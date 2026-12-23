//! An agent that runs as a child process and speaks ACP.
//!
//! Threads: a reader for stdout, a writer for stdin, one that drains stderr, one
//! that waits for the process to exit, and a supervisor that stops it. All but the
//! one that waits send events. The thread that calls
//! [`Backend::submit`] never waits for any of them.

mod connection;
mod decode;

use std::collections::VecDeque;
use std::io::{self, BufReader, Write};
use std::path::Path;
use std::process::{ChildStderr, ChildStdin, ChildStdout};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use self::connection::{Connection, Output};
use super::{Backend, BackendError, EventSink};
use crate::model::{AgentEvent, CloseReason, Command};
use crate::process::{Pipes, Process};
use crate::rpc::{self, LineEnd};

/// The longest line we take from the agent.
const MAX_LINE: usize = 64 * 1024 * 1024;

/// How long the agent has to answer the first request.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// How many messages may wait for an agent that does not read.
const QUEUE: usize = 1024;

/// How long to wait for the last output of an agent that is gone. Another process
/// can keep the pipe open.
const LAST_OUTPUT: Duration = Duration::from_secs(1);

/// How long an agent that failed gets to end.
const FAILED_GRACE: Duration = Duration::from_secs(1);

/// The longest line and the number of lines we keep from stderr.
const STDERR_LINE: usize = 4096;
const STDERR_LINES: usize = 20;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Which way a message went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    ToAgent,
    FromAgent,
}

/// Sees every message, for a protocol log. Called from the threads that read and
/// write.
pub type Tap = Arc<dyn Fn(Way, &[u8]) + Send + Sync>;

/// Something for the writer thread.
enum Outgoing {
    Line(Vec<u8>),
    /// An event to send now, because submit cannot do it.
    Event(AgentEvent),
}

/// Something for the supervisor.
enum Control {
    /// Stop the agent, it has this long.
    Stop(Duration),
    /// The process has exited.
    Exited,
    /// The agent closed one of its pipes.
    PipeEnded(&'static str),
    /// The agent is of no use any more.
    Fail(String),
}

/// The sink, until `Closed` was sent.
struct Events(Mutex<Option<EventSink>>);

impl Events {
    fn send(&self, event: AgentEvent) {
        if let Some(sink) = lock(&self.0).as_mut() {
            sink(event);
        }
    }

    fn close(&self, last: Vec<AgentEvent>, reason: CloseReason) {
        if let Some(mut sink) = lock(&self.0).take() {
            last.into_iter().for_each(&mut sink);
            sink(AgentEvent::Closed(reason));
        }
    }
}

/// What submit and the reader thread share. Locked for short work only.
struct Shared {
    connection: Connection,
    /// `None` when nothing more goes to the agent.
    outgoing: Option<SyncSender<Outgoing>>,
    control: Sender<Control>,
}

impl Shared {
    fn queue(&mut self, item: Outgoing) {
        let Some(outgoing) = &self.outgoing else {
            return;
        };
        match outgoing.try_send(item) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.outgoing = None;
                self.fail("the agent does not read its input".into());
            }
            // The writer has told the supervisor why it ended.
            Err(TrySendError::Disconnected(_)) => self.outgoing = None,
        }
    }

    fn fail(&self, why: String) {
        // Without a supervisor it is over already.
        let _ = self.control.send(Control::Fail(why));
    }
}

/// An agent that speaks ACP over stdin and stdout.
pub struct AcpBackend {
    shared: Arc<Mutex<Shared>>,
    control: Sender<Control>,
    /// Gets a message when the processes are gone.
    stopped: Receiver<()>,
    is_stopped: bool,
}

impl AcpBackend {
    /// Start command, the program and its arguments, in the directory cwd.
    pub fn start(command: &[String], cwd: &Path, sink: EventSink) -> io::Result<Self> {
        Self::start_with_tap(command, cwd, sink, None)
    }

    /// As [`AcpBackend::start`], and show all messages to tap.
    pub fn start_with_tap(
        command: &[String],
        cwd: &Path,
        sink: EventSink,
        tap: Option<Tap>,
    ) -> io::Result<Self> {
        let (process, pipes) = Process::start(command, cwd)?;
        let Pipes {
            stdin,
            stdout,
            stderr,
        } = pipes;
        let (control, controls) = mpsc::channel();
        let (outgoing, to_write) = mpsc::sync_channel(QUEUE);
        let (stopped_tx, stopped) = mpsc::channel();
        let (ended_tx, ended) = mpsc::channel();
        let events = Arc::new(Events(Mutex::new(Some(sink))));
        let shared = Arc::new(Mutex::new(Shared {
            connection: Connection::default(),
            outgoing: Some(outgoing),
            control: control.clone(),
        }));
        {
            let mut shared = lock(&shared);
            let line = shared.connection.start();
            shared.queue(Outgoing::Line(line));
        }
        let last_errors = Arc::new(Mutex::new(VecDeque::new()));

        // Threads that hold a copy of ended_tx until they are done.
        let waiter = process.exit_waiter();
        let exited = control.clone();
        thread::spawn(move || {
            waiter();
            let _ = exited.send(Control::Exited);
        });
        let writer_events = Arc::clone(&events);
        let writer_tap = tap.clone();
        let writer_control = control.clone();
        thread::spawn(move || {
            if write(stdin, &to_write, &writer_events, writer_tap.as_ref()).is_err() {
                // Also without another message: the user waits for an answer to this one.
                let why = "the agent closed its input";
                let _ = writer_control.send(Control::PipeEnded(why));
            }
        });
        let (errors, held) = (Arc::clone(&last_errors), ended_tx.clone());
        let stderr_events = Arc::clone(&events);
        thread::spawn(move || {
            drain(stderr, &errors, &stderr_events);
            drop(held);
        });
        let reader = (Arc::clone(&shared), Arc::clone(&events), control.clone());
        thread::spawn(move || {
            read(stdout, &reader.0, &reader.1, tap.as_ref());
            let why = "the agent closed its output";
            let _ = reader.2.send(Control::PipeEnded(why));
            drop(ended_tx);
        });
        let supervisor = Supervisor {
            process,
            controls,
            shared: Arc::clone(&shared),
            events,
            ended,
            last_errors,
        };
        thread::spawn(move || supervisor.run(&stopped_tx));

        Ok(Self {
            shared,
            control,
            stopped,
            is_stopped: false,
        })
    }

    fn stop(&mut self, grace: Duration) {
        if self.is_stopped {
            return;
        }
        self.is_stopped = true;
        let _ = self.control.send(Control::Stop(grace));
        // The supervisor always gets there: every wait of it has a limit.
        let _ = self.stopped.recv();
    }
}

impl Backend for AcpBackend {
    fn submit(&mut self, command: Command) -> Result<(), BackendError> {
        let mut shared = lock(&self.shared);
        if shared.outgoing.is_none() {
            return Err(BackendError::Closed);
        }
        let output = shared.connection.submit(command)?;
        // Events first: the turn runs before the agent can end it.
        for event in output.events {
            shared.queue(Outgoing::Event(event));
        }
        for line in output.lines {
            shared.queue(Outgoing::Line(line));
        }
        Ok(())
    }

    fn shutdown(mut self: Box<Self>, grace: Duration) {
        self.stop(grace);
    }
}

impl Drop for AcpBackend {
    /// Also after a panic no processes stay behind.
    fn drop(&mut self) {
        self.stop(FAILED_GRACE);
    }
}

/// The writer thread. It ends, and closes the agent's stdin, when the queue is
/// closed and empty, or with an error when the agent does not take any more.
fn write(
    mut stdin: ChildStdin,
    to_write: &Receiver<Outgoing>,
    events: &Events,
    tap: Option<&Tap>,
) -> io::Result<()> {
    for item in to_write {
        match item {
            Outgoing::Line(line) => {
                if let Some(tap) = tap {
                    tap(Way::ToAgent, &line);
                }
                stdin.write_all(&line)?;
            }
            Outgoing::Event(event) => events.send(event),
        }
    }
    Ok(())
}

/// The reader thread.
fn read(stdout: ChildStdout, shared: &Mutex<Shared>, events: &Events, tap: Option<&Tap>) {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut line = Vec::new();
    loop {
        let end = rpc::read_line(&mut reader, &mut line, MAX_LINE);
        let is_last = matches!(end, Ok(LineEnd::Eof));
        let (sent, fail) = match end {
            Ok(LineEnd::Line | LineEnd::Eof) => {
                if let Some(tap) = tap.filter(|_| !line.is_empty()) {
                    tap(Way::FromAgent, &line);
                }
                let mut shared = lock(shared);
                let Output {
                    lines,
                    events,
                    fail,
                } = shared.connection.receive(&line);
                for line in lines {
                    shared.queue(Outgoing::Line(line));
                }
                (events, fail)
            }
            Ok(LineEnd::TooLong) => {
                let why = format!("the agent sent a message over {} MiB", MAX_LINE >> 20);
                (Vec::new(), Some(why))
            }
            Err(err) => (
                Vec::new(),
                Some(format!("cannot read from the agent: {err}")),
            ),
        };
        // Without the lock: this waits when the user interface is slow.
        sent.into_iter().for_each(|event| events.send(event));
        if let Some(why) = fail {
            lock(shared).fail(why);
            return;
        }
        if is_last {
            return;
        }
        // Do not keep the memory of a huge message.
        line.shrink_to(1024 * 1024);
    }
}

/// The thread that reads stderr.
fn drain(stderr: ChildStderr, last: &Mutex<VecDeque<String>>, events: &Events) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while let Ok(end) = rpc::read_line(&mut reader, &mut line, STDERR_LINE) {
        if !line.is_empty() {
            let line = String::from_utf8_lossy(&line).into_owned();
            {
                let mut last = lock(last);
                if last.len() == STDERR_LINES {
                    last.pop_front();
                }
                last.push_back(line.clone());
            }
            events.send(AgentEvent::Log(format!("stderr: {line}")));
        }
        if end == LineEnd::Eof {
            break;
        }
    }
}

/// Why the supervisor stops the agent.
enum End {
    Asked(Duration),
    Exited,
    Failed(String),
}

struct Supervisor {
    process: Process,
    controls: Receiver<Control>,
    shared: Arc<Mutex<Shared>>,
    events: Arc<Events>,
    /// Disconnected when the output of the agent has been read.
    ended: Receiver<()>,
    last_errors: Arc<Mutex<VecDeque<String>>>,
}

impl Supervisor {
    /// Wait for a reason to stop.
    fn wait(&self) -> End {
        let deadline = Instant::now() + START_TIMEOUT;
        let mut starting = true;
        loop {
            let control = if starting {
                let left = deadline.saturating_duration_since(Instant::now());
                self.controls.recv_timeout(left)
            } else {
                self.controls.recv().map_err(RecvTimeoutError::from)
            };
            return match control {
                Ok(Control::Stop(grace)) => End::Asked(grace),
                Ok(Control::Exited) => End::Exited,
                Ok(Control::Fail(why)) => End::Failed(why),
                Ok(Control::PipeEnded(why)) => self.after_pipe(why),
                Err(RecvTimeoutError::Timeout) => {
                    if lock(&self.shared).connection.is_ready() {
                        starting = false;
                        continue;
                    }
                    let seconds = START_TIMEOUT.as_secs();
                    End::Failed(format!("the agent did not answer within {seconds} seconds"))
                }
                Err(RecvTimeoutError::Disconnected) => End::Asked(FAILED_GRACE),
            };
        }
    }

    /// It normally exits right after it closed a pipe, and how it did says more.
    fn after_pipe(&self, why: &str) -> End {
        let deadline = Instant::now() + FAILED_GRACE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            return match self.controls.recv_timeout(left) {
                Ok(Control::Stop(grace)) => End::Asked(grace),
                Ok(Control::Exited) => End::Exited,
                Ok(Control::Fail(why)) => End::Failed(why),
                // Both of them, if it is about to exit.
                Ok(Control::PipeEnded(_)) => continue,
                Err(_) => End::Failed(why.into()),
            };
        }
    }

    fn run(self, stopped: &Sender<()>) {
        let end = self.wait();
        // The writer closes stdin after what is still in the queue.
        lock(&self.shared).outgoing = None;
        let grace = match &end {
            End::Asked(grace) => *grace,
            End::Exited => FAILED_GRACE,
            End::Failed(_) => Duration::ZERO,
        };
        let status = self
            .process
            .stop(grace / 3 * 2, (grace / 3).max(FAILED_GRACE / 4));
        let _ = stopped.send(());

        // Its last words, then nothing more. Nobody sends on this channel.
        let _ = self.ended.recv_timeout(LAST_OUTPUT);
        let turns = lock(&self.shared).connection.close();
        let message = match end {
            End::Asked(_) => None,
            End::Failed(why) => Some(why),
            End::Exited => Some(match status {
                Ok(status) => format!("the agent ended ({status})"),
                Err(err) => format!("the agent ended ({err})"),
            }),
        };
        let reason = match message {
            None => CloseReason::Stopped,
            Some(message) => CloseReason::Failed {
                message,
                stderr: lock(&self.last_errors).drain(..).collect(),
            },
        };
        self.events.close(turns, reason);
    }
}
