//! The models of a session: those of the configuration, and what their servers have.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::model::Model;
use super::model::chat;
use super::model::http::{self, Piece};
use super::tools::TICK;
use crate::model::{Choice, SessionOption};

/// The effort for which nothing is sent.
const DEFAULT: &str = "default";

/// How long a server may take to say what it has.
const LIST_TIME: Duration = Duration::from_secs(20);

/// More than any server has, and what a broken one may send.
const MOST_MODELS: usize = 5000;
const MOST_BYTES: usize = 16 * 1024 * 1024;

/// Where servers say how many tokens fit. There is no standard for it.
const CONTEXT: [&str; 4] = [
    "max_model_len",
    "context_length",
    "context_window",
    "max_input_tokens",
];

/// Where servers listen on this machine if nobody says something else: oMLX and vLLM, llama.cpp
/// before and now, LM Studio, Ollama.
pub const LOCAL_PORTS: [u16; 5] = [8000, 8080, 9931, 1234, 11434];

/// How long one of them has to answer.
const LOCAL_TIME: Duration = Duration::from_millis(1500);

/// A model in the list of a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub context: Option<u64>,
}

/// It only grows, so an index always means the same model.
pub struct Models(Mutex<Vec<Arc<Model>>>);

impl Models {
    pub fn new(models: Vec<Model>) -> Self {
        Self(Mutex::new(models.into_iter().map(Arc::new).collect()))
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Arc<Model>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, index: usize) -> Option<Arc<Model>> {
        self.lock().get(index).cloned()
    }

    /// The index of a model. One that a server had before is there again.
    pub fn find(&self, name: &str) -> Option<usize> {
        let mut models = self.lock();
        let known = models.iter().position(|model| model.name == name);
        known.or_else(|| {
            let id = |entry: &Arc<Model>| {
                let rest = name.strip_prefix(&entry.server)?.strip_prefix('/')?;
                (entry.is_entry() && !rest.is_empty()).then(|| rest.to_string())
            };
            let found = models.iter().filter_map(|entry| Some((entry, id(entry)?)));
            let (entry, id) = found.max_by_key(|(entry, _)| entry.server.len())?;
            let model = entry.other(&id, None);
            models.push(Arc::new(model));
            Some(models.len() - 1)
        })
    }

    /// One entry for each server.
    pub fn servers(&self) -> Vec<Arc<Model>> {
        let mut servers: Vec<Arc<Model>> = Vec::new();
        for model in self.lock().iter().filter(|model| model.is_entry()) {
            if !servers.iter().any(|known| known.has_server_of(model)) {
                servers.push(Arc::clone(model));
            }
        }
        servers
    }

    /// Take in what the server of this entry has. False if nothing is new.
    pub fn learn(&self, entry: &Model, list: &[Listed]) -> bool {
        let mut models = self.lock();
        let mut is_new = false;
        for model in models.iter_mut().filter(|model| model.has_server_of(entry)) {
            let mut better = Model::clone(model);
            if let ("", [only]) = (better.id.as_str(), list) {
                // Nothing to choose.
                better.id.clone_from(&only.id);
            }
            let listed = list.iter().find(|listed| listed.id == better.id);
            better.context = better.context.or(listed.and_then(|listed| listed.context));
            if better.id != model.id || better.context != model.context {
                *model = Arc::new(better);
                is_new = true;
            }
        }
        for listed in list {
            let is_it = |model: &Arc<Model>| model.has_server_of(entry) && model.id == listed.id;
            if !models.iter().any(is_it) {
                models.push(Arc::new(entry.other(&listed.id, listed.context)));
                is_new = true;
            }
        }
        is_new
    }

    /// What the user can choose.
    pub fn option(&self, chosen: usize) -> SessionOption {
        let models = self.lock();
        let current = models.get(chosen);
        // One without an id cannot be used, it is only shown until there is another.
        let is_open = |(at, model): &(usize, &Arc<Model>)| !model.id.is_empty() || *at == chosen;
        let choices = models.iter().enumerate().filter(is_open);
        let choices = choices.map(|(_, model)| {
            let server = model.target.authority();
            let (name, description) = match (model.id.is_empty(), model.is_entry()) {
                (true, _) => ("no model yet".into(), format!("take one of {server}")),
                (_, true) => (model.name.clone(), format!("{} at {server}", model.id)),
                // The name of its server is long, and mostly the same.
                (_, false) => (model.id.clone(), format!("{} at {server}", model.server)),
            };
            Choice {
                value: model.name.clone(),
                name,
                description: Some(description),
            }
        });
        SessionOption {
            id: "model".into(),
            name: "Model".into(),
            category: Some("model".into()),
            current: current.map(|model| model.name.clone()).unwrap_or_default(),
            choices: choices.collect(),
        }
    }
}

/// How much this model thinks, `None` if there is nothing to choose.
pub fn effort_option(model: &Model, chosen: Option<&str>) -> Option<SessionOption> {
    let names = model.efforts.iter().map(|(name, _)| name.as_str());
    let choice = |name: &str| Choice {
        value: name.into(),
        name: name.into(),
        description: (name == DEFAULT).then(|| "what the server does by itself".into()),
    };
    (!model.efforts.is_empty()).then(|| SessionOption {
        id: "effort".into(),
        name: "Effort".into(),
        category: Some("thought_level".into()),
        current: chosen
            .filter(|name| model.effort(name).is_some())
            .unwrap_or(DEFAULT)
            .into(),
        choices: [DEFAULT].into_iter().chain(names).map(choice).collect(),
    })
}

/// An effort that this model has, `None` is the default. The error is for the user.
pub fn known_effort(model: &Model, name: &str) -> Result<Option<String>, String> {
    if name == DEFAULT {
        return Ok(None);
    }
    match model.effort(name) {
        Some(_) => Ok(Some(name.into())),
        None => {
            let names = model.efforts.iter().map(|(name, _)| name.as_str());
            let names: Vec<&str> = [DEFAULT].into_iter().chain(names).collect();
            Err(format!(
                "the model {:?} has no effort {name:?}, there are: {}",
                model.name,
                names.join(", ")
            ))
        }
    }
}

/// What runs on this machine.
#[derive(Default)]
pub struct Local {
    /// One entry for each server.
    pub models: Vec<Model>,
    /// Servers that want a key.
    pub locked: Vec<String>,
}

/// Look for servers with models on this machine.
pub fn find_local(ports: &[u16]) -> Local {
    let look = |port: u16| {
        let url = format!("http://127.0.0.1:{port}/v1");
        let mut model = Model::new(&format!("local-{port}"), &url, "", None).ok()?;
        let start = Instant::now();
        let (status, body) = fetch_list(&model, || start.elapsed() > LOCAL_TIME)?.ok()?;
        let list = match status {
            200 => read_list(&body)?,
            401 | 403 => return Some(Err(model.target.authority())),
            _ => return None,
        };
        if let [only] = list.as_slice() {
            // With several the user has to say it: to load another one can take minutes, and
            // the place of the one that is in use.
            model.id.clone_from(&only.id);
            model.context = only.context;
        }
        (!list.is_empty()).then_some(Ok(model))
    };
    let mut local = Local::default();
    std::thread::scope(|scope| {
        let threads: Vec<_> = ports
            .iter()
            .map(|port| scope.spawn(move || look(*port)))
            .collect();
        for thread in threads {
            match thread.join() {
                Ok(Some(Ok(model))) => local.models.push(model),
                Ok(Some(Err(server))) => local.locked.push(server),
                _ => {}
            }
        }
    });
    local
}

/// Ask the server what it has. `None` if this is not wanted any more, the error is for the
/// user.
pub fn list(entry: &Model, is_over: impl Fn() -> bool) -> Option<Result<Vec<Listed>, String>> {
    let server = entry.target.authority();
    let (status, body) = match fetch_list(entry, is_over)? {
        Ok(answer) => answer,
        Err(why) => return Some(Err(why)),
    };
    if status != 200 {
        let body = entry.hide_key(&String::from_utf8_lossy(&body));
        let said = entry.hide_key(&chat::error_message(body.as_bytes()));
        let why = format!("{server} does not list its models: status {status} {said}");
        return Some(Err(why.trim_end().into()));
    }
    let Some(list) = read_list(&body) else {
        return Some(Err(format!("{server} sent no list of models")));
    };
    Some(Ok(list))
}

/// The status and the body.
type Fetched = Result<(u16, Vec<u8>), String>;

fn fetch_list(entry: &Model, is_over: impl Fn() -> bool) -> Option<Fetched> {
    let start = Instant::now();
    let answer = http::get(&entry.target, "/models", entry.key.as_deref());
    let (mut status, mut body) = (0, Vec::new());
    let server = entry.target.authority();
    loop {
        if is_over() {
            return None;
        }
        if start.elapsed() >= LIST_TIME {
            return Some(Err(format!("{server} does not say which models it has")));
        }
        match answer.next(TICK) {
            None => {}
            Some(Err(why)) => return Some(Err(why)),
            Some(Ok(Piece::Status(code, _))) => status = code,
            Some(Ok(Piece::Data(data))) => {
                body.extend(data);
                if body.len() > MOST_BYTES {
                    return Some(Err(format!("the list of models of {server} is too long")));
                }
            }
            Some(Ok(Piece::End)) => return Some(Ok((status, body))),
        }
    }
}

fn read_list(body: &[u8]) -> Option<Vec<Listed>> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let list = body.get("data").unwrap_or(&body).as_array()?;
    let mut models: Vec<Listed> = Vec::new();
    for model in list.iter().take(MOST_MODELS) {
        let id = model.get("id").and_then(Value::as_str).unwrap_or_default();
        if id.is_empty() || models.iter().any(|known| known.id == id) {
            continue;
        }
        let number = |name: &&str| model.get(*name).and_then(Value::as_u64);
        models.push(Listed {
            id: id.into(),
            context: CONTEXT.iter().find_map(number).filter(|size| *size > 0),
        });
    }
    Some(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(name: &str, port: u16, id: &str) -> Model {
        Model::new(name, &format!("http://h:{port}/v1"), id, None).unwrap()
    }

    fn listed(id: &str, context: Option<u64>) -> Listed {
        Listed {
            id: id.into(),
            context,
        }
    }

    fn names(models: &Models, chosen: usize) -> Vec<String> {
        let option = models.option(chosen);
        option.choices.into_iter().map(|c| c.value).collect()
    }

    /// Nothing listens, something else does, one wants a key, one has several models, one has
    /// a single one.
    #[test]
    fn servers_on_this_machine() {
        use std::io::{Read, Write};
        let serve = |status: &'static str, body: &'static str| {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = server.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for stream in server.incoming() {
                    let mut stream = stream.unwrap();
                    let _ = stream.read(&mut [0; 1024]);
                    let length = body.len();
                    let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n\r\n");
                    let _ = stream.write_all((head + body).as_bytes());
                }
            });
            port
        };
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let nothing = closed.local_addr().unwrap().port();
        drop(closed);
        let page = serve("200", "<html>");
        let locked = serve("401", "{}");
        let two = serve("200", r#"{"data": [{"id": "a"}, {"id": "b"}]}"#);
        let one = serve("200", r#"{"data": [{"id": "c", "max_model_len": 7}]}"#);
        // Takes connections and says nothing.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let quiet = silent.local_addr().unwrap().port();
        let start = Instant::now();
        let found = find_local(&[nothing, page, locked, quiet, two, one]);
        assert!(start.elapsed() < LOCAL_TIME * 2);
        assert_eq!(found.locked, [format!("127.0.0.1:{locked}")]);
        let found: Vec<_> = found
            .models
            .iter()
            .map(|m| (m.name.as_str(), m.id.as_str(), m.context))
            .collect();
        let names = [format!("local-{two}"), format!("local-{one}")];
        assert_eq!(
            found,
            [
                (names[0].as_str(), "", None),
                (names[1].as_str(), "c", Some(7))
            ]
        );
    }

    #[test]
    fn what_servers_send() {
        let body = json!({"object": "list", "data": [
            {"id": "a", "max_model_len": 10}, {"id": "b", "context_length": 20}, {"id": "a"},
            {"id": ""}, {"name": "x"}, 1, {"id": "c", "context_length": "x"},
            {"id": "d", "max_model_len": null, "context_length": 0}]});
        let list = read_list(body.to_string().as_bytes()).unwrap();
        let expected = [("a", Some(10)), ("b", Some(20)), ("c", None), ("d", None)];
        assert_eq!(list, expected.map(|(id, context)| listed(id, context)));
        // Some send only the list.
        assert_eq!(
            read_list(br#"[{"id": "a"}]"#),
            Some(vec![listed("a", None)])
        );
        for wrong in ["", "{}", "<html>", "{\"data\": {}}"] {
            assert_eq!(read_list(wrong.as_bytes()), None, "{wrong}");
        }
    }

    #[test]
    fn the_list_of_a_server() {
        let mut own = entry("own", 1, "a");
        own.context = Some(5);
        let models = Models::new(vec![own, entry("same", 1, "b"), entry("free", 2, "")]);
        let servers = models.servers();
        assert_eq!(servers.len(), 2);
        assert_eq!(names(&models, 0), ["own", "same"]);
        assert_eq!(names(&models, 2), ["own", "same", "free"]);
        assert_eq!(models.option(2).choices[2].name, "no model yet");

        let list = ["a", "b", "c"].map(|id| listed(id, Some(9)));
        assert!(models.learn(&servers[0], &list) && !models.learn(&servers[0], &list));
        assert_eq!(names(&models, 0), ["own", "same", "own/c"]);
        let context = |at: usize| models.get(at).unwrap().context;
        // What the user says counts more.
        assert_eq!((context(0), context(1)), (Some(5), Some(9)));

        // Several to choose from, then only one.
        models.learn(&servers[1], &[listed("x", None), listed("y", None)]);
        assert_eq!(models.get(2).unwrap().id, "");
        models.learn(&servers[1], &[listed("x", Some(3))]);
        assert_eq!(models.get(2).unwrap().id, "x");
        assert_eq!(context(2), Some(3));

        // By name, also before the server has said anything.
        assert_eq!(models.find("own/c"), Some(3));
        let new = models.find("free/some/z").unwrap();
        assert_eq!(models.get(new).unwrap().id, "some/z");
        assert_eq!(models.find("free/some/z"), Some(new));
        for wrong in ["nobody", "own/", "nobody/x", "own/c/"] {
            let found = models.find(wrong);
            assert_eq!(found.is_some(), wrong == "own/c/", "{wrong}");
        }
    }

    #[test]
    fn efforts() {
        let mut model = entry("m", 1, "a");
        assert_eq!(effort_option(&model, Some("high")), None);
        model.request = json!({"temperature": 1, "kwargs": {"a": 1, "think": true}})
            .as_object()
            .unwrap()
            .clone();
        let fields = |value: Value| value.as_object().unwrap().clone();
        model.efforts = vec![
            ("off".into(), fields(json!({"kwargs": {"think": false}}))),
            ("high".into(), fields(json!({"reasoning_effort": "high"}))),
        ];
        let current = |name| effort_option(&model, name).unwrap().current;
        assert_eq!(current(None), "default");
        assert_eq!(
            (current(Some("high")), current(Some("x"))),
            ("high".into(), "default".into())
        );
        let request = |name| Value::Object(model.with_effort(name).request);
        assert_eq!(request(None), Value::Object(model.request.clone()));
        assert_eq!(request(Some("x")), Value::Object(model.request.clone()));
        // Objects are put together, the rest is replaced.
        assert_eq!(
            request(Some("off")),
            json!({"temperature": 1, "kwargs": {"a": 1, "think": false}})
        );
        assert_eq!(request(Some("high"))["reasoning_effort"], "high");
        assert_eq!(known_effort(&model, "default"), Ok(None));
        assert!(
            known_effort(&model, "x")
                .unwrap_err()
                .contains("default, off, high")
        );
    }
}
