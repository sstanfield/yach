//! The rules of `Backend` (X2). Every backend gets the same tests, with prompts
//! that make the agent do the same things: hello, ask, slow, exit.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::agent::{Agent, LIMIT, is_idle, is_running};
use common::model_server::{ModelServer, Say, last};
use yach::backend::acp::AcpBackend;
use yach::backend::harness::HarnessBackend;
use yach::backend::script::{SESSION, ScriptBackend, Step};
use yach::backend::{Backend, BackendError, EventSink};
use yach::model::*;

fn acp(sink: EventSink) -> Box<dyn Backend> {
    let agent = common::fake_agent("");
    Box::new(AcpBackend::start(&agent, Path::new("/"), sink).unwrap())
}

fn script(sink: EventSink) -> Box<dyn Backend> {
    let session = || SessionId(SESSION.into());
    let text = move |text: &str| {
        Step::Event(AgentEvent::Text {
            session: session(),
            role: Role::Agent,
            message: None,
            text: text.into(),
        })
    };
    let option = |id: &str, kind| PermissionOption {
        id: id.into(),
        name: id.into(),
        kind,
    };
    let steps = move |prompt: &str| match prompt {
        "hello" => vec![text("hello "), text("there")],
        "ask" => vec![
            Step::Ask(PermissionAsk {
                question: None,
                from: None,
                tool: ToolId("t".into()),
                details: ToolPatch::default(),
                options: vec![
                    option("yes", PermissionKind::AllowOnce),
                    option("no", PermissionKind::RejectOnce),
                ],
            }),
            text("answered"),
        ],
        "slow" => vec![text("tick "), Step::Pause(LIMIT)],
        "exit 3" => vec![Step::Crash],
        other => panic!("{other}"),
    };
    Box::new(ScriptBackend::start(Box::new(steps), sink))
}

/// Closed is the last event and the only one of its kind.
fn closed(events: &[AgentEvent]) -> &CloseReason {
    let is_closed = |e: &&AgentEvent| matches!(e, AgentEvent::Closed(_));
    assert_eq!(events.iter().filter(is_closed).count(), 1, "{events:?}");
    match events.last() {
        Some(AgentEvent::Closed(reason)) => reason,
        other => panic!("not the last: {other:?}"),
    }
}

fn model() -> ModelServer {
    ModelServer::start(|request| match last(request) {
        ("user", "hello") => vec![Say::Text("hello "), Say::Text("there")],
        ("user", "ask") => vec![Say::call("shell", r#"{"command": "true"}"#)],
        ("tool", _) => vec![Say::Text("answered")],
        ("user", "slow") => vec![Say::Text("tick "), Say::Hang],
        // After a cancelled prompt the next one comes with it.
        ("user", text) if text.ends_with("hello") => vec![Say::Text("hello there")],
        other => panic!("{other:?}"),
    })
}

/// yach's own agent, with a server that plays the model.
fn harness(sink: EventSink) -> Box<dyn Backend> {
    Box::new(HarnessBackend::start(model().settings(), sink))
}

/// The same behind `yach --acp`: both sides of the protocol are ours (E3).
fn served(sink: EventSink) -> Box<dyn Backend> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!("served-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let agent = common::served(&dir, &model().url());
    Box::new(AcpBackend::start(&agent, Path::new("/"), sink).unwrap())
}

fn a_turn(start: fn(EventSink) -> Box<dyn Backend>) {
    let mut agent = Agent::new(start);
    for _ in 0..2 {
        agent.prompt("hello").unwrap();
        let (events, reason) = agent.turn();
        assert_eq!(reason, StopReason::Done);
        // Before everything that belongs to the turn. Settings may come at any time.
        let first = events.iter().find(|e| {
            is_running(e) || matches!(e, AgentEvent::Text { .. } | AgentEvent::Tool { .. })
        });
        assert!(first.is_some_and(is_running), "{events:?}");
        let text = events.iter().filter_map(|e| match e {
            AgentEvent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(text.collect::<String>(), "hello there");
    }
    assert_eq!(closed(&agent.shutdown()), &CloseReason::Stopped);
}

fn one_prompt_at_a_time(start: fn(EventSink) -> Box<dyn Backend>) {
    let mut agent = Agent::new(start);
    agent.prompt("slow").unwrap();
    assert_eq!(agent.prompt("hello"), Err(BackendError::Busy));
    agent.wait_for(|e| matches!(e, AgentEvent::Text { .. }));
    agent.cancel();
    let end = agent.wait_for(is_idle);
    let Some(AgentEvent::Turn { state, .. }) = end.last() else {
        unreachable!();
    };
    assert_eq!(*state, TurnState::Idle(StopReason::Cancelled));
    // Too late, that is fine.
    agent.cancel();
    agent.prompt("hello").unwrap();
    assert_eq!(agent.turn().1, StopReason::Done);
}

fn permission_answers(start: fn(EventSink) -> Box<dyn Backend>) {
    let mut agent = Agent::new(start);
    let request = agent.ask();
    let unknown = agent.answer(request, "maybe");
    assert_eq!(unknown, Err(BackendError::UnknownOption));
    // Words are only for a question.
    let text = PermissionAnswer::Text("yes".into());
    let answer = Command::AnswerPermission {
        request,
        answer: text,
    };
    assert_eq!(
        agent.backend.submit(answer),
        Err(BackendError::UnknownOption)
    );
    let other = agent.answer(PermissionId(request.0 + 1), "yes");
    assert_eq!(other, Err(BackendError::UnknownRequest));
    agent.answer(request, "yes").unwrap();
    let again = agent.answer(request, "yes");
    assert_eq!(again, Err(BackendError::UnknownRequest));
    let end = agent.wait_for(is_idle);
    let is_text = |e: &AgentEvent| matches!(e, AgentEvent::Text { .. });
    assert!(end.iter().any(is_text), "{end:?}");
    // The next one has another id.
    assert_ne!(agent.ask(), request);
}

fn cancel_with_open_permission(start: fn(EventSink) -> Box<dyn Backend>) {
    let mut agent = Agent::new(start);
    let request = agent.ask();
    agent.cancel();
    let late = agent.answer(request, "yes");
    assert_eq!(late, Err(BackendError::UnknownRequest));
    let end = agent.wait_for(is_idle);
    let Some(AgentEvent::Turn { state, .. }) = end.last() else {
        unreachable!();
    };
    assert_eq!(*state, TurnState::Idle(StopReason::Cancelled));
}

fn shutdown_during_a_turn(start: fn(EventSink) -> Box<dyn Backend>) {
    let mut agent = Agent::new(start);
    agent.prompt("slow").unwrap();
    agent.wait_for(|e| matches!(e, AgentEvent::Text { .. }));
    let rest = agent.shutdown();
    assert_eq!(rest.iter().filter(|e| is_idle(e)).count(), 1, "{rest:?}");
    assert_eq!(closed(&rest), &CloseReason::Stopped);
}

fn crash_during_a_turn(start: fn(EventSink) -> Box<dyn Backend>) {
    let mut agent = Agent::new(start);
    agent.prompt("exit 3").unwrap();
    let rest = Agent::rest(&agent.events);
    let ends: Vec<_> = rest.iter().filter(|e| is_idle(e)).collect();
    let [AgentEvent::Turn { state, .. }] = ends[..] else {
        panic!("one end: {rest:?}");
    };
    assert!(matches!(state, TurnState::Idle(StopReason::Error(_))));
    assert!(matches!(closed(&rest), CloseReason::Failed { .. }));
    assert_eq!(agent.prompt("hello"), Err(BackendError::Closed));
}

fn shutdown_while_nobody_listens(start: fn(EventSink) -> Box<dyn Backend>) {
    // No room: every event waits until it is taken, and nobody does.
    let (sender, events) = mpsc::sync_channel(0);
    let backend = start(Box::new(move |event| drop(sender.send(event))));
    let begin = Instant::now();
    backend.shutdown(Duration::from_secs(3));
    assert!(begin.elapsed() < Duration::from_secs(5));
    closed(&Agent::rest(&events));
}

macro_rules! contract {
    ($($backend:ident: $start:ident: $($test:ident)*;)*) => {
        $(mod $backend {
            $(#[test] fn $test() { super::$test(super::$start); })*
        })*
    };
}

contract! {
    acp_backend: acp:
        a_turn
        one_prompt_at_a_time
        permission_answers
        cancel_with_open_permission
        shutdown_during_a_turn
        crash_during_a_turn
        shutdown_while_nobody_listens;
    script_backend: script:
        a_turn
        one_prompt_at_a_time
        permission_answers
        cancel_with_open_permission
        shutdown_during_a_turn
        crash_during_a_turn
        shutdown_while_nobody_listens;
    // It is part of yach and cannot crash alone. What it needs, the server, can: see
    // tests/harness.rs.
    harness_backend: harness:
        a_turn
        one_prompt_at_a_time
        permission_answers
        cancel_with_open_permission
        shutdown_during_a_turn
        shutdown_while_nobody_listens;
    served_harness: served:
        a_turn
        one_prompt_at_a_time
        permission_answers
        cancel_with_open_permission
        shutdown_during_a_turn
        shutdown_while_nobody_listens;
}
