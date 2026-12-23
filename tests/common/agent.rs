//! A backend with a session, to give it prompts and look at its events.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use yach::backend::{Backend, BackendError, EventSink};
use yach::model::*;

pub const LIMIT: Duration = Duration::from_secs(20);

pub struct Agent {
    pub backend: Box<dyn Backend>,
    pub events: Receiver<AgentEvent>,
    pub session: SessionId,
}

impl Agent {
    /// With a session.
    pub fn new(start: impl FnOnce(EventSink) -> Box<dyn Backend>) -> Self {
        Self::in_directory(start, Path::new("/"))
    }

    pub fn in_directory(start: impl FnOnce(EventSink) -> Box<dyn Backend>, cwd: &Path) -> Self {
        let (sender, events) = mpsc::channel();
        let backend = start(Box::new(move |event| drop(sender.send(event))));
        let mut agent = Self {
            backend,
            events,
            session: SessionId(String::new()),
        };
        let first = agent.next();
        assert!(matches!(first, AgentEvent::Ready { .. }), "{first:?}");
        agent.submit(Command::NewSession { cwd: cwd.into() });
        let started = agent.wait_for(|e| matches!(e, AgentEvent::SessionStarted { .. }));
        let Some(AgentEvent::SessionStarted { session }) = started.last() else {
            panic!("no session: {started:?}");
        };
        agent.session = session.clone();
        agent
    }

    pub fn next(&self) -> AgentEvent {
        self.events.recv_timeout(LIMIT).unwrap()
    }

    /// The events up to the one that matches.
    pub fn wait_for(&self, matches: fn(&AgentEvent) -> bool) -> Vec<AgentEvent> {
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

    pub fn submit(&mut self, command: Command) {
        self.backend.submit(command).unwrap();
    }

    pub fn prompt(&mut self, text: &str) -> Result<(), BackendError> {
        self.backend.submit(Command::Prompt {
            session: self.session.clone(),
            text: text.into(),
        })
    }

    pub fn cancel(&mut self) {
        let session = self.session.clone();
        self.submit(Command::Cancel { session });
    }

    /// The events of the turn, from Running to Idle, and why it ended.
    pub fn turn(&self) -> (Vec<AgentEvent>, StopReason) {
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

    pub fn ask(&mut self) -> PermissionId {
        self.prompt("ask").unwrap();
        let events = self.wait_for(|e| matches!(e, AgentEvent::Permission { .. }));
        match events.last() {
            Some(AgentEvent::Permission { request, .. }) => *request,
            _ => panic!("no request"),
        }
    }

    pub fn answer(&mut self, request: PermissionId, option: &str) -> Result<(), BackendError> {
        self.backend.submit(Command::AnswerPermission {
            request,
            answer: PermissionAnswer::Option(option.into()),
        })
    }

    /// Everything until the sink is gone, that is after the last event.
    pub fn rest(events: &Receiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut rest = Vec::new();
        loop {
            match events.recv_timeout(LIMIT) {
                Ok(event) => rest.push(event),
                Err(mpsc::RecvTimeoutError::Disconnected) => return rest,
                Err(err) => panic!("the backend does not end: {err}, {rest:?}"),
            }
        }
    }

    pub fn shutdown(self) -> Vec<AgentEvent> {
        self.backend.shutdown(LIMIT);
        Self::rest(&self.events)
    }
}

pub fn is_idle(event: &AgentEvent) -> bool {
    let AgentEvent::Turn { state, .. } = event else {
        return false;
    };
    matches!(state, TurnState::Idle(_))
}

pub fn is_running(event: &AgentEvent) -> bool {
    let AgentEvent::Turn { state, .. } = event else {
        return false;
    };
    matches!(state, TurnState::Running)
}
