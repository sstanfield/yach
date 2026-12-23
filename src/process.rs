//! Start, watch and stop a child process with everything it starts.

use std::io::{self, PipeReader};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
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

    /// Start a command that gets no input. Its output and its errors come from one
    /// pipe, in the order it wrote them. The environment is ours with these changes,
    /// `None` takes a variable away.
    pub fn start_merged(
        command: &[String],
        cwd: &Path,
        env: &[(&str, Option<&str>)],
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
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer);
        for (name, value) in env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        sys::new_session(&mut command);
        let child = command.spawn()?;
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
    fn output_and_errors_in_order() {
        let script = "echo a; echo b >&2; echo c; read x || echo $GONE$NEW; tty";
        let command = ["env", "GONE=1", "sh", "-c", script].map(String::from);
        let env = [("NEW", Some("new")), ("HOME", None)];
        let (process, reader) = Process::start_merged(&command, Path::new("/"), &env).unwrap();
        let text = io::read_to_string(reader).unwrap();
        assert_eq!(text, "a\nb\nc\n1new\nnot a tty\n");
        process.stop(LONG, LONG).unwrap();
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

    /// Programs that start at the same moment do not get each other's pipes. macOS cannot
    /// make a pipe that is closed for others from the start.
    #[test]
    fn pipes_are_not_shared() {
        use std::io::{Read as _, Write as _};
        let one = || {
            let (process, mut pipes) = sh("exec 0<&-; echo ok; exec sleep 20");
            pipes.stdout.read_exact(&mut [0; 3]).unwrap();
            (process, pipes)
        };
        let begin = Instant::now();
        let start = || (0..12).map(|_| one()).collect::<Vec<_>>();
        let all: Vec<_> = thread::scope(|scope| {
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(start)).collect();
            threads
                .into_iter()
                .flat_map(|t| t.join().unwrap())
                .collect()
        });
        // One that waits for another waits until that ends.
        assert!(begin.elapsed() < Duration::from_secs(15));
        let mut shared = 0;
        for (_, pipes) in &all {
            // Nobody else reads what the process has closed.
            let mut stdin = &pipes.stdin;
            shared += usize::from(stdin.write(b"x").is_ok());
        }
        for (process, _) in all {
            process
                .stop(Duration::ZERO, Duration::from_secs(1))
                .unwrap();
        }
        assert_eq!(shared, 0);
    }
}
