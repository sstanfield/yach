//! An ACP agent that misbehaves as a process (A3, A4, A7).
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

mod common;

use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use yach::backend::acp::AcpBackend;
use yach::backend::{Backend, BackendError};
use yach::model::*;

const LIMIT: Duration = Duration::from_secs(20);

struct Agent {
    backend: Box<AcpBackend>,
    events: Receiver<AgentEvent>,
}

fn text(event: AgentEvent) -> Option<String> {
    match event {
        AgentEvent::Text { text, .. } => Some(text),
        _ => None,
    }
}

impl Agent {
    /// With a session that got this prompt. Room is how many events can wait.
    fn prompt(mode: &str, prompt: &str, room: usize) -> Self {
        Self::run(&common::fake_agent(mode), prompt, room)
    }

    fn run(command: &[String], prompt: &str, room: usize) -> Self {
        let (sender, events) = mpsc::sync_channel(room);
        let sink = Box::new(move |event| drop(sender.send(event)));
        let backend = AcpBackend::start(command, Path::new("/"), sink).unwrap();
        let mut agent = Self {
            backend: Box::new(backend),
            events,
        };
        agent.find(|e| matches!(e, AgentEvent::Ready { .. }).then_some(()));
        agent.submit(Command::NewSession { cwd: "/".into() });
        let session = agent.find(|e| match e {
            AgentEvent::SessionStarted { session } => Some(session),
            _ => None,
        });
        let text = prompt.into();
        agent.submit(Command::Prompt { session, text });
        agent
    }

    fn submit(&mut self, command: Command) {
        self.backend.submit(command).unwrap();
    }

    fn find<T>(&self, find: impl Fn(AgentEvent) -> Option<T>) -> T {
        loop {
            if let Some(found) = find(self.events.recv_timeout(LIMIT).unwrap()) {
                return found;
            }
        }
    }

    /// Why it ended, by itself.
    fn failure(&self) -> (String, Vec<String>) {
        self.find(|e| match e {
            AgentEvent::Closed(CloseReason::Failed { message, stderr }) => Some((message, stderr)),
            AgentEvent::Closed(reason) => panic!("{reason:?}"),
            _ => None,
        })
    }
}

#[test]
fn says_why_it_ended() {
    let (message, stderr) = Agent::prompt("", "exit 3", 100).failure();
    assert!(message.contains("exit status: 3"), "{message}");
    assert_eq!(stderr, ["last words"]);
    let (message, _) = Agent::prompt("", "abort", 100).failure();
    assert!(message.contains("signal"), "{message}");
}

#[test]
fn bad_output_closes_the_connection() {
    let start = Instant::now();
    let (message, _) = Agent::prompt("", "garbage", 100).failure();
    assert!(message.contains("does not speak ACP"), "{message}");
    let (message, _) = Agent::prompt("", "huge", 100).failure();
    assert!(message.contains("over 64 MiB"), "{message}");
    assert!(start.elapsed() < LIMIT);
}

/// Requirement A3: it still runs, but nobody will ever answer the prompt.
#[test]
fn an_agent_that_closes_its_input() {
    let script = r#"
        answer() {
            read -r line; line=${line#*'"id":'}
            echo "{\"jsonrpc\":\"2.0\",\"id\":${line%%[,\}]*},\"result\":$1}"
        }
        answer '{"protocolVersion":1}'
        # Before the answer, so that the prompt comes later. On macOS a write was still taken
        # some milliseconds after that, while another test started a program.
        read -r line; exec 0<&-; line=${line#*'"id":'}; sleep 0.5
        echo "{\"jsonrpc\":\"2.0\",\"id\":${line%%[,\}]*},\"result\":{\"sessionId\":\"s\"}}"
        exec sleep 60"#;
    let command = ["sh", "-c", script].map(str::to_string);
    let start = Instant::now();
    let (message, _) = Agent::run(&command, "hello", 100).failure();
    assert!(message.contains("closed its input"), "{message}");
    assert!(start.elapsed() < Duration::from_secs(10));
}

/// Requirement A4: a process in another group that ignores SIGTERM and holds a
/// pipe open, with an agent that ends well, crashes, or does not want to end.
#[test]
fn no_process_stays() {
    for mode in ["", "stubborn"] {
        let agent = Agent::prompt(mode, "spawn", 100);
        let pid = agent.find(text);
        assert!(common::is_running(&pid), "{pid}");
        let start = Instant::now();
        agent.backend.shutdown(Duration::from_millis(900));
        // It was killed, but the system may still be clearing it away. By itself it would
        // run for much longer.
        while common::is_running(&pid) {
            assert!(start.elapsed() < Duration::from_secs(4), "{mode:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(start.elapsed() < Duration::from_secs(4));
    }
    // A good one ends when its input does, long before a signal.
    let agent = Agent::prompt("", "spawn", 100);
    agent.find(text);
    let start = Instant::now();
    agent.backend.shutdown(Duration::from_secs(6));
    assert!(start.elapsed() < Duration::from_secs(3));
    let mut agent = Agent::prompt("", "spawn", 100);
    let pid = agent.find(text);
    agent.find(|e| matches!(e, AgentEvent::Turn { .. }).then_some(()));
    agent.submit(Command::Prompt {
        session: SessionId("s1".into()),
        text: "abort".into(),
    });
    agent.failure();
    assert!(!common::is_running(&pid), "after a crash");
    // Dropped, as when yach panics.
    let agent = Agent::prompt("", "spawn", 100);
    let pid = agent.find(text);
    drop(agent);
    assert!(!common::is_running(&pid), "after drop");
}

/// Requirement A7: the agent reads nothing and writes all the time.
#[test]
fn an_agent_that_does_not_read() {
    let mut agent = Agent::prompt("", "deaf", 10);
    let cwd = Some("x".repeat(10_000).into());
    let start = Instant::now();
    let mut longest = Duration::ZERO;
    let mut accepted = 0;
    let result = loop {
        let before = Instant::now();
        let cwd = cwd.clone();
        let result = agent.backend.submit(Command::ListSessions { cwd });
        longest = longest.max(before.elapsed());
        if result.is_err() {
            break result;
        }
        accepted += 1;
        assert!(accepted < 10_000, "no limit");
    };
    assert_eq!(result, Err(BackendError::Closed));
    assert!(accepted > 100, "{accepted}");
    assert!(longest < Duration::from_millis(500), "{longest:?}");
    let (message, _) = agent.failure();
    assert!(message.contains("does not read"), "{message}");
    assert!(start.elapsed() < LIMIT);
}

/// Requirement A7: much more than a pipe holds, and a slow receiver.
#[test]
fn nothing_is_lost_in_a_flood() {
    let agent = Agent::prompt("", "flood 20000", 1);
    let mut all = String::new();
    loop {
        match agent.events.recv_timeout(LIMIT).unwrap() {
            AgentEvent::Text { text, .. } => all.push_str(&text),
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            } => {
                assert_eq!(reason, StopReason::Done);
                break;
            }
            _ => {}
        }
        if all.len().is_multiple_of(1000) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let expected: String = (0..20_000).map(|n| format!("{n}\n")).collect();
    assert!(all == expected, "{} of {} bytes", all.len(), expected.len());
}

#[test]
fn unknown_messages_do_not_stop_the_turn() {
    let agent = Agent::prompt("", "unknown", 100);
    // The code the agent got for its own request.
    assert_eq!(agent.find(text), "-32601");
    agent.find(|e| matches!(e, AgentEvent::Turn { .. }).then_some(()));
}

#[test]
fn silence_does_not_block_anything() {
    let mut agent = Agent::prompt("stubborn", "silent", 100);
    agent.submit(Command::Cancel {
        session: SessionId("s1".into()),
    });
    let waited = agent.events.recv_timeout(Duration::from_millis(300));
    assert!(matches!(
        waited,
        Ok(AgentEvent::Turn {
            state: TurnState::Running,
            ..
        }) | Err(RecvTimeoutError::Timeout)
    ));
    agent.backend.shutdown(Duration::from_millis(300));
}
