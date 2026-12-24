//! An agent that plays a script, for tests and for work on the user interface.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::{Backend, BackendError, EventSink};
use crate::model::{
    AgentEvent, AgentInfo, CloseReason, Command, Features, PermissionAnswer, PermissionAsk,
    PermissionId, SessionId, StopReason, TurnState,
};

/// The id of the only session of a script.
pub const SESSION: &str = "script";

/// One thing that happens in a turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Send this event. Its session should be [`SESSION`].
    Event(AgentEvent),
    Pause(Duration),
    /// Ask and wait for the answer.
    Ask(PermissionAsk),
    /// End as an agent that crashed.
    Crash,
}

/// Gives the steps for a prompt.
pub type Script = Box<dyn FnMut(&str) -> Vec<Step> + Send>;

#[derive(Default)]
struct State {
    ready: bool,
    running: bool,
    closed: bool,
    next_permission: u64,
    open: Option<(PermissionId, Vec<String>)>,
    /// That one is a question, which takes any text.
    is_question: bool,
}

/// An agent that plays a [`Script`].
pub struct ScriptBackend {
    state: Arc<Mutex<State>>,
    /// The thread stops when this is dropped.
    commands: Sender<Command>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ScriptBackend {
    pub fn start(script: Script, sink: EventSink) -> Self {
        let (commands, receiver) = mpsc::channel();
        let state = Arc::new(Mutex::new(State::default()));
        let player = Player {
            state: Arc::clone(&state),
            commands: receiver,
            script,
            sink,
        };
        thread::spawn(move || player.run());
        Self { state, commands }
    }
}

impl Backend for ScriptBackend {
    fn submit(&mut self, command: Command) -> Result<(), BackendError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(BackendError::Closed);
        }
        if !state.ready {
            return Err(BackendError::NotReady);
        }
        match &command {
            Command::Prompt { .. } if state.running => return Err(BackendError::Busy),
            Command::Prompt { .. } => state.running = true,
            Command::Cancel { .. } => state.open = None,
            Command::AnswerPermission { request, answer } => {
                let open = state.open.as_ref().filter(|(id, _)| id == request);
                let (_, options) = open.ok_or(BackendError::UnknownRequest)?;
                let is_known = match answer {
                    PermissionAnswer::Option(id) => options.contains(id),
                    PermissionAnswer::Text(_) => state.is_question,
                    PermissionAnswer::Cancelled => true,
                };
                if !is_known {
                    return Err(BackendError::UnknownOption);
                }
                state.open = None;
            }
            Command::NewSession { .. } => {}
            Command::LoadSession { .. }
            | Command::ListSessions { .. }
            | Command::Steer { .. }
            | Command::Run { .. }
            | Command::OpenSide { .. }
            | Command::CloseSide { .. }
            | Command::SetOption { .. } => return Err(BackendError::Unsupported),
        }
        self.commands
            .send(command)
            .map_err(|_| BackendError::Closed)
    }

    fn shutdown(self: Box<Self>, _grace: Duration) {
        lock(&self.state).closed = true;
    }
}

/// How a turn ended.
enum End {
    Turn(StopReason),
    Stopped,
    Crashed,
}

struct Player {
    state: Arc<Mutex<State>>,
    commands: Receiver<Command>,
    script: Script,
    sink: EventSink,
}

impl Player {
    fn run(mut self) {
        lock(&self.state).ready = true;
        (self.sink)(AgentEvent::Ready {
            agent: AgentInfo {
                name: "script".into(),
                version: None,
            },
            features: Features::default(),
        });
        let mut reason = CloseReason::Stopped;
        while let Ok(command) = self.commands.recv() {
            match command {
                Command::NewSession { .. } => (self.sink)(AgentEvent::SessionStarted {
                    session: SessionId(SESSION.into()),
                }),
                Command::Prompt { session, text } => {
                    self.turn(&session, TurnState::Running);
                    let steps = (self.script)(&text);
                    let end = self.play(&session, steps);
                    let stop = match &end {
                        End::Turn(stop) => stop.clone(),
                        _ => StopReason::Error("the agent stopped".into()),
                    };
                    {
                        let mut state = lock(&self.state);
                        state.running = false;
                        state.open = None;
                        state.closed |= !matches!(end, End::Turn(_));
                    }
                    self.turn(&session, TurnState::Idle(stop));
                    match end {
                        End::Turn(_) => {}
                        End::Stopped => break,
                        End::Crashed => {
                            reason = CloseReason::Failed {
                                message: "the script says crash".into(),
                                stderr: Vec::new(),
                            };
                            break;
                        }
                    }
                }
                // Too late, the turn is over.
                _ => {}
            }
        }
        lock(&self.state).closed = true;
        (self.sink)(AgentEvent::Closed(reason));
    }

    fn turn(&mut self, session: &SessionId, state: TurnState) {
        (self.sink)(AgentEvent::Turn {
            session: session.clone(),
            state,
        });
    }

    fn play(&mut self, session: &SessionId, steps: Vec<Step>) -> End {
        for step in steps {
            let wait = match step {
                Step::Event(event) => {
                    (self.sink)(event);
                    Some(Duration::ZERO)
                }
                Step::Pause(time) => Some(time),
                Step::Ask(ask) => {
                    let request = {
                        let mut state = lock(&self.state);
                        let request = PermissionId(state.next_permission);
                        state.next_permission += 1;
                        let options = ask.options.iter().map(|o| o.id.clone()).collect();
                        state.open = Some((request, options));
                        state.is_question = ask.question.is_some();
                        request
                    };
                    (self.sink)(AgentEvent::Permission {
                        session: session.clone(),
                        request,
                        ask: ask.into(),
                    });
                    None
                }
                Step::Crash => return End::Crashed,
            };
            if let Some(end) = self.wait(wait) {
                return end;
            }
        }
        End::Turn(StopReason::Done)
    }

    /// Wait for a time, or for an answer. Returns the end of the turn if that
    /// comes first.
    fn wait(&self, time: Option<Duration>) -> Option<End> {
        let deadline = time.map(|time| Instant::now() + time);
        loop {
            let command = match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    self.commands.recv_timeout(left)
                }
                None => self.commands.recv().map_err(RecvTimeoutError::from),
            };
            match command {
                Ok(Command::Cancel { .. }) => return Some(End::Turn(StopReason::Cancelled)),
                Ok(Command::AnswerPermission { .. }) if deadline.is_none() => return None,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => return Some(End::Stopped),
            }
        }
    }
}
