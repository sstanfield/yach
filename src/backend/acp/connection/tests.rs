use super::*;
use crate::model::{PermissionKind, Role, ToolId, ToolPatch, ToolStatus};
use std::fmt::Write as _;
use std::path::PathBuf;

const GOOSE: &str = include_str!("../../../../tests/fixtures/goose-1.64.0.jsonl");

fn sid() -> SessionId {
    SessionId("s".into())
}

fn receive(connection: &mut Connection, message: &Value) -> Output {
    connection.receive(message.to_string().as_bytes())
}

/// A connection after the first response, with these capabilities.
fn ready(capabilities: &Value) -> Connection {
    let mut connection = Connection::default();
    connection.start();
    let result = json!({"protocolVersion": 1, "agentCapabilities": capabilities,
        "authMethods": [{"id": "a", "name": "A", "description": "Run `x login`"}]});
    let output = receive(&mut connection, &json!({"id": 0, "result": result}));
    assert!(matches!(output.events[..], [AgentEvent::Ready { .. }]));
    connection
}

fn sent(output: &Output) -> Vec<Value> {
    let parse = |line: &Vec<u8>| serde_json::from_slice(line).unwrap();
    output.lines.iter().map(parse).collect()
}

/// Submit a command that sends one message, and return that.
fn submit(connection: &mut Connection, command: Command) -> Value {
    let output = connection.submit(command).unwrap();
    let mut sent = sent(&output);
    assert_eq!(sent.len(), 1);
    sent.remove(0)
}

fn prompt(connection: &mut Connection) -> Value {
    let text = "x".into();
    let session = sid();
    submit(connection, Command::Prompt { session, text })["id"].clone()
}

fn idle(output: &Output) -> &StopReason {
    match &output.events[..] {
        [
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            },
        ] => reason,
        other => panic!("not the end of a turn: {other:?}"),
    }
}

fn ask(connection: &mut Connection, id: &str) -> Output {
    let params = json!({"sessionId": "s", "toolCall": {"toolCallId": "t"},
        "options": [{"optionId": "yes", "kind": "allow_once"}]});
    let method = "session/request_permission";
    receive(
        connection,
        &json!({"id": id, "method": method, "params": params}),
    )
}

/// Send the client's side of a recording as commands and take the agent's side.
/// Returns what happened as text, pieces of text joined.
fn replay(recording: &str) -> String {
    let mut connection = Connection::default();
    // From the ids in the recording to ours. Requests we never make have none.
    let mut ids: HashMap<u64, u64> = HashMap::new();
    let mut last_permission = None;
    let mut story = String::new();
    let mut speaker = None;
    for line in recording.lines() {
        let record: Value = serde_json::from_str(line).unwrap();
        let mut message = record["message"].clone();
        let text = |pointer: &str| message.pointer(pointer).unwrap().as_str().unwrap().into();
        if record["dir"] == "out" {
            let session = || SessionId(text("/params/sessionId"));
            let cwd = || PathBuf::from(text("/params/cwd"));
            let output = match message["method"].as_str() {
                Some("initialize") => Ok(Output {
                    lines: vec![connection.start()],
                    ..Output::default()
                }),
                Some("session/new") => connection.submit(Command::NewSession { cwd: cwd() }),
                Some("session/load") => connection.submit(Command::LoadSession {
                    id: session(),
                    cwd: cwd(),
                }),
                Some("session/list") => {
                    connection.submit(Command::ListSessions { cwd: Some(cwd()) })
                }
                Some("session/prompt") => connection.submit(Command::Prompt {
                    session: session(),
                    text: text("/params/prompt/0/text"),
                }),
                Some("session/cancel") => connection.submit(Command::Cancel { session: session() }),
                // Others are requests that yach does not make, or an answer.
                Some(_) => continue,
                None => {
                    let outcome = &message["result"]["outcome"];
                    let Some(option) = outcome["optionId"].as_str() else {
                        // The cancel has sent it already.
                        continue;
                    };
                    connection.submit(Command::AnswerPermission {
                        request: last_permission.unwrap(),
                        answer: PermissionAnswer::Option(option.into()),
                    })
                }
            };
            let sent = sent(&output.unwrap());
            if let (Some(theirs), Some(ours)) = (message["id"].as_u64(), sent[0]["id"].as_u64()) {
                ids.insert(theirs, ours);
            }
            continue;
        }
        if message.get("method").is_none() {
            let Some(id) = message["id"].as_u64().and_then(|id| ids.get(&id)) else {
                continue;
            };
            message["id"] = json!(id);
        }
        let output = receive(&mut connection, &message);
        assert_eq!(output.fail, None);
        for event in output.events {
            if let AgentEvent::Permission { request, .. } = &event {
                last_permission = Some(*request);
            }
            tell(&mut story, &mut speaker, event);
        }
    }
    story
}

fn tell(story: &mut String, speaker: &mut Option<(Role, bool)>, event: AgentEvent) {
    if let AgentEvent::Text { role, text, .. } = &event {
        if *speaker != Some((*role, true)) {
            write!(story, "\n{role:?}: ").unwrap();
            *speaker = Some((*role, true));
        }
        story.push_str(&text.replace('\n', "/"));
        return;
    }
    let line = match event {
        AgentEvent::Tool {
            id: ToolId(_),
            patch,
            ..
        } => format!(
            "tool {:?} {:?} live {:?} content {:?}",
            patch.title, patch.status, patch.live_output, patch.content
        ),
        AgentEvent::Permission { ask, .. } => {
            let kinds: Vec<_> = ask.options.iter().map(|o| o.kind).collect();
            use PermissionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce};
            assert_eq!(kinds, [AllowAlways, AllowOnce, RejectOnce, RejectAlways]);
            let edits = ask.details.edits.unwrap();
            let edits = edits
                .iter()
                .map(|e| format!("edit {:?} {:?} {:?}\n", e.path, e.old, e.new));
            let edits: String = edits.collect();
            format!("{edits}ask {:?}", ask.details.input.unwrap())
        }
        AgentEvent::Turn {
            state: TurnState::Idle(reason),
            ..
        } => format!("idle {reason:?}"),
        AgentEvent::SessionStarted { .. } => "session".into(),
        AgentEvent::Sessions(list) => format!("sessions {:?}", list[0].title),
        AgentEvent::Log(text) => format!("log {text}"),
        AgentEvent::Failed { message, .. } => format!("failed {message}"),
        // There are many of these, other tests look at them.
        _ => return,
    };
    write!(story, "\n{line}").unwrap();
    *speaker = None;
}

#[test]
fn a_session_with_goose() {
    let story = replay(GOOSE);
    let lines: Vec<&str> = story.lines().collect();
    let expected = [
        "session",
        "Agent: hello there",
        "idle Done",
        r#"tool Some("shell · cat notes.txt") Some(Pending) live None content None"#,
        r#"ask [("command", "cat notes.txt")]"#,
        r#"tool None Some(Running) live Some("alpha\n") content None"#,
        r#"tool None Some(Running) live Some("beta\ngamma\n") content None"#,
        r#"tool None Some(Completed) live None content Some([Text("alpha\nbeta\ngamma")])"#,
        "Agent: The second line is **beta**.",
        "idle Done",
        r#"ask [("command", "echo rejected")]"#,
        "idle Done",
        r#"edit "notes.txt" Some("beta") "BETA""#,
        "ask []",
        "Agent: done",
        "idle Done",
        r#"ask [("command", "echo one")]"#,
        "idle Cancelled",
        "idle Cancelled",
        r#"sessions Some("notes.txt second line")"#,
        // The history of the loaded session.
        "User: Reply with exactly: hello there",
        "Agent: hello there",
        "User: Use your shell tool to run `echo one`.",
        "session",
        // A prompt for a session that does not exist.
        r#"idle Error("Resource not found: Session not found: no-such-session")"#,
    ];
    let mut rest = lines.iter();
    for line in expected {
        assert!(rest.any(|l| *l == line), "{line:?} missing in:\n{story}");
    }
    assert_eq!(lines.iter().filter(|l| l.starts_with("idle")).count(), 7);
    let bad = |l: &&&str| l.starts_with("log") || l.starts_with("failed");
    assert_eq!(lines.iter().find(bad), None, "goose sends nothing unknown");
}

/// A small random generator (xorshift), always the same numbers.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit.max(1) as u64) as usize
    }

    /// Change one value somewhere in a message.
    fn change(&mut self, value: &mut Value) {
        let deeper = self.below(4) != 0;
        match value {
            Value::Object(fields) if deeper && !fields.is_empty() => {
                let key = fields.keys().nth(self.below(fields.len())).unwrap().clone();
                if self.below(8) == 0 {
                    fields.remove(&key);
                } else {
                    self.change(&mut fields[&key]);
                }
            }
            Value::Array(items) if deeper && !items.is_empty() => {
                let index = self.below(items.len());
                self.change(&mut items[index]);
            }
            _ => {
                *value = match self.below(8) {
                    0 => Value::Null,
                    1 => json!(true),
                    2 => json!(-1),
                    3 => json!(1e300),
                    4 => json!(u64::MAX),
                    5 => json!([[], {}]),
                    6 => json!({"type": "text", "sessionId": "s"}),
                    _ => json!("\u{0}\u{1b}[2J漢"),
                }
            }
        }
    }
}

/// Requirement A5.
#[test]
fn changed_messages_never_panic() {
    let messages: Vec<Value> = GOOSE
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["message"].clone())
        .collect();
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut connection = ready(&json!({"loadSession": true}));
    let (mut decoded, mut rejected) = (0, 0);
    for round in 0..100_000 {
        if round % 50 == 0 {
            connection = ready(&json!({"loadSession": true}));
            // Something to answer for each kind of response.
            for command in [
                Command::NewSession { cwd: "/".into() },
                Command::LoadSession {
                    id: SessionId("20261223_1".into()),
                    cwd: "/".into(),
                },
                Command::Prompt {
                    session: SessionId("20261223_1".into()),
                    text: "x".into(),
                },
            ] {
                connection.submit(command).unwrap();
            }
        }
        let mut message = messages[random.below(messages.len())].clone();
        if message.get("method").is_none() {
            message["id"] = json!(random.below(5));
        }
        for _ in 0..random.below(3) {
            random.change(&mut message);
        }
        let mut line = message.to_string().into_bytes();
        if random.below(4) == 0 {
            let index = random.below(line.len());
            match random.below(3) {
                0 => line.truncate(index),
                1 => line[index] = random.below(256) as u8,
                _ => drop(line.remove(index)),
            }
        }
        let output = connection.receive(&line);
        for event in output.events {
            match event {
                AgentEvent::Log(_) => rejected += 1,
                _ => decoded += 1,
            }
        }
    }
    // It tested both ways, not only the first check.
    assert!(
        decoded > 20_000 && rejected > 10_000,
        "{decoded} {rejected}"
    );
}

#[test]
fn cancel_answers_open_permissions() {
    let mut connection = ready(&json!({}));
    let id = prompt(&mut connection);
    let AgentEvent::Permission { request, .. } = ask(&mut connection, "p1").events[0] else {
        panic!("a permission request");
    };
    let output = connection.submit(Command::Cancel { session: sid() });
    let messages = sent(&output.unwrap());
    assert_eq!(messages[0]["method"], "session/cancel");
    assert_eq!(messages[1]["id"], "p1");
    assert_eq!(messages[1]["result"]["outcome"]["outcome"], "cancelled");
    let late = Command::AnswerPermission {
        request,
        answer: PermissionAnswer::Option("yes".into()),
    };
    let late = connection.submit(late);
    assert_eq!(late, Err(BackendError::UnknownRequest));
    // One that crossed the cancel is not shown.
    let output = ask(&mut connection, "p2");
    assert_eq!(output.events, []);
    assert_eq!(
        sent(&output)[0]["result"]["outcome"]["outcome"],
        "cancelled"
    );
    // Some agents answer a cancelled prompt with an error.
    let error = json!({"id": id, "error": {"code": -32800, "message": "aborted"}});
    let output = receive(&mut connection, &error);
    assert_eq!(idle(&output), &StopReason::Cancelled);
    // The next one can ask again. Nothing to cancel is not an error.
    let output = connection.submit(Command::Cancel { session: sid() });
    assert_eq!(output, Ok(Output::default()));
    prompt(&mut connection);
    assert_eq!(ask(&mut connection, "p3").events.len(), 1);
}

#[test]
fn a_turn_that_ends_closes_its_permissions() {
    let mut connection = ready(&json!({}));
    let id = prompt(&mut connection);
    ask(&mut connection, "p");
    let end = json!({"id": id, "result": {"stopReason": "end_turn"}});
    let output = receive(&mut connection, &end);
    assert_eq!(idle(&output), &StopReason::Done);
    assert_eq!(sent(&output)[0]["id"], "p");
}

#[test]
fn not_signed_in() {
    let mut connection = ready(&json!({}));
    submit(&mut connection, Command::NewSession { cwd: "/".into() });
    let error = json!({"id": 1, "error": {"code": -32000, "message": "auth", "data": "why"}});
    let output = receive(&mut connection, &error);
    let [AgentEvent::Failed { request, message }] = &output.events[..] else {
        panic!("{output:?}");
    };
    assert_eq!(*request, Request::NewSession);
    assert!(
        message.contains("Run `x login`") && message.contains("why"),
        "{message}"
    );
}

#[test]
fn before_ready_and_after_close() {
    let mut connection = Connection::default();
    connection.start();
    let new = || Command::NewSession { cwd: "/".into() };
    assert_eq!(connection.submit(new()), Err(BackendError::NotReady));
    let mut connection = ready(&json!({}));
    prompt(&mut connection);
    let ends = connection.close();
    assert_eq!(ends.len(), 1);
    assert_eq!(connection.submit(new()), Err(BackendError::Closed));
    assert_eq!(connection.close(), []);
    assert_eq!(ask(&mut connection, "p"), Output::default());
}

#[test]
fn only_what_the_agent_supports() {
    let load = || Command::LoadSession {
        id: sid(),
        cwd: "/".into(),
    };
    let list = || Command::ListSessions { cwd: None };
    let delete = || Command::DeleteSession { id: sid() };
    let mut connection = ready(&json!({}));
    assert_eq!(connection.submit(load()), Err(BackendError::Unsupported));
    assert_eq!(connection.submit(list()), Err(BackendError::Unsupported));
    assert_eq!(connection.submit(delete()), Err(BackendError::Unsupported));
    let all = json!({"loadSession": true, "sessionCapabilities": {"list": {}, "delete": {}}});
    let mut connection = ready(&all);
    assert_eq!(submit(&mut connection, load())["method"], "session/load");
    assert_eq!(submit(&mut connection, list())["method"], "session/list");
    // One that is not there is deleted too.
    let no = |code: i64| json!({"error": {"code": code, "message": "no"}});
    for (mut answer, is_deleted) in [
        (json!({"result": {}}), true),
        (no(-32002), true),
        (no(-32603), false),
    ] {
        let asked = submit(&mut connection, delete());
        assert_eq!(asked["method"], "session/delete");
        assert_eq!(asked["params"], json!({"sessionId": sid().0}));
        answer["id"] = asked["id"].clone();
        let output = receive(&mut connection, &answer);
        let expected = match is_deleted {
            true => AgentEvent::Deleted(sid()),
            false => AgentEvent::Failed {
                request: Request::DeleteSession,
                message: "no".into(),
            },
        };
        assert_eq!(output.events, [expected]);
    }
}

#[test]
fn a_list_of_sessions_in_pages() {
    let mut connection = ready(&json!({"sessionCapabilities": {"list": {}}}));
    let mut asked = submit(
        &mut connection,
        Command::ListSessions {
            cwd: Some("/x".into()),
        },
    );
    let page = |id: &str, next: Value| json!({"sessions": [{"sessionId": id}], "nextCursor": next});
    let mut cursors = Vec::new();
    // The last one is there twice: an agent that never ends.
    for (id, next) in [("a", "2"), ("b", "3"), ("c", "3")] {
        assert_eq!(asked["params"]["cwd"], "/x");
        cursors.push(asked["params"]["cursor"].clone());
        let answer = json!({"id": asked["id"], "result": page(id, next.into())});
        let output = receive(&mut connection, &answer);
        match sent(&output).pop() {
            Some(next) => asked = next,
            None => {
                let [AgentEvent::Sessions(all)] = &output.events[..] else {
                    panic!("{output:?}");
                };
                let ids: Vec<_> = all.iter().map(|one| one.id.0.as_str()).collect();
                assert_eq!(ids, ["a", "b", "c"]);
            }
        }
    }
    assert_eq!(cursors, [json!(null), json!("2"), json!("3")]);
}

/// Options that yach has no use for do not hide the modes.
#[test]
fn modes_besides_other_options() {
    let mut connection = ready(&json!({}));
    let asked = submit(&mut connection, Command::NewSession { cwd: "/".into() });
    let result = json!({"sessionId": "s",
        "configOptions": [{"id": "x", "name": "X", "type": "boolean", "currentValue": true}],
        "modes": {"currentModeId": "ask", "availableModes": [{"id": "ask", "name": "Ask"}]}});
    let output = receive(
        &mut connection,
        &json!({"id": asked["id"], "result": result}),
    );
    assert_eq!(current(&output), "ask");
}

/// The value of the only option in the last event.
fn current(output: &Output) -> &str {
    match output.events.last() {
        Some(AgentEvent::Options { options, .. }) => &options[0].current,
        other => panic!("no options: {other:?}"),
    }
}

fn set(value: &str) -> Command {
    Command::SetOption {
        session: sid(),
        option: "mode".into(),
        value: value.into(),
    }
}

#[test]
fn options_and_the_older_modes() {
    let modes = json!({"currentModeId": "a", "availableModes": [{"id": "a"}, {"id": "b"}]});
    let options = |current| {
        json!([{"id": "mode", "category": "mode", "type": "select", "currentValue": current,
            "options": [{"value": "a"}, {"value": "b"}]}])
    };
    let change = json!({"method": "session/update", "params": {"sessionId": "s",
        "update": {"sessionUpdate": "current_mode_update", "currentModeId": "a"}}});

    let mut connection = ready(&json!({}));
    submit(&mut connection, Command::NewSession { cwd: "/".into() });
    let result = json!({"sessionId": "s", "modes": modes});
    let output = receive(&mut connection, &json!({"id": 1, "result": result}));
    assert_eq!(current(&output), "a");
    let sent = submit(&mut connection, set("b"));
    assert_eq!(sent["method"], "session/set_mode");
    assert_eq!(sent["params"]["modeId"], "b");
    let output = receive(&mut connection, &json!({"id": 2, "result": {}}));
    assert_eq!(current(&output), "b");
    assert_eq!(current(&receive(&mut connection, &change)), "a");

    // Both: the newer one counts, and a mode update changes it too.
    let mut connection = ready(&json!({}));
    submit(&mut connection, Command::NewSession { cwd: "/".into() });
    let result = json!({"sessionId": "s", "modes": modes, "configOptions": options("b")});
    let output = receive(&mut connection, &json!({"id": 1, "result": result}));
    assert_eq!(current(&output), "b");
    assert_eq!(current(&receive(&mut connection, &change)), "a");
    let sent = submit(&mut connection, set("b"));
    assert_eq!(sent["method"], "session/set_config_option");
    assert_eq!(sent["params"]["configId"], "mode");
    let result = json!({"configOptions": options("b")});
    let output = receive(&mut connection, &json!({"id": 2, "result": result}));
    assert_eq!(current(&output), "b");
}

#[test]
fn other_versions_and_other_programs() {
    for version in [json!(2), json!("1"), Value::Null] {
        let mut connection = Connection::default();
        connection.start();
        let result = json!({"id": 0, "result": {"protocolVersion": version}});
        let output = receive(&mut connection, &result);
        assert!(output.fail.unwrap().contains("version 1"));
    }
    let mut connection = Connection::default();
    connection.start();
    // A few lines are fine, and a good one starts the count again.
    for _ in 0..3 {
        for _ in 0..MAX_BAD_LINES {
            assert_eq!(connection.receive(b"y").fail, None);
        }
        assert_eq!(connection.receive(b"{\"method\":\"$/x\"}").fail, None);
    }
    let failed = (0..=MAX_BAD_LINES).find_map(|_| connection.receive(b"y").fail);
    assert!(failed.is_some());
}

/// Requirement A6.
#[test]
fn unknown_things_are_logged_without_their_content() {
    let mut connection = ready(&json!({}));
    for (message, sends) in [
        (json!({"method": "x/y", "params": {"secret": 1}}), 0),
        (json!({"id": 1, "method": "x/y", "params": "secret"}), 1),
        (json!({"id": 99, "result": "secret"}), 0),
        (json!({"method": "session/update", "params": "secret"}), 0),
        (
            json!({"method": "session/update", "params": {"sessionId": "s",
                "update": {"sessionUpdate": "x", "text": "secret"}}}),
            0,
        ),
    ] {
        let output = receive(&mut connection, &message);
        assert_eq!(output.lines.len(), sends, "{message}");
        let [AgentEvent::Log(log)] = &output.events[..] else {
            panic!("{message}: {output:?}");
        };
        assert!(!log.contains("secret"), "{log}");
    }
    // An unknown field changes nothing.
    let update = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t",
        "status": "failed", "new": {"a": 1}});
    let params = json!({"sessionId": "s", "update": update, "more": 1});
    let output = receive(
        &mut connection,
        &json!({"method": "session/update", "params": params}),
    );
    let patch = ToolPatch {
        status: Some(ToolStatus::Failed),
        ..ToolPatch::default()
    };
    let tool = AgentEvent::Tool {
        session: sid(),
        id: ToolId("t".into()),
        patch,
    };
    assert_eq!(output.events, [tool]);
}

/// A running turn in the session s of an agent with this answer to `initialize`.
fn working(extra: &Value) -> Connection {
    let mut connection = Connection::default();
    connection.start();
    let mut result = json!({"protocolVersion": 1});
    let fields = extra.as_object().unwrap().clone();
    result.as_object_mut().unwrap().extend(fields);
    receive(&mut connection, &json!({"id": 0, "result": result}));
    let prompt = Command::Prompt {
        session: sid(),
        text: "a".into(),
    };
    connection.submit(prompt).unwrap();
    connection
}

fn steer(id: u64) -> Command {
    Command::Steer {
        session: sid(),
        id: SteerId(id),
        text: "b".into(),
    }
}

fn steered(id: u64, fate: Fate) -> AgentEvent {
    AgentEvent::Steered {
        session: sid(),
        id: SteerId(id),
        fate,
    }
}

/// As goose 1.64.0 does it.
#[test]
fn goose_takes_a_prompt_while_it_works() {
    let mut connection = working(&json!({"agentCapabilities": {"_meta": {"goose": {}}}}));
    let update = |update: Value| json!({"method": "session/update", "params": {"sessionId": "s", "update": update}});
    let run = |id: Value| {
        update(json!({"sessionUpdate": "session_info_update",
            "_meta": {"goose": {"activeRunId": id}}}))
    };
    // Its run is not known yet.
    let output = connection.submit(steer(1)).unwrap();
    assert_eq!(output, Output::default());
    let output = receive(&mut connection, &run(json!("r")));
    let line = &sent(&output)[0];
    assert_eq!(line["method"], "_goose/unstable/session/steer");
    assert_eq!(line["params"]["expectedRunId"], "r");
    assert_eq!(line["params"]["prompt"][0]["text"], "b");
    // It has it, but the model does not.
    let answer = json!({"id": line["id"], "result": {"runId": "r", "messageId": "m"}});
    assert_eq!(receive(&mut connection, &answer), Output::default());
    let chunk = |message: &str| {
        update(
            json!({"sessionUpdate": "user_message_chunk", "messageId": message,
            "content": {"type": "text", "text": "b"}}),
        )
    };
    let output = receive(&mut connection, &chunk("m"));
    assert_eq!(output.events, [steered(1, Fate::Taken)]);
    // Others are text.
    let output = receive(&mut connection, &chunk("other"));
    assert!(matches!(output.events[..], [AgentEvent::Text { .. }]));

    let output = connection.submit(steer(2)).unwrap();
    let error = json!({"code": -32602, "message": "no"});
    let output = receive(
        &mut connection,
        &json!({"id": sent(&output)[0]["id"], "error": error}),
    );
    assert_eq!(output.events[0], steered(2, Fate::Refused));
    receive(&mut connection, &run(Value::Null));
    receive(
        &mut connection,
        &json!({"id": 1, "result": {"stopReason": "end_turn"}}),
    );
    // Too late.
    let output = connection.submit(steer(3)).unwrap();
    assert_eq!(output.events, [steered(3, Fate::Refused)]);

    // Stopped before the run was known: nobody wants it any more.
    let mut connection = working(&json!({"agentCapabilities": {"_meta": {"goose": {}}}}));
    connection.submit(steer(1)).unwrap();
    let session = sid();
    connection.submit(Command::Cancel { session }).unwrap();
    let output = receive(&mut connection, &run(json!("r")));
    assert!(output.lines.is_empty(), "{output:?}");
}

/// As opencode 2.5.1 does it.
#[test]
fn an_agent_that_announces_steering() {
    let mut connection = working(&json!({"_meta": {"steering": {"supported": true}}}));
    for (id, outcome, fate) in [(1, "injected", Fate::Kept), (2, "something", Fate::Refused)] {
        let output = connection.submit(steer(id)).unwrap();
        let line = &sent(&output)[0];
        assert_eq!(line["method"], "_session/steering");
        let answer = json!({"id": line["id"], "result": {"outcome": outcome}});
        let output = receive(&mut connection, &answer);
        assert_eq!(output.events, [steered(id, fate)]);
    }
    // It is read when another message starts.
    let mut write = |kind: &str, message: &str| {
        let update = json!({"sessionUpdate": kind, "messageId": message,
            "content": {"type": "text", "text": "x"}});
        let params = json!({"sessionId": "s", "update": update});
        let message = json!({"method": "session/update", "params": params});
        receive(&mut connection, &message).events
    };
    // The first one could be from before, nobody knows.
    let events = write("agent_thought_chunk", "m1:reasoning:0");
    assert_eq!(events[0], steered(1, Fate::Taken));
    assert_eq!(write("agent_message_chunk", "m1").len(), 1);
    let output = connection.submit(steer(3)).unwrap();
    let answer = json!({"id": sent(&output)[0]["id"], "result": {"outcome": "injected"}});
    receive(&mut connection, &answer);
    let mut write = |message: &str| {
        let update = json!({"sessionUpdate": "agent_message_chunk", "messageId": message,
            "content": {"type": "text", "text": "x"}});
        let params = json!({"sessionId": "s", "update": update});
        let message = json!({"method": "session/update", "params": params});
        receive(&mut connection, &message).events
    };
    assert_eq!(write("m1").len(), 1, "still the same step");
    assert_eq!(write("m2")[0], steered(3, Fate::Taken));
    let mut connection = working(&json!({}));
    assert_eq!(connection.submit(steer(1)), Err(BackendError::Unsupported));
}

/// What an agent says about a session while it loads it counts, also when the answer says
/// nothing about it.
#[test]
fn settings_before_the_session_is_there() {
    let mut connection = ready(&json!({"loadSession": true}));
    let cwd = "/".into();
    submit(&mut connection, Command::LoadSession { id: sid(), cwd });
    let options = json!([{"id": "model", "category": "model", "type": "select",
        "currentValue": "a", "options": [{"value": "a"}, {"value": "b"}]}]);
    let update = json!({"sessionUpdate": "config_option_update", "configOptions": options});
    let params = json!({"sessionId": "s", "update": update});
    let method = "session/update";
    receive(
        &mut connection,
        &json!({"method": method, "params": params}),
    );
    receive(&mut connection, &json!({"id": 1, "result": null}));
    let set = Command::SetOption {
        session: sid(),
        option: "model".into(),
        value: "b".into(),
    };
    let sent = submit(&mut connection, set);
    assert_eq!(sent["method"], "session/set_config_option");
}

/// Nobody would see the question, and the agent would wait for ever.
#[test]
fn a_permission_for_nobody_is_cancelled() {
    let mut connection = ready(&json!({}));
    let is_cancelled =
        |output: &Output| sent(output)[0]["result"]["outcome"]["outcome"] == "cancelled";
    assert!(is_cancelled(&ask(&mut connection, "p1")), "without a turn");
    prompt(&mut connection);
    let params = json!({"sessionId": "sub", "toolCall": {"toolCallId": "t"},
        "options": [{"optionId": "yes", "kind": "allow_once"}]});
    let method = "session/request_permission";
    let other = json!({"id": "p2", "method": method, "params": params});
    assert!(is_cancelled(&receive(&mut connection, &other)));
    assert!(sent(&ask(&mut connection, "p3")).is_empty(), "this is one");
}
