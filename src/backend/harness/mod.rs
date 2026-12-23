//! yach's own agent: a loop around a model with a few tools. The plan is in
//! docs/HARNESS.md.
//!
//! Threads: one for each session, which does all its work, one that delivers the events
//! of all of them, and short ones for a connection or a command. The channel to the
//! deliverer has no limit, so that no work and no [`Backend::submit`] waits for a slow
//! screen. What goes in is slow enough: a model writes little, and tools limit what they
//! show.

mod context;
pub mod model;
mod permission;
mod repair;
mod tools;
mod turn;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

use self::context::Context;
use self::model::Model;
use self::permission::{Mode, Rules};
use self::tools::{Cancel, Place, TICK};
use self::turn::Turns;
use super::{Backend, BackendError, EventSink, Tap};
use crate::model::{
    AgentEvent, AgentInfo, Choice, CloseReason, Command, Fate, Features, PermissionAnswer,
    PermissionId, Request, SessionId, SessionOption, SteerId, StopReason, TurnState, Usage,
};

/// How long files with long output are kept.
const KEEP_OUTPUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long the work may take to stop when nobody said how long.
const DROP_GRACE: Duration = Duration::from_secs(2);

/// What the agent needs to know.
pub struct Settings {
    /// The first one is used until the user takes another. Never empty.
    pub models: Vec<Model>,
    /// For long output. `None` keeps nothing.
    pub outputs: Option<PathBuf>,
    /// Environment variables with keys.
    pub hidden: Vec<String>,
    /// Requests to the model in a turn, while the user is there to go on.
    pub max_steps: u32,
    /// How long to wait for a server that is away.
    pub patience: Duration,
    /// The first pause before another try, the next ones are longer.
    pub pause: Duration,
    pub tap: Option<Tap>,
}

impl Settings {
    pub fn new(models: Vec<Model>) -> Self {
        Self {
            models,
            outputs: None,
            hidden: Vec::new(),
            max_steps: 100,
            patience: Duration::from_secs(60 * 60),
            pause: Duration::from_secs(1),
            tap: None,
        }
    }
}

/// What all sessions share.
struct Common {
    models: Vec<Model>,
    outputs: Option<PathBuf>,
    hidden: Vec<String>,
    max_steps: u32,
    patience: Duration,
    pause: Duration,
    tap: Option<Tap>,
    permissions: AtomicU64,
}

impl Common {
    fn next_permission(&self) -> PermissionId {
        PermissionId(self.permissions.fetch_add(1, Ordering::Relaxed))
    }
}

/// A prompt to work on, and what stops it.
struct Prompt {
    /// Kept from a turn that was cancelled. The model reads them first.
    before: Vec<(SteerId, String)>,
    text: String,
    cancel: Cancel,
}

/// What the user has chosen.
#[derive(Debug, Clone, Copy, Default)]
struct Chosen {
    mode: Mode,
    /// Index of the model.
    model: usize,
}

#[derive(Default)]
struct State {
    is_closed: bool,
    /// From `Prompt` to the end of its turn.
    running: Option<Cancel>,
    prompt: Option<Prompt>,
    steers: Vec<(SteerId, String)>,
    chosen: Chosen,
    /// The open permission request and the ids of its options.
    open: Option<(PermissionId, Vec<String>)>,
    /// The answer to it: an option, or none.
    answer: Option<Option<String>>,
}

/// What `submit` and the thread of a session share. Locked for short work only.
#[derive(Default)]
struct Session {
    state: Mutex<State>,
    changed: Condvar,
}

impl Session {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settings(&self) -> Chosen {
        self.lock().chosen
    }

    /// Wait for a prompt. `None` when the session is closed.
    fn next_prompt(&self) -> Option<Prompt> {
        let mut state = self.lock();
        loop {
            if state.is_closed {
                return None;
            }
            if let Some(prompt) = state.prompt.take() {
                return Some(prompt);
            }
            let next = self.changed.wait(state);
            state = next.unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn take_steers(&self) -> Vec<(SteerId, String)> {
        std::mem::take(&mut self.lock().steers)
    }

    /// The model is done. False if the turn goes on because there are new prompts, else the
    /// next one can come from now on.
    fn end_turn(&self, may_go_on: bool) -> bool {
        let mut state = self.lock();
        if may_go_on && !state.steers.is_empty() && !state.is_closed {
            return false;
        }
        state.running = None;
        state.open = None;
        true
    }

    fn open(&self, request: PermissionId, options: Vec<String>) {
        let mut state = self.lock();
        state.answer = None;
        state.open = Some((request, options));
    }

    /// The option that the user took, `None` if none of them.
    fn wait_for_answer(&self, cancel: &Cancel) -> Option<String> {
        let mut state = self.lock();
        loop {
            if cancel.is_cancelled() || state.is_closed {
                state.open = None;
                return None;
            }
            if let Some(answer) = state.answer.take() {
                return answer;
            }
            let next = self.changed.wait_timeout(state, TICK);
            state = next.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn close(&self) {
        let mut state = self.lock();
        state.is_closed = true;
        if let Some(cancel) = &state.running {
            cancel.cancel();
        }
        self.changed.notify_all();
    }
}

/// yach's own agent.
pub struct HarnessBackend {
    common: Arc<Common>,
    sessions: HashMap<SessionId, Arc<Session>>,
    /// `None` when it is stopped.
    events: Option<Sender<AgentEvent>>,
    /// Every thread of a session holds a copy of the sender, so this ends with the last.
    ended: Receiver<()>,
    alive: Option<Sender<()>>,
}

impl HarnessBackend {
    pub fn start(settings: Settings, mut sink: EventSink) -> Self {
        let (events, to_send) = mpsc::channel();
        let (alive, ended) = mpsc::channel();
        let Settings {
            models,
            outputs,
            hidden,
            max_steps,
            patience,
            pause,
            tap,
        } = settings;
        if let Some(dir) = outputs.clone() {
            thread::spawn(move || remove_old(&dir));
        }
        thread::spawn(move || {
            sink(AgentEvent::Ready {
                agent: AgentInfo {
                    name: "yach".into(),
                    version: Some(env!("CARGO_PKG_VERSION").into()),
                },
                features: Features {
                    load_session: false,
                    list_sessions: false,
                    steer: true,
                },
            });
            // Until every session has ended and the backend is gone.
            for event in to_send {
                sink(event);
            }
            sink(AgentEvent::Closed(CloseReason::Stopped));
        });
        Self {
            common: Arc::new(Common {
                models,
                outputs,
                hidden,
                max_steps,
                patience,
                pause,
                tap,
                permissions: AtomicU64::new(0),
            }),
            sessions: HashMap::new(),
            events: Some(events),
            ended,
            alive: Some(alive),
        }
    }

    fn new_session(&mut self, cwd: PathBuf, events: Sender<AgentEvent>) {
        let id = SessionId(format!(
            "{}-{}",
            std::process::id(),
            self.sessions.len() + 1
        ));
        let session = Arc::new(Session::default());
        self.sessions.insert(id.clone(), Arc::clone(&session));
        let (common, alive) = (Arc::clone(&self.common), self.alive.clone());
        thread::spawn(move || {
            let guard = Guard {
                id: id.clone(),
                session: Arc::clone(&session),
                events: events.clone(),
                _alive: alive,
            };
            // Without links, paths are compared with it.
            let cwd = match cwd
                .canonicalize()
                .and_then(|cwd| fs::read_dir(&cwd).map(|_| cwd))
            {
                Ok(cwd) => cwd,
                Err(err) => {
                    session.close();
                    let _ = events.send(AgentEvent::Failed {
                        request: Request::NewSession,
                        message: format!("cannot work in {}: {err}", cwd.display()),
                    });
                    return;
                }
            };
            let (system, warnings) = context::instructions(&cwd);
            let turns = Turns {
                place: Place {
                    cwd,
                    outputs: common.outputs.clone(),
                    hidden: common.hidden.clone(),
                },
                context: Context::new(system),
                rules: Rules::default(),
                next_message: 0,
                next_tool: 0,
                has_worked: false,
                id: id.clone(),
                session,
                common,
                events,
            };
            turns.send(AgentEvent::SessionStarted {
                session: id.clone(),
            });
            turns.send(options(&turns.common, &id, Chosen::default()));
            turns.send(AgentEvent::Usage {
                session: id,
                usage: Usage {
                    used: None,
                    size: turns.common.models.first().and_then(|model| model.context),
                    cost: None,
                },
            });
            warnings
                .into_iter()
                .for_each(|text| turns.send(AgentEvent::Warning(text)));
            turns.run();
            drop(guard);
        });
    }

    fn stop(&mut self, grace: Duration) {
        self.events = None;
        self.alive = None;
        for session in self.sessions.values() {
            session.close();
        }
        // Nobody sends anything: this waits for the last thread.
        let _ = self.ended.recv_timeout(grace);
    }
}

/// Tells the user when the thread of a session ends with a bug.
struct Guard {
    id: SessionId,
    session: Arc<Session>,
    events: Sender<AgentEvent>,
    _alive: Option<Sender<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        let was_running = self.session.lock().running.take().is_some();
        self.session.close();
        if was_running {
            let why = "a bug in yach ended this session, /new starts another one";
            let _ = self.events.send(AgentEvent::Turn {
                session: self.id.clone(),
                state: TurnState::Idle(StopReason::Error(why.into())),
            });
        }
    }
}

/// The settings of a session, as the user can change them.
fn options(common: &Common, session: &SessionId, chosen: Chosen) -> AgentEvent {
    let names = common.models.iter().map(|model| Choice {
        value: model.name.clone(),
        name: model.name.clone(),
        description: Some(format!("{} at {}", model.id, model.target.authority())),
    });
    let current = common.models.get(chosen.model);
    let model = SessionOption {
        id: "model".into(),
        name: "Model".into(),
        category: Some("model".into()),
        current: current.map(|model| model.name.clone()).unwrap_or_default(),
        choices: names.collect(),
    };
    AgentEvent::Options {
        session: session.clone(),
        options: vec![permission::option(chosen.mode), model],
    }
}

/// Remove output that nobody will read any more. Only our own files are in there.
fn remove_old(dir: &Path) {
    let old = SystemTime::now() - KEEP_OUTPUT;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let is_ours = entry.file_name().to_string_lossy().starts_with("output-");
        let time = entry.metadata().and_then(|data| data.modified());
        if is_ours && time.is_ok_and(|time| time < old) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl Backend for HarnessBackend {
    fn submit(&mut self, command: Command) -> Result<(), BackendError> {
        let events = self.events.clone().ok_or(BackendError::Closed)?;
        let find = |id: &SessionId| self.sessions.get(id).ok_or(BackendError::Closed);
        match command {
            Command::NewSession { cwd } => self.new_session(cwd, events),
            Command::LoadSession { .. } | Command::ListSessions { .. } => {
                return Err(BackendError::Unsupported);
            }
            Command::Prompt { session, text } => {
                let session = find(&session)?;
                let mut state = session.lock();
                if state.is_closed {
                    return Err(BackendError::Closed);
                }
                if state.running.is_some() {
                    return Err(BackendError::Busy);
                }
                let cancel = Cancel::default();
                state.running = Some(cancel.clone());
                let before = std::mem::take(&mut state.steers);
                state.prompt = Some(Prompt {
                    before,
                    text,
                    cancel,
                });
                session.changed.notify_all();
            }
            Command::Steer {
                session: id,
                id: steer,
                text,
            } => {
                let session = find(&id)?;
                let mut state = session.lock();
                // Too late, the turn has just ended. The user interface sends it again.
                if state.running.as_ref().is_none_or(Cancel::is_cancelled) {
                    return Err(BackendError::Unsupported);
                }
                state.steers.push((steer, text));
                // With the lock: the session takes it in after this.
                let _ = events.send(AgentEvent::Steered {
                    session: id,
                    id: steer,
                    fate: Fate::Kept,
                });
            }
            Command::Cancel { session } => {
                let session = find(&session)?;
                let mut state = session.lock();
                if let Some(cancel) = &state.running {
                    cancel.cancel();
                }
                state.open = None;
                session.changed.notify_all();
            }
            Command::AnswerPermission { request, answer } => {
                let is_it =
                    |state: &State| state.open.as_ref().is_some_and(|(id, _)| *id == request);
                let session = self
                    .sessions
                    .values()
                    .find(|session| is_it(&session.lock()));
                let session = session.ok_or(BackendError::UnknownRequest)?;
                let mut state = session.lock();
                let answer = match answer {
                    PermissionAnswer::Option(id) => {
                        let mut options = state.open.iter().flat_map(|(_, options)| options);
                        if !options.any(|option| *option == id) {
                            return Err(BackendError::UnknownOption);
                        }
                        Some(id)
                    }
                    PermissionAnswer::Cancelled => None,
                };
                state.open = None;
                state.answer = Some(answer);
                session.changed.notify_all();
            }
            Command::SetOption {
                session: id,
                option,
                value,
            } => {
                let session = find(&id)?;
                let mut state = session.lock();
                match option.as_str() {
                    "mode" => {
                        state.chosen.mode =
                            Mode::from_value(&value).ok_or(BackendError::UnknownOption)?;
                    }
                    "model" => {
                        let mut models = self.common.models.iter();
                        let model = models.position(|model| model.name == value);
                        state.chosen.model = model.ok_or(BackendError::UnknownOption)?;
                    }
                    _ => return Err(BackendError::UnknownOption),
                }
                let _ = events.send(options(&self.common, &id, state.chosen));
            }
        }
        Ok(())
    }

    fn shutdown(mut self: Box<Self>, grace: Duration) {
        self.stop(grace);
    }
}

impl Drop for HarnessBackend {
    /// Also after a panic no command stays behind.
    fn drop(&mut self) {
        self.stop(DROP_GRACE);
    }
}
