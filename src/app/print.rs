//! `yach --print`: one prompt, the answer goes to stdout.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::backend::{Backend, BackendError};
use crate::model::{
    AgentEvent, CloseReason, Command, MessageId, PermissionAnswer, PermissionAsk, PermissionKind,
    Role, StopReason, TurnState,
};
use crate::sys;
use crate::ui::sanitize::SafeText;

/// How long the agent has to clean up.
const GRACE: Duration = Duration::from_secs(3);

/// Events that may wait for a slow stdout.
const QUEUE: usize = 1024;

/// The agent, until somebody stops it.
type Running = Arc<Mutex<Option<Box<dyn Backend>>>>;

/// Send the prompt to the agent that start gives, and print the answer. The error is a
/// message for the user.
pub fn run(prompt: &str, mut start: super::Start, cwd: &Path) -> Result<(), String> {
    let mut signals = sys::catch_signals(&[sys::SIGINT, sys::SIGTERM, sys::SIGHUP])
        .map_err(|err| format!("cannot handle signals: {err}"))?;
    let (sender, events) = mpsc::sync_channel(QUEUE);
    let sink = Box::new(move |event| drop(sender.send(event)));
    let running: Running = Arc::new(Mutex::new(Some(start(sink)?)));

    // This stops the agent also when the main thread waits for stdout.
    let to_stop = Arc::clone(&running);
    let on_signal = thread::spawn(move || {
        let mut signal = [0];
        if signals.read_exact(&mut signal).is_ok() {
            if !stop(&to_stop) {
                // The main thread stops it, and is over soon. If not, this is.
                thread::sleep(Duration::from_secs(10));
            }
            std::process::exit(128 + i32::from(signal[0]));
        }
    });

    let mut printer = Printer {
        out: io::stdout(),
        prompt,
        cwd,
        running: &running,
        message: None,
        at_line_start: true,
    };
    let mut result = Err("the agent stopped".to_string());
    for event in &events {
        if let Some(end) = printer.event(event) {
            result = end;
            break;
        }
    }
    if !stop(&running) {
        // The other thread stops the agent, it also ends the program.
        let _ = on_signal.join();
    }
    result
}

/// Stop the agent. False if somebody else does.
fn stop(running: &Running) -> bool {
    let agent = running
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    match agent {
        Some(agent) => {
            agent.shutdown(GRACE);
            true
        }
        None => false,
    }
}

struct Printer<'a, W> {
    out: W,
    prompt: &'a str,
    cwd: &'a Path,
    running: &'a Running,
    /// The message that is being printed.
    message: Option<MessageId>,
    at_line_start: bool,
}

impl<W: Write> Printer<'_, W> {
    /// Take an event. Returns the result when it was the last one of interest.
    fn event(&mut self, event: AgentEvent) -> Option<Result<(), String>> {
        let done = match event {
            AgentEvent::Ready { .. } => self.submit(Command::NewSession {
                cwd: self.cwd.to_path_buf(),
            }),
            AgentEvent::SessionStarted { session } => self.submit(Command::Prompt {
                session,
                text: self.prompt.to_string(),
            }),
            AgentEvent::Text {
                role: Role::Agent,
                message,
                text,
                ..
            } => self.print(message, &text),
            AgentEvent::Places { places, .. } => {
                self.print(None, &crate::model::Place::list(&places))
            }
            AgentEvent::Permission { request, ask, .. } => {
                let what = if ask.question.is_some() {
                    "answered"
                } else {
                    "allowed"
                };
                note(&format!("not {what}: {}", title(&ask)));
                let answer = reject(&ask);
                self.submit(Command::AnswerPermission { request, answer })
            }
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            } => {
                let ended = self.end_line();
                return Some(ended.and_then(|()| check(reason)));
            }
            AgentEvent::Failed { message, .. } => Err(message),
            AgentEvent::Warning(text) => {
                note(&text);
                Ok(())
            }
            AgentEvent::Closed(reason) => Err(match reason {
                CloseReason::Stopped => "the agent stopped".into(),
                CloseReason::Failed { message, stderr } if stderr.is_empty() => message,
                CloseReason::Failed { message, stderr } => {
                    format!("{message}. It said:\n{}", stderr.join("\n"))
                }
            }),
            _ => Ok(()),
        };
        done.err().map(Err)
    }

    fn submit(&self, command: Command) -> Result<(), String> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        match running.as_mut().map(|agent| agent.submit(command)) {
            // It is being stopped, or stopped by itself: Closed says why.
            None | Some(Ok(()) | Err(BackendError::Closed)) => Ok(()),
            Some(Err(err)) => Err(err.to_string()),
        }
    }

    fn print(&mut self, message: Option<MessageId>, text: &str) -> Result<(), String> {
        if message != self.message {
            self.end_line()?;
            self.message = message;
        }
        let text = SafeText::new(text);
        if let Some(last) = text.as_str().chars().next_back() {
            self.at_line_start = last == '\n';
        }
        self.write(text.as_str())
    }

    fn end_line(&mut self) -> Result<(), String> {
        if self.at_line_start {
            return Ok(());
        }
        self.at_line_start = true;
        self.write("\n")
    }

    fn write(&mut self, text: &str) -> Result<(), String> {
        let written = self.out.write_all(text.as_bytes());
        written
            .and_then(|()| self.out.flush())
            .map_err(|err| format!("cannot write the answer: {err}"))
    }
}

fn check(reason: StopReason) -> Result<(), String> {
    Err(match reason {
        StopReason::Done => return Ok(()),
        StopReason::MaxTokens => "the answer is cut off, it reached the token limit".into(),
        StopReason::MaxRequests => "the agent stopped, it reached its limit of requests".into(),
        StopReason::Refused => "the agent refused to answer".into(),
        StopReason::Cancelled => "the agent cancelled the prompt".into(),
        StopReason::Other(why) => format!("the agent stopped: {why}"),
        StopReason::Error(why) => why,
    })
}

/// Nobody is there to ask, so the answer is no.
fn reject(ask: &PermissionAsk) -> PermissionAnswer {
    let no = ask
        .options
        .iter()
        .find(|option| option.kind == PermissionKind::RejectOnce);
    no.map_or(PermissionAnswer::Cancelled, |option| {
        PermissionAnswer::Option(option.id.clone())
    })
}

fn title(ask: &PermissionAsk) -> String {
    let title = ask.details.title.as_deref().unwrap_or("a tool");
    title.lines().next().unwrap_or_default().to_string()
}

fn note(text: &str) {
    // Nothing to do when stderr is gone.
    let _ = writeln!(io::stderr(), "yach: {}", SafeText::new(text));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PermissionOption, ToolId, ToolPatch};

    #[test]
    fn never_allows_anything() {
        let ask = |kinds: &[PermissionKind]| PermissionAsk {
            question: None,
            from: None,
            tool: ToolId("t".into()),
            details: ToolPatch::default(),
            options: kinds
                .iter()
                .map(|kind| PermissionOption {
                    id: format!("{kind:?}"),
                    name: "reject".into(),
                    kind: *kind,
                })
                .collect(),
        };
        use PermissionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce, Unknown};
        let answer = reject(&ask(&[AllowAlways, AllowOnce, RejectOnce, RejectAlways]));
        assert_eq!(answer, PermissionAnswer::Option("RejectOnce".into()));
        // Not for all times, that is for the user to say.
        for kinds in [&[AllowOnce, RejectAlways][..], &[Unknown], &[]] {
            assert_eq!(reject(&ask(kinds)), PermissionAnswer::Cancelled);
        }
    }
}
