//! yach's own agent with a server that plays the model. The names in the comments are the
//! requirements in docs/HARNESS.md.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[macro_use]
mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command as Process;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::agent::{Agent, is_idle};
use common::model_server::{ModelServer, Say, last};
use common::tmux::Tmux;
use serde_json::{Value, json};
use yach::backend::BackendError;
use yach::backend::harness::model::Model;
use yach::backend::harness::{HarnessBackend, Settings};
use yach::model::*;

/// A project directory that goes away.
struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("yach-project-{}-{number}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(dir.join("project")).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn cwd(&self) -> PathBuf {
        self.0.join("project")
    }

    fn agent(&self, settings: Settings) -> Agent {
        let start = |sink| Box::new(HarnessBackend::start(settings, sink)) as Box<_>;
        Agent::in_directory(start, &self.cwd())
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn shell(command: &str) -> Say {
    Say::call("shell", &json!({"command": command}).to_string())
}

/// The model answers each request with the next of these, then with "end".
fn steps(steps: Vec<Vec<Say>>) -> ModelServer {
    let steps = Mutex::new(steps.into_iter());
    let end = || vec![Say::Text("end")];
    ModelServer::start(move |_| steps.lock().unwrap().next().unwrap_or_else(end))
}

fn set_mode(agent: &mut Agent, mode: &str) {
    let session = agent.session.clone();
    agent.submit(Command::SetOption {
        session,
        option: "mode".into(),
        value: mode.into(),
    });
}

/// Give a prompt and answer every question in the same way.
fn work(agent: &mut Agent, answer: &str) -> (Vec<AgentEvent>, StopReason) {
    agent.prompt("go").unwrap();
    let mut events = Vec::new();
    loop {
        let event = agent.next();
        if let AgentEvent::Permission { request, .. } = &event {
            agent.answer(*request, answer).unwrap();
        }
        let reason = match &event {
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            } => Some(reason.clone()),
            _ => None,
        };
        events.push(event);
        if let Some(reason) = reason {
            return (events, reason);
        }
    }
}

fn messages(body: &str) -> Vec<Value> {
    let body: Value = serde_json::from_str(body).unwrap();
    body["messages"].as_array().unwrap().clone()
}

/// The results of tools that the model got with the last request.
fn results(server: &ModelServer) -> Vec<String> {
    let messages = messages(server.bodies().last().unwrap());
    let tools = messages.iter().filter(|m| m["role"] == "tool");
    tools
        .map(|m| m["content"].as_str().unwrap().into())
        .collect()
}

/// H2: each call has one result, right after it.
fn check_history(body: &str) {
    let mut open: Vec<String> = Vec::new();
    let mut seen = Vec::new();
    for message in messages(body) {
        if message["role"] == "tool" {
            let id = message["tool_call_id"].as_str().unwrap();
            let at = open.iter().position(|open| open == id);
            open.remove(at.unwrap_or_else(|| panic!("{id} is not open: {body}")));
            continue;
        }
        assert!(open.is_empty(), "no result for {open:?}: {body}");
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let id = call["id"].as_str().unwrap().to_string();
            assert!(!seen.contains(&id), "{id} twice: {body}");
            let arguments = call["function"]["arguments"].as_str().unwrap();
            assert!(
                serde_json::from_str::<Value>(arguments)
                    .unwrap()
                    .is_object()
            );
            seen.push(id.clone());
            open.push(id);
        }
    }
    assert!(open.is_empty(), "no result for {open:?}: {body}");
}

fn count(events: &[AgentEvent], is_it: impl Fn(&AgentEvent) -> bool) -> usize {
    events.iter().filter(|event| is_it(event)).count()
}

fn is_question(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::Permission { .. })
}

#[test]
fn reads_and_runs() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "content\n").unwrap();
    fs::write(project.cwd().join("AGENTS.md"), "Be kind.").unwrap();
    let server = steps(vec![vec![
        Say::Text("I look."),
        // Names and arguments as other models write them.
        Say::call("read_file", r#"{"path": "a.txt", "limit": "5"}"#),
        Say::call("bash", r#"{"command": "echo out; exit 2",}"#),
    ]]);
    let mut agent = project.agent(server.settings());
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    assert_eq!(results(&server), ["content\n", "out\n[exit code 2]"]);
    assert_eq!(count(&events, is_question), 1, "not for the file");
    let tokens = events.iter().find_map(|event| match event {
        AgentEvent::Tokens { tokens, .. } => Some((tokens.total, tokens.written)),
        _ => None,
    });
    assert_eq!(tokens, Some((220, 20)));
    let bodies = server.bodies();
    assert!(bodies[0].contains("Be kind."));
    bodies.iter().for_each(|body| check_history(body));

    // H11: what was sent stays as it was.
    work(&mut agent, "yes");
    let bodies: Vec<_> = server.bodies().iter().map(|body| messages(body)).collect();
    assert_eq!(bodies.len(), 3);
    for pair in bodies.windows(2) {
        assert!(pair[1].len() > pair[0].len() && pair[1].starts_with(&pair[0]));
    }
}

/// H4: nothing happens before the answer, or after a no.
#[test]
fn nothing_without_an_answer() {
    let project = Project::new();
    fs::write(project.0.join("secret"), "password").unwrap();
    std::os::unix::fs::symlink(project.0.join("secret"), project.cwd().join("link")).unwrap();
    let calls = || {
        vec![vec![
            shell("touch ran1"),
            Say::call("bash", r#"{"command": "touch ran2""#),
            Say::call("read", r#"{"path": "../secret"}"#),
            Say::call("read", r#"{"path": "link"}"#),
        ]]
    };
    let server = steps(calls());
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    for n in 0..4 {
        let events = agent.wait_for(is_question);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(fs::read_dir(project.cwd()).unwrap().count(), 1, "call {n}");
        let Some(AgentEvent::Permission { request, .. }) = events.last() else {
            unreachable!();
        };
        agent.answer(*request, "no").unwrap();
    }
    agent.wait_for(is_idle);
    assert_eq!(
        results(&server),
        ["The user did not allow this. It did not run."; 4]
    );
    assert!(!server.bodies().concat().contains("password"));

    // H15: in auto nothing asks, and what would is run or refused.
    let server = steps(calls());
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    let (events, _) = work(&mut agent, "no question should come");
    assert_eq!(count(&events, is_question), 0);
    let results = results(&server);
    assert_eq!(results[..2], ["[no output]", "[no output]"]);
    assert!(
        results[2..].iter().all(|r| r.starts_with("Not allowed: ")),
        "{results:?}"
    );
    assert!(project.cwd().join("ran1").exists() && project.cwd().join("ran2").exists());
    assert!(!server.bodies().concat().contains("password"));
}

#[test]
fn always_is_for_the_same_command() {
    let project = Project::new();
    let server = steps(vec![vec![
        shell("true"),
        shell("true"),
        shell("true; true"),
    ]]);
    let mut agent = project.agent(server.settings());
    let (events, _) = work(&mut agent, "same");
    assert_eq!(count(&events, is_question), 2);
}

/// H3
#[test]
fn cancel_is_quick() {
    let project = Project::new();
    let file = project.cwd().join("pid");
    let script = "trap '' TERM; echo $$ > pid.new; mv pid.new pid; while :; do sleep 60; done";
    let server = steps(vec![
        vec![shell(script), shell("touch late")],
        vec![Say::Hang],
    ]);
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    let start = Instant::now();
    while !file.exists() {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid = fs::read_to_string(&file).unwrap();
    assert!(common::is_running(pid.trim()));
    let start = Instant::now();
    agent.cancel();
    assert_eq!(agent.turn().1, StopReason::Cancelled);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert!(!common::is_running(pid.trim()));
    assert!(!project.cwd().join("late").exists());

    // While the server thinks: it is told by the end of the connection.
    agent.prompt("more").unwrap();
    while server.bodies().len() < 2 {
        std::thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    agent.cancel();
    agent.wait_for(is_idle);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    while server.left.load(Ordering::Relaxed) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the server still works"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let body = server.bodies().pop().unwrap();
    check_history(&body);
    let results = results(&server);
    assert!(results[0].contains("the user stopped it") && results[1].starts_with("Not run"));
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) % n
    }
}

/// H2: whatever happens at any step. The history is checked with every request.
#[test]
fn every_call_has_a_result() {
    let checked = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..8)
        .map(|seed| {
            let checked = Arc::clone(&checked);
            std::thread::spawn(move || {
                let project = Project::new();
                let random = Mutex::new(Random(seed));
                let server = ModelServer::start(move |_| {
                    let mut random = random.lock().unwrap();
                    let mut parts = Vec::new();
                    for _ in 0..random.below(4) {
                        parts.push(match random.below(7) {
                            0 => Say::Text("text"),
                            1 => shell("true"),
                            2 => Say::Call(
                                String::new(),
                                "shell".into(),
                                r#"{"command": "tr"#.into(),
                            ),
                            3 => Say::Call("same".into(), "nothing".into(), "[]".into()),
                            4 => Say::Call("same".into(), "read".into(), r#"{"path": "."}"#.into()),
                            5 => shell("sleep 5"),
                            _ => Say::call("", "\u{0}"),
                        });
                    }
                    parts.extend(match random.below(8) {
                        0 => Some(Say::Finish("length")),
                        1 => Some(Say::Drop),
                        2 => Some(Say::Hang),
                        _ => None,
                    });
                    parts
                });
                let mut agent = project.agent(server.settings());
                let mut random = Random(seed + 100);
                for _ in 0..12 {
                    agent.prompt("go").unwrap();
                    let until = Instant::now() + Duration::from_millis(random.below(250));
                    // Then it is cancelled, wherever it is.
                    loop {
                        let left = until.saturating_duration_since(Instant::now());
                        match agent.events.recv_timeout(left) {
                            Ok(AgentEvent::Permission { request, .. }) => {
                                let answer = ["yes", "same", "no"][random.below(3) as usize];
                                agent.answer(request, answer).unwrap();
                            }
                            Ok(event) if is_idle(&event) => break,
                            Ok(_) => {}
                            Err(_) => {
                                agent.cancel();
                                agent.wait_for(is_idle);
                                break;
                            }
                        }
                    }
                }
                let bodies = server.bodies();
                bodies.iter().for_each(|body| check_history(body));
                checked.fetch_add(bodies.len(), Ordering::Relaxed);
            })
        })
        .collect();
    threads
        .into_iter()
        .for_each(|thread| thread.join().unwrap());
    assert!(checked.load(Ordering::Relaxed) > 100, "{checked:?}");
}

/// H8: any bytes from the server.
#[test]
fn broken_answers() {
    let project = Project::new();
    let good = b"data: {\"choices\":[{\"delta\":{\"content\":\"a\",\"tool_calls\":[{\"index\":0,\
                 \"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n";
    let random = Mutex::new(Random(7));
    let server = ModelServer::start(move |_| {
        let mut random = random.lock().unwrap();
        let mut bytes = good.to_vec();
        for _ in 0..1 + random.below(4) {
            let at = random.below(bytes.len() as u64) as usize;
            bytes[at] = random.below(256) as u8;
        }
        bytes.truncate(random.below(2 * bytes.len() as u64) as usize);
        vec![Say::Raw(bytes)]
    });
    let mut settings = server.settings();
    settings.pause = Duration::from_millis(1);
    settings.patience = Duration::from_millis(20);
    settings.max_steps = 3;
    let mut agent = project.agent(settings);
    for _ in 0..200 {
        work(&mut agent, "no");
    }
    server.bodies().iter().for_each(|body| check_history(body));
}

#[test]
fn limits_of_a_turn() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |_| {
        vec![shell(&format!(
            "echo {}",
            next.fetch_add(1, Ordering::Relaxed)
        ))]
    });
    let mut settings = server.settings();
    settings.max_steps = 15;
    let mut agent = project.agent(settings);
    assert_eq!(work(&mut agent, "yes").1, StopReason::MaxRequests);
    assert_eq!(server.bodies().len(), 15);
    // Nobody is there to go on, so there is no such limit.
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    while server.bodies().len() < 40 {
        assert!(!is_idle(&agent.next()));
    }

    // The same again and again.
    let server = ModelServer::start(|_| vec![shell("true")]);
    let mut agent = project.agent(server.settings());
    let (_, reason) = work(&mut agent, "yes");
    assert_eq!(
        reason,
        StopReason::Other("the model repeats the same call".into())
    );
    let results = results(&server);
    let told = results
        .iter()
        .position(|r| r.contains("Do something else"))
        .unwrap();
    assert_eq!((told, results.len()), (3, 6), "{results:?}");
}

#[test]
fn answers_that_are_not_right() {
    let project = Project::new();
    let call = || shell("touch ran");
    // Cut off: what it calls is not run, and it can do better.
    let server = steps(vec![vec![call(), Say::Finish("length")]]);
    let (_, reason) = work(&mut project.agent(server.settings()), "yes");
    assert_eq!(reason, StopReason::Done);
    assert!(results(&server)[0].starts_with("Not run: your answer reached the limit"));
    assert!(!project.cwd().join("ran").exists());
    // omlx leaves the call out.
    let cut = || vec![Say::Finish("length")];
    let server = steps(vec![cut(), cut()]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::Done
    );
    let server = steps(vec![cut(), cut(), cut()]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::MaxTokens
    );
    let server = steps(vec![vec![Say::Text("half"), Say::Finish("length")]]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::MaxTokens
    );
    let server = steps(vec![vec![Say::Finish("content_filter")]]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::Refused
    );

    // A call as text: it is told once.
    let text = r#"{"name": "shell", "arguments": {"command": "touch ran"}}"#;
    let server = steps(vec![vec![Say::Text(text)], vec![Say::Text(text)]]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "yes").1,
        StopReason::Done
    );
    assert_eq!(server.bodies().len(), 2);
    let bodies = server.bodies();
    assert!(
        last(&serde_json::from_str(&bodies[1]).unwrap())
            .1
            .contains("nothing ran")
    );
    assert!(!project.cwd().join("ran").exists());
}

#[test]
fn a_server_with_problems() {
    let project = Project::new();
    let warnings =
        |events: &[AgentEvent]| count(events, |event| matches!(event, AgentEvent::Warning(_)));
    // Away for a while, in different ways.
    let server = steps(vec![
        vec![Say::Text("ok")],
        vec![Say::Status(503, "busy")],
        vec![Say::Text("half of"), Say::Drop],
        vec![Say::Status(429, r#"{"error": {"message": "slow down"}}"#)],
        vec![Say::Drop],
    ]);
    let mut agent = project.agent(server.settings());
    assert_eq!(work(&mut agent, "").1, StopReason::Done);
    let (events, reason) = work(&mut agent, "");
    assert_eq!(
        (reason, warnings(&events)),
        (StopReason::Done, 1),
        "{events:?}"
    );
    let bodies = server.bodies();
    assert!(bodies[1..].iter().all(|body| *body == bodies[1]) && bodies.len() == 6);

    // Errors that another try does not change. The session goes on after them.
    for (status, body, part) in [
        (401, r#"{"error": "no key"}"#, "no key. Check \"key_env\""),
        (
            404,
            r#"{"error": {"message": "no such model"}}"#,
            "no such model. Check \"url\"",
        ),
        (400, "<html>", "refuses the request"),
    ] {
        let server = steps(vec![vec![Say::Status(status, body)]]);
        let mut agent = project.agent(server.settings());
        let StopReason::Error(why) = work(&mut agent, "").1 else {
            panic!("{status}");
        };
        assert!(
            why.contains(part) && why.contains(&status.to_string()),
            "{why}"
        );
        assert_eq!(server.bodies().len(), 1);
        assert_eq!(work(&mut agent, "").1, StopReason::Done);
    }

    // It was never there: no reason to wait for an hour.
    let mut settings = server.settings();
    settings.patience = Duration::from_secs(3600);
    settings.models = vec![Model::new("m", "http://127.0.0.1:1/v1", "x", None).unwrap()];
    let start = Instant::now();
    let StopReason::Error(why) = work(&mut project.agent(settings), "").1 else {
        panic!("no server");
    };
    assert!(
        why.contains("127.0.0.1:1") && start.elapsed() < Duration::from_secs(5),
        "{why}"
    );
}

#[test]
fn prompts_while_it_works() {
    let project = Project::new();
    let server = steps(vec![vec![shell("sleep 0.5")], vec![Say::Text("a")]]);
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    let steer = |agent: &mut Agent, id: u64, text: &str| {
        agent.backend.submit(Command::Steer {
            session: agent.session.clone(),
            id: SteerId(id),
            text: text.into(),
        })
    };
    assert!(steer(&mut agent, 1, "too early").is_err());
    agent.prompt("go").unwrap();
    agent.wait_for(|e| matches!(e, AgentEvent::Tool { patch, .. } if patch.status == Some(ToolStatus::Running)));
    steer(&mut agent, 2, "also this").unwrap();
    let events = agent.wait_for(is_idle);
    let fates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Steered { id, fate, .. } => Some((id.0, *fate)),
            _ => None,
        })
        .collect();
    assert_eq!(fates, [(2, Fate::Kept), (2, Fate::Taken)]);
    let bodies = server.bodies();
    assert_eq!(
        last(&serde_json::from_str(&bodies[1]).unwrap()),
        ("user", "also this")
    );

    // Kept when the turn is cancelled: the model reads it before the next prompt.
    let server = steps(vec![vec![Say::Text("a"), Say::Hang]]);
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    agent.wait_for(|e| matches!(e, AgentEvent::Text { .. }));
    steer(&mut agent, 4, "kept").unwrap();
    agent.cancel();
    agent.wait_for(is_idle);
    agent.prompt("next").unwrap();
    agent.turn();
    let body = serde_json::from_str(&server.bodies()[1]).unwrap();
    assert_eq!(last(&body), ("user", "kept\n\nnext"));

    // During the last answer: the turn goes on with it, or it is given back to be the
    // next prompt.
    for (parts, fate, requests) in [
        (vec![Say::Text("a")], Fate::Taken, 2),
        (vec![Say::Status(400, "no")], Fate::Refused, 1),
    ] {
        let gate = Arc::new(AtomicUsize::new(0));
        let opened = Arc::clone(&gate);
        let server = ModelServer::start(move |request| {
            if last(request).1 != "go" {
                return vec![Say::Text("b")];
            }
            while opened.load(Ordering::Relaxed) == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            parts.clone()
        });
        let mut agent = project.agent(server.settings());
        agent.prompt("go").unwrap();
        steer(&mut agent, 3, "new").unwrap();
        gate.store(1, Ordering::Relaxed);
        let events = agent.turn().0;
        let is_it = |e: &AgentEvent| matches!(e, AgentEvent::Steered { fate: f, .. } if *f == fate);
        assert_eq!(count(&events, is_it), 1, "{events:?}");
        assert_eq!(server.bodies().len(), requests);
    }
}

/// H10: the key goes to the server and nowhere else.
#[test]
fn the_key_is_secret() {
    const KEY: &str = "sk-very-secret-key";
    let project = Project::new();
    let server = steps(vec![vec![Say::call(
        "shell",
        r#"{"command": "env; ps -axww -o command"}"#,
    )]]);
    let config = project.0.join("config/yach");
    fs::create_dir_all(&config).unwrap();
    let models = json!({"agent": "yach", "models": {
        "m": {"url": server.url(), "model": "x", "key_env": "YACH_TEST_KEY"}}});
    fs::write(config.join("config.json"), models.to_string()).unwrap();
    let run = |key: Option<&str>| {
        let mut yach = Process::new(env!("CARGO_BIN_EXE_yach"));
        yach.args(["--log-protocol", "-p", "go"]);
        yach.env("XDG_CONFIG_HOME", project.0.join("config"));
        yach.env("XDG_STATE_HOME", project.0.join("state"));
        yach.env_remove("YACH_TEST_KEY");
        yach.envs(key.map(|key| ("YACH_TEST_KEY", key)));
        let out = yach.current_dir(project.cwd()).output().unwrap();
        let text = [out.stdout, out.stderr].map(|bytes| String::from_utf8(bytes).unwrap());
        (out.status.code(), text)
    };
    let (code, [out, err]) = run(None);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("YACH_TEST_KEY is not set"), "{err}");

    // `--print` refuses the command, so this is only the log.
    let (code, [out, err]) = run(Some(KEY));
    assert_eq!((code, out.as_str()), (Some(0), "end\n"), "{err}");
    let heads = server.heads();
    assert!(heads.len() == 2 && heads[0].contains(&format!("Bearer {KEY}")));
    let mut logs = 0;
    let mut dirs = vec![project.0.join("state")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
            assert!(!text.contains(KEY), "{}", path.display());
            logs += usize::from(text.contains("messages"));
        }
    }
    assert_eq!(logs, 1, "the protocol log has the requests");
}

#[test]
fn settings_of_a_session() {
    let project = Project::new();
    let server = steps(vec![]);
    let mut settings = server.settings();
    settings
        .models
        .push(Model::new("other", &server.url(), "other-id", None).unwrap());
    let mut agent = project.agent(settings);
    let set = |agent: &mut Agent, option: &str, value: &str| {
        let session = agent.session.clone();
        let (option, value) = (option.into(), value.into());
        agent.backend.submit(Command::SetOption {
            session,
            option,
            value,
        })
    };
    for (option, value) in [("mode", "night"), ("model", "x"), ("speed", "9")] {
        assert_eq!(
            set(&mut agent, option, value),
            Err(BackendError::UnknownOption)
        );
    }
    set(&mut agent, "model", "other").unwrap();
    let is_new = |e: &AgentEvent| match e {
        AgentEvent::Options { options, .. } => options.iter().any(|o| o.current == "other"),
        _ => false,
    };
    agent.wait_for(is_new);
    work(&mut agent, "");
    assert!(server.bodies()[0].contains("\"model\":\"other-id\""));

    // A directory that is not there.
    agent.submit(Command::NewSession {
        cwd: "/no/such".into(),
    });
    let is_failed = |e: &AgentEvent| matches!(e, AgentEvent::Failed { .. });
    let failed = agent.wait_for(is_failed);
    assert!(format!("{:?}", failed.last()).contains("cannot work in /no/such"));
}

/// The whole program: a question in the interface, and its answer.
#[test]
fn in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let server = steps(vec![vec![
        Say::Text("I run it."),
        shell("echo from-$((40+2))"),
    ]]);
    let config = project.0.join("yach");
    fs::create_dir_all(&config).unwrap();
    let models = json!({"models": {
        "tiny": {"url": server.url(), "model": "x", "context": 1000}}});
    fs::write(config.join("config.json"), models.to_string()).unwrap();
    let command = format!(
        "cd {}; XDG_CONFIG_HOME={} {} --agent yach; echo code $?; sleep 60",
        project.cwd().display(),
        project.0.display(),
        env!("CARGO_BIN_EXE_yach")
    );
    let t = Tmux::new((80, 24), &command);
    t.wait_for("idle");
    t.prompt("go");
    let screen = t.wait_for("Allow exactly this command");
    assert!(
        screen.contains("echo from-$((40+2))") && !screen.contains("from-42"),
        "{screen}"
    );
    // A key right after the question came is no answer.
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["1"]);
    t.wait("the end", |s| s.contains("end") && s.contains("idle"));
    assert_eq!(results(&server), ["from-42\n"]);
    t.keys(&["C-d"]);
    let screen = t.wait_for("code 0");
    assert!(!screen.contains("--resume"), "{screen}");
}
