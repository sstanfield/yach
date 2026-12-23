//! Start, watch and stop a child process with everything it starts.

use std::io;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::sys;

/// How often to look whether processes are gone, while stopping only.
const POLL: Duration = Duration::from_millis(10);

/// How long to wait for processes to go after `SIGKILL`.
const KILL_WAIT: Duration = Duration::from_secs(1);

/// A child process in a session of its own.
#[derive(Debug)]
pub struct Process {
    child: Child,
}

/// The pipes to a child process.
#[derive(Debug)]
pub struct Pipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

impl Process {
    /// Start command (the program and its arguments) in the directory cwd.
    pub fn start(command: &[String], cwd: &Path) -> io::Result<(Self, Pipes)> {
        let Some((program, args)) = command.split_first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the command is empty",
            ));
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        sys::new_session(&mut command);
        let mut child = command.spawn()?;
        match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
            (Some(stdin), Some(stdout), Some(stderr)) => Ok((
                Self { child },
                Pipes {
                    stdin,
                    stdout,
                    stderr,
                },
            )),
            // They are always there after Stdio::piped.
            _ => Err(io::Error::other("no pipes to the process")),
        }
    }

    /// The process id. Also the id of its session.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// A function that returns when the process has exited, for another thread.
    pub fn exit_waiter(&self) -> impl FnOnce() + Send + 'static {
        let pid = self.id();
        // It fails when stop() was faster, then the process is gone as well.
        move || drop(sys::wait_for_exit(pid))
    }

    /// Stop the process and everything it started that is still in its session.
    ///
    /// Waits up to `exit` for it to end by itself: the caller has closed its
    /// stdin, and agents clean up best on their own. Then everything left gets
    /// `SIGTERM`, and `SIGKILL` after `term`.
    pub fn stop(mut self, exit: Duration, term: Duration) -> io::Result<ExitStatus> {
        let session = self.id();
        let mut status = None;
        let deadline = Instant::now() + exit;
        loop {
            status = status.or(self.child.try_wait()?);
            if status.is_some() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(POLL);
        }
        for (signal, wait) in [(sys::SIGTERM, term), (sys::SIGKILL, KILL_WAIT)] {
            let deadline = Instant::now() + wait;
            let mut left = sys::signal_session(session, signal);
            while left > 0 && Instant::now() < deadline {
                thread::sleep(POLL);
                // Reaps it, the others belong to init.
                status = status.or(self.child.try_wait()?);
                left = if signal == sys::SIGKILL {
                    // Again: one may have started another just before.
                    sys::signal_session(session, signal)
                } else {
                    sys::session_members(session).len()
                };
            }
        }
        match status {
            Some(status) => Ok(status),
            None => self.child.try_wait()?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the process does not end, not even with SIGKILL",
                )
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(100);

    fn sh(script: &str) -> (Process, Pipes) {
        let command = ["sh", "-c", script].map(String::from);
        Process::start(&command, Path::new("/")).unwrap()
    }

    /// Wait until the script says that it is ready.
    fn first_line(pipes: &mut Pipes) -> String {
        let mut line = String::new();
        BufReader::new(&mut pipes.stdout)
            .read_line(&mut line)
            .unwrap();
        line.trim().to_string()
    }

    #[test]
    fn ends_by_itself_when_stdin_closes() {
        let (process, pipes) = sh("read x; exit 3");
        drop(pipes);
        let start = Instant::now();
        assert_eq!(process.stop(LONG, LONG).unwrap().code(), Some(3));
        assert!(start.elapsed() < LONG);
    }

    #[test]
    fn sigterm_then_sigkill() {
        use std::os::unix::process::ExitStatusExt;
        let (process, mut pipes) = sh("echo ok; exec sleep 60");
        first_line(&mut pipes);
        let status = process.stop(SHORT, LONG).unwrap();
        assert_eq!(status.signal(), Some(sys::SIGTERM));

        let (process, mut pipes) = sh("trap '' TERM; echo ok; while :; do sleep 60; done");
        first_line(&mut pipes);
        let status = process.stop(SHORT, SHORT).unwrap();
        assert_eq!(status.signal(), Some(sys::SIGKILL));
    }

    #[test]
    fn what_it_started_goes_too() {
        // The process ends well, a child in another process group ignores SIGTERM.
        let (process, mut pipes) =
            sh("set -m; (trap '' TERM; echo ok; while :; do sleep 60; done) & read x; exit 0");
        first_line(&mut pipes);
        let session = process.id();
        drop(pipes);
        assert!(process.stop(LONG, SHORT).unwrap().success());
        assert!(sys::session_members(session).is_empty());
    }

    #[test]
    fn cannot_start() {
        let start = |command: &[&str]| {
            let command: Vec<String> = command.iter().map(|s| s.to_string()).collect();
            Process::start(&command, Path::new("/")).unwrap_err().kind()
        };
        assert_eq!(start(&["/no/such/program"]), io::ErrorKind::NotFound);
        assert_eq!(start(&[]), io::ErrorKind::InvalidInput);
    }
}
