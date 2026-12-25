//! Programs that bring tools, over MCP on their standard input and output. Only tools: no
//! resources, prompts, and nothing that a server wants from us.
//!
//! There are two protocols. The older one starts with a handshake. In the one of 2026-07-28
//! every request says all that the server has to know, and only the client asks.
//!
//! Threads: for each server one that reads, one that writes, one for its errors, and one
//! that waits for its end.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{BufReader, Write as _};
use std::path::PathBuf;
use std::process::{ChildStderr, ChildStdin, ChildStdout};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::sandbox::State;
use super::tools::{Cancel, Place, TICK, environment};
use crate::process::{Pipes, Process};
use crate::rpc::{self, LineEnd, Message, RpcError};

/// The protocol without a handshake.
pub const NEW: &str = "2026-07-28";

/// The older ones, the latest first. What we use of them is the same in all.
pub const OLD: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The longest message that we take.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

/// How much a server may send without an answer to a request.
const MAX_FLOOD: usize = 64 * 1024 * 1024;

/// How many messages may wait for a server that does not read.
const QUEUE: usize = 256;

/// How long a server may take for the first answers. Some are downloaded first.
const START: Duration = Duration::from_secs(60);

/// How long a server may take to say that it does not know a request.
const LIST: Duration = Duration::from_secs(30);

/// The most pages of a list.
const MAX_PAGES: usize = 100;

/// How often a call that the server did not finish is sent again, and the pause before.
const MAX_AGAIN: usize = 20;
const PAUSE: Duration = Duration::from_millis(500);

/// To end by itself after its input is closed, and after `SIGTERM`.
const EXIT: Duration = Duration::from_millis(500);
const TERM: Duration = Duration::from_millis(300);

/// How long to wait for the last output of a server that is gone.
const LAST_OUTPUT: Duration = Duration::from_millis(300);

/// What is kept of its errors.
const ERROR_LINE: usize = 1000;
const ERROR_LINES: usize = 5;

/// What the configuration says about a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// The program and its arguments.
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The tools to use, by the names that the server has for them. `None` is all.
    pub tools: Option<Vec<String>>,
    /// Those that need no yes.
    pub allow: Vec<String>,
    pub in_sandbox: bool,
    /// It comes with the project, so it runs in a sandbox or not at all.
    pub is_from_project: bool,
    /// For a call.
    pub timeout: Duration,
    /// Speaks only [`NEW`].
    pub is_new: bool,
}

impl Entry {
    pub fn new(name: &str, command: Vec<String>) -> Self {
        Self {
            name: name.into(),
            command,
            env: Vec::new(),
            tools: None,
            allow: Vec::new(),
            in_sandbox: true,
            is_from_project: false,
            timeout: Duration::from_secs(120),
            is_new: false,
        }
    }
}

/// A tool as a server describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Described {
    pub name: String,
    pub description: String,
    pub input: Value,
}

/// Why there is no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Cancelled,
    /// The server says so. The request did nothing.
    Refused(i64, String),
    /// It never got the request.
    NotSent(String),
    /// It got the request, and nobody knows what it did.
    Lost(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "it was stopped",
            Self::Refused(_, why) | Self::NotSent(why) | Self::Lost(why) => why,
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a server depends on. With another sandbox it has to start again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Around {
    sandboxed: State,
    projects: Vec<PathBuf>,
}

struct Running {
    entry: Entry,
    cwd: PathBuf,
    around: Around,
    server: Arc<Server>,
}

/// The servers of all sessions. Two sessions in the same directory share one.
#[derive(Default)]
pub struct Servers {
    /// `None` when no more may start.
    running: Mutex<Option<Vec<Running>>>,
}

impl Servers {
    pub fn new() -> Self {
        Self {
            running: Mutex::new(Some(Vec::new())),
        }
    }

    /// The one for this entry, started if it does not run, or not in the right sandbox.
    fn get(&self, entry: &Entry, place: &Place, cancel: &Cancel) -> Result<Arc<Server>, Failure> {
        let around = Around {
            sandboxed: if entry.in_sandbox {
                place.sandboxed
            } else {
                State::Off
            },
            projects: place.projects().map(PathBuf::from).collect(),
        };
        if entry.is_from_project && around.sandboxed == State::Off {
            return Err(Failure::NotSent(
                "it comes with the project, so it runs only in the sandbox, which was off when \
                 it was to start. Set `sandbox: on` in your configuration, or put the server there \
                 to run it without one"
                    .into(),
            ));
        }
        let is_it = |other: &Running| other.entry == *entry && other.cwd == place.cwd;
        let server = loop {
            // Locked until it runs, or two sessions would start two. It is not greeted yet, so
            // this is short.
            let mut running = lock(&self.running);
            let all = running.as_mut();
            let all = all.ok_or_else(|| Failure::NotSent("yach ends".into()))?;
            let Some(at) = all.iter().position(is_it) else {
                let server = Arc::new(Server::start(entry, around.sandboxed, place)?);
                all.push(Running {
                    entry: entry.clone(),
                    cwd: place.cwd.clone(),
                    around,
                    server: Arc::clone(&server),
                });
                break server;
            };
            let is_good = |one: &&Running| one.around == around && !one.server.has_ended();
            if let Some(one) = all.get(at).filter(is_good) {
                break Arc::clone(&one.server);
            }
            // It has to be gone before the next one starts: both may want the same files.
            let old = all.swap_remove(at);
            drop(running);
            old.server.stop(EXIT);
        };
        // Somebody else may have started it a moment ago: then this waits for it.
        server.greet(entry.is_new, cancel)?;
        Ok(server)
    }

    /// What a server offers now.
    pub fn list(
        &self,
        entry: &Entry,
        place: &Place,
        cancel: &Cancel,
    ) -> Result<Vec<Described>, Failure> {
        self.get(entry, place, cancel)?.list(cancel)
    }

    /// Use a tool. The result is as the server gave it.
    pub fn call(
        &self,
        entry: &Entry,
        place: &Place,
        cancel: &Cancel,
        tool: &str,
        args: &Value,
    ) -> Result<Value, Failure> {
        let server = self.get(entry, place, cancel)?;
        server.call(tool, args, entry.timeout, cancel)
    }

    /// Stop all of them at once, and start no more.
    pub fn stop(&self, exit: Duration) {
        let all = lock(&self.running).take().unwrap_or_default();
        let stop = |one: Running| thread::spawn(move || one.server.stop(exit));
        let threads: Vec<_> = all.into_iter().map(stop).collect();
        for thread in threads {
            let _ = thread.join();
        }
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop(Duration::ZERO);
    }
}

/// The protocol that a server speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Era {
    Old,
    New,
}

type Answer = Result<Value, RpcError>;

#[derive(Default)]
struct Shared {
    next: u64,
    waiting: HashMap<u64, Sender<Answer>>,
    /// To its input. `None` closes that.
    outgoing: Option<SyncSender<Vec<u8>>>,
    /// Why it is of no use any more.
    ended: Option<String>,
    /// The last lines of its errors.
    errors: VecDeque<String>,
    /// Bytes since the last answer.
    flood: usize,
}

impl Shared {
    fn send(&mut self, line: Vec<u8>) -> bool {
        let Some(outgoing) = &self.outgoing else {
            return false;
        };
        match outgoing.try_send(line) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.end("it does not read its input");
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Everybody who waits learns it, since their senders go. The first reason counts.
    fn end(&mut self, why: &str) {
        if self.ended.is_none() {
            self.ended = Some(why.into());
        }
        self.waiting.clear();
        self.outgoing = None;
    }

    fn why(&self) -> String {
        let why = self.ended.as_deref().unwrap_or("it has ended");
        match self.errors.is_empty() {
            true => why.into(),
            false => {
                let lines: Vec<_> = self.errors.iter().map(String::as_str).collect();
                format!("{why}. Its last errors: {}", lines.join(" / "))
            }
        }
    }
}

/// `None` when it was stopped. Locked while somebody does that, so that nobody goes on before
/// it is gone.
type Holder = Mutex<Option<Process>>;

fn stop(process: &Holder, exit: Duration) {
    let mut process = lock(process);
    if let Some(process) = process.take() {
        let _ = process.stop(exit, TERM);
    }
}

/// A program that runs.
struct Server {
    shared: Arc<Mutex<Shared>>,
    process: Arc<Holder>,
    /// Known after the first answer. Locked while somebody finds out.
    era: Mutex<Option<Era>>,
}

impl Server {
    fn start(entry: &Entry, sandboxed: State, place: &Place) -> Result<Self, Failure> {
        let mut command = entry.command.clone();
        let mut env = environment(place, sandboxed);
        if entry.is_from_project {
            // Only inside of the sandbox: with some variables it would not be one.
            let own = entry
                .env
                .iter()
                .map(|(name, value)| format!("{name}={value}"));
            let start = std::iter::once("/usr/bin/env".to_string()).chain(own);
            command.splice(..0, start);
        } else {
            let own = entry.env.iter();
            env.extend(own.map(|(name, value)| (name.as_str(), Some(value.as_str()))));
        }
        let command = place.sandbox.command(sandboxed, command, place);
        let command = command.map_err(Failure::NotSent)?;
        let own = |(name, value): (&str, Option<&str>)| (name.into(), value.map(Into::into));
        let env = env.into_iter().map(own).collect();
        // The thread that asks may be one that only looks for the tools.
        let started = Process::start_lasting(command, place.cwd.clone(), env);
        let (process, pipes) =
            started.map_err(|err| Failure::NotSent(format!("it cannot be started: {err}")))?;
        let Pipes {
            stdin,
            stdout,
            stderr,
        } = pipes;
        let (outgoing, to_write) = mpsc::sync_channel(QUEUE);
        let shared = Arc::new(Mutex::new(Shared {
            outgoing: Some(outgoing),
            ..Shared::default()
        }));
        thread::spawn(move || write(stdin, &to_write));
        let (errors_read, errors_end) = mpsc::channel::<()>();
        let errors = Arc::clone(&shared);
        thread::spawn(move || {
            drain(stderr, &errors);
            drop(errors_read);
        });
        let waiter = process.exit_waiter();
        let process = Arc::new(Mutex::new(Some(process)));
        let (reader, held) = (Arc::clone(&shared), Arc::clone(&process));
        thread::spawn(move || {
            let why = read(stdout, &reader);
            // What it says about its end comes at the same time.
            let _ = errors_end.recv_timeout(LAST_OUTPUT);
            lock(&reader).end(&why);
            stop(&held, EXIT);
        });
        let (exited, held) = (Arc::clone(&shared), Arc::clone(&process));
        thread::spawn(move || {
            waiter();
            // Another process can hold its output open, and answers nothing.
            thread::sleep(2 * LAST_OUTPUT);
            lock(&exited).end("the program has ended");
            stop(&held, EXIT);
        });
        Ok(Self {
            shared,
            process,
            era: Mutex::new(None),
        })
    }

    fn has_ended(&self) -> bool {
        lock(&self.shared).ended.is_some()
    }

    fn stop(&self, exit: Duration) {
        // It should go when its input ends.
        lock(&self.shared).end("yach has stopped it");
        stop(&self.process, exit);
    }

    /// Find out which protocol it speaks, once.
    fn greet(&self, is_new: bool, cancel: &Cancel) -> Result<Era, Failure> {
        let mut era = loop {
            if let Ok(era) = self.era.try_lock() {
                break era;
            }
            if cancel.is_cancelled() {
                return Err(Failure::Cancelled);
            }
            thread::sleep(TICK);
        };
        if let Some(era) = *era {
            return Ok(era);
        }
        let found = if is_new {
            self.discover(cancel)
        } else {
            // The specification has it the other way round. But some servers of the old
            // protocol never answer again after a request that they do not know.
            match self.initialize(cancel) {
                Err(Failure::Refused(_, why)) => {
                    self.discover(cancel).map_err(|other| match other {
                        Failure::Refused(..) => {
                            Failure::NotSent(format!("it refuses to start: {why}"))
                        }
                        other => other,
                    })
                }
                other => other,
            }
        };
        match found {
            Ok(found) => {
                *era = Some(found);
                Ok(found)
            }
            Err(why) => {
                // Half started it is of no use. The next one starts again.
                let why = match why {
                    Failure::Lost(why) => Failure::NotSent(why),
                    other => other,
                };
                self.stop(Duration::ZERO);
                Err(why)
            }
        }
    }

    fn initialize(&self, cancel: &Cancel) -> Result<Era, Failure> {
        let latest = OLD.first().copied().unwrap_or_default();
        let params = json!({
            "protocolVersion": latest,
            "capabilities": {},
            "clientInfo": client(),
        });
        let answer = self.ask("initialize", params, START, cancel, false);
        let answer = answer.map_err(|why| match why {
            Failure::Lost(why) if !self.has_ended() => Failure::Lost(format!(
                "{why}. If it speaks only the new protocol, it needs \"protocol\": \"{NEW}\""
            )),
            other => other,
        })?;
        let version = answer.get("protocolVersion").and_then(Value::as_str);
        let version = version.unwrap_or_default();
        if !OLD.contains(&version) {
            let text = format!("it speaks version {version:?} of MCP, which yach does not know");
            return Err(Failure::NotSent(text));
        }
        lock(&self.shared).send(rpc::notification("notifications/initialized", json!({})));
        Ok(Era::Old)
    }

    fn discover(&self, cancel: &Cancel) -> Result<Era, Failure> {
        let answer = self.ask("server/discover", with_meta(json!({})), START, cancel, true)?;
        let versions = answer.get("supportedVersions").and_then(Value::as_array);
        if versions.is_some_and(|versions| versions.iter().any(|version| version == NEW)) {
            return Ok(Era::New);
        }
        let versions = versions.map_or(String::new(), |list| Value::from(list.clone()).to_string());
        Err(Failure::NotSent(format!(
            "it speaks other versions of MCP: {versions}"
        )))
    }

    fn list(&self, cancel: &Cancel) -> Result<Vec<Described>, Failure> {
        let deadline = Instant::now() + LIST;
        let mut all = Vec::new();
        let mut cursor: Option<Value> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = {
                let left = deadline.saturating_duration_since(Instant::now());
                self.request("tools/list", params, left, cancel)?
            };
            let tools = page.get("tools").and_then(Value::as_array);
            all.extend(tools.into_iter().flatten().filter_map(described));
            // An empty one goes on too.
            cursor = page
                .get("nextCursor")
                .filter(|next| next.is_string())
                .cloned();
            if cursor.is_none() {
                return Ok(all);
            }
        }
        Err(Failure::NotSent("its list of tools has no end".into()))
    }

    fn call(
        &self,
        tool: &str,
        args: &Value,
        timeout: Duration,
        cancel: &Cancel,
    ) -> Result<Value, Failure> {
        let deadline = Instant::now() + timeout;
        let mut params = json!({"name": tool, "arguments": args});
        for _ in 0..MAX_AGAIN {
            let left = deadline.saturating_duration_since(Instant::now());
            let result = self.request("tools/call", params.clone(), left, cancel)?;
            if result.get("resultType").and_then(Value::as_str) != Some("input_required") {
                return Ok(result);
            }
            // It may only want to be asked again. We have said that we can do nothing else.
            let wants = result.get("inputRequests").and_then(Value::as_object);
            let state = result.get("requestState").cloned();
            let (true, Some(state)) = (wants.is_none_or(|wants| wants.is_empty()), state) else {
                let text = "it wants to ask the user something, and yach cannot do that yet";
                return Err(Failure::Lost(text.into()));
            };
            if let Some(params) = params.as_object_mut() {
                params.insert("requestState".into(), state);
            }
            let end = Instant::now() + PAUSE.min(left);
            while Instant::now() < end {
                if cancel.is_cancelled() {
                    return Err(Failure::Cancelled);
                }
                thread::sleep(TICK);
            }
        }
        Err(Failure::Lost("it never finished the call".into()))
    }

    /// A request after the start, in the protocol of the server.
    fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &Cancel,
    ) -> Result<Value, Failure> {
        let era = *lock(&self.era);
        let params = match era {
            Some(Era::New) => with_meta(params),
            _ => params,
        };
        self.ask(method, params, timeout, cancel, true)
    }

    fn ask(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &Cancel,
        may_cancel: bool,
    ) -> Result<Value, Failure> {
        let (sender, answer) = mpsc::channel();
        let id = {
            let mut shared = lock(&self.shared);
            shared.next += 1;
            let id = shared.next;
            if !shared.send(rpc::request(id, method, params)) {
                return Err(Failure::NotSent(shared.why()));
            }
            shared.waiting.insert(id, sender);
            id
        };
        let give_up = |reason: &str| {
            let mut shared = lock(&self.shared);
            shared.waiting.remove(&id);
            if may_cancel {
                let params = json!({"requestId": id, "reason": reason});
                shared.send(rpc::notification("notifications/cancelled", params));
            }
        };
        let deadline = Instant::now() + timeout;
        loop {
            match answer.recv_timeout(TICK) {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(RpcError {
                    code,
                    message,
                    data,
                })) => {
                    let data = data.map_or(String::new(), |data| format!(" ({data})"));
                    return Err(Failure::Refused(code, message + &data));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Lost(lock(&self.shared).why()));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if cancel.is_cancelled() {
                give_up("the user stopped it");
                return Err(Failure::Cancelled);
            }
            if Instant::now() >= deadline {
                give_up("it took too long");
                let seconds = timeout.as_millis().div_ceil(1000);
                return Err(Failure::Lost(format!("no answer within {seconds} s")));
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop(Duration::ZERO);
    }
}

fn client() -> Value {
    json!({"name": "yach", "version": env!("CARGO_PKG_VERSION")})
}

/// What the new protocol wants in each request.
fn with_meta(mut params: Value) -> Value {
    if let Some(params) = params.as_object_mut() {
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": NEW,
            "io.modelcontextprotocol/clientInfo": client(),
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        params.insert("_meta".into(), meta);
    }
    params
}

fn described(tool: &Value) -> Option<Described> {
    let text = |name: &str| tool.get(name).and_then(Value::as_str);
    Some(Described {
        name: text("name").filter(|name| !name.is_empty())?.into(),
        description: text("description")
            .or(text("title"))
            .unwrap_or_default()
            .into(),
        input: tool.get("inputSchema").cloned().unwrap_or_default(),
    })
}

/// The thread that writes. It closes the input of the server when it ends.
fn write(mut stdin: ChildStdin, lines: &Receiver<Vec<u8>>) {
    for line in lines {
        // The reader sees that it is gone.
        if stdin.write_all(&line).is_err() {
            return;
        }
    }
}

/// The thread that reads. Returns why it ended.
fn read(stdout: ChildStdout, shared: &Mutex<Shared>) -> String {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut line = Vec::new();
    loop {
        match rpc::read_line(&mut reader, &mut line, MAX_MESSAGE) {
            Ok(LineEnd::Line) => {}
            Ok(LineEnd::Eof) => return "it closed its output".into(),
            Ok(LineEnd::TooLong) => {
                return format!("it sent a message over {} MiB", MAX_MESSAGE >> 20);
            }
            Err(err) => return format!("its output cannot be read: {err}"),
        }
        // Some print other things too, those are not for us.
        let messages = rpc::parse_batch(&line);
        let mut shared = lock(shared);
        shared.flood += line.len() + 1;
        for message in messages {
            match message {
                Ok(Message::Response { id, result }) => {
                    let sender = id.as_u64().and_then(|id| shared.waiting.remove(&id));
                    if let Some(sender) = sender {
                        shared.flood = 0;
                        let _ = sender.send(result);
                    }
                }
                // Only in the old protocol. We have said that we can do none of it.
                Ok(Message::Request { id, method, .. }) => {
                    let answer = match method.as_str() {
                        "ping" => rpc::response(&id, json!({})),
                        _ => rpc::error_response(&id, rpc::METHOD_NOT_FOUND, "yach cannot do this"),
                    };
                    shared.send(answer);
                }
                Ok(Message::Notification { .. }) | Err(_) => {}
            }
        }
        if shared.flood > MAX_FLOOD {
            return format!("it sent over {} MiB without an answer", MAX_FLOOD >> 20);
        }
        if shared.ended.is_some() {
            return String::new();
        }
        drop(shared);
        // Do not keep the memory of a huge message.
        line.shrink_to(1024 * 1024);
    }
}

/// The thread that reads its errors.
fn drain(stderr: ChildStderr, shared: &Mutex<Shared>) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while let Ok(end) = rpc::read_line(&mut reader, &mut line, ERROR_LINE) {
        let text = String::from_utf8_lossy(&line).trim().to_string();
        if !text.is_empty() {
            let mut shared = lock(shared);
            if shared.errors.len() == ERROR_LINES {
                shared.errors.pop_front();
            }
            shared.errors.push_back(text);
        }
        if end == LineEnd::Eof {
            break;
        }
    }
}
