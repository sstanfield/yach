//! The rules of `Backend` (X2). Every backend gets the same tests, with prompts
//! that make the agent do the same things: hello, ask, slow, exit.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

mod common;

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use yach::backend::acp::AcpBackend;
use yach::backend::script::{SESSION, ScriptBackend, Step};
use yach::backend::{Backend, BackendError, EventSink};
use yach::model::*;

const LIMIT: Duration = Duration::from_secs(20);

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

struct Agent {
    backend: Box<dyn Backend>,
    events: Receiver<AgentEvent>,
    session: SessionId,
}

impl Agent {
    /// With a session.
    fn new(start: fn(EventSink) -> Box<dyn Backend>) -> Self {
        let (sender, events) = mpsc::channel();
        let backend = start(Box::new(move |event| drop(sender.send(event))));
        let mut agent = Self {
            backend,
            events,
            session: SessionId(String::new()),
        };
        let first = agent.next();
        assert!(matches!(first, AgentEvent::Ready { .. }), "{first:?}");
        agent.submit(Command::NewSession { cwd: "/".into() });
        let started = agent.wait_for(|e| matches!(e, AgentEvent::SessionStarted { .. }));
        let Some(AgentEvent::SessionStarted { session }) = started.last() else {
            panic!("no session: {started:?}");
        };
        agent.session = session.clone();
        agent
    }

    fn next(&self) -> AgentEvent {
        self.events.recv_timeout(LIMIT).unwrap()
    }

    /// The events up to the one that matches.
    fn wait_for(&self, matches: fn(&AgentEvent) -> bool) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        loop {
            let event = self.next();
            let found = matches(&event);
            events.push(event);
            if found {
                return events;
            }
        }
    }

    fn submit(&mut self, command: Command) {
        self.backend.submit(command).unwrap();
    }

    fn prompt(&mut self, text: &str) -> Result<(), BackendError> {
        self.backend.submit(Command::Prompt {
            session: self.session.clone(),
            text: text.into(),
        })
    }

    fn cancel(&mut self) {
        let session = self.session.clone();
        self.submit(Command::Cancel { session });
    }

    /// The events of the turn, from Running to Idle, and why it ended.
    fn turn(&self) -> (Vec<AgentEvent>, StopReason) {
        let events = self.wait_for(is_idle);
        assert_eq!(events.iter().filter(|e| is_running(e)).count(), 1);
        let Some(AgentEvent::Turn {
            state: TurnState::Idle(reason),
            ..
        }) = events.last()
        else {
            panic!("no end");
        };
        let reason = reason.clone();
        (events, reason)
    }

    fn ask(&mut self) -> PermissionId {
        self.prompt("ask").unwrap();
        let events = self.wait_for(|e| matches!(e, AgentEvent::Permission { .. }));
        match events.last() {
            Some(AgentEvent::Permission { request, .. }) => *request,
            _ => panic!("no request"),
        }
    }

    fn answer(&mut self, request: PermissionId, option: &str) -> Result<(), BackendError> {
        self.backend.submit(Command::AnswerPermission {
            request,
            answer: PermissionAnswer::Option(option.into()),
        })
    }

    /// Everything until the sink is gone, that is after the last event.
    fn rest(events: &Receiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut rest = Vec::new();
        loop {
            match events.recv_timeout(LIMIT) {
                Ok(event) => rest.push(event),
                Err(mpsc::RecvTimeoutError::Disconnected) => return rest,
                Err(err) => panic!("the backend does not end: {err}, {rest:?}"),
            }
        }
    }

    fn shutdown(self) -> Vec<AgentEvent> {
        self.backend.shutdown(LIMIT);
        Self::rest(&self.events)
    }
}

fn is_idle(event: &AgentEvent) -> bool {
    let AgentEvent::Turn { state, .. } = event else {
        return false;
    };
    matches!(state, TurnState::Idle(_))
}

fn is_running(event: &AgentEvent) -> bool {
    let AgentEvent::Turn { state, .. } = event else {
        return false;
    };
    matches!(state, TurnState::Running)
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

fn a_turn(start: fn(EventSink) -> Box<dyn Backend>) {
    let mut agent = Agent::new(start);
    for _ in 0..2 {
        agent.prompt("hello").unwrap();
        let (events, reason) = agent.turn();
        assert_eq!(reason, StopReason::Done);
        assert!(is_running(&events[0]), "{events:?}");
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
    let other = agent.answer(PermissionId(request.0 + 1), "yes");
    assert_eq!(other, Err(BackendError::UnknownRequest));
    agent.answer(request, "yes").unwrap();
    let again = agent.answer(request, "yes");
    assert_eq!(again, Err(BackendError::UnknownRequest));
    let end = agent.wait_for(is_idle);
    assert!(matches!(end[0], AgentEvent::Text { .. }), "{end:?}");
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
    ($($test:ident)*) => {
        mod acp_backend {
            $(#[test] fn $test() { super::$test(super::acp); })*
        }
        mod script_backend {
            $(#[test] fn $test() { super::$test(super::script); })*
        }
    };
}

contract! {
    a_turn
    one_prompt_at_a_time
    permission_answers
    cancel_with_open_permission
    shutdown_during_a_turn
    crash_during_a_turn
    shutdown_while_nobody_listens
}
