//! yach's own agent with MCP servers, good and bad ones. `examples/mcp_server.rs` checks
//! what it is told: a wrong message ends it, and the test sees that.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[macro_use]
mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::agent::{Agent, is_idle};
use common::model_server::{ModelServer, Say};
use common::{example, is_running};
use serde_json::{Value, json};
use yach::backend::harness::mcp::Entry;
use yach::backend::harness::sandbox::{Setting, Word};
use yach::backend::harness::{HarnessBackend, Settings, ToolEntry};
use yach::model::*;

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("yach-mcp-{}-{number}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(dir.join("project")).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn cwd(&self) -> PathBuf {
        self.0.join("project")
    }

    fn agent(&self, settings: Settings) -> Agent {
        let start = |sink| Box::new(HarnessBackend::start(settings, sink)) as _;
        Agent::in_directory(start, &self.cwd())
    }

    /// What the server was told.
    fn log(&self) -> Vec<Value> {
        let text = fs::read_to_string(self.0.join("log")).unwrap_or_default();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn entry(&self, mode: &str) -> Entry {
        let mut entry = Entry::new("s", vec![example("mcp_server"), mode.into()]);
        let log = self.0.join("log").display().to_string();
        entry.env = vec![("MCP_LOG".into(), log)];
        entry
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn steps(steps: Vec<Vec<Say>>) -> ModelServer {
    let steps = Mutex::new(steps.into_iter());
    let end = || vec![Say::Text("end")];
    ModelServer::start(move |_| steps.lock().unwrap().next().unwrap_or_else(end))
}

fn call(tool: &str, text: &str) -> Say {
    Say::call(
        &format!("mcp__s__{tool}"),
        &json!({"text": text}).to_string(),
    )
}

fn set(agent: &mut Agent, option: &str, value: &str) {
    let session = agent.session.clone();
    let (option, value) = (option.into(), value.into());
    agent.submit(Command::SetOption {
        session,
        option,
        value,
    });
}

/// Work on a prompt, with this answer to each question.
fn work(agent: &mut Agent, text: &str, answer: &str) -> Vec<AgentEvent> {
    agent.prompt(text).unwrap();
    let mut events = Vec::new();
    loop {
        let event = agent.next();
        if let AgentEvent::Permission { request, .. } = &event {
            agent.answer(*request, answer).unwrap();
        }
        let is_last = is_idle(&event);
        events.push(event);
        if is_last {
            return events;
        }
    }
}

/// How the turn ends that runs.
fn end(agent: &Agent) -> StopReason {
    match agent.wait_for(is_idle).pop() {
        Some(AgentEvent::Turn {
            state: TurnState::Idle(reason),
            ..
        }) => reason,
        other => panic!("{other:?}"),
    }
}

fn questions(events: &[AgentEvent]) -> usize {
    let is_it = |event: &&AgentEvent| matches!(event, AgentEvent::Permission { .. });
    events.iter().filter(is_it).count()
}

fn warnings(events: &[AgentEvent]) -> String {
    let texts = events.iter().filter_map(|event| match event {
        AgentEvent::Warning(text) => Some(text.as_str()),
        _ => None,
    });
    texts.collect::<Vec<_>>().join("\n")
}

fn results(server: &ModelServer) -> Vec<String> {
    let body: Value = serde_json::from_str(server.bodies().last().unwrap()).unwrap();
    let messages = body["messages"].as_array().unwrap().iter();
    let tools = messages.filter(|message| message["role"] == "tool");
    tools
        .map(|m| m["content"].as_str().unwrap().into())
        .collect()
}

fn offered(body: &str) -> Vec<String> {
    let body: Value = serde_json::from_str(body).unwrap();
    let tools = body["tools"].as_array().unwrap().iter();
    tools
        .map(|t| t["function"]["name"].as_str().unwrap().into())
        .collect()
}

/// One of each protocol: everything that it can do right or wrong without its end.
#[test]
fn both_protocols() {
    for mode in ["old", "new", "strange"] {
        let project = Project::new();
        let server = steps(vec![vec![
            call("echo", "hi"),
            call("fail", ""),
            call("again", ""),
            call("ask", ""),
            call("env", "HOME"),
            call("env", "MCP_LOG"),
            call("big", ""),
            Say::call("mcp__s__echo", "{}"),
            Say::call("mcp__s__any_thing", r#"{"x": [1]}"#),
        ]]);
        let mut settings = server.settings();
        settings.servers = vec![project.entry(mode)];
        // One that is always there.
        settings.hidden = vec!["HOME".into()];
        settings.outputs = Some(project.0.join("outputs"));
        let mut agent = project.agent(settings);
        set(&mut agent, "mode", "auto");
        let events = work(&mut agent, "go", "no");
        assert_eq!(
            (warnings(&events).as_str(), questions(&events)),
            ("", 0),
            "{mode}"
        );
        let names = offered(&server.bodies()[0]);
        let first = names
            .iter()
            .position(|name| name.starts_with("mcp__"))
            .unwrap();
        assert_eq!(names[first - 1], "job", "after the built-in ones");
        assert_eq!(names[first..].len(), 13);
        assert!(names[first..].is_sorted());

        let got = results(&server);
        assert_eq!(got[0], "hi");
        assert!(got[1].contains("refuses this: Unknown tool"), "{}", got[1]);
        assert_eq!(got[2], "after 2");
        assert!(got[3].contains("ask the user"), "{}", got[3]);
        assert_eq!(got[4], "not set");
        assert!(got[5].ends_with("/log"));
        // H9
        assert!(got[6].len() < 52_000 && got[6].contains("all of it is in"));
        assert!(got[7].contains("text is missing"), "{}", got[7]);
        assert_eq!(got[8], r#"{"x":[1]}"#);

        let log = project.log();
        assert_eq!(log[0]["method"], "initialize");
        let has_meta = |m: &Value| m["params"]["_meta"].is_object();
        let count = log.iter().filter(|m| has_meta(m)).count();
        if mode == "new" {
            assert_eq!(
                (&log[1]["method"], count),
                (&json!("server/discover"), log.len() - 1)
            );
        } else {
            assert_eq!(count, 0);
            // What the server asked has an answer.
            let has = |id: Value, field: &str| {
                log.iter().any(|m| m["id"] == id && m.get(field).is_some())
            };
            assert!(has(json!("p"), "result") && has(json!(1), "error"));
        }
        let events = format!("{:?}", work(&mut agent, "/shell off", ""));
        assert!(events.contains("the MCP servers stay"), "{events}");
        agent.shutdown();
    }
}

/// It needs a yes, whatever it says about itself. H4: nothing happens before it.
#[test]
fn questions_about_tools() {
    let project = Project::new();
    let file = project.cwd().join("f").display().to_string();
    let server = steps(vec![
        vec![call("write", &file), call("env", "x")],
        vec![],
        vec![
            call("write", &file),
            call("write", &file),
            call("echo", "a"),
        ],
    ]);
    let mut settings = server.settings();
    let mut entry = project.entry("old");
    entry.allow = vec!["env".into()];
    entry.tools = Some(["env", "write", "echo"].map(String::from).into());
    settings.servers = vec![entry];
    let mut agent = project.agent(settings);
    let events = work(&mut agent, "go", "no");
    assert_eq!(questions(&events), 1);
    assert!(!PathBuf::from(&file).exists());
    assert!(!project.log().iter().any(|m| m["params"]["name"] == "write"));
    assert_eq!(
        offered(&server.bodies()[0])
            .iter()
            .filter(|n| n.starts_with("mcp"))
            .count(),
        3
    );
    // For this tool from now on, and for no other.
    agent.prompt("go").unwrap();
    let is_question = |e: &AgentEvent| matches!(e, AgentEvent::Permission { .. });
    for tool in ["s: write", "s: echo"] {
        let events = agent.wait_for(is_question);
        let Some(AgentEvent::Permission { request, ask, .. }) = events.last() else {
            unreachable!()
        };
        assert_eq!(ask.details.title.as_deref(), Some(tool));
        assert_eq!(ask.options.len(), 3);
        agent.answer(*request, "same").unwrap();
    }
    agent.wait_for(is_idle);
    assert!(PathBuf::from(&file).exists());
}

/// Servers that are of no use from the start. The others and the work go on.
#[test]
fn bad_from_the_start() {
    for (mode, part) in [
        ("dead", "no\u{1b}[31m database"),
        ("noise", "without an answer"),
        ("future", "version \"2099-01-01\""),
    ] {
        let project = Project::new();
        let server = steps(vec![vec![Say::call(
            "mcp__good__echo",
            r#"{"text": "hi"}"#,
        )]]);
        let mut settings = server.settings();
        let mut good = project.entry("old");
        good.name = "good".into();
        let gone = Entry::new("t", vec!["/no/such/program".into()]);
        settings.servers = vec![project.entry(mode), good, gone];
        let mut agent = project.agent(settings);
        let events = work(&mut agent, "go", "yes");
        let text = warnings(&events);
        assert!(
            text.contains("server \"s\" is not used") && text.contains(part),
            "{text}"
        );
        assert!(
            text.contains("server \"t\" is not used: it cannot be started"),
            "{text}"
        );
        assert_eq!(results(&server), ["hi"]);
        let events = format!("{:?}", work(&mut agent, "/mcp", ""));
        assert!(events.contains("- good, 13 of 13 tools") && events.contains("- s: not used"));
    }
}

/// One that says nothing holds up the first prompt, but not the user.
#[test]
fn silent_at_the_start() {
    let project = Project::new();
    let server = steps(vec![]);
    let mut settings = server.settings();
    settings.servers = vec![project.entry("silent")];
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    let is_warning = |e: &AgentEvent| matches!(e, AgentEvent::Warning(_));
    assert!(warnings(&agent.wait_for(is_warning)).contains("waiting for the MCP server"));
    let start = Instant::now();
    agent.cancel();
    assert_eq!(end(&agent), StopReason::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(1) && server.bodies().is_empty());
    let start = Instant::now();
    agent.shutdown();
    assert!(start.elapsed() < Duration::from_secs(3));
}

/// Servers that go wrong in a call: the model learns it, and the next call starts them again.
#[test]
fn bad_in_a_call() {
    // So much takes a slow machine some time, it must not end by that.
    let ending = [
        ("die", "Its last errors: it was too much"),
        ("flood", "over 64 MiB"),
        ("line", "over 16 MiB"),
    ];
    let hanging = [
        ("slow", "no answer within 2 s"),
        ("deaf", "no answer within 2 s"),
    ];
    // How often one starts: at first, and after each that ended.
    for (bad, timeout, starts, cancelled) in [(&ending[..], 18, 4, 0), (&hanging, 2, 1, 1)] {
        let project = Project::new();
        let calls = bad
            .iter()
            .flat_map(|(tool, _)| [call(tool, ""), call("echo", "again")]);
        let server = steps(vec![calls.collect()]);
        let mut settings = server.settings();
        let mut entry = project.entry("old");
        entry.timeout = Duration::from_secs(timeout);
        settings.servers = vec![entry];
        let mut agent = project.agent(settings);
        set(&mut agent, "mode", "auto");
        work(&mut agent, "go", "no");
        let got = results(&server);
        assert_eq!(got.len(), 2 * bad.len());
        for (pair, (tool, part)) in got.chunks(2).zip(bad) {
            assert!(
                pair[0].contains(part) && pair[0].contains("Nobody knows"),
                "{tool}: {pair:?}"
            );
            // The last one reads nothing any more, but it has not ended.
            let is_back = pair[1].starts_with("again");
            assert_eq!(is_back, *tool != "deaf", "{tool}: {pair:?}");
        }
        let log = project.log();
        let count = |method: &str| log.iter().filter(|m| m["method"] == method).count();
        assert_eq!(count("initialize"), starts);
        assert_eq!(count("notifications/cancelled"), cancelled);
    }
}

/// The protocol of 2025-03-26 can have answers in a list.
#[test]
fn a_batch() {
    let project = Project::new();
    let server = steps(vec![vec![call("echo", "hi")]]);
    let mut settings = server.settings();
    let mut entry = project.entry("batch");
    entry.timeout = Duration::from_secs(5);
    settings.servers = vec![entry];
    let mut agent = project.agent(settings);
    work(&mut agent, "go", "yes");
    assert_eq!(results(&server), ["hi"]);
}

/// H3, and nothing is left when yach ends.
#[test]
fn cancelled_and_stopped() {
    let project = Project::new();
    let server = steps(vec![vec![call("slow", "")]]);
    let mut settings = server.settings();
    let mut entry = project.entry("old");
    // It ignores what it is told, and has a child.
    let program = format!(
        "trap '' TERM; echo $$ > {0}/pid; sleep 300 & echo $! > {0}/child; exec {1} old",
        project.0.display(),
        example("mcp_server")
    );
    entry.command = ["sh", "-c", &program].map(String::from).into();
    settings.servers = vec![entry];
    let mut agent = project.agent(settings);
    set(&mut agent, "mode", "auto");
    agent.prompt("go").unwrap();
    let is_running_tool = |e: &AgentEvent| match e {
        AgentEvent::Tool { patch, .. } => patch.status == Some(ToolStatus::Running),
        _ => false,
    };
    agent.wait_for(is_running_tool);
    let start = Instant::now();
    agent.cancel();
    assert_eq!(end(&agent), StopReason::Cancelled);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    let pid = fs::read_to_string(project.0.join("pid")).unwrap();
    assert!(is_running(pid.trim()));
    agent.shutdown();
    let child = fs::read_to_string(project.0.join("child")).unwrap();
    assert!(!is_running(pid.trim()) && !is_running(child.trim()));
}

/// H5: in the sandbox, also when that changes, and one of a project only there.
#[test]
fn in_the_sandbox() {
    let project = Project::new();
    let server = steps(vec![
        vec![call("echo", "a")],
        vec![],
        vec![
            call("echo", "b"),
            Say::call("mcp__theirs__echo", r#"{"text": "x"}"#),
        ],
    ]);
    let started = project.0.join("started");
    // The last word, and what must not reach the sandbox itself.
    let program = format!(
        "for word; do :; done; echo \"$word$THEIRS\" >> {}; exec \"$@\"",
        started.display()
    );
    let words = ["sh", "-c", &program, "box"].map(|word| Word::One(word.into()));
    let mut settings = server.settings();
    settings.sandbox = Setting::Own("box".into());
    settings.sandboxes = vec![("box".into(), words.into())];
    let mut theirs = project.entry("new");
    theirs.name = "theirs".into();
    theirs.is_from_project = true;
    theirs.env.push(("THEIRS".into(), "1".into()));
    settings.servers = vec![project.entry("old"), theirs];
    let mut agent = project.agent(settings);
    set(&mut agent, "mode", "auto");
    work(&mut agent, "go", "no");
    let lines = || {
        let mut lines: Vec<String> = fs::read_to_string(&started)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        lines.sort();
        lines
    };
    assert_eq!(lines(), ["new", "old"]);
    assert_eq!(results(&server), ["a"]);
    // Only the one of the old protocol gets this.
    let starts = || {
        let log = project.log();
        let is_it = |m: &&Value| m["method"] == "notifications/initialized";
        log.iter().filter(is_it).count()
    };
    assert_eq!(starts(), 1);
    set(&mut agent, "sandbox", "off");
    work(&mut agent, "go", "no");
    let got = results(&server);
    // It runs again, and not in the sandbox.
    assert_eq!(starts(), 2);
    assert_eq!((lines().len(), got[1].as_str()), (2, "b"));
    assert!(got[2].contains("runs only in the sandbox"), "{}", got[2]);
}

/// H11: a session that is opened again has the same start, and sessions share a server.
#[test]
fn the_same_start() {
    let project = Project::new();
    let server = steps(vec![vec![call("echo", "a")]]);
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings.servers = vec![project.entry("old")];
        settings
    };
    let mut agent = project.agent(settings());
    work(&mut agent, "go", "yes");
    let id = agent.session.clone();
    let before = server.bodies().pop().unwrap();
    let load = |agent: &mut Agent| {
        let (id, cwd) = (id.clone(), project.cwd());
        agent.submit(Command::LoadSession { id, cwd });
        agent.wait_for(|e| matches!(e, AgentEvent::SessionStarted { .. }));
    };
    load(&mut agent);
    work(&mut agent, "go", "no");
    let starts = || {
        project
            .log()
            .iter()
            .filter(|m| m["method"] == "initialize")
            .count()
    };
    assert_eq!(starts(), 1);
    agent.shutdown();
    let mut agent = project.agent(settings());
    load(&mut agent);
    agent.session = id.clone();
    work(&mut agent, "go", "no");
    assert_eq!(starts(), 2);
    let after = server.bodies().pop().unwrap();
    let parts = |body: &str| {
        let body: Value = serde_json::from_str(body).unwrap();
        (
            body["tools"].clone(),
            body["messages"].as_array().unwrap().clone(),
        )
    };
    let ((tools, old), (same, new)) = (parts(&before), parts(&after));
    assert!(tools == same && new.starts_with(&old));
}

/// Two tools with one name would be refused by servers of models, and a yes to one of them
/// would count for the other.
#[test]
fn a_name_is_there_once() {
    let project = Project::new();
    let server = steps(vec![vec![Say::call("mcp__s__echo", "{}")]]);
    let mut settings = server.settings();
    settings.servers = vec![project.entry("old")];
    let mut own = ToolEntry::new("mcp__s__echo", vec!["echo".into(), "mine".into()]);
    own.asks = false;
    own.in_sandbox = false;
    settings.tools = vec![own];
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    let (events, _) = agent.turn();
    let is_warning = |event: &&AgentEvent| matches!(event, AgentEvent::Warning(text) if text.contains("has the same name for the model"));
    assert_eq!(events.iter().filter(is_warning).count(), 1, "{events:?}");
    let body: Value = serde_json::from_str(&server.bodies()[0]).unwrap();
    let tools = body["tools"].as_array().unwrap().iter();
    let mut names: Vec<_> = tools
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    let all = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), all);
    assert_eq!(results(&server), ["mine\n"], "the first one stays");
}

/// The tools of a server come after the mark, and are not a part of what came since.
#[test]
fn a_mark_before_the_tools() {
    let project = Project::new();
    let server = steps(vec![vec![Say::Text("a"), Say::Count(20_000)]; 5]);
    let mut settings = server.settings();
    settings.servers = vec![project.entry("good")];
    let mut agent = project.agent(settings);
    for text in ["/mark", "hi"] {
        agent.prompt(text).unwrap();
        let events = agent.wait_for(is_idle);
        let usage = events.iter().rev().find_map(|event| match event {
            AgentEvent::Usage { usage, .. } => Some((usage.used?, usage.mark?)),
            _ => None,
        });
        let (used, mark) = usage.unwrap();
        assert!(used.saturating_sub(mark) < 300, "{text}: {used} {mark}");
    }
}
