//! Connects an agent with the outside.

use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::backend::{Backend, EventSink};
use crate::model::state::{Level, State};
use crate::model::{AgentEvent, Command};
use crate::sys;
use crate::ui::clipboard::Copy;
use crate::ui::editor::{EditorBox, Parts};
use crate::ui::terminal::{self, Input, Terminal};
use crate::ui::{Action, Ui};

pub mod print;

/// Events that may wait. A fast agent has to wait for the screen, not fill memory.
const QUEUE: usize = 1024;

/// The time between two frames.
const FRAME: Duration = Duration::from_millis(16);

/// The longest time to take events before drawing.
const WORK: Duration = Duration::from_millis(8);

/// How long the agent has to clean up.
const GRACE: Duration = Duration::from_secs(3);

/// What wakes the main thread.
enum Wake {
    Agent(AgentEvent),
    /// `None` when the terminal is gone.
    Input(Option<Input>),
    Signal(u8),
}

/// Run the user interface until the user quits. Start makes the agent. The error is
/// a message for the user.
pub fn run(
    start: impl FnOnce(EventSink) -> Result<Box<dyn Backend>, String>,
    cwd: &Path,
) -> Result<(), String> {
    if let Some(why) = terminal::missing() {
        return Err(format!(
            "{why}. For one answer without the interface use yach --print"
        ));
    }
    keep_panic_message();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_inside(start, cwd)));
    // The terminal is normal again here.
    let message = PANIC.lock().unwrap_or_else(PoisonError::into_inner).take();
    match (result, message) {
        (Ok(result), None) => result,
        (Ok(Err(err)), Some(_)) => Err(err),
        (_, message) => Err(format!(
            "internal error, please report it: {}",
            message.unwrap_or_default()
        )),
    }
}

/// What a panic said. The screen is the wrong place while the interface runs.
static PANIC: Mutex<Option<String>> = Mutex::new(None);

fn keep_panic_message() {
    std::panic::set_hook(Box::new(|info| {
        let mut message = PANIC.lock().unwrap_or_else(PoisonError::into_inner);
        // The first one is the cause.
        message.get_or_insert_with(|| info.to_string());
    }));
}

fn run_inside(
    start: impl FnOnce(EventSink) -> Result<Box<dyn Backend>, String>,
    cwd: &Path,
) -> Result<(), String> {
    let (sender, events) = mpsc::sync_channel(QUEUE);
    let to_agent = sender.clone();
    let sink = Box::new(move |event| drop(to_agent.send(Wake::Agent(event))));
    // Before the terminal changes, so that its error can be read.
    let backend = start(sink)?;
    let terminal = watch_signals(sender.clone())
        .and_then(|()| Terminal::start(move |input| drop(sender.send(Wake::Input(input)))));
    let terminal = match terminal {
        Ok(terminal) => terminal,
        Err(err) => {
            drop(events);
            backend.shutdown(GRACE);
            return Err(format!("cannot use the terminal: {err}"));
        }
    };
    let mut app = App {
        events,
        state: State::new(cwd.to_path_buf()),
        ui: Ui::new(terminal::look()),
        terminal,
        backend,
    };
    let ended = app.run();
    let App {
        events,
        terminal,
        backend,
        ..
    } = app;
    // In this order: the input thread may wait for a place in the queue, and the
    // terminal waits for that thread. Then the user has the terminal back while the
    // agent cleans up.
    drop(events);
    drop(terminal);
    backend.shutdown(GRACE);
    ended.map_err(|err| format!("cannot write to the terminal: {err}"))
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

/// The order of the fields matters after a panic, see the end of [`run_inside`].
struct App {
    events: Receiver<Wake>,
    state: State,
    ui: Ui,
    terminal: Terminal,
    backend: Box<dyn Backend>,
}

impl App {
    fn run(&mut self) -> io::Result<()> {
        let mut parts = Parts::default();
        let mut editor = EditorBox::new(&mut parts, "> ")?;
        let mut size = self.terminal.size();
        let mut last_frame: Option<Instant> = None;
        let mut dirty = true;
        loop {
            let now = Instant::now();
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
            let first = match wait {
                Some(wait) => self.events.recv_timeout(wait),
                None => self.events.recv().map_err(RecvTimeoutError::from),
            };
            dirty = true;
            let mut next = match first {
                Ok(wake) => Some(wake),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };
            let begin = Instant::now();
            while let Some(wake) = next {
                let now = Instant::now();
                match wake {
                    Wake::Agent(event) => {
                        self.state.apply(event, now);
                        self.send_next(now);
                    }
                    Wake::Signal(signal) if i32::from(signal) == sys::SIGWINCH => {
                        size = self.terminal.size();
                        // Also if it is the same: it may have been another one
                        // for a moment, and the terminal cut off what did not fit.
                        self.ui.redraw();
                    }
                    Wake::Signal(_) | Wake::Input(None) => return Ok(()),
                    Wake::Input(Some(input)) => {
                        for (event, more) in Ui::input(input) {
                            let action =
                                self.ui.event(event, more, &self.state, &mut editor, now)?;
                            match action {
                                None => {}
                                Some(Action::Quit) => return Ok(()),
                                Some(Action::Submit(text)) => {
                                    drop(editor);
                                    parts.remember(&text);
                                    editor = EditorBox::new(&mut parts, "> ")?;
                                    self.state.queue.push_back(text);
                                    self.send_next(now);
                                }
                                Some(Action::ClearPrompt) => {
                                    drop(editor);
                                    editor = EditorBox::new(&mut parts, "> ")?;
                                }
                                Some(Action::Cancel) => {
                                    if let Some(command) = self.state.cancel() {
                                        self.submit(command);
                                    }
                                    // They were meant to follow an answer.
                                    for text in self.state.queue.drain(..) {
                                        if !editor.is_empty() {
                                            editor.paste("\n")?;
                                        }
                                        editor.paste(&text)?;
                                    }
                                }
                                Some(action) => self.act(action, now)?,
                            }
                        }
                    }
                }
                next = if begin.elapsed() < WORK {
                    self.events.try_recv().ok()
                } else {
                    None
                };
            }
        }
    }

    /// The actions that do not change the editor.
    fn act(&mut self, action: Action, now: Instant) -> io::Result<()> {
        match action {
            Action::Answer(answer) => {
                if let Some(command) = self.state.answer(answer) {
                    self.submit(command);
                }
            }
            Action::Copy(text) => {
                let copy = Copy::new(&text);
                if let Some(sequence) = &copy.sequence {
                    self.terminal.write(sequence)?;
                }
                copy.run_program(text);
                self.ui.say(copy.message, now);
            }
            Action::ToggleMouse => {
                let on = !self.terminal.has_mouse();
                self.terminal.set_mouse(on)?;
                self.ui.set_mouse(on);
                if on {
                    self.ui.say("mouse on", now);
                }
            }
            Action::UseKitty => self.terminal.use_kitty()?,
            Action::Redraw => self.ui.redraw(),
            // The event loop has done these.
            Action::Quit | Action::Submit(_) | Action::ClearPrompt | Action::Cancel => {}
        }
        Ok(())
    }

    /// Start a session when the agent is ready, and send the next prompt when it is
    /// free.
    fn send_next(&mut self, now: Instant) {
        if self.state.needs_session() {
            let cwd = self.state.cwd.clone();
            self.submit(Command::NewSession { cwd });
        }
        if let Some(command) = self.state.next_prompt(now) {
            self.submit(command);
        }
    }

    fn submit(&mut self, command: Command) {
        let is_prompt = matches!(command, Command::Prompt { .. });
        if let Err(err) = self.backend.submit(command) {
            if is_prompt {
                self.state.turn = None;
            }
            self.state.notice(Level::Error, &err.to_string());
        }
    }
}

/// The message when the program of the agent does not start.
pub fn cannot_start(command: &[String], err: &io::Error) -> String {
    let program = command.first().map_or("", String::as_str);
    format!("cannot start the agent {program:?}: {err}. Install it, or name another one after --")
}
