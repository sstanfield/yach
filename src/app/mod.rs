//! Connects an agent with the outside.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::backend::{Backend, BackendError, EventSink};
use crate::cli::{VERSION, VERSION_LONG};
use crate::clock;
use crate::config;
use crate::log::{self, Log};
use crate::model::state::{Activity, Kind, Level, Open, Phase, State, ToolState};
use crate::model::{
    AgentEvent, CloseReason, Command, PermissionAnswer, Request, SessionId, SessionOption,
    SessionSummary,
};
use crate::process::one_start;
use crate::sys;
use crate::ui::clipboard::Copy;
use crate::ui::editor::{EditorBox, Parts};
use crate::ui::numbers::duration;
use crate::ui::picker::{Item, Picker};
use crate::ui::sanitize::SafeText;
use crate::ui::terminal::{self, Input, Terminal};
use crate::ui::{Action, Field, Ui};

mod commands;
mod editor;
mod export;
pub mod print;

use commands::Own;

/// Events that may wait. A fast agent has to wait for the screen, not fill memory.
const QUEUE: usize = 1024;

/// The time between two frames.
const FRAME: Duration = Duration::from_millis(16);

/// The longest time to take events before drawing.
const WORK: Duration = Duration::from_millis(8);

/// How long the agent has to clean up.
const GRACE: Duration = Duration::from_secs(3);

/// Starts the agent, also again after it ended. The error is for the user.
pub type Start = Box<dyn FnMut(EventSink) -> Result<Box<dyn Backend>, String>>;

/// How to run the interface.
#[derive(Debug, Default)]
pub struct Options {
    /// The directory to work in.
    pub cwd: PathBuf,
    /// Load this session and do not start a new one.
    pub resume: Option<SessionId>,
    /// Where the history, the log and rescued transcripts go. `None` keeps nothing.
    pub state_dir: Option<PathBuf>,
    /// The arguments that name the agent if it is not the default one, for the exit
    /// summary.
    pub agent: Vec<String>,
    /// Edit with the keys of vi.
    pub vi: bool,
    /// Do not show what the model thinks.
    pub hide_thinking: bool,
}

/// What wakes the main thread.
enum Wake {
    /// From the agent with this number.
    Agent(u64, AgentEvent),
    /// `None` when the terminal is gone.
    Input(Option<Input>),
    Signal(u8),
}

/// Run the user interface until the user quits. The error is a message for the user.
pub fn run(start: Start, options: Options) -> Result<(), String> {
    if let Some(why) = terminal::missing() {
        return Err(format!(
            "{why}. For one answer without the interface use yach --print"
        ));
    }
    keep_panic_message();
    let (sender, events) = mpsc::sync_channel(QUEUE);
    let mut agents = Agents {
        start,
        events: sender.clone(),
        number: 0,
        current: None,
        stopping: Vec::new(),
    };
    // Before the terminal changes, so that its error can be read.
    agents.start()?;
    let terminal = watch_signals(sender.clone()).and_then(|()| take_terminal(sender));
    let terminal = match terminal {
        Ok(terminal) => terminal,
        Err(err) => {
            drop(events);
            agents.stop_all();
            return Err(format!("cannot use the terminal: {err}"));
        }
    };
    let mut parts = Parts::new(options.vi);
    let (log, warnings) = open_files(options.state_dir.as_deref(), &mut parts);
    let mut state = State::new(options.cwd.clone());
    if let Some(id) = options.resume.clone() {
        state.want(Open::Load(id, options.cwd.clone(), None));
    }
    state.notice(Level::Quiet, &format!("yach {VERSION}"));
    for warning in warnings {
        state.notice(Level::Error, &warning);
    }
    let mut app = App {
        events,
        early: VecDeque::new(),
        is_over: false,
        state,
        ui: Ui::new(terminal::look()),
        terminal,
        agents,
        log,
        list: None,
        give_back: false,
        back: Vec::new(),
        type_in: None,
        places: None,
        recalled: None,
        quit: false,
        saved: None,
    };
    app.ui.hide_thoughts(options.hide_thinking);
    app.ui.set_commands(commands::names());
    app.log.line(&format!("yach {VERSION} started"));
    let started = Instant::now();
    let ended = panic::catch_unwind(AssertUnwindSafe(|| app.run(&mut parts)));

    let App {
        events,
        terminal,
        state,
        mut agents,
        mut log,
        saved,
        ..
    } = app;
    // In this order: the input thread may wait for a place in the queue, and the
    // terminal waits for that thread. Then the user has the terminal back while the
    // agent cleans up.
    drop(events);
    drop(terminal);
    let message = PANIC.lock().unwrap_or_else(PoisonError::into_inner).take();
    let was_asked = matches!(ended, Ok(Ok(End::Quit))) && message.is_none();
    // After a panic the state may be odd, that must not end in another one.
    let summary = panic::catch_unwind(AssertUnwindSafe(|| {
        let is_new = saved != Some(progress(&state));
        let rescue = (!was_asked && is_new).then_some(options.state_dir.as_deref());
        summary(&state, started.elapsed(), &options, rescue.flatten())
    }));
    // Nothing to do when stdout is gone.
    let _ = io::stdout().write_all(summary.unwrap_or_default().as_bytes());
    agents.stop_all();
    log.line("ended");

    let error = match ended {
        Ok(Ok(_)) => None,
        Ok(Err(err)) => Some(format!("cannot write to the terminal: {err}")),
        Err(_) => Some(String::new()),
    };
    match (error, message) {
        (None, None) => Ok(()),
        (Some(error), None) if !error.is_empty() => Err(error),
        (_, message) => {
            let message = message.unwrap_or_default();
            log.line(&format!("panic: {message}"));
            Err(format!(
                "internal error in yach {VERSION}, please report it: {message}"
            ))
        }
    }
}

/// What a panic said. The screen is the wrong place while the interface runs.
static PANIC: Mutex<Option<String>> = Mutex::new(None);

fn keep_panic_message() {
    panic::set_hook(Box::new(|info| {
        let mut message = PANIC.lock().unwrap_or_else(PoisonError::into_inner);
        // The first one is the cause.
        message.get_or_insert_with(|| info.to_string());
    }));
}

/// The log and the history. What does not work is said, but it is no reason not to
/// run.
fn open_files(dir: Option<&Path>, parts: &mut Parts) -> (Log, Vec<String>) {
    let Some(dir) = dir else {
        return (Log::default(), Vec::new());
    };
    let mut warnings = Vec::new();
    if let Err(err) = config::make_private_dir(dir) {
        let dir = dir.display();
        warnings.push(format!("no history and no log, cannot make {dir}: {err}"));
        return (Log::default(), warnings);
    }
    if let Err(err) = parts.use_file(&dir.join("history")) {
        warnings.push(format!("cannot use {}/history: {err}", dir.display()));
    }
    let log = Log::open(dir).unwrap_or_else(|err| {
        warnings.push(format!("cannot use {}/log: {err}", dir.display()));
        Log::default()
    });
    (log, warnings)
}

fn take_terminal(sender: SyncSender<Wake>) -> io::Result<Terminal> {
    Terminal::start(move |input| drop(sender.send(Wake::Input(input))))
}

fn watch_signals(sender: SyncSender<Wake>) -> io::Result<()> {
    use io::Read;
    let mut pipe = sys::catch_signals(&[sys::SIGWINCH, sys::SIGTERM, sys::SIGHUP, sys::SIGINT])?;
    thread::spawn(move || {
        let mut signal = [0];
        while pipe.read_exact(&mut signal).is_ok() {
            if sender.send(Wake::Signal(signal[0])).is_err() {
                return;
            }
        }
    });
    Ok(())
}

/// The agent that runs, and those before it that have not ended yet.
struct Agents {
    start: Start,
    events: SyncSender<Wake>,
    /// Counts the agents, so that nobody listens to an old one.
    number: u64,
    current: Option<Box<dyn Backend>>,
    stopping: Vec<JoinHandle<()>>,
}

impl Agents {
    /// Start an agent, in place of the one that runs.
    fn start(&mut self) -> Result<(), String> {
        self.stop();
        self.number += 1;
        let (number, events) = (self.number, self.events.clone());
        let sink = Box::new(move |event| drop(events.send(Wake::Agent(number, event))));
        self.current = Some((self.start)(sink)?);
        Ok(())
    }

    /// Stop the agent without waiting for it.
    fn stop(&mut self) {
        self.stopping.retain(|thread| !thread.is_finished());
        if let Some(backend) = self.current.take() {
            let stop = move || backend.shutdown(GRACE);
            self.stopping.push(thread::spawn(stop));
        }
    }

    /// Stop everything and wait until it is gone.
    fn stop_all(&mut self) {
        self.stop();
        for thread in self.stopping.drain(..) {
            let _ = thread.join();
        }
    }

    fn submit(&mut self, command: Command) -> Result<(), BackendError> {
        match &mut self.current {
            Some(backend) => backend.submit(command),
            None => Err(BackendError::Closed),
        }
    }
}

/// Why the event loop ended.
enum End {
    Quit,
    /// By a signal, or the terminal is gone.
    Outside,
}

/// What the list on the screen is about.
enum List {
    Sessions(Vec<SessionSummary>),
    /// The sessions are not here yet.
    NoSessions,
    Options(Vec<SessionOption>),
    Choices(SessionOption),
    Status(Vec<Field>),
    /// Blocks of tools to watch, `None` is the session. And the epoch of the state: after it
    /// they are other ones.
    Views(Vec<Option<usize>>, u32),
    /// The same, to stop one.
    Stop(Vec<Option<usize>>, u32),
    /// The text for the editor, for those that have one.
    Help(Vec<Option<String>>),
    /// Where to go back to in the conversation.
    Places(Vec<crate::model::Place>),
    /// Whether to overwrite this file.
    Overwrite(PathBuf),
    /// Whether to delete the session with this index. The others, and what the user has searched,
    /// are for the list after that.
    Delete(Vec<SessionSummary>, usize, String),
}

/// Characters of a title in the list of tasks.
const LISTED_TITLE: usize = 36;

/// How much there is to save.
type Progress = (u32, usize, u64);

fn progress(state: &State) -> Progress {
    (state.epoch, state.blocks.len(), state.lines)
}

struct App {
    events: Receiver<Wake>,
    /// Came while nobody could look at it, before those in `events`.
    early: VecDeque<Wake>,
    /// A signal to end came while the user was in their editor.
    is_over: bool,
    state: State,
    ui: Ui,
    terminal: Terminal,
    agents: Agents,
    log: Log,
    list: Option<List>,
    /// The prompts that wait go back to the editor.
    give_back: bool,
    /// Prompts that go back into the editor, after what is in it.
    back: Vec<String>,
    /// Text for the editor if it is empty.
    type_in: Option<String>,
    /// Where to go back to, to choose from.
    places: Option<Vec<crate::model::Place>>,
    /// A prompt that was taken out of the queue to edit it, and its place.
    recalled: Option<(usize, String)>,
    quit: bool,
    /// How much was in the transcript when it was saved.
    saved: Option<Progress>,
}

impl App {
    fn run(&mut self, parts: &mut Parts) -> io::Result<End> {
        let mut editor = EditorBox::new(parts, "> ")?;
        let mut size = self.terminal.size();
        let mut last_frame: Option<Instant> = None;
        let mut dirty = true;
        loop {
            let now = Instant::now();
            if self.state.ignores_cancel(now) {
                let text = "the agent does not stop, /restart kills it";
                self.state.notice(Level::Error, text);
                self.say_if_hidden(text, now);
            }
            // A frame now, or as soon as the last one is old enough.
            let rest = last_frame.map_or(Duration::ZERO, |last| {
                (last + FRAME).saturating_duration_since(now)
            });
            if dirty && rest.is_zero() {
                let frame = self.ui.frame(size, &self.state, &mut editor, now)?;
                if !frame.is_empty() {
                    self.terminal.write(&frame)?;
                }
                last_frame = Some(now);
                dirty = false;
            }
            let wait = if dirty {
                Some(rest)
            } else {
                self.ui.next_tick(&self.state, now)
            };
            let early = self.early.pop_front();
            let first = match wait {
                _ if early.is_some() => early.ok_or(RecvTimeoutError::Timeout),
                Some(wait) => self.events.recv_timeout(wait),
                None => self.events.recv().map_err(RecvTimeoutError::from),
            };
            dirty = true;
            let mut next = match first {
                Ok(wake) => Some(wake),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(End::Outside),
            };
            let begin = Instant::now();
            while let Some(wake) = next {
                let now = Instant::now();
                match wake {
                    Wake::Agent(number, event) if number == self.agents.number => {
                        self.agent_event(event, now);
                        if let Some(text) = self.ui.exchange(&self.state, || editor.text()) {
                            drop(editor);
                            editor = EditorBox::with(parts, "> ", &text)?;
                        }
                    }
                    Wake::Agent(..) => {}
                    Wake::Signal(signal) if i32::from(signal) == sys::SIGWINCH => {
                        size = self.terminal.size();
                        // Also if it is the same: it may have been another one
                        // for a moment, and the terminal cut off what did not fit.
                        self.ui.redraw();
                    }
                    Wake::Signal(signal) => {
                        self.log.line(&format!("signal {signal}"));
                        return Ok(End::Outside);
                    }
                    Wake::Input(None) => return Ok(End::Outside),
                    Wake::Input(Some(input)) => {
                        for (event, more) in Ui::input(input) {
                            let action =
                                self.ui.event(event, more, &self.state, &mut editor, now)?;
                            let used = matches!(
                                action,
                                Some(Action::Submit(_) | Action::Answer(PermissionAnswer::Text(_)))
                            );
                            if used || action == Some(Action::ClearPrompt) {
                                drop(editor);
                                if let Some(Action::Submit(text)) = &action {
                                    parts.remember(text);
                                }
                                editor = EditorBox::new(parts, "> ")?;
                            }
                            if action == Some(Action::Edit) {
                                let text = self.edit(&editor.text(), now)?;
                                if self.is_over {
                                    return Ok(End::Outside);
                                }
                                size = self.terminal.size();
                                drop(editor);
                                editor = EditorBox::with(parts, "> ", &text)?;
                            } else if let Some(action) = action {
                                self.act(action, now)?;
                            }
                            if self.quit {
                                return Ok(End::Quit);
                            }
                            if let Some(text) = self.ui.exchange(&self.state, || editor.text()) {
                                drop(editor);
                                editor = EditorBox::with(parts, "> ", &text)?;
                            }
                        }
                    }
                }
                // The older ones first.
                self.take_left();
                if std::mem::take(&mut self.give_back) {
                    // They were meant to follow something that did not happen.
                    let texts = self.state.give_back();
                    self.back.extend(texts);
                }
                // Not into an answer, that goes to the agent.
                if !self.ui.has_answer() {
                    for text in std::mem::take(&mut self.back) {
                        editor.append(&text)?;
                    }
                }
                if let Some(text) = self.type_in.take().filter(|_| editor.is_empty()) {
                    editor.paste(&text)?;
                }
                if let Some(places) = self.places.take() {
                    self.show_places(places, editor.is_empty());
                }
                next = if begin.elapsed() < WORK {
                    let early = self.early.pop_front();
                    early.or_else(|| self.events.try_recv().ok())
                } else {
                    None
                };
            }
        }
    }

    /// Prompts that the agent did not take, for the editor.
    fn take_left(&mut self) {
        self.back.append(&mut self.state.left_prompts);
        if let Some(side) = &mut self.state.side {
            self.back.append(&mut side.left_prompts);
        }
    }

    fn agent_event(&mut self, event: AgentEvent, now: Instant) {
        match &event {
            AgentEvent::Log(text) => self.log.line(text),
            AgentEvent::Ready { agent, .. } => {
                let version = agent.version.as_deref().unwrap_or("without a version");
                self.log.line(&format!("agent {} {version}", agent.name));
            }
            AgentEvent::Closed(CloseReason::Failed { message, .. }) => {
                self.log.line(&format!("agent failed: {message}"));
            }
            AgentEvent::Failed { request, message } => {
                self.log.line(message);
                if *request == Request::ListSessions && self.waits_for_sessions() {
                    self.ui.stop_picking();
                }
            }
            AgentEvent::Warning(text) => self.say_if_hidden(text, now),
            AgentEvent::Sessions(sessions) if self.waits_for_sessions() => {
                let typed = self.ui.picking().unwrap_or_default().0;
                self.show_sessions(sessions.clone(), 0, &typed);
            }
            AgentEvent::Deleted(id) => self.is_deleted(id, now),
            AgentEvent::Places { session, places }
                if self.state.session.as_ref() == Some(session) =>
            {
                self.places = Some(places.clone());
            }
            AgentEvent::Turn {
                session,
                state: crate::model::TurnState::Running,
            } if self.state.session.as_ref() == Some(session) => {
                self.places = None;
                // The numbers in it may not be right any more.
                if self.ui.is_picking() && matches!(self.list, Some(List::Places(_))) {
                    self.ui.stop_picking();
                    self.list = None;
                }
            }
            _ => {}
        }
        let is_closed = matches!(event, AgentEvent::Closed(_));
        let is_failure = matches!(event, AgentEvent::Failed { .. });
        let is_not_opened = matches!(
            event,
            AgentEvent::Failed {
                request: Request::NewSession | Request::LoadSession,
                ..
            }
        );
        let before = self.state.session.clone();
        // The event may close the side conversation.
        self.take_left();
        self.state.apply(event, now);
        if is_failure && let Some(block) = self.state.blocks.last() {
            let text = block.text().to_string();
            self.say_if_hidden(&text, now);
        }
        if before != self.state.session
            && let Some(session) = before.filter(|_| self.state.session.is_some())
        {
            // What runs in it would go on where nobody sees it. An agent that is new does not
            // know it, and others have nothing for that.
            let _ = self.agents.submit(Command::Close { session });
        }
        if is_closed {
            let text = "Enter starts the agent again. What you typed is kept.";
            self.state.notice(Level::Info, text);
            self.give_back = true;
        }
        if is_not_opened && !self.state.wants_session() {
            // They are for the session that is not there, not for the one before it.
            self.give_back = true;
        } else {
            self.send_next(now);
        }
        // Without a session they would wait forever.
        self.give_back |= is_failure && self.state.is_without_session();
    }

    fn act(&mut self, action: Action, now: Instant) -> io::Result<()> {
        if matches!(action, Action::Submit(_) | Action::ClearPrompt) {
            // It is sent again, or dropped.
            self.recalled = None;
        }
        match action {
            Action::Submit(text) => match commands::parse(&text) {
                Some(Ok(own)) => self.own(own, now)?,
                Some(Err(why)) => self.ui.say(why, now),
                None => self.prompt(text, now),
            },
            Action::Cancel => {
                if let Some(command) = self.state.cancel(now) {
                    self.submit(command, now);
                }
                self.give_back = true;
            }
            Action::SendNow => {
                if let Some(command) = self.state.send_now(now) {
                    self.submit(command, now);
                }
            }
            Action::Recalled { from, to } => self.recall(&from, &to, now),
            Action::Answer(answer) => {
                if let Some(command) = self.state.answer(answer) {
                    self.submit(command, now);
                }
            }
            Action::Picked(index) => self.picked(index, now)?,
            Action::Delete(index) => self.delete_session(index, now),
            Action::Agents => self.show_agents(now),
            Action::Tasks => self.show_tasks(now),
            Action::CloseSide => self.close_side(),
            Action::CancelSide => {
                let side = self.state.side.as_mut();
                if let Some(command) = side.and_then(|side| side.cancel(now)) {
                    self.submit(command, now);
                }
                // As for the main one: what waited goes back into the editor.
                let side = self.state.side.as_mut();
                let texts = side.map(|side| side.give_back());
                self.back.extend(texts.unwrap_or_default());
            }
            Action::Type(text) => self.type_in = Some(text.into()),
            Action::Choose(category) => self.option(category, None, now),
            Action::Restart => self.restart(now),
            Action::Copy(text) => self.copy(text, now)?,
            Action::UseKitty => self.terminal.use_kitty()?,
            Action::Redraw => self.ui.redraw(),
            Action::Quit => self.quit = true,
            // The event loop has a new editor.
            Action::ClearPrompt | Action::Edit => {}
        }
        Ok(())
    }

    /// The user went through the old prompts. One that still waits is not sent while
    /// it is in the editor, and goes back if the user goes on without a change.
    fn recall(&mut self, from: &str, to: &str, now: Instant) {
        // It is about the one before.
        if self.recalled.is_some() {
            self.ui.unsay();
        }
        if let Some((at, text)) = self.recalled.take()
            && text == from
        {
            // Also while the agent or a session starts.
            let is_over = matches!(
                self.state.activity(),
                Activity::Idle | Activity::NoSession | Activity::Disconnected
            );
            if !is_over {
                let at = at.min(self.state.queue.len());
                self.state.queue.insert(at, text.into());
            } else {
                // To start something new now would be a surprise.
                let text = "that prompt was not sent, nothing runs any more. It is in the history";
                self.ui.say(text, now);
            }
        }
        if let Some(at) = self.state.recall(to) {
            self.recalled = Some((at, to.into()));
            self.ui.say("not queued any more, Enter sends it", now);
        }
    }

    /// Ask something on the side, while the agent goes on. More of it needs no command.
    fn btw(&mut self, text: String, now: Instant) {
        if self.state.side.is_none() {
            if !self.state.features.side {
                self.ui
                    .say("this agent takes no questions on the side", now);
                return;
            }
            let Some(command) = self.state.open_side() else {
                self.ui.say("there is no session yet", now);
                return;
            };
            if !self.submit(command, now) {
                self.state.close_side();
                self.type_in = Some(format!("/btw {text}"));
                return;
            }
        }
        if !text.is_empty() {
            self.prompt(text, now);
        }
    }

    fn close_side(&mut self) {
        if let Some(command) = self.state.close_side() {
            // An agent that is gone has forgotten it too.
            let _ = self.agents.submit(command);
        }
    }

    fn prompt(&mut self, text: String, now: Instant) {
        if let Some(side) = &mut self.state.side {
            side.queue.push_back(text.into());
            self.send_next(now);
            return;
        }
        // It goes to the main agent, so that is what the user sees then.
        self.ui.show_main(&self.state);
        self.state.queue.push_back(text.into());
        if matches!(self.state.phase, Phase::Closed(_)) {
            self.restart(now);
        } else if self.state.is_without_session() {
            // Perhaps it works now, the user may have signed in.
            self.state.want(Open::Resume);
        }
        self.send_next(now);
    }

    fn own(&mut self, own: Own, now: Instant) -> io::Result<()> {
        match own {
            Own::Help => {
                let (items, texts) = commands::help(&self.state).into_iter().unzip();
                self.show("Help", items, 0, List::Help(texts));
            }
            Own::Quit => self.quit = true,
            Own::New => self.open(Open::New, now),
            Own::Sessions { all } => {
                let cwd = (!all).then(|| self.state.cwd.clone());
                if self.submit(Command::ListSessions { cwd }, now) {
                    self.show("Sessions, loading them", Vec::new(), 0, List::NoSessions);
                }
            }
            Own::Option(category, value) => self.option(category, value, now),
            Own::Options => {
                let options = self.state.options.clone();
                if options.is_empty() {
                    self.ui.say("the agent has no settings", now);
                    return Ok(());
                }
                let items = options.iter().map(|option| {
                    let current = option.choices.iter().find(|c| c.value == option.current);
                    item(&option.name, current.map_or(&option.current, |c| &c.name))
                });
                self.show("Settings", items.collect(), 0, List::Options(options));
            }
            Own::Version => {
                self.state
                    .notice(Level::Quiet, &format!("yach {VERSION_LONG}"));
            }
            Own::Btw(text) => self.btw(text, now),
            Own::Agents => self.show_agents(now),
            Own::Stop => self.stop_one(now),
            Own::Status => {
                let fields = Ui::fields(&self.state);
                let items = fields.iter().map(|(_, name, value)| item(name, value));
                let items = items.collect();
                let fields = fields.iter().map(|(field, ..)| *field).collect();
                self.show("Status", items, 0, List::Status(fields));
            }
            Own::Thinking(show) => {
                let hide = show.map_or(!self.ui.hides_thoughts(), |show| !show);
                self.ui.hide_thoughts(hide);
                let what = if hide { "hidden" } else { "shown" };
                self.ui.say(format!("thoughts are {what}"), now);
            }
            Own::Copy { code } => {
                let text = if code {
                    export::last_code(self.state.addressed())
                } else {
                    export::last_answer(self.state.addressed())
                };
                match text {
                    Some(text) => self.copy(text, now)?,
                    None if code => self.ui.say("there is no code block", now),
                    None => self.ui.say("there is no answer", now),
                }
            }
            Own::Save(name) => {
                let path = self.save_path(name);
                self.save(path, false, now);
            }
            Own::Find(text) => {
                if !self.ui.find(&text, &self.state) {
                    let text = format!("{text} is not in the transcript");
                    self.ui.say(SafeText::one_line(&text).as_str(), now);
                }
            }
            Own::Restart => self.restart(now),
        }
        Ok(())
    }

    /// Change to another session.
    fn open(&mut self, open: Open, now: Instant) {
        let is_open = |id: &SessionId| self.state.session.as_ref() == Some(id);
        if let Open::Load(id, ..) = &open
            && is_open(id)
            && !matches!(self.state.phase, Phase::Closed(_))
        {
            self.ui.say("this is the session that you are in", now);
            return;
        }
        if self.state.turn.is_some() {
            self.ui
                .say("the agent is working, stop it first with Ctrl-C", now);
        } else if matches!(self.state.phase, Phase::Closed(_)) {
            self.restart(now);
            self.state.want(open);
        } else {
            self.close_side();
            self.state.want(open);
            self.send_next(now);
        }
    }

    fn restart(&mut self, now: Instant) {
        self.log.line("starting the agent again");
        // The new one decides, the old one may still say something.
        self.state.restarted(now);
        if let Err(why) = self.agents.start() {
            self.log.line(&why);
            let reason = CloseReason::Failed {
                message: why,
                stderr: Vec::new(),
            };
            self.state.apply(AgentEvent::Closed(reason), now);
            self.give_back = true;
        }
    }

    fn option(&mut self, category: &str, value: Option<String>, now: Instant) {
        let is_it = |o: &&SessionOption| o.category.as_deref() == Some(category);
        // As the user knows it.
        let name = match category {
            "thought_level" => "effort",
            category => category,
        };
        let Some(option) = self.state.options.iter().find(is_it).cloned() else {
            self.ui
                .say(format!("the agent has no {name} to change"), now);
            return;
        };
        let Some(value) = value else {
            self.show_choices(option);
            return;
        };
        let fits = |c: &&crate::model::Choice| c.value == value || c.name == value;
        match option.choices.iter().find(fits) {
            Some(choice) => {
                let value = choice.value.clone();
                self.set_option(option.id, value, now);
            }
            None => {
                let text = format!("there is no {name} {value}, /{name} shows all");
                self.ui.say(SafeText::one_line(&text).as_str(), now);
            }
        }
    }

    fn set_option(&mut self, option: String, value: String, now: Instant) {
        let Some(session) = self.state.session.clone() else {
            self.ui.say("there is no session", now);
            return;
        };
        let command = Command::SetOption {
            session,
            option,
            value,
        };
        self.submit(command, now);
    }

    // ----- lists -----

    fn show(&mut self, title: &str, items: Vec<Item>, chosen: usize, list: List) {
        self.ui.pick(Picker::new(title, items, chosen));
        self.list = Some(list);
    }

    /// The answer to `/rewind` can come much later, when the agent was working.
    fn show_places(&mut self, places: Vec<crate::model::Place>, is_free: bool) {
        if !is_free
            || self.ui.is_browsing()
            || self.state.side.is_some()
            || self.ui.is_picking()
            || self.ui.has_answer()
        {
            // It would take the keys that are meant for something else.
            let text = "The list of /rewind is not shown now, since you do something else. \
                        /rewind shows it again.";
            self.state.notice(Level::Info, text);
            return;
        }
        let items = places.iter().map(|place| item(&place.name, &place.detail));
        let items = items.collect();
        let first = places.iter().position(|place| place.prompt.is_some());
        let first = first.unwrap_or(0);
        self.show("Go back to before", items, first, List::Places(places));
    }

    fn show_choices(&mut self, option: SessionOption) {
        let items = option.choices.iter().map(|choice| {
            let detail = choice.description.as_deref();
            item(&choice.name, detail.unwrap_or_default())
        });
        let current = option
            .choices
            .iter()
            .position(|c| c.value == option.current);
        let title = option.name.clone();
        self.show(
            &title,
            items.collect(),
            current.unwrap_or(0),
            List::Choices(option),
        );
    }

    /// The session and all that works for it, to watch one of them.
    fn show_agents(&mut self, now: Instant) {
        let helpers = self.state.all_helpers().rev();
        let (mut active, mut ended) = (Vec::new(), Vec::new());
        for (block, tool) in helpers {
            match tool.ended {
                None => active.insert(0, block),
                Some(_) => ended.push(block),
            }
        }
        if active.is_empty() && ended.is_empty() {
            self.ui
                .say("no other agents have worked in this session", now);
            return;
        }
        active.extend(ended);
        self.show_views("Agents: choose one to watch", active, now);
    }

    /// Stop the agent that the user watches, or let them choose.
    fn stop_one(&mut self, now: Instant) {
        if !self.state.features.stop_helper {
            self.ui.say("this agent cannot stop only one of them", now);
            return;
        }
        let active: Vec<_> = self.state.active_helpers().map(|(at, _)| at).collect();
        let watched = self.ui.watching().filter(|at| active.contains(at));
        if let Some(block) = watched {
            self.stop_helper(block, now);
        } else if active.is_empty() {
            self.ui.say("no other agent works now", now);
        } else {
            let (items, blocks) = self.views(active, now);
            self.show(
                "Stop: choose an agent",
                items,
                0,
                List::Stop(blocks, self.state.epoch),
            );
        }
    }

    fn stop_helper(&mut self, block: usize, now: Instant) {
        // It may have ended while the list was open.
        let command = self.state.stop_helper(block);
        let is_sent = command.is_some_and(|command| self.submit(command, now));
        self.ui.say(
            match is_sent {
                true => "stopped it, the main agent knows",
                false => "it has ended already",
            },
            now,
        );
    }

    /// What runs and what waits.
    fn show_tasks(&mut self, now: Instant) {
        let blocks = self.state.active_tools().map(|(block, _)| block).collect();
        self.show_views("Tasks: choose one to watch", blocks, now);
    }

    fn show_views(&mut self, title: &str, blocks: Vec<usize>, now: Instant) {
        let turn = self.state.turn.as_ref();
        let mut main = turn.map_or("idle".into(), |t| {
            let time = now.saturating_duration_since(t.started);
            format!("works {}", duration(time, false))
        });
        let watching = self.ui.watching();
        if watching.is_none() && self.state.side.is_none() {
            main = format!("you are here, {main}");
        }
        let (mut items, mut views) = (vec![item("main", &main)], vec![None]);
        let (more, blocks) = self.views(blocks, now);
        items.extend(more);
        views.extend(blocks);
        let chosen = views.iter().position(|view| *view == watching);
        let list = List::Views(views, self.state.epoch);
        self.show(title, items, chosen.unwrap_or(0), list);
    }

    /// A line for each of these tools.
    fn views(&self, blocks: Vec<usize>, now: Instant) -> (Vec<Item>, Vec<Option<usize>>) {
        let watching = self.ui.watching();
        let time = |start: Option<Instant>, end: Option<Instant>| {
            let time = start.map(|t| end.unwrap_or(now).saturating_duration_since(t));
            time.map_or(String::new(), |t| format!(" {}", duration(t, false)))
        };
        let is_aside = self.state.side.is_some();
        let detail = |detail: String, view: Option<usize>| match watching == view && !is_aside {
            true => format!("you are here, {detail}"),
            false => detail,
        };
        let (mut items, mut views) = (Vec::new(), Vec::new());
        for at in blocks {
            let Some(block) = self.state.blocks.get(at) else {
                continue;
            };
            let Kind::Tool(tool) = &block.kind else {
                continue;
            };
            let state = match tool.state {
                ToolState::Pending => "waits",
                ToolState::Running => "works",
                ToolState::Completed => "done",
                ToolState::Failed => "failed",
                ToolState::Interrupted => "stopped",
            };
            let mut text = format!("{state}{}", time(tool.started, tool.ended));
            if let Some(quiet) = tool.quiet(now) {
                text.push_str(&format!(", nothing new for {}", duration(quiet, false)));
            }
            let last = block.text().trim_end().lines().next_back();
            if let Some(last) = last.filter(|_| tool.ended.is_none()) {
                text.push_str(&format!(": {last}"));
            }
            // What it does now is the news, so it has to fit too.
            let mut name = SafeText::one_line(&tool.title).as_str().to_string();
            if let Some((end, _)) = name.char_indices().nth(LISTED_TITLE) {
                name.truncate(end);
                name.push_str("...");
            }
            items.push(item(&name, &detail(text, Some(at))));
            views.push(Some(at));
        }
        (items, views)
    }

    /// Something that is in the transcript, which is not on the screen now.
    fn say_if_hidden(&mut self, text: &str, now: Instant) {
        if self.state.side.is_some() || self.ui.watching().is_some() {
            self.ui.say(SafeText::one_line(text).as_str(), now);
        }
    }

    fn waits_for_sessions(&self) -> bool {
        self.ui.is_picking() && matches!(self.list, Some(List::NoSessions))
    }

    /// Ask before it is gone for good.
    fn delete_session(&mut self, index: usize, now: Instant) {
        let Some(List::Sessions(sessions)) = &self.list else {
            return;
        };
        let Some(session) = sessions.get(index) else {
            return;
        };
        if Some(&session.id) == self.state.session_id() {
            self.ui.say(
                "this is the session that you are in, /new starts another one",
                now,
            );
            return;
        }
        let title = session.title.as_deref().unwrap_or(&session.id.0);
        let title = format!("Delete for good: {title}");
        let sessions = sessions.clone();
        let typed = self.ui.picking().unwrap_or_default().0;
        let items = vec![item("No", ""), item("Yes, delete it", "")];
        self.show(&title, items, 0, List::Delete(sessions, index, typed));
    }

    fn is_deleted(&mut self, id: &SessionId, now: Instant) {
        let picking = self.ui.picking();
        let sessions = match self.list.as_mut().filter(|_| picking.is_some()) {
            Some(List::Sessions(sessions) | List::Delete(sessions, ..)) => sessions,
            _ => return self.ui.say("the session is deleted", now),
        };
        let Some(gone) = sessions.iter().position(|session| session.id == *id) else {
            return;
        };
        let title = sessions.remove(gone).title.unwrap_or_else(|| id.0.clone());
        let title = SafeText::one_line(&title);
        self.ui.say(format!("the session is deleted: {title}"), now);
        // The user may have gone on to another one, or be asked about it.
        let after = |at: usize| at - usize::from(at > gone);
        match (self.list.take(), picking) {
            (Some(List::Sessions(sessions)), Some((typed, chosen))) => {
                let at = chosen.map_or(0, after);
                self.show_sessions(sessions, at, &typed);
                let is_empty = self
                    .ui
                    .picking()
                    .is_some_and(|(_, chosen)| chosen.is_none());
                if let Some(List::Sessions(sessions)) = self.list.take_if(|_| is_empty) {
                    // It was the last one that the user has searched.
                    self.show_sessions(sessions, at, "");
                }
            }
            (Some(List::Delete(sessions, at, typed)), _) if at == gone => {
                self.show_sessions(sessions, at, &typed);
            }
            (Some(List::Delete(sessions, at, typed)), _) => {
                self.list = Some(List::Delete(sessions, after(at), typed));
            }
            (list, _) => self.list = list,
        }
    }

    /// The list with the text that the user has typed to search in it.
    fn show_sessions(&mut self, sessions: Vec<SessionSummary>, chosen: usize, typed: &str) {
        let ours = &self.state.cwd;
        let items = sessions.iter().map(|session| {
            // To the minute, the rest is noise.
            let updated = session.updated.as_deref().unwrap_or_default();
            let time = clock::local(updated).unwrap_or_else(|| updated.into());
            let mut detail = time;
            if let Some(size) = session.size {
                detail.push_str(&format!("  {}", megabytes(size)));
            }
            if session.cwd != *ours {
                detail.push_str(&format!("  {}", session.cwd.display()));
            }
            if Some(&session.id) == self.state.session_id() {
                detail.push_str("  this one");
            }
            item(session.title.as_deref().unwrap_or(&session.id.0), &detail)
        });
        let items: Vec<_> = items.collect();
        let title = match sessions
            .iter()
            .map(|session| session.size)
            .sum::<Option<u64>>()
        {
            Some(all) if all > 0 => format!("Sessions, {}", megabytes(all)),
            _ => "Sessions".into(),
        };
        let mut picker = Picker::new(&title, items, 0);
        picker.search(typed, chosen);
        picker.can_delete = self.state.features.delete_sessions;
        self.ui.pick(picker);
        self.list = Some(List::Sessions(sessions));
    }

    /// The user chose something from the list.
    fn picked(&mut self, index: usize, now: Instant) -> io::Result<()> {
        match self.list.take() {
            Some(List::Sessions(sessions)) => {
                if let Some(session) = sessions.into_iter().nth(index) {
                    self.open(Open::Load(session.id, session.cwd, session.title), now);
                }
            }
            Some(List::Options(options)) => {
                if let Some(option) = options.into_iter().nth(index) {
                    self.show_choices(option);
                }
            }
            Some(List::Choices(option)) => {
                if let Some(choice) = option.choices.into_iter().nth(index) {
                    self.set_option(option.id, choice.value, now);
                }
            }
            Some(List::Places(places)) => {
                if let Some(place) = places.into_iter().nth(index) {
                    self.prompt(place.command, now);
                    self.type_in = place.prompt;
                }
            }
            Some(List::Overwrite(path)) => {
                if index == 1 {
                    self.save(path, true, now);
                }
            }
            Some(List::Delete(sessions, at, typed)) => {
                if index == 1
                    && let Some(session) = sessions.get(at)
                {
                    let id = session.id.clone();
                    self.submit(Command::DeleteSession { id }, now);
                }
                // It goes from the list when it is gone.
                self.show_sessions(sessions, at, &typed);
            }
            Some(List::Status(fields)) => {
                let field = fields.get(index);
                let action = field.and_then(|field| self.ui.use_field(*field, &self.state));
                if let Some(action) = action {
                    self.act(action, now)?;
                }
            }
            Some(List::Views(_, epoch) | List::Stop(_, epoch)) if epoch != self.state.epoch => {
                self.ui.say("that list was of another session", now);
            }
            Some(List::Views(views, _)) => {
                if let Some(view) = views.into_iter().nth(index) {
                    self.close_side();
                    let is_there = view.is_none_or(|block| self.state.watch(block));
                    self.ui.watch(&self.state, view.filter(|_| is_there));
                }
            }
            Some(List::Stop(views, _)) => {
                if let Some(block) = views.into_iter().nth(index).flatten() {
                    self.stop_helper(block, now);
                }
            }
            Some(List::Help(texts)) => self.type_in = texts.into_iter().nth(index).flatten(),
            Some(List::NoSessions) | None => {}
        }
        Ok(())
    }

    // ----- files and the clipboard -----

    fn copy(&mut self, text: String, now: Instant) -> io::Result<()> {
        let copy = Copy::new(&text);
        if let Some(sequence) = &copy.sequence {
            self.terminal.write(sequence)?;
        }
        copy.run_program(text, |command| {
            let _one = one_start();
            command.spawn()
        });
        self.ui.say(copy.message, now);
        Ok(())
    }

    /// The file for `/save`, in the directory of the session.
    fn save_path(&self, name: Option<String>) -> PathBuf {
        let Some(name) = name else {
            let id = self.state.session_id().map_or("session", |id| &id.0);
            // The id comes from the agent.
            let is_safe = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
            let id: String = id.chars().filter(is_safe).take(64).collect();
            return self.state.cwd.join(format!("yach-{id}.md"));
        };
        match (name.strip_prefix("~/"), std::env::home_dir()) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => self.state.cwd.join(name),
        }
    }

    fn save(&mut self, path: PathBuf, overwrite: bool, now: Instant) {
        let text = export::markdown(&self.state);
        match write_private(&path, &text, overwrite) {
            Ok(()) => {
                self.saved = Some(progress(&self.state));
                let short = path.strip_prefix(&self.state.cwd).unwrap_or(&path);
                let text = format!("saved to {}", short.display());
                self.ui.say(SafeText::one_line(&text).as_str(), now);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let short = path.strip_prefix(&self.state.cwd).unwrap_or(&path);
                let title = format!("{} exists", short.display());
                let items = vec![item("Keep it", ""), item("Overwrite it", &leads_to(&path))];
                self.show(&title, items, 0, List::Overwrite(path));
            }
            Err(err) => {
                let text = format!("cannot save: {err}: {}", path.display());
                self.ui.say(SafeText::one_line(&text).as_str(), now);
            }
        }
    }

    // ----- commands to the agent -----

    /// Start or load a session if one is wanted, and send the next prompt when the
    /// agent is free.
    fn send_next(&mut self, now: Instant) {
        if let Some(command) = self.state.next_session() {
            self.submit(command, now);
        }
        if let Some(command) = self.state.next_prompt(now) {
            self.submit(command, now);
        }
        while let Some(command) = self.state.next_steer() {
            self.submit(command, now);
        }
        if let Some(command) = self.state.side.as_mut().and_then(|s| s.next_prompt(now)) {
            self.submit(command, now);
        }
        while let Some(command) = self.state.side.as_mut().and_then(|s| s.next_steer()) {
            self.submit(command, now);
        }
    }

    /// Whether the agent took it.
    fn submit(&mut self, command: Command, now: Instant) -> bool {
        let to = match &command {
            Command::Prompt { session, .. }
            | Command::Run { session, .. }
            | Command::Steer { session, .. } => Some(session),
            _ => None,
        };
        let is_aside = to.is_some() && to == self.state.addressed().session.as_ref();
        let is_aside = is_aside && self.state.side.is_some();
        let prompt = match &command {
            Command::Prompt { text, .. } => Some(text.clone()),
            Command::Run { command, .. } => Some(format!("!{command}")),
            _ => None,
        };
        let steer = match &command {
            Command::Steer { id, .. } => Some(*id),
            _ => None,
        };
        let opens = matches!(
            command,
            Command::NewSession { .. } | Command::LoadSession { .. }
        );
        let Err(err) = self.agents.submit(command) else {
            return true;
        };
        let state = match &mut self.state.side {
            Some(side) if is_aside => side,
            _ => &mut self.state,
        };
        if let Some(id) = steer {
            // It waits for the end of the turn.
            state.not_steered(id);
            return false;
        }
        if let Some(text) = prompt {
            state.not_sent(text);
            self.give_back |= !is_aside;
        }
        if opens {
            self.state.not_opened(&err.to_string());
            self.give_back = true;
        } else if err != BackendError::Closed || !self.is_closing() {
            self.ui.say(err.to_string(), now);
        }
        false
    }

    /// The agent is gone, but that event is still on its way.
    fn is_closing(&self) -> bool {
        !matches!(self.state.phase, Phase::Closed(_))
    }
}

fn item(name: &str, detail: &str) -> Item {
    Item {
        name: name.into(),
        detail: detail.into(),
    }
}

/// Small ones have a size too.
fn megabytes(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} KB", bytes.div_ceil(1000)),
        _ => format!("{}.{} MB", bytes / 1_000_000, bytes / 100_000 % 10),
    }
}

/// What is replaced, if that is another file. The agent could have made the link.
fn leads_to(path: &Path) -> String {
    let real = path.canonicalize().ok().filter(|_| path.is_symlink());
    real.map_or_else(String::new, |real| {
        format!("it is a link to {}", real.display())
    })
}

/// Write a file that only the user can read. The old one stays until the new one is
/// complete.
fn write_private(path: &Path, text: &str, overwrite: bool) -> io::Result<()> {
    if !overwrite {
        let mut file = log::create_private(path)?;
        return file.write_all(text.as_bytes());
    }
    // A link stays a link.
    let path = path.canonicalize()?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let new = path.with_file_name(name);
    let mut options = std::fs::OpenOptions::new();
    let options = options.write(true).create_new(true).mode(0o600);
    let written = options
        .open(&new)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&new, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    written
}

/// What is printed at the end. With a directory in rescue the transcript is written
/// there.
fn summary(state: &State, time: Duration, options: &Options, rescue: Option<&Path>) -> String {
    let mut lines = Vec::new();
    if !state.blocks.iter().any(|b| b.kind == Kind::Prompt) {
        // Nothing was said.
        return String::new();
    }
    if let Some(title) = &state.title {
        lines.push(title.clone());
    }
    let prompts = match state.turns {
        0 => "No new prompts".into(),
        1 => "1 prompt".into(),
        n => format!("{n} prompts"),
    };
    let mut work = format!("{prompts} in {}", duration(time, false));
    if let Some(used) = state.usage.used {
        work.push_str(&format!(", {used} tokens in the context"));
    }
    if let Some(cost) = &state.usage.cost {
        work.push_str(&format!(", {:.2} {}", cost.amount, cost.currency));
    }
    lines.push(work);
    if !state.changed.is_empty() {
        const MOST: usize = 20;
        lines.push("Files the agent says it changed:".into());
        let names = state.changed.iter().take(MOST);
        // Some agents send whole paths, others not.
        let short = |name: &String| {
            let path = Path::new(name);
            let path = path.strip_prefix(&state.cwd).unwrap_or(path);
            format!("  {}", path.display())
        };
        lines.extend(names.map(short));
        if state.changed.len() > MOST {
            lines.push(format!("  and {} more", state.changed.len() - MOST));
        }
    }
    if let Some(id) = state.session_id() {
        lines.push(format!("Session {}", id.0));
        if state.features.load_session {
            let mut command = format!("yach --resume {}", quoted(&id.0));
            for part in &options.agent {
                command.push_str(&format!(" {}", quoted(part)));
            }
            if state.cwd != options.cwd {
                let cwd = quoted(&state.cwd.to_string_lossy());
                command = format!("cd {cwd} && {command}");
            }
            lines.push(format!("Go on with: {command}"));
        }
    }
    if let Some(dir) = rescue {
        let path = dir.join(format!("transcript-{}.md", log::unique()));
        lines.push(
            match write_private(&path, &export::markdown(state), false) {
                Ok(()) => format!("The transcript is in {}", path.display()),
                Err(err) => format!("cannot write the transcript to {}: {err}", path.display()),
            },
        );
    }
    let mut out = String::new();
    for line in lines {
        // Titles, names and ids come from the agent.
        out.push_str(SafeText::one_line(&line).as_str());
        out.push('\n');
    }
    out
}

/// A word for the shell.
fn quoted(word: &str) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c);
    if !word.is_empty() && word.chars().all(is_plain) {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The message when the program of the agent does not start.
pub fn cannot_start(command: &[String], err: &io::Error) -> String {
    let program = command.first().map_or("", String::as_str);
    format!(
        "cannot start the agent {program:?}: {err}. Install it, or name another one with --agent or after --"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cost, Features, MessageId, Role, ToolId, ToolKind, ToolPatch, Usage};
    use crate::model::{Location, ToolStatus};

    #[test]
    fn words_for_the_shell() {
        for word in ["abc", "a b", "it's", "", "$(x)", "-r", "a;b", "\\"] {
            let mut sh = std::process::Command::new("sh");
            let script = format!("printf %s {}", quoted(word));
            let out = sh.args(["-c", &script]).output().unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), word);
        }
        assert_eq!(quoted("20261223_1"), "20261223_1");
    }

    /// Requirement M7: what an agent says cannot do anything to the shell's screen.
    #[test]
    fn what_is_printed_at_the_end() {
        let now = Instant::now();
        let session = SessionId("s 1\x1b[2J".into());
        let mut state = State::new("/work".into());
        let options = Options {
            cwd: "/home".into(),
            agent: vec!["--".into(), "my agent".into(), "acp".into()],
            ..Options::default()
        };
        let show = |state: &State| summary(state, Duration::from_secs(75), &options, None);
        state.apply(
            AgentEvent::Ready {
                agent: Default::default(),
                features: Features {
                    load_session: true,
                    ..Features::default()
                },
            },
            now,
        );
        assert!(state.next_session().is_some());
        let started = AgentEvent::SessionStarted {
            session: session.clone(),
        };
        state.apply(started, now);
        assert_eq!(show(&state), "", "nothing was said");
        state.queue.push_back("hi".to_string().into());
        assert!(state.next_prompt(now).is_some());
        for event in [
            AgentEvent::Title {
                session: session.clone(),
                title: Some("Fix\n\x1b]0;x\x07it".into()),
            },
            AgentEvent::Text {
                session: session.clone(),
                role: Role::Agent,
                message: Some(MessageId("m".into())),
                text: "x".into(),
            },
            AgentEvent::Tool {
                session: session.clone(),
                id: ToolId("t".into()),
                patch: ToolPatch {
                    kind: Some(ToolKind::Edit),
                    status: Some(ToolStatus::Completed),
                    locations: Some(vec![Location {
                        path: "/work/a\x1bb.rs".into(),
                        line: None,
                    }]),
                    ..ToolPatch::default()
                },
            },
            AgentEvent::Usage {
                session: session.clone(),
                usage: Usage {
                    used: Some(5),
                    size: None,
                    cost: Some(Cost {
                        amount: 1.0,
                        currency: "USD\x07".into(),
                    }),
                    mark: None,
                },
            },
        ] {
            state.apply(event, now);
        }
        let shown = show(&state);
        assert!(
            shown.chars().all(|c| !c.is_control() || c == '\n'),
            "{shown}"
        );
        for part in [
            "1 prompt in 1m15s, 5 tokens in the context, 1.00 USD",
            "  a\u{fffd}b.rs",
            "Go on with: cd /work && yach --resume 's 1\u{fffd}[2J' -- 'my agent' acp",
        ] {
            assert!(shown.contains(part), "{part:?} in\n{shown}");
        }
    }

    #[test]
    fn overwriting_keeps_links_and_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("yach-save-{}", log::unique()));
        std::fs::create_dir(&dir).unwrap();
        let (file, link) = (dir.join("a.md"), dir.join("link.md"));
        write_private(&file, "one", false).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let err = write_private(&link, "two", false).unwrap_err();
        let real = file.canonicalize().unwrap();
        assert_eq!(
            leads_to(&link),
            format!("it is a link to {}", real.display())
        );
        assert_eq!(leads_to(&file), "");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
        write_private(&link, "two", true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        assert!(link.symlink_metadata().unwrap().is_symlink());
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "nothing left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
