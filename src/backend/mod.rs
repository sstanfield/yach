//! What every kind of agent looks like to the rest of yach.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::model::{AgentEvent, Command};

pub mod acp;
pub mod harness;
pub mod script;

/// Where a backend sends its events. It may block when the receiver is slow, a
/// backend must not call it from [`Backend::submit`].
pub type EventSink = Box<dyn FnMut(AgentEvent) + Send>;

/// Which way a message went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    ToAgent,
    FromAgent,
}

/// Sees every message, for a protocol log. Called from the threads that read and
/// write.
pub type Tap = Arc<dyn Fn(Way, &[u8]) + Send + Sync>;

/// An agent. It gets an [`EventSink`] when it is made and keeps these rules, that
/// `tests/contract.rs` checks for every backend:
///
/// - `Ready` is the first event, unless the agent does not get that far. `Closed`
///   is the last one and always comes, once.
/// - Every accepted `Prompt` leads to one `Turn` with `Idle`.
/// - Anything unexpected from the agent becomes a `Warning` or `Log`.
pub trait Backend: Send {
    /// Take a command. Never blocks and never waits for the agent.
    fn submit(&mut self, command: Command) -> Result<(), BackendError>;

    /// Stop the agent and all its processes. It has about `grace` to end by
    /// itself. Works while nobody receives events.
    fn shutdown(self: Box<Self>, grace: Duration);
}

/// Why a command was not accepted. Nothing happens then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// `Ready` has not come yet.
    NotReady,
    /// The session is working on a prompt.
    Busy,
    /// The agent does not do this.
    Unsupported,
    /// No such permission request, or it was answered or cancelled.
    UnknownRequest,
    /// The answer is not one of the offered options.
    UnknownOption,
    /// The agent is gone, or takes no more input.
    Closed,
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotReady => "the agent is still starting, try again in a moment",
            Self::Busy => "the agent is working, wait or cancel first",
            Self::Unsupported => "this agent does not support that",
            Self::UnknownRequest => "this permission request is no longer open",
            Self::UnknownOption => "the agent did not offer this option",
            Self::Closed => "the agent is not running, restart it to go on",
        })
    }
}

impl std::error::Error for BackendError {}
