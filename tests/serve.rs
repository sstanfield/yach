//! `yach --acp` as a client sees it, with a server that plays the model. The names in the
//! comments are the requirements in docs/ACP.md.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::agent::LIMIT;
use common::model_server::{ModelServer, Say, last};
use serde_json::{Value, json};

/// A directory that goes away, with a project in it.
struct Place(PathBuf);

impl Place {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("yach-serve-{}-{number}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(dir.join("project")).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn cwd(&self) -> PathBuf {
        self.0.join("project")
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    next: u64,
    /// All that came, in order.
    seen: Vec<Value>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn start(place: &Place, server: &ModelServer) -> Self {
        Self::run(&common::served(&place.0, &server.url()))
    }

    fn run(command: &[String]) -> Self {
        let mut command_line = Command::new(&command[0]);
        command_line.args(&command[1..]);
        command_line.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = {
            let _one = yach::process::one_start();
            command_line.stderr(Stdio::null()).spawn().unwrap()
        };
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                // E1: nothing else is on stdout.
                let line = line.unwrap();
                let message: Value =
                    serde_json::from_str(&line).unwrap_or_else(|err| panic!("{err}: {line}"));
                assert_eq!(message["jsonrpc"], "2.0");
                if sender.send(message).is_err() {
                    // The end of the pipe goes too.
                    return;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            messages,
            next: 0,
            seen: Vec::new(),
        }
    }

    /// With the capabilities of a client, and a session.
    fn with_session(place: &Place, server: &ModelServer, can: Value) -> (Self, String) {
        let mut client = Self::start(place, server);
        client.initialize(can);
        let session = client.open(place);
        (client, session)
    }

    fn initialize(&mut self, can: Value) -> Value {
        let params = json!({"protocolVersion": 1, "clientCapabilities": can});
        self.call("initialize", params).unwrap()
    }

    fn open(&mut self, place: &Place) -> String {
        let new = json!({"cwd": place.cwd(), "mcpServers": []});
        let new = self.call("session/new", new).unwrap();
        new["sessionId"].as_str().unwrap().into()
    }

    fn write(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
    }

    /// Returns the id.
    fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write(&message.to_string());
        id
    }

    fn notify(&mut self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.write(&message.to_string());
    }

    fn reply(&mut self, id: &Value, result: Value) {
        let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
        self.write(&message.to_string());
    }

    fn next(&mut self) -> Value {
        let message = self.messages.recv_timeout(LIMIT);
        let message = message.unwrap_or_else(|err| panic!("{err}: {:#?}", self.seen));
        self.seen.push(message.clone());
        message
    }

    fn wait(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.next();
            if matches(&message) {
                return message;
            }
        }
    }

    /// The result, or the code of the error.
    fn result(&mut self, id: u64) -> Result<Value, i64> {
        let answer = self.wait(|m| m["method"].is_null() && m["id"] == id);
        match answer.get("result") {
            Some(result) => Ok(result.clone()),
            None => Err(answer["error"]["code"].as_i64().unwrap()),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, i64> {
        let id = self.request(method, params);
        self.result(id)
    }

    fn prompt(&mut self, session: &str, text: &str) -> u64 {
        let block = json!({"type": "text", "text": text});
        self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [block]}),
        )
    }

    /// The updates of this kind so far.
    fn updates(&self, kind: &str) -> Vec<&Value> {
        let updates = self.seen.iter().map(|m| &m["params"]["update"]);
        updates.filter(|u| u["sessionUpdate"] == kind).collect()
    }

    fn text(&self, kind: &str) -> String {
        let updates = self.updates(kind).into_iter();
        updates
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect()
    }

    /// Whether it ends by itself, soon.
    fn ends(&mut self) -> Option<i32> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("it does not end");
    }
}

fn is(method: &'static str) -> impl Fn(&Value) -> bool {
    move |message| message["method"] == method
}

/// The model answers each request with the next of these, then with "end".
fn steps(steps: Vec<Vec<Say>>) -> ModelServer {
    let steps = Mutex::new(steps.into_iter());
    let end = || vec![Say::Text("end")];
    ModelServer::start(move |_| steps.lock().unwrap().next().unwrap_or_else(end))
}

fn write(path: &str) -> Say {
    Say::call(
        "write",
        &json!({"path": path, "content": "new\n"}).to_string(),
    )
}

fn shell(command: &str) -> Say {
    Say::call("shell", &json!({"command": command}).to_string())
}

fn yes() -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": "yes"}})
}

#[test]
fn a_turn_with_a_change() {
    let place = Place::new();
    let server = steps(vec![vec![Say::Text("I write it."), write("a.txt")]]);
    let mut client = Client::start(&place, &server);
    let about = client.initialize(json!({}));
    assert_eq!(about["protocolVersion"], 1);
    assert_eq!(about["agentCapabilities"]["loadSession"], true);
    let new = json!({"cwd": place.cwd(), "mcpServers": []});
    let new = client.call("session/new", new).unwrap();
    let session = new["sessionId"].as_str().unwrap().to_string();
    let options = new["configOptions"].as_array().unwrap();
    let ids: Vec<_> = options.iter().map(|o| o["id"].as_str().unwrap()).collect();
    assert_eq!(ids[..3], ["mode", "sandbox", "model"]);
    assert_eq!(new["modes"]["currentModeId"], "ask");
    client.wait(|m| m["params"]["update"]["sessionUpdate"] == "available_commands_update");

    let id = client.prompt(&session, "write a file");
    let ask = client.wait(is("session/request_permission"));
    let (asked, options) = (&ask["params"], &ask["params"]["options"]);
    assert_eq!(asked["sessionId"], *session);
    assert_eq!(options[0]["kind"], "allow_once");
    let call = client.updates("tool_call")[0].clone();
    assert_eq!(call["toolCallId"], asked["toolCall"]["toolCallId"]);
    assert_eq!(
        (&call["kind"], &call["title"]),
        (&json!("edit"), &json!("a.txt"))
    );
    let path = place.cwd().join("a.txt");
    let diff = json!({"type": "diff", "path": path, "oldText": null, "newText": "new\n"});
    assert_eq!(call["content"], json!([diff]));
    assert!(!path.exists());
    client.reply(&ask["id"], yes());
    // E3: nothing of the turn comes after its answer.
    assert_eq!(client.result(id), Ok(json!({"stopReason": "end_turn"})));
    assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
    let calls = client.updates("tool_call_update");
    let last = calls.iter().rev().find(|u| !u["status"].is_null()).unwrap();
    assert_eq!(last["status"], "completed");
    assert_eq!(last["content"], json!([diff]));
    assert_eq!(client.text("agent_message_chunk"), "I write it.end");
    let title = client.updates("session_info_update")[0];
    assert_eq!(title["title"], "write a file");
    drop(client.stdin.take());
    assert_eq!(client.ends(), Some(0));
    assert!(client.messages.try_iter().count() == 0);
}

/// E4: only a yes is a yes.
#[test]
fn answers() {
    let selected = |id: &str| json!({"outcome": {"outcome": "selected", "optionId": id}});
    for (answer, is_yes) in [
        (json!({"result": yes()}), true),
        (json!({"result": selected("no")}), false),
        (json!({"result": selected("other")}), false),
        (
            json!({"result": {"outcome": {"outcome": "cancelled"}}}),
            false,
        ),
        (
            json!({"result": {"outcome": {"outcome": "_new", "optionId": "yes"}}}),
            false,
        ),
        (json!({"result": {"outcome": {"optionId": "yes"}}}), false),
        (json!({"result": {}}), false),
        (json!({"result": null}), false),
        (json!({"error": {"code": -32603, "message": "no"}}), false),
    ] {
        let place = Place::new();
        let server = steps(vec![vec![write("a.txt")]]);
        let (mut client, session) = Client::with_session(&place, &server, json!({}));
        let id = client.prompt(&session, "go");
        let ask = client.wait(is("session/request_permission"));
        // Somebody else's id does nothing.
        client.reply(&json!(999), yes());
        client.reply(&json!("x"), yes());
        let mut message = answer.clone();
        message["jsonrpc"] = json!("2.0");
        message["id"] = ask["id"].clone();
        client.write(&message.to_string());
        assert_eq!(client.result(id).unwrap()["stopReason"], "end_turn");
        assert_eq!(place.cwd().join("a.txt").exists(), is_yes, "{answer}");
    }
}

/// E2.
#[test]
fn bad_input() {
    let place = Place::new();
    let server = steps(Vec::new());
    let mut client = Client::start(&place, &server);
    let cwd = place.cwd();
    for (line, code) in [
        ("hello", -32700),
        ("[]", -32600),
        ("{}", -32600),
        (r#"{"method": 1}"#, -32600),
        (r#"{"id": [], "method": 1}"#, -32600),
        ("\u{0}", -32700),
    ] {
        client.write(line);
        let answer = client.next();
        assert_eq!(
            (&answer["id"], &answer["error"]["code"]),
            (&Value::Null, &json!(code))
        );
    }
    // The client has to know which request it was, but an answer has none.
    client.write(r#"{"id": 3}"#);
    client.write(r#"{"id": "a", "method": 1}"#);
    let answer = client.next();
    assert_eq!(
        (&answer["id"], &answer["error"]["code"]),
        (&json!("a"), &json!(-32600))
    );
    client.write("");
    client.notify("nobody/knows", json!({}));
    client.notify("session/cancel", json!({"sessionId": "x"}));
    client.notify("session/cancel", Value::Null);
    client.notify("$/cancel_request", json!({"requestId": 7}));
    let block = json!([{"type": "text", "text": "hi"}]);
    let session = client.open(&place);
    for (method, params, code) in [
        ("nobody/knows", json!({}), -32601),
        ("authenticate", json!({"methodId": "x"}), -32601),
        ("session/new", json!({}), -32602),
        (
            "session/new",
            json!({"cwd": "project", "mcpServers": []}),
            -32602,
        ),
        ("session/new", json!({"cwd": cwd, "mcpServers": 1}), -32602),
        (
            "session/new",
            json!({"cwd": cwd, "additionalDirectories": ["x"]}),
            -32602,
        ),
        (
            "session/new",
            json!({"cwd": cwd.join("gone"), "mcpServers": []}),
            -32603,
        ),
        (
            "session/load",
            json!({"cwd": cwd, "mcpServers": []}),
            -32602,
        ),
        (
            "session/load",
            json!({"cwd": cwd, "sessionId": "x", "mcpServers": []}),
            -32002,
        ),
        (
            "session/resume",
            json!({"cwd": cwd, "sessionId": "../x"}),
            -32002,
        ),
        ("session/list", json!({"cwd": "x"}), -32602),
        ("session/list", json!({"cursor": "x"}), -32602),
        ("session/prompt", json!({"prompt": block}), -32602),
        (
            "session/prompt",
            json!({"sessionId": "x", "prompt": block}),
            -32002,
        ),
        (
            "session/prompt",
            json!({"sessionId": session, "prompt": []}),
            -32602,
        ),
        (
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "image"}]}),
            -32602,
        ),
        (
            "session/set_mode",
            json!({"sessionId": session, "modeId": "x"}),
            -32602,
        ),
        ("session/set_mode", json!({"sessionId": session}), -32602),
        (
            "session/set_config_option",
            json!({"sessionId": session, "configId": "x", "value": "y"}),
            -32602,
        ),
        (
            "session/set_config_option",
            json!({"sessionId": session, "configId": "mode", "type": "boolean", "value": true}),
            -32602,
        ),
    ] {
        assert_eq!(
            client.call(method, params.clone()),
            Err(code),
            "{method} {params}"
        );
    }
    let id = client.prompt(&session, "hi");
    assert_eq!(client.result(id).unwrap()["stopReason"], "end_turn");
}

/// E3. The second prompt waits for the first one.
#[test]
fn cancel_and_wait() {
    let place = Place::new();
    let server = ModelServer::start(|request| match last(request) {
        ("user", text) if text.ends_with("slow") => vec![Say::Text("tick"), Say::Hang],
        ("user", text) if text.ends_with("ask") => vec![shell("true")],
        _ => vec![Say::Text("done")],
    });
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    let cancelled = Ok(json!({"stopReason": "cancelled"}));
    let is_text = |m: &Value| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk";

    let slow = client.prompt(&session, "slow");
    let more = [client.prompt(&session, "a"), client.prompt(&session, "b")];
    client.wait(is_text);
    // Only this one.
    client.notify("$/cancel_request", json!({"requestId": more[0]}));
    assert_eq!(client.result(more[0]), cancelled);
    client.notify("$/cancel_request", json!({"requestId": slow}));
    assert_eq!(client.result(slow), cancelled);
    assert_eq!(client.result(more[1]).unwrap()["stopReason"], "end_turn");

    // Everything of the session.
    let slow = client.prompt(&session, "slow");
    let more = client.prompt(&session, "a");
    client.wait(is_text);
    client.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(client.result(more), cancelled);
    assert_eq!(client.result(slow), cancelled);

    // With a question. The client learns that nobody waits for it, and is late.
    let ask = client.prompt(&session, "ask");
    let question = client.wait(is("session/request_permission"));
    client.notify("session/cancel", json!({"sessionId": session}));
    let withdrawn = client.wait(is("$/cancel_request"));
    assert_eq!(withdrawn["params"]["requestId"], question["id"]);
    client.reply(&question["id"], yes());
    assert_eq!(client.result(ask), cancelled);
    let last = client.prompt(&session, "a");
    assert_eq!(client.result(last).unwrap()["stopReason"], "end_turn");
}

/// What goes wrong at the server is the error of the prompt.
#[test]
fn an_error_of_the_server() {
    let place = Place::new();
    let server = steps(vec![vec![Say::Status(400, "no such model")]]);
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    let id = client.prompt(&session, "go");
    let answer = client.wait(|m| m["method"].is_null() && m["id"] == id);
    let why = answer["error"]["message"].as_str().unwrap();
    assert!(why.contains("no such model"), "{why}");
    let id = client.prompt(&session, "go");
    assert!(client.result(id).is_ok());
}

#[test]
fn questions_of_the_model() {
    let ask = || {
        let args = json!({"question": "Which one?", "choices": ["red", "blue"]});
        Say::call("ask", &args.to_string())
    };
    let answers = |place: &Place, can: Value, reply: Value| {
        let server = steps(vec![vec![ask()]]);
        let (mut client, session) = Client::with_session(place, &server, can);
        let id = client.prompt(&session, "go");
        let question = client.wait(|m| m["method"].is_string() && m["id"].is_u64());
        client.reply(&question["id"], reply);
        client.result(id).unwrap();
        let body: Value = serde_json::from_str(server.bodies().last().unwrap()).unwrap();
        (question, last(&body).1.to_string())
    };
    let place = Place::new();
    let forms = json!({"elicitation": {"form": {}}});
    for (content, expected) in [
        (json!({"choice": "1"}), "The user answers: blue"),
        (
            json!({"choice": "1", "words": " green "}),
            "The user answers: green",
        ),
        (json!({"words": ""}), "no answer"),
        (json!({"choice": "7"}), "no answer"),
    ] {
        let reply = json!({"action": "accept", "content": content});
        let (question, answer) = answers(&place, forms.clone(), reply);
        assert_eq!(question["method"], "elicitation/create");
        assert_eq!(question["params"]["message"], "Which one?");
        let fields = &question["params"]["requestedSchema"]["properties"];
        assert_eq!(
            fields["choice"]["oneOf"][1],
            json!({"const": "1", "title": "blue"})
        );
        assert!(
            answer.to_lowercase().contains(&expected.to_lowercase()),
            "{answer}"
        );
    }
    let reply = json!({"action": "decline", "content": {"choice": "1"}});
    assert!(!answers(&place, forms, reply).1.contains("blue"));

    let reply = json!({"outcome": {"outcome": "selected", "optionId": "0"}});
    let (question, answer) = answers(&place, json!({"elicitation": {"form": null}}), reply);
    assert_eq!(question["method"], "session/request_permission");
    assert_eq!(question["params"]["toolCall"]["title"], "Which one?");
    assert_eq!(answer, "The user answers: red");
}

/// Each question names the helper and is a call of its own, which ends too.
#[test]
fn questions_of_a_helper() {
    let place = Place::new();
    let outside = place.0.join("outside.txt");
    fs::write(&outside, "far away\n").unwrap();
    let path = outside.clone();
    let server = ModelServer::start(move |request| {
        let messages = request["messages"].as_array().unwrap();
        let is_helper = !messages.iter().any(|m| m["content"] == "go");
        let results = messages.iter().filter(|m| m["role"] == "tool").count();
        match (is_helper, results) {
            (false, 0) => {
                let args = json!({"task": "build it", "helper": "builder"});
                vec![Say::call("agent", &args.to_string())]
            }
            (true, 0) => vec![Say::call("read", &json!({"path": path}).to_string())],
            (true, 1) => vec![write("b.txt")],
            _ => vec![Say::Text("found")],
        }
    });
    let command = common::served(&place.0, &server.url());
    let file = place.0.join("config/yach/config.yaml");
    let yaml = fs::read_to_string(&file).unwrap()
        + "helpers:\n  builder:\n    write: true\n    description: builds\n";
    fs::write(&file, yaml).unwrap();
    let no = || json!({"outcome": {"outcome": "cancelled"}});
    for (replies, ends) in [
        ([no(), no()], ["failed", "failed"]),
        ([yes(), yes()], ["completed", "completed"]),
    ] {
        let mut client = Client::run(&command);
        client.initialize(json!({}));
        let session = client.open(&place);
        let id = client.prompt(&session, "go");
        let mut own = Vec::new();
        for reply in replies {
            let ask = client.wait(is("session/request_permission"));
            own.push(ask["params"]["toolCall"]["toolCallId"].clone());
            client.reply(&ask["id"], reply);
        }
        client.result(id).unwrap();
        let calls = client.updates("tool_call");
        let ids: Vec<_> = calls
            .iter()
            .map(|call| call["toolCallId"].clone())
            .collect();
        assert_eq!(ids[1..], own, "{calls:?}");
        assert_eq!(calls[0]["kind"], "think");
        let title = |at: usize| calls[at]["title"].as_str().unwrap();
        assert!(title(1).starts_with("builder: ") && title(1).contains("outside.txt"));
        assert_eq!(calls[1]["locations"][0]["path"], json!(outside));
        // Where the file will be, not in the copy.
        let b = place.cwd().join("b.txt");
        assert_eq!(calls[2]["content"][0]["path"], json!(b));
        assert_eq!(b.exists(), ends[1] == "completed");
        for (id, expected) in own.iter().zip(ends) {
            let updates = client.updates("tool_call_update").into_iter();
            let updates: Vec<_> = updates.filter(|u| u["toolCallId"] == *id).collect();
            assert!(updates.iter().all(|u| u["title"].is_null()));
            let mut ends = updates.iter().rev().filter(|u| !u["status"].is_null());
            assert_eq!(ends.next().unwrap()["status"], expected, "{id}");
        }
    }
}

/// E5, and one session at a time for each id.
#[test]
fn old_sessions() {
    let place = Place::new();
    let server = steps(vec![vec![Say::Text("one"), write("a.txt")]]);
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    let id = client.prompt(&session, "hello");
    let ask = client.wait(is("session/request_permission"));
    client.reply(&ask["id"], yes());
    client.result(id).unwrap();

    let all = client
        .call("session/list", json!({"cwd": place.cwd()}))
        .unwrap();
    assert_eq!(all["sessions"][0]["sessionId"], *session);
    assert_eq!(all["sessions"][0]["title"], "hello");
    assert_eq!(all["sessions"][0]["cwd"], json!(place.cwd()));
    assert!(all["nextCursor"].is_null());
    let none = client
        .call("session/list", json!({"cwd": "/nowhere"}))
        .unwrap();
    assert_eq!(none, json!({"sessions": []}));

    let old = json!({"cwd": place.cwd(), "sessionId": session, "mcpServers": []});
    // Also while it is open here, and after it was closed.
    for close in [false, true] {
        if close {
            for _ in 0..2 {
                let params = json!({"sessionId": session});
                assert_eq!(client.call("session/close", params), Ok(json!({})));
            }
            let id = client.prompt(&session, "x");
            assert_eq!(client.result(id), Err(-32002));
        }
        client.seen.clear();
        let loaded = client.call("session/load", old.clone()).unwrap();
        assert_eq!(loaded["modes"]["currentModeId"], "ask");
        assert_eq!(client.text("user_message_chunk"), "hello");
        assert_eq!(client.text("agent_message_chunk"), "oneend");
        assert_eq!(client.updates("tool_call").len(), 1);
        let ended = client.updates("tool_call_update");
        assert_eq!(ended.last().unwrap()["status"], "completed");
    }
    client.seen.clear();
    client.call("session/resume", old).unwrap();
    // Nor after its answer.
    let id = client.prompt(&session, "again");
    client.result(id).unwrap();
    assert_eq!(client.text("agent_message_chunk"), "end");
    for kind in ["user_message_chunk", "tool_call", "tool_call_update"] {
        assert!(client.updates(kind).is_empty(), "{kind}");
    }
    assert!(server.bodies().last().unwrap().contains("hello"));
}

/// A client deletes sessions, also the one that it has open.
#[test]
fn deleting_sessions() {
    let place = Place::new();
    let server = steps(vec![vec![Say::Text("one")]]);
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    let id = client.prompt(&session, "hello");
    client.result(id).unwrap();
    let all = client.call("session/list", json!({})).unwrap();
    assert_eq!(all["sessions"].as_array().unwrap().len(), 1);
    // The second time it is gone already, and that is fine.
    for _ in 0..2 {
        let params = json!({"sessionId": session});
        assert_eq!(client.call("session/delete", params), Ok(json!({})));
        let all = client.call("session/list", json!({})).unwrap();
        assert_eq!(all, json!({"sessions": []}));
    }
    let id = client.prompt(&session, "x");
    assert_eq!(client.result(id), Err(-32002));
    let old = json!({"cwd": place.cwd(), "sessionId": session, "mcpServers": []});
    assert!(client.call("session/load", old).is_err());
    let bad = json!({"sessionId": "../x"});
    assert_eq!(client.call("session/delete", bad), Err(-32603));
}

/// Two sessions work at the same time, and each has its own.
#[test]
fn two_sessions() {
    let place = Place::new();
    let server = ModelServer::start(|request| match last(request) {
        ("user", "slow") => vec![Say::Text("tick"), Say::Hang],
        _ => vec![Say::Text("done")],
    });
    let mut client = Client::start(&place, &server);
    client.initialize(json!({}));
    let new = json!({"cwd": place.cwd(), "mcpServers": []});
    let ids = [(); 2].map(|()| client.request("session/new", new.clone()));
    let mut sessions = Vec::new();
    while sessions.len() < 2 {
        let answer = client.wait(|m| m["result"]["sessionId"].is_string());
        assert!(ids.contains(&answer["id"].as_u64().unwrap()));
        sessions.push(answer["result"]["sessionId"].as_str().unwrap().to_string());
    }
    assert_ne!(sessions[0], sessions[1]);
    let slow = client.prompt(&sessions[0], "slow");
    let id = client.prompt(&sessions[1], "hi");
    client.result(id).unwrap();
    client.seen.clear();
    let close = json!({"sessionId": sessions[0]});
    let close = client.request("session/close", close);
    assert_eq!(client.result(slow), Ok(json!({"stopReason": "cancelled"})));
    client.result(close).unwrap();
    let id = client.prompt(&sessions[1], "hi");
    client.result(id).unwrap();
}

#[test]
fn options() {
    let place = Place::new();
    let server = steps(vec![vec![write("a.txt")]]);
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    let set = json!({"sessionId": session, "configId": "mode", "value": "plan"});
    let all = client.call("session/set_config_option", set).unwrap();
    assert_eq!(all["configOptions"][0]["currentValue"], "plan");
    let set = json!({"sessionId": session, "modeId": "edit"});
    assert_eq!(client.call("session/set_mode", set), Ok(json!({})));
    let mode = client.wait(|m| m["params"]["update"]["currentModeId"] == "edit");
    assert_eq!(
        mode["params"]["update"]["sessionUpdate"],
        "current_mode_update"
    );
    let updates = client.updates("config_option_update");
    let last = updates.last().unwrap();
    assert_eq!(last["configOptions"][0]["currentValue"], "edit");
    // It counts: there is no question.
    let id = client.prompt(&session, "go");
    client.result(id).unwrap();
    assert!(place.cwd().join("a.txt").exists());
    assert!(!client.seen.iter().any(is("session/request_permission")));
}

/// Commands of yach are in the list for the client, and one that would show a list gives a text.
#[test]
fn commands() {
    let place = Place::new();
    let server = steps(vec![]);
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    let known = client
        .wait(|m| m["params"]["update"]["sessionUpdate"] == "available_commands_update")
        .to_string();
    for name in ["mark", "forget", "once", "rewind", "back", "version"] {
        assert!(known.contains(&format!("\"{name}\"")), "{name}: {known}");
    }
    for prompt in ["one", "two", "/rewind"] {
        client.seen.clear();
        let id = client.prompt(&session, prompt);
        client.result(id).unwrap();
    }
    assert_eq!(
        client.text("agent_message_chunk"),
        "- `/rewind 2` (-1    2): two\n- `/rewind 1` (-2    1): one\n"
    );
}

/// An editor can show which yach it runs. No model is asked.
#[test]
fn the_version() {
    let place = Place::new();
    let server = steps(vec![]);
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    client.seen.clear();
    let id = client.prompt(&session, "/version");
    assert_eq!(client.result(id).unwrap()["stopReason"], "end_turn");
    let version = format!("yach {}", yach::cli::VERSION_LONG);
    assert_eq!(client.text("agent_message_chunk"), version);
    assert!(server.bodies().is_empty());
}

/// The output of a command is there while it runs.
#[test]
fn output_while_it_runs() {
    let place = Place::new();
    let server = steps(vec![vec![shell("echo first; sleep 60")]]);
    let (mut client, session) = Client::with_session(&place, &server, json!({}));
    let id = client.prompt(&session, "go");
    let ask = client.wait(is("session/request_permission"));
    client.reply(&ask["id"], yes());
    let shown = client.wait(|m| m.to_string().contains("first\\n```"));
    assert_eq!(
        shown["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    client.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(client.result(id).unwrap()["stopReason"], "cancelled");
}

/// E6: stdin ends while an answer waits for a client that does not read.
#[test]
fn nobody_reads_to_the_end() {
    let place = Place::new();
    let command = common::served(&place.0, &steps(Vec::new()).url());
    let mut child = {
        let _one = yach::process::one_start();
        let mut command_line = Command::new(&command[0]);
        command_line.args(&command[1..]).stderr(Stdio::null());
        command_line.stdin(Stdio::piped()).stdout(Stdio::piped());
        command_line.spawn().unwrap()
    };
    let mut stdin = child.stdin.take().unwrap();
    let line = format!("{{\"id\": \"{}\", \"method\": \"x\"}}\n", "x".repeat(1000));
    for _ in 0..200 {
        stdin.write_all(line.as_bytes()).unwrap();
    }
    drop(stdin);
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > LIMIT {
            let _ = child.kill();
            panic!("it does not end");
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

/// A slow client gets all that it reads, also after the end of stdin.
#[test]
fn somebody_reads_slowly() {
    let place = Place::new();
    let command = common::served(&place.0, &steps(Vec::new()).url());
    let mut child = {
        let _one = yach::process::one_start();
        let mut command_line = Command::new(&command[0]);
        command_line.args(&command[1..]).stderr(Stdio::null());
        command_line.stdin(Stdio::piped()).stdout(Stdio::piped());
        command_line.spawn().unwrap()
    };
    let (mut stdin, mut stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let line = format!("{{\"id\": \"{}\", \"method\": \"x\"}}\n", "x".repeat(1000));
    for _ in 0..200 {
        stdin.write_all(line.as_bytes()).unwrap();
    }
    drop(stdin);
    let mut all = Vec::new();
    let mut part = [0; 4096];
    loop {
        match stdout.read(&mut part).unwrap() {
            0 => break,
            count => all.extend(&part[..count]),
        }
        // Longer than yach waits for a client that takes nothing.
        thread::sleep(Duration::from_millis(80));
    }
    let lines = all.split_inclusive(|b| *b == b'\n');
    assert_eq!(lines.filter(|line| line.ends_with(b"\n")).count(), 200);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

/// Loaded again and closed before it was there: nothing opens later, and nothing is left.
#[test]
fn closed_while_it_opens() {
    let place = Place::new();
    let begin = std::time::SystemTime::now();
    let (mut client, session) = Client::with_session(&place, &steps(Vec::new()), json!({}));
    let id = client.prompt(&session, "hi");
    client.result(id).unwrap();
    let old = json!({"cwd": place.cwd(), "sessionId": session, "mcpServers": []});
    let mut loads: Vec<_> = (0..5)
        .map(|_| client.request("session/load", old.clone()))
        .collect();
    loads.push(client.request("session/close", json!({"sessionId": session})));
    let close = loads[5];
    let mut answers = Vec::new();
    while answers.len() < loads.len() {
        let answer = client.wait(|m| m["method"].is_null());
        assert_eq!(answer["error"].is_null(), answer["id"] == close, "{answer}");
        answers.push(answer["id"].as_u64().unwrap());
    }
    answers.sort_unstable();
    assert_eq!(answers, loads);
    let id = client.prompt(&session, "x");
    assert_eq!(client.result(id), Err(-32002));
    // Each backend has a directory for temporary files. Those that are old are of others that had
    // the same number.
    let name = format!("yach-{}-", client.child.id());
    let is_left = || {
        let mut all = fs::read_dir(std::env::temp_dir()).unwrap().flatten();
        all.any(|one| {
            let is_new = one.metadata().and_then(|data| data.modified());
            let is_new = is_new.is_ok_and(|time| time >= begin);
            is_new && one.file_name().to_string_lossy().starts_with(&name)
        })
    };
    let start = Instant::now();
    while is_left() {
        assert!(start.elapsed() < LIMIT);
        thread::sleep(Duration::from_millis(20));
    }
}

/// Servers and directories of the client. E8.
#[test]
fn what_the_client_brings() {
    let place = Place::new();
    let other = place.0.join("other");
    fs::create_dir_all(&other).unwrap();
    let new_file = other.join("a.txt");
    let server = steps(vec![
        vec![write(new_file.to_str().unwrap())],
        vec![shell("env")],
    ]);
    let mut command = common::served(&place.0, &server.url());
    command.push("--log-protocol".into());
    let mut client = Client::run(&command);
    client.initialize(json!({"session": {"notices": {}}}));
    let log = place.0.join("log");
    let new = json!({
        "cwd": place.cwd(),
        "additionalDirectories": [other],
        "mcpServers": [
            {"name": "my server", "command": common::example("mcp_server"), "args": ["old"],
             "env": [{"name": "MCP_LOG", "value": log}, {"name": "TOKEN", "value": "s3cr3t"}]},
            {"type": "http", "name": "web", "url": "http://127.0.0.1:1/",
             "headers": [{"name": "Authorization", "value": "s3cr3t"}]},
            // This has the same name for the model.
            {"name": "my.server", "command": common::example("mcp_server"), "args": ["old"],
             "env": []},
            {"name": "bad", "command": "x", "args": [], "env": [{"name": "s3cr3t"}]},
        ]
    });
    let new = client.call("session/new", new).unwrap();
    let session = new["sessionId"].as_str().unwrap().to_string();
    let set = json!({"sessionId": session, "configId": "mode", "value": "auto"});
    client.call("session/set_config_option", set).unwrap();
    let id = client.prompt(&session, "go");
    client.result(id).unwrap();
    assert!(new_file.exists());
    assert!(server.bodies()[0].contains("mcp__my_server__"));
    assert!(server.bodies()[0].contains("mcp__my_server_2__"));
    let notices = client.updates("notice");
    let has = |text: &str| notices.iter().any(|n| n.to_string().contains(text));
    assert!(has("\\\"web\\\"") && has("\\\"bad\\\""), "{notices:?}");
    assert!(
        client
            .updates("agent_message_chunk")
            .iter()
            .all(|u| !u.to_string().contains("web"))
    );

    assert!(!client.seen.iter().any(|m| m.to_string().contains("s3cr3t")));
    assert!(!server.bodies().iter().any(|body| body.contains("s3cr3t")));
    let state = place.0.join("state/yach");
    let mut has_log = false;
    for dir in [state.join("sessions"), state] {
        for file in fs::read_dir(dir).unwrap().flatten() {
            if file.path().is_file() {
                has_log |= file.file_name().to_string_lossy().starts_with("protocol-");
                let text = fs::read_to_string(file.path()).unwrap();
                assert!(!text.contains("s3cr3t"));
            }
        }
    }
    assert!(has_log);
}

/// The configuration is read for each session, and an error in it is for the user.
#[test]
fn a_configuration_that_is_wrong() {
    let place = Place::new();
    let server = steps(Vec::new());
    let command = common::served(&place.0, &server.url());
    let file = place.0.join("config/yach/config.yaml");
    let good = fs::read_to_string(&file).unwrap();
    fs::write(&file, "modes: 7\n").unwrap();
    let mut client = Client::run(&command);
    client.initialize(json!({}));
    let new = json!({"cwd": place.cwd(), "mcpServers": []});
    let id = client.request("session/new", new);
    let answer = client.wait(|m| m["id"] == id);
    let why = answer["error"]["message"].as_str().unwrap();
    assert!(
        why.contains("config.yaml") && why.contains("modes"),
        "{why}"
    );
    fs::write(&file, good).unwrap();
    client.open(&place);
}

/// E6: with a command that runs.
#[test]
fn nothing_stays() {
    for way in ["stdin", "TERM", "stdout", "session/close", "session/load"] {
        let place = Place::new();
        let server = steps(vec![vec![shell("echo pid $$; exec sleep 60")]]);
        let (mut client, session) = Client::with_session(&place, &server, json!({}));
        client.prompt(&session, "go");
        let ask = client.wait(is("session/request_permission"));
        client.reply(&ask["id"], yes());
        let shown = client.wait(|m| {
            m["params"]["update"]["content"]
                .to_string()
                .contains("pid ")
        });
        let text = shown["params"]["update"]["content"][0]["content"]["text"].clone();
        let pid = text.as_str().unwrap().split("pid ").nth(1).unwrap();
        let pid = pid.split_whitespace().next().unwrap().to_string();
        assert!(common::is_running(&pid));
        match way {
            "stdin" => {
                drop(client.stdin.take());
                assert_eq!(client.ends(), Some(0));
            }
            "TERM" => {
                let yach = client.child.id().to_string();
                let kill = Command::new("kill").arg(yach).status();
                assert!(kill.unwrap().success());
                assert_eq!(client.ends(), Some(128 + 15));
            }
            "session/close" | "session/load" => {
                // It is not with the others any more when stdin ends.
                let old = json!({"cwd": place.cwd(), "sessionId": session, "mcpServers": []});
                client.request(way, old);
                drop(client.stdin.take());
                assert_eq!(client.ends(), Some(0));
            }
            _ => {
                client.messages = mpsc::channel().1;
                // The first answer that nobody takes ends it, and stdin is still open. The thread
                // that reads here takes one before it is gone.
                for _ in 0..50 {
                    let line = b"{\"id\": 1, \"method\": \"x\"}\n";
                    let _ = client.stdin.as_mut().unwrap().write_all(line);
                    thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(client.ends(), Some(0));
            }
        }
        assert!(!common::is_running(&pid), "{way}");
        let left = fs::read_dir(place.0.join("state/yach/copies"));
        assert_eq!(left.map_or(0, Iterator::count), 0);
    }
}

/// A client that does not read is no reason to stay.
#[test]
fn nobody_reads() {
    let place = Place::new();
    let server = steps(vec![vec![Say::Text("tick"), Say::Hang]]);
    let command = common::served(&place.0, &server.url());
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Each of these has an answer, until the pipe is full. The signal comes in the middle.
    let writer = thread::spawn(move || {
        let line = format!("{{\"id\": \"{}\", \"method\": \"x\"}}\n", "x".repeat(1000));
        while stdin.write_all(line.as_bytes()).is_ok() {}
    });
    // Before its first answer a signal would just end it, and on a busy machine that takes a while.
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut [0]).unwrap();
    thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none());
    let pid = child.id().to_string();
    assert!(Command::new("kill").arg(&pid).status().unwrap().success());
    let start = Instant::now();
    assert_eq!(child.wait().unwrap().code(), Some(128 + 15));
    assert!(start.elapsed() < Duration::from_secs(8));
    writer.join().unwrap();
}

/// Several requests to delete a session that is open: all find it gone.
#[test]
fn deleted_several_times_at_once() {
    let place = Place::new();
    let server = steps(Vec::new());
    let mut client = Client::start(&place, &server);
    client.initialize(json!({}));
    for _ in 0..10 {
        let session = client.open(&place);
        let id = client.prompt(&session, "hello");
        client.result(id).unwrap();
        let params = json!({"sessionId": session});
        for _ in 0..3 {
            client.request("session/delete", params.clone());
        }
        for _ in 0..3 {
            let answer = client.wait(|m| m["method"].is_null());
            assert_eq!(answer["result"], json!({}), "{answer}");
        }
    }
}

/// A client asks for it and goes away.
#[test]
fn deleted_when_the_client_leaves() {
    for is_open in [true, false] {
        let place = Place::new();
        let (mut client, session) = Client::with_session(&place, &steps(Vec::new()), json!({}));
        let id = client.prompt(&session, "hello");
        client.result(id).unwrap();
        let params = json!({"sessionId": session});
        if !is_open {
            client.call("session/close", params.clone()).unwrap();
        }
        client.request("session/delete", params);
        drop(client.stdin.take());
        assert_eq!(client.ends(), Some(0));
        let left = fs::read_dir(place.0.join("state/yach/sessions")).unwrap();
        assert_eq!(left.count(), 0, "open: {is_open}");
    }
}

/// E2, with a model that has no efforts.
#[test]
fn an_option_that_is_not_there() {
    let place = Place::new();
    let command = common::served(&place.0, &steps(Vec::new()).url());
    let file = place.0.join("config/yach/config.yaml");
    let yaml = fs::read_to_string(&file).unwrap() + "    efforts: []\n";
    fs::write(&file, yaml).unwrap();
    let mut client = Client::run(&command);
    client.initialize(json!({}));
    let session = client.open(&place);
    for (option, value) in [("effort", "default"), ("mode", "plan")] {
        let set = json!({"sessionId": session, "configId": option, "value": value});
        client.request("session/set_config_option", set);
    }
    // One is refused, and the other one works.
    let mut refused = 0;
    for _ in 0..2 {
        let answer = client.wait(|m| m["method"].is_null());
        refused += usize::from(!answer["error"].is_null());
    }
    assert_eq!(refused, 1);
}

/// E8, also when the client has servers in another form.
#[test]
fn secrets_in_an_object() {
    let place = Place::new();
    let mut command = common::served(&place.0, &steps(Vec::new()).url());
    command.push("--log-protocol".into());
    let mut client = Client::run(&command);
    client.initialize(json!({}));
    let new = json!({"cwd": place.cwd(), "mcpServers":
        {"web": {"command": "x", "env": {"TOKEN": "s3cr3t"}}}});
    assert_eq!(client.call("session/new", new), Err(-32602));
    let files = fs::read_dir(place.0.join("state/yach")).unwrap().flatten();
    let files: Vec<_> = files.filter(|file| file.path().is_file()).collect();
    assert!(!files.is_empty());
    for file in files {
        assert!(!fs::read_to_string(file.path()).unwrap().contains("s3cr3t"));
    }
}
