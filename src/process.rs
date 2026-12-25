//! Start, watch and stop a child process with everything it starts.

use std::io::{self, PipeReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::sys;

/// How often to look whether processes are gone, while stopping only.
const POLL: Duration = Duration::from_millis(10);

/// How long to wait for processes to go after `SIGKILL`.
const KILL_WAIT: Duration = Duration::from_secs(1);

/// Hold this while a program with pipes starts.
///
/// macOS cannot make a pipe that other programs do not get: it is made first, and closed
/// for them after that. One that starts in between holds the pipe for as long as it runs.
/// Then nobody sees that the pipe has ended, and a start can wait for that too.
pub fn one_start() -> MutexGuard<'static, ()> {
    static STARTING: Mutex<()> = Mutex::new(());
    STARTING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The user that this process belongs to, as files have it.
pub fn user() -> u32 {
    sys::user()
}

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

fn change(command: &mut Command, env: &[(&str, Option<&str>)]) {
    for (name, value) in env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
}

impl Process {
    /// Start command (the program and its arguments) in the directory cwd. The environment
    /// is ours with these changes, `None` takes a variable away.
    pub fn start(
        command: &[String],
        cwd: &Path,
        env: &[(&str, Option<&str>)],
    ) -> io::Result<(Self, Pipes)> {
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
        change(&mut command, env);
        sys::new_session(&mut command);
        let mut child = {
            let _one = one_start();
            command.spawn()?
        };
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

    /// As [`Self::start`], for a process that stays when the thread that asks for it ends.
    /// bwrap with `--die-with-parent` ends together with the *thread* that started it, that is
    /// how Linux has it.
    pub fn start_lasting(
        command: Vec<String>,
        cwd: PathBuf,
        env: Vec<(String, Option<String>)>,
    ) -> io::Result<(Self, Pipes)> {
        type Start = Box<dyn FnOnce() + Send>;
        static STARTER: OnceLock<Sender<Start>> = OnceLock::new();
        let starter = STARTER.get_or_init(|| {
            let (sender, starts) = mpsc::channel::<Start>();
            thread::spawn(move || starts.into_iter().for_each(|start| start()));
            sender
        });
        let (sender, started) = mpsc::channel();
        let start: Start = Box::new(move || {
            let env: Vec<_> = env
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_deref()))
                .collect();
            let _ = sender.send(Self::start(&command, &cwd, &env));
        });
        let gone = || io::Error::other("the thread that starts programs is gone");
        starter.send(start).map_err(|_| gone())?;
        started.recv().map_err(|_| gone())?
    }

    /// Start a command that gets this input, or none. Its output and its errors come from one
    /// pipe, in the order it wrote them. The environment is as with [`Self::start`].
    pub fn start_merged(
        command: &[String],
        cwd: &Path,
        env: &[(&str, Option<&str>)],
        input: Option<Vec<u8>>,
    ) -> io::Result<(Self, PipeReader)> {
        let Some((program, args)) = command.split_first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the command is empty",
            ));
        };
        let _one = one_start();
        let (reader, writer) = io::pipe()?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(match input {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(writer.try_clone()?)
            .stderr(writer);
        change(&mut command, env);
        sys::new_session(&mut command);
        let mut child = command.spawn()?;
        if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
            // It may not read all of it, or be slow. It ends with the process.
            thread::spawn(move || drop(stdin.write_all(&input)));
        }
        // The command holds our copies of the write end: dropped here, so that the
        // pipe ends with the processes.
        drop(command);
        Ok((Self { child }, reader))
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
        // One that is just ending counts as gone, and cannot be reaped for a moment.
        let deadline = Instant::now() + KILL_WAIT;
        loop {
            status = status.or(self.child.try_wait()?);
            if let Some(status) = status {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the process does not end, not even with SIGKILL",
                ));
            }
            thread::sleep(POLL);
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
        Process::start(&command, Path::new("/"), &[]).unwrap()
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
    fn output_and_errors_in_order() {
        let script = "echo a; echo b >&2; echo c; read x || echo $GONE$NEW; tty";
        let command = ["env", "GONE=1", "sh", "-c", script].map(String::from);
        let env = [("NEW", Some("new")), ("HOME", None)];
        let (process, reader) =
            Process::start_merged(&command, Path::new("/"), &env, None).unwrap();
        let text = io::read_to_string(reader).unwrap();
        assert_eq!(text, "a\nb\nc\n1new\nnot a tty\n");
        process.stop(LONG, LONG).unwrap();
    }

    #[test]
    fn cannot_start() {
        let start = |command: &[&str]| {
            let command: Vec<String> = command.iter().map(|s| s.to_string()).collect();
            Process::start(&command, Path::new("/"), &[])
                .unwrap_err()
                .kind()
        };
        assert_eq!(start(&["/no/such/program"]), io::ErrorKind::NotFound);
        assert_eq!(start(&[]), io::ErrorKind::InvalidInput);
    }
}
