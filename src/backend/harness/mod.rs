//! yach's own agent: a loop around a model with a few tools. The plan is in
//! docs/HARNESS.md.
//!
//! Threads: one for each session, which does all its work, one that delivers the events
//! of all of them, and short ones for a connection or a command. The channel to the
//! deliverer has no limit, so that no work and no [`Backend::submit`] waits for a slow
//! screen. What goes in is slow enough: a model writes little, and tools limit what they
//! show.

mod agent;
mod client;
mod compact;
mod context;
mod copy;
mod image;
pub mod mcp;
pub mod model;
pub mod models;
mod permission;
mod places;
mod repair;
mod rewind;
pub mod sandbox;
mod session;
mod skills;
mod tools;
mod turn;
mod writer;

use std::collections::{HashMap, HashSet};
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use self::context::Context;
use self::mcp::Servers;
use self::model::Model;
use self::models::Models;
pub use self::permission::Mode;
use self::permission::Rules;
use self::sandbox::Sandbox;
use self::session::{Entry, Journal, Loaded};
pub use self::tools::Entry as ToolEntry;
pub use self::tools::agent::{Entry as HelperEntry, Pick};
use self::tools::work::Work;
use self::tools::{Cancel, Jobs, Place, Seen, TICK, Tools};
use self::turn::Turns;
use super::{Backend, BackendError, EventSink, Tap};
use crate::model::{
    AgentCommand, AgentEvent, AgentInfo, CloseReason, Command, Fate, Features, PermissionAnswer,
    PermissionAsk, PermissionId, Request, SessionId, SessionSummary, SteerId, StopReason, ToolId,
    TurnState,
};

/// How long files with long output are kept.
const KEEP_OUTPUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long the work may take to stop when nobody said how long.
const DROP_GRACE: Duration = Duration::from_secs(2);

/// What a project brings that runs something, and what the user should know about it.
#[derive(Default)]
pub struct Brought {
    pub tools: Vec<ToolEntry>,
    pub servers: Vec<mcp::Entry>,
    pub warnings: Vec<String>,
}

pub type FindBrought = Box<dyn Fn(&Path) -> Brought + Send + Sync>;

/// What a mode works with, if it is not the main model.
#[derive(Debug, Clone, Default)]
pub struct ModeModel {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Of [`Mode::Plan`]: the mode that builds what was planned.
    pub then: Option<Mode>,
}

/// What the agent needs to know.
pub struct Settings {
    /// The first one is used until the user takes another. Never empty.
    pub models: Vec<Model>,
    /// For the user, at the start.
    pub warnings: Vec<String>,
    /// What a session starts with, and how much the model thinks then.
    pub mode: Mode,
    pub effort: Option<String>,
    /// For long output. `None` keeps nothing.
    pub outputs: Option<PathBuf>,
    /// For copies of the project, in which helpers write. Without it none does.
    pub copies: Option<PathBuf>,
    /// For the files of sessions. `None` keeps nothing.
    pub sessions: Option<PathBuf>,
    /// After this time without a change they are deleted. `None` keeps them.
    pub keep_sessions: Option<Duration>,
    /// Where to make the directory for temporary files of the model.
    pub temp: PathBuf,
    /// Environment variables with keys.
    pub hidden: Vec<String>,
    /// Directories that may be read without a question, and those to work in as in the
    /// project. `~` is known.
    pub read: Vec<String>,
    pub write: Vec<String>,
    /// What limits commands. Off if nobody says something else.
    pub sandbox: sandbox::Setting,
    /// Programs of the user that can be the sandbox.
    pub sandboxes: Vec<sandbox::Own>,
    /// Whether a session starts with the tool `shell`.
    pub shell: bool,
    /// Directories with skills, besides those of the project.
    pub skills: Vec<PathBuf>,
    /// A file with instructions of the user for all projects.
    pub instructions: Option<PathBuf>,
    /// Commands that are tools too.
    pub tools: Vec<ToolEntry>,
    /// Programs that bring tools.
    pub servers: Vec<mcp::Entry>,
    /// Finds those of a project. Only for one that the user trusts.
    pub find_brought: Option<FindBrought>,
    /// Requests to the model in a turn, while the user is there to go on.
    pub max_steps: u32,
    /// The same for the mode `auto`, and how long a turn may take. `None` is no limit.
    pub auto_steps: Option<u32>,
    pub auto_time: Option<Duration>,
    /// Helpers with a model of their own, besides the one with the model of the session.
    pub helpers: Vec<HelperEntry>,
    /// Requests of a helper for one task.
    pub helper_steps: usize,
    pub modes: Vec<(Mode, ModeModel)>,
    /// The user does not want to be asked before a plan is built.
    pub hands_over: bool,
    /// How long to wait for a server that is away.
    pub patience: Duration,
    /// The first pause before another try, the next ones are longer.
    pub pause: Duration,
    /// How long a question waits in the mode `auto`. Then it counts as a no.
    pub answer_time: Duration,
    pub tap: Option<Tap>,
}

/// Only for one that never ends: one in a circle is found much earlier.
const HELPER_STEPS: usize = 200;

impl Settings {
    pub fn new(models: Vec<Model>) -> Self {
        Self {
            models,
            warnings: Vec::new(),
            mode: Mode::default(),
            effort: None,
            outputs: None,
            copies: None,
            sessions: None,
            keep_sessions: None,
            temp: std::env::temp_dir(),
            hidden: Vec::new(),
            read: Vec::new(),
            write: Vec::new(),
            sandbox: sandbox::Setting::Off,
            sandboxes: Vec::new(),
            shell: true,
            skills: Vec::new(),
            instructions: None,
            tools: Vec::new(),
            servers: Vec::new(),
            find_brought: None,
            max_steps: 100,
            auto_steps: None,
            auto_time: None,
            helpers: Vec::new(),
            helper_steps: HELPER_STEPS,
            modes: Vec::new(),
            hands_over: false,
            patience: Duration::from_secs(60 * 60),
            pause: Duration::from_secs(1),
            answer_time: Duration::from_secs(10 * 60),
            tap: None,
        }
    }
}

/// What all sessions share.
struct Common {
    models: Models,
    /// Names of models that have no encrypted thoughts.
    plain: Mutex<HashSet<String>>,
    mode: Mode,
    effort: Option<String>,
    outputs: Option<PathBuf>,
    copies: Option<PathBuf>,
    journals: Option<PathBuf>,
    /// How long they are kept, until somebody has taken care of that.
    keep_sessions: Mutex<Option<Duration>>,
    temp: Option<PathBuf>,
    hidden: Vec<String>,
    read: Vec<String>,
    write: Vec<String>,
    sandbox: Arc<Sandbox>,
    shell: bool,
    user: context::User,
    tools: Vec<ToolEntry>,
    server_entries: Vec<mcp::Entry>,
    servers: Arc<Servers>,
    find_brought: Option<FindBrought>,
    max_steps: u32,
    auto_steps: Option<u32>,
    auto_time: Option<Duration>,
    helpers: Vec<HelperEntry>,
    helper_steps: usize,
    modes: Vec<(Mode, ModeModel)>,
    hands_over: bool,
    patience: Duration,
    pause: Duration,
    answer_time: Duration,
    tap: Option<Tap>,
}

impl Common {
    /// The mode that builds what was planned, if there is one.
    fn builds(&self) -> Option<Mode> {
        let plan = self.modes.iter().find(|(mode, _)| *mode == Mode::Plan);
        plan.and_then(|(_, own)| own.then)
    }
}

/// A prompt to work on, and what stops it.
struct Prompt {
    /// Kept from a turn that was cancelled. The model reads them first.
    before: Vec<(SteerId, String)>,
    text: String,
    /// It is a command of the user, not a prompt for the model.
    is_run: bool,
    cancel: Cancel,
}

/// What the user has chosen.
#[derive(Debug, Clone, Default)]
struct Chosen {
    mode: Mode,
    sandbox: sandbox::State,
    /// Index of the model.
    model: usize,
    /// Used if the model has it, `None` is the default.
    effort: Option<String>,
    /// Model and effort for the modes that have none of their own, while in one that has.
    main: Option<(usize, Option<String>)>,
}

impl Chosen {
    /// Change the mode, and to its model.
    fn enter(&mut self, mode: Mode, common: &Common) {
        self.mode = mode;
        if let Some((model, effort)) = self.main.take() {
            (self.model, self.effort) = (model, effort);
        }
        let Some((_, own)) = common.modes.iter().find(|(one, _)| *one == mode) else {
            return;
        };
        self.main = Some((self.model, self.effort.clone()));
        let model = own.model.as_ref().and_then(|name| common.models.find(name));
        self.model = model.unwrap_or(self.model);
        self.effort = own.effort.clone().or_else(|| self.effort.take());
    }
}

#[derive(Default)]
struct State {
    is_closed: bool,
    /// From `Prompt` to the end of its turn.
    running: Option<Cancel>,
    prompt: Option<Prompt>,
    steers: Vec<(SteerId, String)>,
    chosen: Chosen,
    /// The main model has one at most, and each helper.
    open: Vec<Open>,
    /// A question got no answer in time, and the user has done nothing since.
    is_away: bool,
    /// As of its last step.
    basis: Option<Arc<Basis>>,
    /// Those at work, by the tools that show them. The user can stop one.
    helpers: Vec<(ToolId, Arc<Work>)>,
}

/// What a session knows and may do at one moment, for a conversation on the side.
struct Basis {
    context: Context,
    place: Place,
    rules: Rules,
    tools: Tools,
    has_worked: bool,
}

/// A question that waits for its answer.
struct Open {
    request: PermissionId,
    /// The ids of its options.
    options: Vec<String>,
    /// The user may write something else.
    takes_text: bool,
    answer: Option<PermissionAnswer>,
}

/// How a question ended.
enum Answered {
    By(PermissionAnswer),
    /// There was no answer in time.
    Nobody,
}

/// What `submit` and the thread of a session share. Locked for short work only.
#[derive(Default)]
struct Session {
    state: Mutex<State>,
    changed: Condvar,
    /// Held while the changes of a helper come into the project: one after another.
    merging: Mutex<()>,
}

impl Session {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settings(&self) -> Chosen {
        self.lock().chosen.clone()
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

    fn has_steers(&self) -> bool {
        !self.lock().steers.is_empty()
    }

    /// The model is done. False if the turn goes on because there are new prompts, else the
    /// next one can come from now on.
    fn end_turn(&self, may_go_on: bool) -> bool {
        let mut state = self.lock();
        if may_go_on && !state.steers.is_empty() && !state.is_closed {
            return false;
        }
        state.running = None;
        state.open.clear();
        true
    }

    fn add_helper(&self, tool: &ToolId, work: &Arc<Work>) {
        let mut state = self.lock();
        state.helpers.retain(|(_, work)| !work.has_ended());
        state.helpers.push((tool.clone(), Arc::clone(work)));
    }

    /// Show a question and wait for its answer.
    fn ask(&self, client: &client::Client, ask: PermissionAsk, cancel: &Cancel) -> Answered {
        let request = PermissionId::new_one();
        self.open(Open {
            request,
            options: ask.options.iter().map(|option| option.id.clone()).collect(),
            takes_text: ask.question.is_some(),
            answer: None,
        });
        client.send(AgentEvent::Permission {
            session: client.id.clone(),
            request,
            ask: Box::new(ask),
        });
        self.wait_for_answer(request, cancel, client.common.answer_time)
    }

    fn open(&self, open: Open) {
        self.lock().open.push(open);
    }

    /// Only `auto` has a limit for it: in the other modes the user is there.
    fn wait_for_answer(&self, request: PermissionId, cancel: &Cancel, limit: Duration) -> Answered {
        let mut start = Instant::now();
        let mut state = self.lock();
        loop {
            let at = state.open.iter().position(|open| open.request == request);
            if state.chosen.mode != Mode::Auto {
                // Who changes to it with a question open is there.
                start = Instant::now();
            }
            let Some(at) = at else {
                return Answered::By(PermissionAnswer::Cancelled);
            };
            if cancel.is_cancelled() || state.is_closed {
                state.open.remove(at);
                return Answered::By(PermissionAnswer::Cancelled);
            }
            if state.open[at].answer.is_some() {
                let answer = state.open.remove(at).answer;
                return Answered::By(answer.unwrap_or(PermissionAnswer::Cancelled));
            }
            if start.elapsed() >= limit {
                state.open.remove(at);
                state.is_away = true;
                return Answered::Nobody;
            }
            let next = self.changed.wait_timeout(state, TICK);
            state = next.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Then another question would only take time. Not in the other modes: who chose one of
    /// them wants to be asked.
    fn is_nobody_there(&self) -> bool {
        let state = self.lock();
        state.is_away && state.chosen.mode == Mode::Auto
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
            mode,
            effort,
            outputs,
            copies,
            sessions: journals,
            keep_sessions,
            temp,
            hidden,
            read,
            write,
            sandbox,
            sandboxes,
            shell,
            skills,
            instructions,
            tools,
            servers,
            find_brought,
            max_steps,
            auto_steps,
            auto_time,
            helpers,
            helper_steps,
            modes,
            hands_over,
            patience,
            pause,
            answer_time,
            tap,
            warnings,
        } = settings;
        // This is not a screen: the thread below delivers them, after `Ready`.
        for text in warnings {
            let _ = events.send(AgentEvent::Warning(text));
        }
        let keeps_sessions = journals.is_some();
        let temp = match own_directory(&temp) {
            Ok(dir) => Some(dir),
            Err(err) => {
                let text = format!(
                    "the agent has no directory for temporary files, cannot make one in {}: {err}",
                    temp.display()
                );
                let _ = events.send(AgentEvent::Warning(text));
                None
            }
        };
        if let Some(dir) = outputs.clone() {
            thread::spawn(move || remove_old(&dir));
        }
        if let Some(dir) = copies.clone() {
            let (outputs, events) = (outputs.clone(), events.clone());
            // Of a yach that crashed.
            thread::spawn(move || {
                for text in copy::clean_up(&dir, outputs.as_deref()) {
                    let _ = events.send(AgentEvent::Warning(text));
                }
            });
        }
        thread::spawn(move || {
            sink(AgentEvent::Ready {
                agent: AgentInfo {
                    name: "yach".into(),
                    version: Some(env!("CARGO_PKG_VERSION").into()),
                },
                features: Features {
                    load_session: keeps_sessions,
                    list_sessions: keeps_sessions,
                    delete_sessions: keeps_sessions,
                    steer: true,
                    stop_helper: true,
                    side: true,
                    all_tokens: true,
                    run: true,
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
                models: Models::new(models),
                plain: Mutex::default(),
                mode,
                effort,
                outputs,
                copies,
                journals,
                keep_sessions: Mutex::new(keep_sessions),
                temp,
                hidden,
                read,
                write,
                sandbox: Arc::new(Sandbox::new(sandbox, sandboxes)),
                shell,
                user: context::User {
                    skills,
                    file: instructions,
                },
                tools,
                server_entries: servers,
                servers: Arc::new(Servers::new()),
                find_brought,
                max_steps,
                auto_steps,
                auto_time,
                helpers,
                helper_steps,
                modes,
                hands_over,
                patience,
                pause,
                answer_time,
                tap,
            }),
            sessions: HashMap::new(),
            events: Some(events),
            ended,
            alive: Some(alive),
        }
    }

    /// Start a session, or go on with an old one.
    fn open(&mut self, old: Option<SessionId>, cwd: PathBuf, events: Sender<AgentEvent>) {
        let request = match old {
            Some(_) => Request::LoadSession,
            None => Request::NewSession,
        };
        let is_old = old.is_some();
        let id = old.unwrap_or_else(session::new_id);
        let session = Arc::new(Session::default());
        if let Some(open) = self.sessions.insert(id.clone(), Arc::clone(&session)) {
            // We have it ourselves. Its thread leaves the file, and the new one waits.
            open.close();
        }
        let (common, alive) = (Arc::clone(&self.common), self.alive.clone());
        thread::spawn(move || {
            let guard = Guard {
                id: id.clone(),
                session: Arc::clone(&session),
                events: events.clone(),
                _alive: alive,
            };
            let failed = |message| {
                session.close();
                let _ = events.send(AgentEvent::Failed { request, message });
            };
            // Without links, paths are compared with it.
            let cwd = match cwd
                .canonicalize()
                .and_then(|cwd| fs::read_dir(&cwd).map(|_| cwd))
            {
                Ok(cwd) => cwd,
                Err(err) => return failed(format!("cannot work in {}: {err}", cwd.display())),
            };
            let mut warnings = Vec::new();
            let journal = match (&common.journals, is_old) {
                (Some(dir), true) => {
                    let is_over = || session.lock().is_closed;
                    load(dir, &id, (&cwd, &mut warnings), is_over)
                }
                (dir, _) => Ok(Loaded {
                    journal: Journal::new(dir.clone(), id.clone(), cwd.clone()),
                    entries: Vec::new(),
                }),
            };
            let Loaded { journal, entries } = match journal {
                Ok(loaded) => loaded,
                Err(why) => return failed(why),
            };
            // With the model that it had, if there is one of that name.
            let last = entries.iter().rev().find_map(|entry| match entry {
                Entry::Answer { model, .. } => Some(model),
                _ => None,
            });
            // Not with one that it had only for a mode.
            let is_of_mode = |name: &&String| {
                let mut modes = common.modes.iter();
                modes.any(|(_, own)| own.model.as_ref() == Some(*name))
            };
            let last = last.filter(|name| !is_of_mode(name));
            let model = last.and_then(|name| common.models.find(name)).unwrap_or(0);
            let (sandbox, warning) = common.sandbox.start();
            warnings.extend(warning);
            let mut chosen = Chosen {
                sandbox,
                model,
                effort: common.effort.clone(),
                ..Chosen::default()
            };
            chosen.enter(common.mode, &common);
            session.lock().chosen = chosen.clone();
            let model = common.models.get(chosen.model);
            let keep_thoughts = model.as_ref().is_none_or(|m| m.thoughts);
            // A mode can have an effort of its own.
            let effort = chosen.effort.as_ref();
            let effort = effort.filter(|effort| common.effort.as_ref() == Some(*effort));
            if let (Some(model), Some(effort)) = (&model, effort) {
                warnings.extend(models::known_effort(model, effort).err());
            }
            let is_home = places::has_home(&cwd);
            if is_home {
                warnings.push(format!(
                    "{} has your home directory, so it is no project: every file needs a yes, and \
                     commands in the sandbox cannot change it",
                    cwd.display()
                ));
            }
            let (others, readable) = open_directories(&common, &cwd, &mut warnings);
            let (commands, servers) = brought(&common, &cwd, &mut warnings);
            let mut tools = Tools::new(common.shell, &common.helpers, &commands);
            if common.builds().is_some() {
                tools.can_hand_over();
            }
            let place = Place {
                cwd,
                is_copy: false,
                is_home,
                configured: others.clone(),
                others,
                readable,
                outputs: common.outputs.clone(),
                copies: common.copies.clone(),
                temp: common.temp.clone(),
                hidden: common.hidden.clone(),
                model: String::new(),
                sandbox: Arc::clone(&common.sandbox),
                sandboxed: chosen.sandbox,
                seen: Seen::default(),
                jobs: Jobs::default(),
                sees: None,
                room: usize::MAX,
                is_shared: false,
            };
            let (system, more) = context::instructions(&place, &common.user, journal.day());
            warnings.extend(more);
            let mut turns = Turns {
                place,
                context: Context::new(system, tools.declared()),
                journal,
                rules: Rules::default(),
                next_tool: 0,
                told_to_plan: false,
                has_title: false,
                skipped: HashSet::new(),
                refused: None,
                plan: Vec::new(),
                has_planned: false,
                agreed: None,
                handed: None,
                is_building: false,
                until: None,
                tools,
                knows_shell: true,
                starting: Vec::new(),
                servers: Vec::new(),
                pending: Vec::new(),
                history: rewind::History::default(),
                marked: None,
                is_side: false,
                id: id.clone(),
                session: Arc::clone(&session),
                client: client::Client {
                    id: id.clone(),
                    common: Arc::clone(&common),
                    events: events.clone(),
                    next_message: 0,
                    has_worked: false,
                    aside: None,
                    is_helper: false,
                    work: None,
                    partial: None,
                    has_shown: false,
                    status: None,
                },
                helpers: agent::Helpers::default(),
                common,
            };
            // Meanwhile the user can write. The first request waits for them.
            turns.start_servers(servers);
            warnings.extend(turns.replay(entries, keep_thoughts));
            turns.publish();
            turns.send(AgentEvent::SessionStarted {
                session: id.clone(),
            });
            turns.common.remove_old_sessions(&events);
            turns.send(options(&turns.common, &id, &chosen));
            turns.send(AgentEvent::Commands {
                session: id.clone(),
                commands: vec![
                    AgentCommand {
                        name: PROJECT.into(),
                        description: "list, add or remove directories to work in".into(),
                        hint: Some("[add|remove DIR]".into()),
                    },
                    AgentCommand {
                        name: COMPACT.into(),
                        description: "replace the older conversation with a summary".into(),
                        hint: Some("[what matters most]".into()),
                    },
                    AgentCommand {
                        name: MARK.into(),
                        description: "remember this place in the conversation, or an earlier one"
                            .into(),
                        hint: Some("[NAME] [-2]".into()),
                    },
                    AgentCommand {
                        name: FORGET.into(),
                        description: "take the last prompt out of the context, or all since a \
                                      mark; files stay as they are"
                            .into(),
                        hint: Some("[NAME or -2] [: WHAT MATTERS]".into()),
                    },
                    AgentCommand {
                        name: REWIND.into(),
                        description: "go back in the conversation, to a mark or one of your \
                                      prompts; files stay as they are"
                            .into(),
                        hint: Some("[NAME or -2]".into()),
                    },
                    AgentCommand {
                        name: ONCE.into(),
                        description: "do this, and take it out of the context when it is done"
                            .into(),
                        hint: Some("PROMPT".into()),
                    },
                    AgentCommand {
                        name: BACK.into(),
                        description:
                            "undo the last /forget, /once or /rewind; again: forward once more"
                                .into(),
                        hint: None,
                    },
                    AgentCommand {
                        name: SHELL.into(),
                        description: "whether the model can run commands".into(),
                        hint: Some("[on|off]".into()),
                    },
                    AgentCommand {
                        name: JOBS.into(),
                        description: "list or stop commands in the background".into(),
                        hint: Some("[stop NUMBER]".into()),
                    },
                    AgentCommand {
                        name: MCP.into(),
                        description: "the MCP servers and their tools".into(),
                        hint: None,
                    },
                    AgentCommand {
                        name: SKILLS.into(),
                        description: "the skills, and where they come from".into(),
                        hint: None,
                    },
                    AgentCommand {
                        name: SKILL.into(),
                        description: "work as this skill says".into(),
                        hint: Some("NAME [what to do]".into()),
                    },
                    AgentCommand {
                        name: VERSION.into(),
                        description: "show which yach this is, and how it was built".into(),
                        hint: None,
                    },
                ],
            });
            warnings
                .into_iter()
                .for_each(|text| turns.send(AgentEvent::Warning(text)));
            ask_servers(&turns.common, &id, &session, &events);
            turns.run();
            drop(guard);
        });
    }

    /// Start a conversation on the side of a session, also while that works.
    fn open_side(
        &mut self,
        main: &SessionId,
        id: SessionId,
        events: Sender<AgentEvent>,
    ) -> Result<(), BackendError> {
        let main = self.sessions.get(main).ok_or(BackendError::Closed)?;
        let state = main.lock();
        let basis = state.basis.clone().ok_or(BackendError::NotReady)?;
        let session = Arc::new(Session::default());
        session.lock().chosen = Chosen {
            // It decides what needs no question, and the rest is refused.
            mode: Mode::Ask,
            ..state.chosen.clone()
        };
        drop(state);
        self.sessions.insert(id.clone(), Arc::clone(&session));
        let (common, alive) = (Arc::clone(&self.common), self.alive.clone());
        thread::spawn(move || {
            let guard = Guard {
                id: id.clone(),
                session: Arc::clone(&session),
                events: events.clone(),
                _alive: alive,
            };
            let mut context = basis.context.fork();
            context.add(&Entry::Note(turn::ASIDE.into()), true);
            let turns = Turns {
                journal: Journal::new(None, id.clone(), basis.place.cwd.clone()),
                place: basis.place.apart(),
                context,
                rules: basis.rules.clone(),
                next_tool: 0,
                told_to_plan: false,
                has_title: false,
                skipped: HashSet::new(),
                refused: None,
                plan: Vec::new(),
                has_planned: false,
                agreed: None,
                handed: None,
                is_building: false,
                until: None,
                knows_shell: basis.tools.has_shell,
                tools: basis.tools.clone(),
                starting: Vec::new(),
                servers: Vec::new(),
                pending: Vec::new(),
                history: rewind::History::default(),
                marked: None,
                is_side: true,
                client: client::Client {
                    id: id.clone(),
                    common: Arc::clone(&common),
                    events,
                    next_message: 0,
                    has_worked: basis.has_worked,
                    aside: None,
                    is_helper: false,
                    work: None,
                    partial: None,
                    has_shown: false,
                    status: None,
                },
                id,
                session,
                helpers: agent::Helpers::default(),
                common,
            };
            drop(basis);
            turns.run();
            drop(guard);
        });
        Ok(())
    }

    fn stop(&mut self, grace: Duration) {
        if self.events.is_none() {
            // `shutdown` has done it, and `drop` follows.
            return;
        }
        self.events = None;
        self.alive = None;
        for session in self.sessions.values() {
            session.close();
        }
        // Nobody sends anything: this waits for the last thread.
        let start = Instant::now();
        let _ = self.ended.recv_timeout(grace);
        let left = grace.saturating_sub(start.elapsed());
        self.common
            .servers
            .stop(left.min(Duration::from_millis(500)));
        // Only if it is empty: the user may want what is in there. The system clears it.
        if let Some(dir) = &self.common.temp {
            let _ = fs::remove_dir(dir);
        }
    }
}

const STOPPED_BY_USER: &str = "The user has stopped it before it was done. Do not start it again \
                               unless they ask for that.";

/// The commands that a session does itself.
const PROJECT: &str = "project";
const COMPACT: &str = "compact";
const MARK: &str = "mark";
const FORGET: &str = "forget";
const ONCE: &str = "once";
const REWIND: &str = "rewind";
const BACK: &str = "back";
const SHELL: &str = "shell";
const MCP: &str = "mcp";
const JOBS: &str = "jobs";
const SKILLS: &str = "skills";
const SKILL: &str = "skill";
const VERSION: &str = "version";

/// The other projects and what may be read: from the configuration, and what yach knows.
fn open_directories(
    common: &Common,
    cwd: &Path,
    warnings: &mut Vec<String>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut open = |name: &str, list: &[String], may_be_home: bool| {
        let mut dirs = Vec::new();
        for text in list {
            match places::given(text, cwd) {
                Ok(dir) if !may_be_home && places::has_home(&dir) => warnings.push(format!(
                    "{text} in \"{name}\" is not used, it has your home directory"
                )),
                Ok(dir) if dirs.contains(&dir) => {}
                Ok(dir) => dirs.push(dir),
                Err(why) => warnings.push(format!("in \"{name}\": {why}")),
            }
        }
        dirs
    };
    let mut others = open("write", &common.write, false);
    others.retain(|dir| dir != cwd);
    let mut readable = open("read", &common.read, true);
    readable.extend(places::readable());
    let skills = skills::real_places(&common.user.skills).into_iter();
    readable.extend(skills.filter(|dir| !places::has_home(dir)));
    // The rest of the repository that the project is in.
    readable.extend(places::repository(cwd));
    (others, readable)
}

/// The commands that are tools and the servers, of the user and of the project.
fn brought(
    common: &Common,
    cwd: &Path,
    warnings: &mut Vec<String>,
) -> (Vec<ToolEntry>, Vec<mcp::Entry>) {
    let (mut tools, mut servers) = (common.tools.clone(), common.server_entries.clone());
    let Some(find) = &common.find_brought else {
        return (tools, servers);
    };
    let found = find(cwd);
    warnings.extend(found.warnings);
    // The user's own ones have their names.
    let mut taken = |what: &str, name: &str| {
        warnings.push(format!(
            "the {what} {name:?} of the project is not used, yours has the same name"
        ));
    };
    for tool in found.tools {
        if tools.iter().any(|other| other.name == tool.name) {
            taken("tool", &tool.name);
        } else {
            tools.push(tool);
        }
    }
    for server in found.servers {
        if servers.iter().any(|other| other.name == server.name) {
            taken("MCP server", &server.name);
        } else {
            servers.push(server);
        }
    }
    (tools, servers)
}

/// The sessions in the directory for their files, of the project in `cwd` or all.
pub fn sessions(dir: &Path, cwd: Option<&Path>) -> Vec<SessionSummary> {
    // As sessions have it.
    let cwd = cwd.map(|cwd| cwd.canonicalize().unwrap_or(cwd.into()));
    session::list(dir, cwd.as_deref())
}

impl Common {
    /// Once, and only when the first session is open: it may be an old one itself.
    fn remove_old_sessions(&self, events: &Sender<AgentEvent>) {
        let keep = self.keep_sessions.lock();
        let keep = keep.unwrap_or_else(PoisonError::into_inner).take();
        if let (Some(keep), Some(dir)) = (keep, self.journals.clone()) {
            let events = events.clone();
            thread::spawn(move || {
                let count = session::delete_older(&dir, keep);
                if count > 0 {
                    let text = format!("deleted {count} old sessions, as keep_sessions says");
                    let _ = events.send(AgentEvent::Log(text));
                }
            });
        }
    }
}

/// Delete a session from the directory for their files. The error is for the user.
pub fn delete_session(dir: &Path, id: &SessionId) -> Result<(), String> {
    session::delete(dir, id)
}

/// Open the file of a session that belongs to this directory.
fn load(
    dir: &Path,
    id: &SessionId,
    (cwd, warnings): (&Path, &mut Vec<String>),
    is_over: impl Fn() -> bool,
) -> Result<Loaded, String> {
    let loaded = Journal::load(dir, id, is_over)?;
    let old = loaded.journal.cwd().to_path_buf();
    if old.is_dir() && old != cwd {
        // The model knows paths there, and would change files here.
        let old = old.display();
        return Err(format!("this session belongs to {old}, start yach there"));
    }
    if old != cwd {
        warnings.push(format!(
            "this session was in {}, which is gone",
            old.display()
        ));
    }
    Ok(loaded)
}

/// A new directory that only the user can look into.
fn own_directory(base: &Path) -> io::Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("yach-{}-{number}", std::process::id()));
        match DirBuilder::new().mode(0o700).create(&dir) {
            // Of an old yach, or somebody else's.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            made => return made.and_then(|()| dir.canonicalize()),
        }
    }
}

/// When the thread of a session ends, a prompt that was accepted ends too: one that nobody
/// took because the session was closed, or one that met a bug.
struct Guard {
    id: SessionId,
    session: Arc<Session>,
    events: Sender<AgentEvent>,
    _alive: Option<Sender<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        // From here on no other prompt is accepted.
        self.session.close();
        if self.session.lock().running.take().is_none() {
            return;
        }
        let reason = if thread::panicking() {
            let why = "a bug in yach ended this session, /new starts another one";
            StopReason::Error(why.into())
        } else {
            StopReason::Cancelled
        };
        let _ = self.events.send(AgentEvent::Turn {
            session: self.id.clone(),
            state: TurnState::Idle(reason),
        });
    }
}

/// The settings of a session, as the user can change them.
fn options(common: &Common, session: &SessionId, chosen: &Chosen) -> AgentEvent {
    let mut options = vec![
        permission::option(chosen.mode),
        common.sandbox.option(chosen.sandbox),
        common.models.option(chosen.model),
    ];
    let model = common.models.get(chosen.model);
    options.extend(model.and_then(|m| models::effort_option(&m, chosen.effort.as_deref())));
    AgentEvent::Options {
        session: session.clone(),
        options,
    }
}

/// Learn from every server which models it has, while the session already works. One that
/// does not answer is no news: only a prompt needs it, and that says what is wrong.
fn ask_servers(
    common: &Arc<Common>,
    id: &SessionId,
    session: &Arc<Session>,
    events: &Sender<AgentEvent>,
) {
    for server in common.models.servers() {
        let (common, id) = (Arc::clone(common), id.clone());
        let (session, events) = (Arc::clone(session), events.clone());
        thread::spawn(move || {
            let list = models::list(&server, || session.lock().is_closed);
            if let Some(Ok(list)) = list
                && common.models.learn(&server, &list)
            {
                // With the lock, or an older state could come after a newer one.
                let state = session.lock();
                let _ = events.send(options(&common, &id, &state.chosen));
            }
        });
    }
}

/// Remove output that nobody will read any more. Only our own files are in there.
fn remove_old(dir: &Path) {
    let now = SystemTime::now();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let is_of = |start| name.to_string_lossy().starts_with(start);
        let time = entry.metadata().and_then(|data| data.modified());
        let is_older = |keep| time.as_ref().is_ok_and(|time| *time < now - keep);
        if is_of("output-") && is_older(KEEP_OUTPUT) {
            let _ = fs::remove_file(entry.path());
        } else if is_of(copy::UNMERGED) && is_older(copy::KEEP_WORK) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

impl Backend for HarnessBackend {
    fn submit(&mut self, command: Command) -> Result<(), BackendError> {
        let events = self.events.clone().ok_or(BackendError::Closed)?;
        let find = |id: &SessionId| self.sessions.get(id).ok_or(BackendError::Closed);
        let is_run = matches!(command, Command::Run { .. });
        match command {
            Command::NewSession { cwd } => self.open(None, cwd, events),
            Command::LoadSession { id, cwd } => {
                if self.common.journals.is_none() {
                    return Err(BackendError::Unsupported);
                }
                self.open(Some(id), cwd, events);
            }
            Command::ListSessions { cwd } => {
                let dir = self.common.journals.clone();
                let dir = dir.ok_or(BackendError::Unsupported)?;
                thread::spawn(move || {
                    let list = sessions(&dir, cwd.as_deref());
                    let _ = events.send(AgentEvent::Sessions(list));
                });
            }
            Command::DeleteSession { id } => {
                let dir = self.common.journals.clone();
                let dir = dir.ok_or(BackendError::Unsupported)?;
                thread::spawn(move || {
                    let request = Request::DeleteSession;
                    let _ = events.send(match session::delete(&dir, &id) {
                        Ok(()) => AgentEvent::Deleted(id),
                        Err(message) => AgentEvent::Failed { request, message },
                    });
                });
            }
            Command::Prompt {
                session,
                text: ref given,
            }
            | Command::Run {
                session,
                command: ref given,
            } => {
                let session = find(&session)?;
                let mut state = session.lock();
                if state.is_closed {
                    return Err(BackendError::Closed);
                }
                if state.running.is_some() {
                    return Err(BackendError::Busy);
                }
                let cancel = Cancel::default();
                state.is_away = false;
                state.running = Some(cancel.clone());
                let before = std::mem::take(&mut state.steers);
                state.prompt = Some(Prompt {
                    before,
                    text: given.clone(),
                    is_run,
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
                // Or it is no prompt for the model: that has to wait for the end.
                let is_ours = turn::own_command(&text).is_some();
                if is_ours || state.running.as_ref().is_none_or(Cancel::is_cancelled) {
                    return Err(BackendError::Unsupported);
                }
                state.is_away = false;
                state.steers.push((steer, text));
                // With the lock: the session takes it in after this.
                let _ = events.send(AgentEvent::Steered {
                    session: id,
                    id: steer,
                    fate: Fate::Kept,
                });
            }
            Command::OpenSide { session, side } => self.open_side(&session, side, events)?,
            Command::Close { session } => {
                let session = self.sessions.remove(&session);
                session.ok_or(BackendError::Closed)?.close();
            }
            Command::Cancel { session } => {
                let session = find(&session)?;
                let mut state = session.lock();
                if let Some(cancel) = &state.running {
                    cancel.cancel();
                }
                state.open.clear();
                session.changed.notify_all();
            }
            Command::StopHelper { session, tool } => {
                let session = find(&session)?;
                let state = session.lock();
                // If it is not there it has just ended.
                if let Some((_, work)) = state.helpers.iter().find(|(id, _)| *id == tool) {
                    work.stop(STOPPED_BY_USER);
                }
            }
            Command::AnswerPermission { request, answer } => {
                let is_open = |open: &Open| open.request == request && open.answer.is_none();
                let is_it = |state: &State| state.open.iter().any(is_open);
                let session = self
                    .sessions
                    .values()
                    .find(|session| is_it(&session.lock()));
                let session = session.ok_or(BackendError::UnknownRequest)?;
                let mut state = session.lock();
                let mut all = state.open.iter_mut();
                let open = all.find(|open| is_open(open));
                let open = open.ok_or(BackendError::UnknownRequest)?;
                let is_known = match &answer {
                    PermissionAnswer::Option(id) => open.options.contains(id),
                    PermissionAnswer::Text(_) => open.takes_text,
                    PermissionAnswer::Cancelled => true,
                };
                if !is_known {
                    return Err(BackendError::UnknownOption);
                }
                open.answer = Some(answer);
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
                        let mode = Mode::from_value(&value).ok_or(BackendError::UnknownOption)?;
                        // The user may have taken another model in it.
                        if mode != state.chosen.mode {
                            state.chosen.enter(mode, &self.common);
                        }
                    }
                    "sandbox" => {
                        let sandbox = self.common.sandbox.state(&value);
                        state.chosen.sandbox = sandbox.ok_or(BackendError::UnknownOption)?;
                    }
                    "model" => {
                        let model = self.common.models.find(&value);
                        state.chosen.model = model.ok_or(BackendError::UnknownOption)?;
                    }
                    "effort" => {
                        let model = self.common.models.get(state.chosen.model);
                        // It is no option of one without any.
                        let model = model.filter(|model| !model.efforts.is_empty());
                        let effort = model.and_then(|m| models::known_effort(&m, &value).ok());
                        state.chosen.effort = effort.ok_or(BackendError::UnknownOption)?;
                    }
                    _ => return Err(BackendError::UnknownOption),
                }
                state.is_away = false;
                let _ = events.send(options(&self.common, &id, &state.chosen));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every prompt that was accepted ends, also one that nobody began with.
    #[test]
    fn a_prompt_for_a_closed_session() {
        for has_prompt in [true, false] {
            let session = Arc::new(Session::default());
            if has_prompt {
                let mut state = session.lock();
                state.running = Some(Cancel::default());
                state.prompt = Some(Prompt {
                    before: Vec::new(),
                    text: "go".into(),
                    is_run: false,
                    cancel: Cancel::default(),
                });
            }
            let (events, sent) = mpsc::channel();
            let guard = Guard {
                id: SessionId("a".into()),
                session: Arc::clone(&session),
                events,
                _alive: None,
            };
            session.close();
            assert!(session.next_prompt().is_none());
            drop(guard);
            let ends = |event: &AgentEvent| {
                let cancelled = TurnState::Idle(StopReason::Cancelled);
                matches!(event, AgentEvent::Turn { state, .. } if *state == cancelled)
            };
            let sent: Vec<_> = sent.iter().collect();
            assert_eq!(sent.iter().filter(|event| ends(event)).count(), sent.len());
            assert_eq!(sent.len(), usize::from(has_prompt));
        }
    }
}
