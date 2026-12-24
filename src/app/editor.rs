//! The user's own editor for a long prompt.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use super::{App, Wake, take_terminal};
use crate::process::one_start;
use crate::sys;
use crate::ui::pasted;
use crate::ui::sanitize::SafeText;

/// How often to look whether the editor has ended.
const TICK: Duration = Duration::from_millis(30);

/// How long the editor may take to end after a signal. It has to leave the terminal as it was.
const GRACE: Duration = Duration::from_secs(1);

/// More is no prompt, and our own editor would be slow with it.
const MOST: u64 = 1024 * 1024;

/// The editor as git finds it. It can have arguments.
fn name() -> String {
    let set = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    set("VISUAL")
        .or_else(|| set("EDITOR"))
        .unwrap_or_else(|| "vi".into())
}

/// A file with this text that only the user can read.
fn file(text: &str) -> io::Result<PathBuf> {
    let time = crate::clock::utc(std::time::SystemTime::now()).replace(['-', ':'], "");
    let name = format!("yach-prompt-{}-{time}.md", std::process::id());
    let path = std::env::temp_dir().join(name);
    let mut options = OpenOptions::new();
    let mut file = options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    // As text files are. The last one goes away again when this is read.
    let end = if text.is_empty() { "" } else { "\n" };
    let written = file.write_all(format!("{text}{end}").as_bytes());
    if let Err(err) = written {
        let _ = fs::remove_file(&path);
        return Err(err);
    }
    Ok(path)
}

fn text_in(path: &Path) -> io::Result<String> {
    if fs::metadata(path)?.len() > MOST {
        let text = format!("it is larger than {} MiB", MOST >> 20);
        return Err(io::Error::other(text));
    }
    let text = pasted(&fs::read(path)?);
    // Editors end the last line.
    Ok(text.strip_suffix('\n').unwrap_or(&text).into())
}

impl App {
    /// Let the user go on with this text in their editor. Returns what it is after that. The
    /// error is only for the terminal: with any other problem the text stays.
    pub(super) fn edit(&mut self, text: &str, now: Instant) -> io::Result<String> {
        let editor = name();
        let edited = match file(text) {
            Ok(path) => {
                let ended = self.with_terminal(&editor, &path);
                if ended.is_err() {
                    let _ = fs::remove_file(&path);
                }
                let edited = ended?.and_then(|status| {
                    if status.success() {
                        text_in(&path)
                    } else {
                        Err(io::Error::other(format!("{editor} ended with {status}")))
                    }
                });
                let _ = fs::remove_file(&path);
                edited
            }
            Err(err) => Err(err),
        };
        Ok(edited.unwrap_or_else(|err| {
            let why = format!("the prompt is as it was: {err}");
            self.ui.say(SafeText::one_line(&why).as_str(), now);
            text.into()
        }))
    }

    /// The outer error is for our terminal, the inner one for the editor.
    fn with_terminal(&mut self, editor: &str, path: &Path) -> io::Result<io::Result<ExitStatus>> {
        // The input thread may wait for a place in the queue.
        while !self.terminal.stop_reading() {
            if let Ok(wake) = self.events.recv_timeout(TICK) {
                self.early.push_back(wake);
            }
        }
        self.terminal.leave();
        let modes = sys::TerminalModes::now()?;
        // A shell takes the arguments apart, and finds the program. With exec it is our child,
        // and gets the signal.
        let mut command = Command::new("sh");
        command.args(["-c", &format!("exec {editor} \"$1\""), "sh"]);
        command.arg(path);
        let started = {
            let _one = one_start();
            command.spawn()
        };
        let ended = started.and_then(|child| self.wait_for(child));
        // One that was killed leaves its own.
        modes.restore()?;
        if !self.is_over {
            self.terminal = take_terminal(self.agents.events.clone())?;
            self.ui.redraw();
        }
        Ok(ended)
    }

    /// The agent goes on meanwhile.
    fn wait_for(&mut self, mut child: Child) -> io::Result<ExitStatus> {
        // First what came before.
        let early = std::mem::take(&mut self.early);
        for wake in early {
            self.meanwhile(wake);
        }
        let mut end = None;
        loop {
            if self.is_over {
                let end = *end.get_or_insert_with(|| {
                    sys::terminate(&child);
                    Instant::now() + GRACE
                });
                if Instant::now() > end {
                    child.kill()?;
                    return child.wait();
                }
            }
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            match self.events.recv_timeout(TICK) {
                Ok(wake) => self.meanwhile(wake),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return child.wait(),
            }
        }
    }

    fn meanwhile(&mut self, wake: Wake) {
        match wake {
            Wake::Agent(number, event) if number == self.agents.number => {
                self.agent_event(event, Instant::now());
            }
            Wake::Agent(..) => {}
            // Ctrl-C was for the editor, and the size is looked at after it.
            Wake::Signal(signal) if [sys::SIGINT, sys::SIGWINCH].contains(&i32::from(signal)) => {}
            Wake::Signal(_) => self.is_over = true,
            Wake::Input(_) => self.early.push_back(wake),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_text_goes_there_and_back() {
        for text in ["", "a", "a\nb\n", "\tä"] {
            let path = file(text).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            let back = text_in(&path);
            fs::remove_file(&path).unwrap();
            assert_eq!((back.unwrap().as_str(), mode & 0o777), (text, 0o600));
        }
    }
}
