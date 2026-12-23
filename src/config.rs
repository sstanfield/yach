//! What the user can configure, and where yach keeps files.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// The agent that yach knows without a configuration.
const GOOSE: (&str, &[&str]) = ("goose", &["goose", "acp"]);

/// The name of the agent that is built in.
pub const OWN_AGENT: &str = "yach";

/// A model for the agent that is built in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// Of an OpenAI chat API, the part before `/chat/completions`.
    pub url: String,
    /// The server's name for it.
    pub model: String,
    /// The environment variable with the key. The key itself is not in this file.
    pub key_env: Option<String>,
    /// Tokens that fit in its context.
    pub context: Option<u64>,
    /// Added to each request.
    pub request: Map<String, Value>,
    /// Send its thoughts back to it.
    pub thoughts: bool,
}

/// A part of a command: a word, or some that are there once for each project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Word {
    One(String),
    Each(Vec<String>),
}

/// What limits the commands of the agent that is built in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sandbox {
    On,
    Offline,
    Off,
    /// A program that is put in front of each command.
    Own(Vec<Word>),
}

/// The configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The name of the agent to run when the user names none.
    pub agent: String,
    /// Names, and the commands with their arguments. Never empty ones.
    pub agents: BTreeMap<String, Vec<String>>,
    pub models: BTreeMap<String, Model>,
    /// The one to use, there is one if there are models.
    pub model: Option<String>,
    /// `None` if the file says nothing about it.
    pub sandbox: Option<Sandbox>,
    /// Directories that the agent that is built in may read, and those it works in too.
    pub read: Vec<String>,
    pub write: Vec<String>,
    /// The most requests and minutes of a turn in the mode `auto`.
    pub auto_steps: Option<u32>,
    pub auto_minutes: Option<u32>,
    /// Edit prompts as vi does.
    pub vi: bool,
    /// Show what the model thinks.
    pub thinking: bool,
}

impl Default for Config {
    fn default() -> Self {
        let (name, command) = GOOSE;
        let command = command.iter().map(|s| s.to_string()).collect();
        Self {
            agent: name.into(),
            agents: BTreeMap::from([(name.into(), command)]),
            models: BTreeMap::new(),
            model: None,
            sandbox: None,
            read: Vec::new(),
            write: Vec::new(),
            auto_steps: None,
            auto_minutes: None,
            vi: false,
            thinking: true,
        }
    }
}

/// What is wrong in a configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Read the file, defaults if there is none. The error is for the user.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}, {e}", path.display())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!("cannot read {}: {err}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let value: Value = serde_json::from_str(text).map_err(|err| {
            // Its message ends with the place.
            let message = err.to_string();
            let what = message.split(" at line ").next().unwrap_or_default();
            ConfigError {
                line: err.line().max(1),
                message: format!("this is not JSON: {what}"),
            }
        })?;
        let keys = keys(text);
        let error = |path: &[&str], message: String| {
            let key = keys.iter().find(|key| key.path == path);
            ConfigError {
                line: key.map_or(1, |key| key.line),
                message,
            }
        };
        let Value::Object(fields) = &value else {
            return Err(error(&[], "the file must be an object, {…}".into()));
        };
        // JSON lets the last one win, without a word.
        for (at, key) in keys.iter().enumerate() {
            if keys.iter().take(at).any(|k| k.path == key.path) {
                let name = key.path.last().map_or("", String::as_str);
                return Err(ConfigError {
                    line: key.line,
                    message: format!("{name:?} is there twice"),
                });
            }
        }

        let mut config = Self::default();
        for (key, value) in fields {
            let wrong = |what: &str| error(&[key], format!("{key:?} must be {what}"));
            match key.as_str() {
                "agent" => {
                    let name = value
                        .as_str()
                        .ok_or_else(|| wrong("the name of an agent"))?;
                    config.agent = name.into();
                }
                "agents" => {
                    let agents = value.as_object();
                    let agents = agents.ok_or_else(|| wrong("an object with names of agents"))?;
                    for (name, command) in agents {
                        if name == OWN_AGENT {
                            let text = format!("{name:?} is built in, take another name");
                            return Err(error(&[key, name], text));
                        }
                        let command = words(command).ok_or_else(|| {
                            let text = "must be a program and its arguments, for example";
                            let text = format!("{name:?} {text} [\"goose\", \"acp\"]");
                            error(&[key, name], text)
                        })?;
                        config.agents.insert(name.clone(), command);
                    }
                }
                "models" => {
                    let models = value.as_object();
                    let models = models.ok_or_else(|| wrong("an object with names of models"))?;
                    for (name, model) in models {
                        let model = parse_model(model).map_err(|(field, text)| match field {
                            Some(field) => error(&[key, name, &field], text),
                            None => error(&[key, name], format!("{name:?} {text}")),
                        })?;
                        config.models.insert(name.clone(), model);
                    }
                }
                "model" => {
                    let name = value.as_str();
                    config.model = Some(name.ok_or_else(|| wrong("the name of a model"))?.into());
                }
                "editor" => {
                    config.vi = match value.as_str() {
                        Some("vi") => true,
                        Some("emacs") => false,
                        _ => return Err(wrong("\"emacs\" or \"vi\"")),
                    }
                }
                "sandbox" => {
                    config.sandbox = Some(parse_sandbox(value).ok_or_else(|| {
                        wrong("\"on\", \"offline\", \"off\" or a program and its arguments")
                    })?);
                }
                "read" | "write" => {
                    // One from here would be another one for each project.
                    let is_whole =
                        |dir: &String| dir.starts_with('/') || dir == "~" || dir.starts_with("~/");
                    let list = words_of(value).filter(|list| list.iter().all(is_whole));
                    let list = list.ok_or_else(|| {
                        wrong("a list of directories, each with / or ~/ at its start")
                    })?;
                    match key.as_str() {
                        "read" => config.read = list,
                        _ => config.write = list,
                    }
                }
                "auto" => {
                    let example = "an object such as {\"steps\": 500, \"minutes\": 480}";
                    for (name, value) in value.as_object().ok_or_else(|| wrong(example))? {
                        let number = value.as_u64().and_then(|n| u32::try_from(n).ok());
                        let number = number.filter(|n| *n > 0);
                        let text = match name.as_str() {
                            "steps" | "minutes" if number.is_none() => "must be a number above 0",
                            "steps" => {
                                config.auto_steps = number;
                                continue;
                            }
                            "minutes" => {
                                config.auto_minutes = number;
                                continue;
                            }
                            _ => "is not known, there are \"minutes\" and \"steps\"",
                        };
                        return Err(error(&[key, name], format!("{name:?} {text}")));
                    }
                }
                "thinking" => {
                    config.thinking = value.as_bool().ok_or_else(|| wrong("true or false"))?;
                }
                _ => {
                    let text = "is not known, there are \"agent\", \"agents\", \"auto\", \"editor\", \
                                \"model\", \"models\", \"read\", \"sandbox\", \"thinking\" \
                                and \"write\"";
                    return Err(error(&[key], format!("{key:?} {text}")));
                }
            }
        }
        if config.agent != OWN_AGENT
            && let Err(message) = config.command(&config.agent)
        {
            return Err(error(&["agent"], message));
        }
        match &config.model {
            Some(name) if !config.models.contains_key(name) => {
                let text = format!("there is no model {name:?} in \"models\"");
                return Err(error(&["model"], text));
            }
            Some(_) => {}
            None => config.model = config.models.keys().next().cloned(),
        }
        Ok(config)
    }

    /// The command of an agent. The error says which ones there are.
    pub fn command(&self, name: &str) -> Result<&[String], String> {
        let command = self.agents.get(name).map(Vec::as_slice);
        command.ok_or_else(|| {
            let names: Vec<&str> = self.agents.keys().map(String::as_str).collect();
            let names = names.join(", ");
            format!("there is no agent {name:?}, \"agents\" has: {names}")
        })
    }
}

/// A model. The error has the field, if it is one, and what is wrong.
fn parse_model(value: &Value) -> Result<Model, (Option<String>, String)> {
    let example = "must have \"url\" and \"model\", for example {\"url\": \
                   \"http://localhost:8000/v1\", \"model\": \"name\"}";
    let fields = value.as_object().ok_or((None, example.to_string()))?;
    let mut model = Model {
        url: String::new(),
        model: String::new(),
        key_env: None,
        context: None,
        request: Map::new(),
        thoughts: true,
    };
    for (key, value) in fields {
        let wrong = |what: &str| (Some(key.clone()), format!("{key:?} must be {what}"));
        let text = || {
            value
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        match key.as_str() {
            "url" => model.url = text().ok_or_else(|| wrong("an address"))?,
            "model" => model.model = text().ok_or_else(|| wrong("the server's name for it"))?,
            "key_env" => {
                let name = text().ok_or_else(|| wrong("the name of an environment variable"))?;
                model.key_env = Some(name);
            }
            "context" => {
                let size = value.as_u64().filter(|size| *size > 0);
                model.context = Some(size.ok_or_else(|| wrong("a number of tokens"))?);
            }
            "request" => {
                let fields = value.as_object();
                model.request = fields.ok_or_else(|| wrong("an object, {…}"))?.clone();
            }
            "thoughts" => {
                model.thoughts = value.as_bool().ok_or_else(|| wrong("true or false"))?;
            }
            _ => {
                let text = "is not known, there are \"context\", \"key_env\", \"model\", \
                            \"request\", \"thoughts\" and \"url\"";
                return Err((Some(key.clone()), format!("{key:?} {text}")));
            }
        }
    }
    if model.url.is_empty() || model.model.is_empty() {
        return Err((None, example.into()));
    }
    Ok(model)
}

fn parse_sandbox(value: &Value) -> Option<Sandbox> {
    let words = match value {
        Value::Bool(true) => return Some(Sandbox::On),
        Value::Bool(false) => return Some(Sandbox::Off),
        Value::String(text) => {
            return match text.as_str() {
                "on" => Some(Sandbox::On),
                "offline" => Some(Sandbox::Offline),
                "off" => Some(Sandbox::Off),
                _ => None,
            };
        }
        value => value.as_array()?,
    };
    let word = |word: &Value| match word {
        Value::String(word) => Some(Word::One(word.clone())),
        word => words_of(word).map(Word::Each),
    };
    let words: Vec<Word> = words.iter().map(word).collect::<Option<_>>()?;
    let is_program = matches!(words.first(), Some(Word::One(name)) if !name.is_empty());
    is_program.then_some(Sandbox::Own(words))
}

fn words_of(value: &Value) -> Option<Vec<String>> {
    let words = value.as_array()?.iter();
    words
        .map(|word| word.as_str().map(str::to_string))
        .collect()
}

/// A list of strings that is not empty, and names a program.
fn words(value: &Value) -> Option<Vec<String>> {
    let words = words_of(value)?;
    words
        .first()
        .is_some_and(|w| !w.is_empty())
        .then_some(words)
}

/// A key and the line it is in.
#[derive(Debug, PartialEq, Eq)]
struct Key {
    /// The keys around it, and the key itself.
    path: Vec<String>,
    line: usize,
}

/// All keys of a text that is JSON, in order. `serde_json` does not tell where they
/// are. Those in arrays are left out.
fn keys(text: &str) -> Vec<Key> {
    let mut out = Vec::new();
    // The key that each open object or array is the value of.
    let mut open: Vec<Option<String>> = Vec::new();
    let mut last: Option<String> = None;
    let mut line = 1;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        match c {
            '\n' => line += 1,
            '{' => open.push(last.take()),
            '[' => {
                last = None;
                open.push(None);
            }
            '}' | ']' => {
                open.pop();
                last = None;
            }
            ',' => last = None,
            '"' => {
                let mut escaped = false;
                let end = rest.char_indices().skip(1).find(|(_, c)| {
                    let is_end = *c == '"' && !escaped;
                    escaped = *c == '\\' && !escaped;
                    is_end
                });
                len = end.map_or(rest.len(), |(at, _)| at + 1);
                let (string, after) = rest.split_at_checked(len).unwrap_or((rest, ""));
                if after.trim_start().starts_with(':') {
                    let key: String = serde_json::from_str(string).unwrap_or_default();
                    // The first one has no key.
                    let around = open.iter().skip(1).cloned().collect::<Option<Vec<_>>>();
                    if let Some(mut path) = around {
                        path.push(key.clone());
                        out.push(Key { path, line });
                    }
                    last = Some(key);
                }
            }
            _ => {}
        }
        rest = rest.get(len..).unwrap_or_default();
    }
    out
}

/// The configuration file. `None` without a home directory.
pub fn config_file() -> Option<PathBuf> {
    let dir = dir_for("XDG_CONFIG_HOME", ".config")?;
    Some(dir.join("config.json"))
}

/// The directory for the history, logs and rescued transcripts. `None` without a
/// home directory.
pub fn state_dir() -> Option<PathBuf> {
    dir_for("XDG_STATE_HOME", ".local/state")
}

fn dir_for(variable: &str, default: &str) -> Option<PathBuf> {
    let xdg = std::env::var_os(variable).map(PathBuf::from);
    our_dir(xdg, std::env::home_dir(), default)
}

fn our_dir(xdg: Option<PathBuf>, home: Option<PathBuf>, default: &str) -> Option<PathBuf> {
    // The specification says to ignore relative ones.
    let base = xdg.filter(|dir| dir.is_absolute());
    let base = base.or_else(|| Some(home.filter(|h| h.is_absolute())?.join(default)));
    Some(base?.join("yach"))
}

/// Make a directory that only the user can read, if it is not there.
pub fn make_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_files_go() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            let dir = our_dir(xdg.map(PathBuf::from), home.map(PathBuf::from), ".x/y");
            dir.map(|dir| dir.display().to_string())
        };
        assert_eq!(dir(Some("/x"), Some("/h")).as_deref(), Some("/x/yach"));
        let home = Some("/h/.x/y/yach".to_string());
        assert_eq!(dir(Some("x"), Some("/h")), home);
        assert_eq!(dir(None, Some("/h")), home);
        assert_eq!(dir(Some(""), None), None);
    }

    #[test]
    fn a_configuration() {
        assert_eq!(Config::parse("{}"), Ok(Config::default()));
        let text = r#"{
            "agent": "other", "editor": "vi", "thinking": false,
            "agents": { "other": ["env", "A={\"b\": 1}", "x"] }
        }"#;
        let config = Config::parse(text).unwrap();
        assert!(config.vi && !config.thinking);
        assert_eq!(config.command("other").unwrap()[1], "A={\"b\": 1}");
        // Still there, and can be another one.
        assert_eq!(config.command("goose").unwrap(), ["goose", "acp"]);
        let config = Config::parse(r#"{"agents": {"goose": ["g"]}}"#).unwrap();
        assert_eq!(config.command("goose").unwrap(), ["g"]);
        assert!(config.command("x").unwrap_err().contains("goose"));
    }

    #[test]
    fn models() {
        let text = r#"{
            "agent": "yach", "models": {
                "b": { "url": "http://x/v1", "model": "q:low" },
                "a": { "url": "https://y", "model": "z", "key_env": "K", "context": 1000,
                       "request": { "stream_options": null }, "thoughts": false }
            }
        }"#;
        let config = Config::parse(text).unwrap();
        assert_eq!(config.model.as_deref(), Some("a"), "the first by name");
        let b = &config.models["b"];
        assert!(b.thoughts && b.key_env.is_none() && b.request.is_empty());
        assert_eq!(config.models["a"].request["stream_options"], Value::Null);
        // Without models it says so only when it is used.
        assert_eq!(Config::parse(r#"{"agent": "yach"}"#).unwrap().model, None);
    }

    #[test]
    fn limits_of_auto() {
        let config = Config::parse(r#"{"auto": {"steps": 5, "minutes": 60}}"#).unwrap();
        assert_eq!(
            (config.auto_steps, config.auto_minutes),
            (Some(5), Some(60))
        );
        for (wrong, part) in [
            ("1", "\"auto\" must be an object"),
            ("{\"steps\": 0}", "\"steps\" must be"),
            ("{\"minutes\": \"1\"}", "\"minutes\" must be"),
            ("{\"hours\": 1}", "\"hours\" is not known"),
        ] {
            let error = Config::parse(&format!("{{\n\"auto\": {wrong}}}")).unwrap_err();
            assert!(error.line == 2 && error.message.contains(part), "{error}");
        }
    }

    #[test]
    fn directories() {
        let config = Config::parse(r#"{"read": ["~/a", "/b"], "write": ["~"]}"#).unwrap();
        assert_eq!((config.read.len(), config.write[0].as_str()), (2, "~"));
        for wrong in ["1", "\"/a\"", "[1]", "[\"a\"]", "[\"~a\"]", "[\"\"]"] {
            let error = Config::parse(&format!("{{\"write\": {wrong}}}")).unwrap_err();
            assert!(error.message.contains("list of directories"), "{wrong}");
        }
    }

    #[test]
    fn sandboxes() {
        let sandbox = |text: &str| {
            let text = format!("{{\"sandbox\": {text}}}");
            Config::parse(&text).map(|config| config.sandbox)
        };
        assert_eq!(Config::default().sandbox, None);
        assert_eq!(sandbox("true"), Ok(Some(Sandbox::On)));
        assert_eq!(sandbox("\"offline\""), Ok(Some(Sandbox::Offline)));
        assert_eq!(sandbox("false"), Ok(Some(Sandbox::Off)));
        let own = Sandbox::Own(vec![
            Word::One("box".into()),
            Word::Each(vec!["-w".into(), "{project}".into()]),
        ]);
        assert_eq!(sandbox(r#"["box", ["-w", "{project}"]]"#), Ok(Some(own)));
        for wrong in [
            "1",
            "\"yes\"",
            "[]",
            "[\"\"]",
            "[[\"a\"]]",
            "[\"a\", 1]",
            "[\"a\", [1]]",
        ] {
            assert!(sandbox(wrong).is_err(), "{wrong}");
        }
    }

    /// The exit condition of milestone 4: line and key.
    #[test]
    fn errors_name_the_line_and_the_key() {
        for (text, line, part) in [
            ("", 1, "not JSON"),
            ("{\n\"agent\": \"goose\",\n}", 3, "not JSON"),
            ("[]", 1, "object"),
            ("{\n\n\"edtor\": 1}", 3, "\"edtor\" is not known"),
            ("{\"a\\u0067ent\":\n 1}", 1, "\"agent\" must be"),
            ("{\n\"agent\": \"x\"}", 2, "no agent \"x\""),
            (
                "{\"agents\": {},\n\"editor\": \"nano\"}",
                2,
                "\"editor\" must be",
            ),
            ("{\n\"thinking\": \"off\"}", 2, "\"thinking\" must be"),
            ("{\n\"agents\": []}", 2, "\"agents\" must be"),
            (
                "{\"agents\": {\n\"a\": [\"x\"],\n\"b\": []}}",
                3,
                "\"b\" must be",
            ),
            ("{\"agents\": {\n\"a\": [\"\"]}}", 2, "\"a\" must be"),
            ("{\"agents\": {\n\"a\": [\"x\", 1]}}", 2, "\"a\" must be"),
            ("{\"agents\": {\n\"a\": \"x y\"}}", 2, "\"a\" must be"),
            // The same key in two places is found in the right one.
            (
                "{\"agents\": {\"editor\": [\"x\"]},\n\"editor\": 1}",
                2,
                "\"editor\" must",
            ),
            ("{\"editor\": \"vi\",\n\"editor\": \"emacs\"}", 2, "twice"),
            (
                "{\"agents\": {\n\"yach\": [\"x\"]}}",
                2,
                "\"yach\" is built in",
            ),
            ("{\n\"models\": 1}", 2, "\"models\" must be"),
            ("{\"models\": {\n\"a\": 1}}", 2, "\"a\" must have"),
            (
                "{\"models\": {\n\"a\": {\"url\": \"http://x\"}}}",
                2,
                "\"a\" must have",
            ),
            (
                "{\"models\": {\"a\": {\n\"url\": 1}}}",
                2,
                "\"url\" must be",
            ),
            (
                "{\"models\": {\"a\": {\n\"key\": \"x\"}}}",
                2,
                "\"key\" is not known",
            ),
            (
                "{\"models\": {\"a\": {\n\"context\": 0}}}",
                2,
                "\"context\" must be",
            ),
            ("{\n\"model\": \"x\"}", 2, "no model \"x\""),
        ] {
            let error = Config::parse(text).unwrap_err();
            assert_eq!(error.line, line, "{text}: {error}");
            assert!(error.message.contains(part), "{text}: {error}");
        }
    }
}
