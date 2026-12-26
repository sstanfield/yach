//! `yach --acp`: another program is the interface, over ACP on stdin and stdout. The design is
//! in docs/ACP.md.
//!
//! Threads: one reads stdin, one waits for signals, and short ones start and stop backends.
//! The main thread has all state and is the only one that writes to stdout.

mod encode;
mod prompt;

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use self::encode::Shown;
use crate::backend::harness::mcp;
use crate::backend::{Backend, BackendError, EventSink, Tap, Way};
use crate::model::{
    AgentEvent, CloseReason, Command, PermissionAnswer, PermissionAsk, PermissionId, Place, Role,
    SessionId, SessionOption, SessionSummary, StopReason, ToolId, ToolPatch, ToolStatus, TurnState,
};
use crate::rpc::{self, LineEnd, METHOD_NOT_FOUND, Message, RpcError};
use crate::sys;

/// The version of the protocol.
const VERSION: u64 = 1;

/// The longest line that we take.
const MAX_LINE: usize = 64 * 1024 * 1024;

/// Messages and events that may wait for the main thread.
const QUEUE: usize = 1024;

/// How long a session has to clean up.
const GRACE: Duration = Duration::from_secs(3);

/// Sessions in one answer to `session/list`.
const PAGE: usize = 200;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const NOT_FOUND: i64 = -32002;

/// What a client wants for a session.
pub struct Wanted {
    /// Programs with tools.
    pub servers: Vec<mcp::Entry>,
    /// More directories to work in.
    pub dirs: Vec<PathBuf>,
}

type Start = dyn Fn(Wanted, EventSink) -> Result<Box<dyn Backend>, String> + Send + Sync;
type Delete = dyn Fn(&SessionId) -> Result<(), String> + Send + Sync;
type List = dyn Fn(Option<&Path>) -> Vec<SessionSummary> + Send + Sync;

/// What this needs from the rest of yach.
pub struct Host {
    /// Start a backend for one session. It sends `Options` after each `SessionStarted`.
    pub start: Arc<Start>,
    /// The sessions that can be loaded, of this directory or all.
    pub list: Arc<List>,
    /// Delete one that is not open. The error is for the user.
    pub delete: Arc<Delete>,
    /// Sees all messages of the protocol.
    pub tap: Option<Tap>,
    /// Write a line to stderr.
    pub note: fn(&str),
}

/// Why a request does not work: a code and a message.
type Refusal = (i64, String);

fn bad(why: impl Into<String>) -> Refusal {
    (INVALID_PARAMS, why.into())
}

/// Names a session here. It has no id of its own before it has started.
type Key = u64;

/// Something for the main thread.
enum Input {
    Message(Message),
    /// A line that is no message, and the id for the answer.
    Bad(Value, Refusal),
    Agent(Key, AgentEvent),
    /// The backend is there, or not.
    Started(Key, Result<(), Refusal>),
    /// The answer to a request, from a thread that worked on it.
    Answer(Value, Result<Value, Refusal>),
    /// Nobody asks any more. The error is a message for the user.
    End(Result<(), String>),
}

#[derive(Default)]
struct Backends {
    all: HashMap<Key, Box<dyn Backend>>,
    /// Those that are out of `all` and not stopped yet.
    leaving: usize,
    /// No more may run.
    is_closed: bool,
}

/// The backends that run.
#[derive(Clone, Default)]
struct Pool(Arc<(Mutex<Backends>, Condvar)>);

impl Pool {
    fn lock(&self) -> MutexGuard<'_, Backends> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn leaving(&self, all: &mut Backends, backend: Box<dyn Backend>) -> Leaving {
        all.leaving += 1;
        Leaving {
            pool: self.clone(),
            backend: Some(backend),
        }
    }

    /// Work that has to be done before yach ends: until this is dropped.
    fn work(&self) -> Leaving {
        self.lock().leaving += 1;
        Leaving {
            pool: self.clone(),
            backend: None,
        }
    }

    fn add(&self, key: Key, backend: Box<dyn Backend>) {
        let mut all = self.lock();
        if all.is_closed {
            let backend = self.leaving(&mut all, backend);
            drop(all);
            drop(backend);
        } else {
            all.all.insert(key, backend);
        }
    }

    fn take(&self, key: Key) -> Option<Leaving> {
        let mut all = self.lock();
        let backend = all.all.remove(&key)?;
        Some(self.leaving(&mut all, backend))
    }

    fn submit(&self, key: Key, command: Command) -> Result<(), BackendError> {
        let mut all = self.lock();
        let backend = all.all.get_mut(&key).ok_or(BackendError::Closed)?;
        backend.submit(command)
    }

    /// Stop all of them at once, and wait also for those that were leaving already. False if
    /// somebody else does.
    fn stop(&self) -> bool {
        let mut all = self.lock();
        if std::mem::replace(&mut all.is_closed, true) {
            return false;
        }
        for (_, backend) in std::mem::take(&mut all.all) {
            self.leaving(&mut all, backend).stop();
        }
        // Each has only its grace, so this is for one that hangs.
        let gone = self
            .0
            .1
            .wait_timeout_while(all, GRACE * 2, |all| all.leaving > 0);
        drop(gone);
        true
    }
}

/// A backend that nobody has any more. It is stopped when this is dropped, which takes time.
/// yach does not end before that.
struct Leaving {
    pool: Pool,
    backend: Option<Box<dyn Backend>>,
}

impl Leaving {
    fn stop(self) {
        thread::spawn(move || drop(self));
    }
}

impl Drop for Leaving {
    fn drop(&mut self) {
        if let Some(backend) = self.backend.take() {
            backend.shutdown(GRACE);
        }
        self.pool.lock().leaving -= 1;
        self.pool.0.1.notify_all();
    }
}

/// Stdout, and when the client has last taken something of it.
struct Watched<W> {
    out: W,
    last: Arc<Mutex<Instant>>,
}

impl<W: Write> Write for Watched<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // In parts, so that a long message does not look like a client that is gone.
        let part = &bytes[..bytes.len().min(16 * 1024)];
        let count = self.out.write(part)?;
        self.out.flush()?;
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// End the program, whatever the main thread waits for.
fn quit(pool: &Pool, code: i32) -> ! {
    if !pool.stop() {
        // The main thread does it, and is over soon. If not, this is.
        thread::sleep(Duration::from_secs(10));
    }
    std::process::exit(code)
}

/// Serve the client on stdin and stdout until it goes away. The error is a message for the
/// user.
pub fn run(host: Host) -> Result<(), String> {
    let mut signals = sys::catch_signals(&[sys::SIGINT, sys::SIGTERM, sys::SIGHUP])
        .map_err(|err| format!("cannot handle signals: {err}"))?;
    let (sender, inputs) = mpsc::sync_channel(QUEUE);
    let pool = Pool::default();

    // This works also when the main thread waits for stdout.
    let to_stop = pool.clone();
    let on_signal = thread::spawn(move || {
        let mut signal = [0];
        if signals.read_exact(&mut signal).is_ok() {
            quit(&to_stop, 128 + i32::from(signal[0]));
        }
    });
    let (to_main, tap, to_stop) = (sender.clone(), host.tap.clone(), pool.clone());
    let last = Arc::new(Mutex::new(Instant::now()));
    let out = Watched {
        out: io::stdout(),
        last: Arc::clone(&last),
    };
    thread::spawn(move || {
        let end = read(io::stdin(), &to_main, tap.as_ref());
        let code = i32::from(end.is_err());
        // The main thread may wait for a client that does not read any more.
        thread::spawn(move || {
            loop {
                thread::sleep(GRACE);
                let last = last.lock().unwrap_or_else(PoisonError::into_inner);
                if last.elapsed() >= GRACE {
                    break;
                }
            }
            quit(&to_stop, code);
        });
        let _ = to_main.send(Input::End(end));
    });

    let mut server = Server::new(out, host, pool.clone(), sender);
    let result = loop {
        let input = match server.has_more_output() {
            true => inputs.recv_timeout(encode::LIVE),
            false => inputs.recv().map_err(RecvTimeoutError::from),
        };
        match input {
            Ok(Input::End(result)) => break result,
            Ok(input) => server.take(input),
            Err(RecvTimeoutError::Timeout) => {}
            // Not while the server has a sender.
            Err(RecvTimeoutError::Disconnected) => break Ok(()),
        }
        server.show_output();
        if server.is_broken {
            // The client is gone.
            break Ok(());
        }
    };
    // Nobody waits for a place in the queue.
    drop(inputs);
    if !pool.stop() {
        // The other thread does, it also ends the program.
        let _ = on_signal.join();
    }
    result
}

/// A line for the protocol log, which has the values of `env` and `headers` only as "…".
fn without_secrets(line: &[u8]) -> Vec<u8> {
    let message = serde_json::from_slice::<Value>(line).ok();
    let Some(mut message) = message.filter(Value::is_object) else {
        // It cannot be searched, and helps nobody much.
        return match line.windows(10).any(|part| part == b"mcpServers") {
            true => b"\"no message, and maybe with secrets\"".to_vec(),
            false => line.to_vec(),
        };
    };
    let mut servers = message.pointer_mut("/params/mcpServers");
    if let Some(other) = servers.as_deref_mut().filter(|all| !all.is_array()) {
        // It is refused, and nobody knows where its values are.
        *other = json!("…");
    }
    for server in servers.and_then(Value::as_array_mut).into_iter().flatten() {
        for key in ["env", "headers"] {
            let Some(field) = server.get_mut(key) else {
                continue;
            };
            let Some(all) = field.as_array_mut() else {
                *field = json!("…");
                continue;
            };
            for one in all {
                match one.get_mut("value") {
                    Some(value) => *value = json!("…"),
                    None => *one = json!("…"),
                }
            }
        }
    }
    message.to_string().into_bytes()
}

/// What to do with a line that is no message.
fn wrong(line: &[u8], why: String) -> Input {
    let Ok(message) = serde_json::from_slice::<Value>(line) else {
        return Input::Bad(Value::Null, (PARSE_ERROR, why));
    };
    let id = message
        .get("id")
        .filter(|id| id.is_string() || id.is_number());
    let id = id.cloned().unwrap_or_default();
    if message.get("method").is_some() || id.is_null() {
        return Input::Bad(id, (INVALID_REQUEST, why));
    }
    // An answer without a result. It has an end too, and is no yes.
    let result = Err(RpcError {
        code: 0,
        message: why,
        data: None,
    });
    Input::Message(Message::Response { id, result })
}

/// The thread that reads stdin. Returns when nobody asks any more, with a message for the user
/// if that is an error.
fn read(stdin: impl Read, to_main: &SyncSender<Input>, tap: Option<&Tap>) -> Result<(), String> {
    let mut reader = BufReader::with_capacity(64 * 1024, stdin);
    let mut line = Vec::new();
    loop {
        let end = match rpc::read_line(&mut reader, &mut line, MAX_LINE) {
            Ok(LineEnd::TooLong) => {
                // What follows is no message.
                break Err(format!("a message has over {} MiB", MAX_LINE >> 20));
            }
            Ok(end) => end,
            Err(err) => break Err(format!("cannot read from stdin: {err}")),
        };
        if !line.trim_ascii().is_empty() {
            if let Some(tap) = tap {
                tap(Way::ToAgent, &without_secrets(&line));
            }
            let input = match rpc::parse(&line) {
                Ok(message) => Input::Message(message),
                Err(why) => wrong(&line, why),
            };
            if to_main.send(input).is_err() {
                return Ok(());
            }
        }
        if end == LineEnd::Eof {
            break Ok(());
        }
        // Do not keep the memory of a huge message.
        line.shrink_to(1024 * 1024);
    }
}

/// How a session comes to be.
enum What {
    New,
    /// Show what was said.
    Load(SessionId),
    Resume(SessionId),
}

/// The request for a session, until it is answered.
struct Opening {
    request: Value,
    what: What,
    has_backend: bool,
    is_ready: bool,
}

/// A prompt that waits for its answer.
struct Turn {
    request: Value,
    text: String,
}

/// A request to change an option.
struct Setting {
    request: Value,
    option: String,
    value: String,
    /// With `session/set_mode`, the older way.
    is_mode: bool,
}

struct Session {
    /// Known from the start for an old one.
    id: Option<SessionId>,
    cwd: PathBuf,
    opening: Option<Opening>,
    /// Came before the client knew the session.
    later: Vec<AgentEvent>,
    options: Vec<SessionOption>,
    /// The first one is with the agent.
    turns: VecDeque<Turn>,
    settings: VecDeque<Setting>,
    /// The calls of this turn.
    tools: HashMap<ToolId, Shown>,
}

/// A question that the client has.
struct Asked {
    key: Key,
    request: PermissionId,
    tool: ToolId,
    is_form: bool,
}

struct Server<W> {
    out: W,
    host: Host,
    pool: Pool,
    /// For the threads that this starts.
    sender: SyncSender<Input>,
    /// What the client can do.
    has_forms: bool,
    has_notices: bool,
    sessions: HashMap<Key, Session>,
    asked: HashMap<u64, Asked>,
    next: u64,
    /// Stdout takes nothing any more.
    is_broken: bool,
}

/// The absolute path in this field.
fn directory(value: &Value) -> Option<PathBuf> {
    let path = value.as_str().map(PathBuf::from);
    path.filter(|path| path.is_absolute())
}

fn list<'a>(params: &'a Value, key: &str) -> Result<&'a [Value], Refusal> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(list)) => Ok(list),
        Some(_) => Err(bad(format!("{key} is no list"))),
    }
}

/// A server of the client. The error has no values of its environment (requirement E8).
fn server(value: &Value) -> Result<mcp::Entry, String> {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(String::from);
    let name = text(value, "name").unwrap_or_default();
    let is_fine = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    // It is a part of the names of tools, and models take only these.
    let short: String = name
        .chars()
        .map(|c| if is_fine(c) { c } else { '_' })
        .collect();
    let wrong = |why: &str| format!("the MCP server {name:?} is not used: {why}");
    let Some(command) = text(value, "command").filter(|command| !command.is_empty()) else {
        return Err(wrong("yach can use only servers that it starts itself"));
    };
    if short.is_empty() {
        return Err(wrong("it has no name"));
    }
    let args = list(value, "args").map_err(|(_, why)| wrong(&why))?;
    let args = args.iter().map(|arg| arg.as_str().map(String::from));
    let args = args.collect::<Option<Vec<_>>>();
    let args = args.ok_or_else(|| wrong("an argument is no text"))?;
    let env = list(value, "env").map_err(|(_, why)| wrong(&why))?;
    let env = env
        .iter()
        .map(|one| Some((text(one, "name")?, text(one, "value")?)));
    let env = env.collect::<Option<Vec<_>>>();
    let mut entry = mcp::Entry::new(&short, [vec![command], args].concat());
    entry.env = env.ok_or_else(|| wrong("a part of its environment is no text"))?;
    Ok(entry)
}

impl<W: Write> Server<W> {
    fn new(out: W, host: Host, pool: Pool, sender: SyncSender<Input>) -> Self {
        Self {
            out,
            host,
            pool,
            sender,
            has_forms: false,
            has_notices: false,
            sessions: HashMap::new(),
            asked: HashMap::new(),
            next: 0,
            is_broken: false,
        }
    }

    // ----- What goes out -----

    fn send(&mut self, line: &[u8]) {
        if self.is_broken {
            return;
        }
        if let Some(tap) = &self.host.tap {
            tap(Way::FromAgent, line);
        }
        let sent = self.out.write_all(line).and_then(|()| self.out.flush());
        self.is_broken = sent.is_err();
    }

    fn answer(&mut self, request: &Value, result: Result<Value, Refusal>) {
        let line = match result {
            Ok(result) => rpc::response(request, result),
            Err((code, why)) => rpc::error_response(request, code, &why),
        };
        self.send(&line);
    }

    fn update(&mut self, key: Key, update: Value) {
        let session = self.sessions.get(&key);
        let Some(id) = session.and_then(|session| session.id.as_ref()) else {
            return;
        };
        if !update.is_null() {
            let params = json!({"sessionId": id.0, "update": update});
            self.send(&rpc::notification("session/update", params));
        }
    }

    // ----- What comes in -----

    fn take(&mut self, input: Input) {
        match input {
            Input::Message(Message::Request { id, method, params }) => {
                let result = self.request(&id, &method, &params);
                // `None`: it is answered later.
                if let Some(result) = result.transpose() {
                    self.answer(&id, result);
                }
            }
            Input::Message(Message::Notification { method, params }) => {
                self.notification(&method, &params);
            }
            Input::Message(Message::Response { id, result }) => self.response(&id, &result),
            Input::Bad(id, why) => self.answer(&id, Err(why)),
            Input::Agent(key, event) => self.event(key, event),
            Input::Started(key, Ok(())) => {
                if let Some(opening) = self.opening(key) {
                    opening.has_backend = true;
                    self.open_when_ready(key);
                } else if let Some(backend) = self.pool.take(key) {
                    // Closed in the meantime.
                    backend.stop();
                }
            }
            Input::Started(key, Err(why)) => self.not_opened(key, why),
            Input::Answer(request, result) => self.answer(&request, result),
            // The loop has seen it.
            Input::End(_) => {}
        }
    }

    fn request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Value,
    ) -> Result<Option<Value>, Refusal> {
        match method {
            "initialize" => return Ok(Some(self.initialize(params))),
            "session/new" => self.open(id, params, What::New)?,
            "session/load" => self.open(id, params, What::Load(session_id(params)?))?,
            "session/resume" => self.open(id, params, What::Resume(session_id(params)?))?,
            "session/list" => self.list(id, params)?,
            "session/prompt" => {
                let key = self.find(params)?;
                let session = self.sessions.get_mut(&key).ok_or_else(unknown)?;
                let text = prompt::text(list(params, "prompt")?, &session.cwd).map_err(bad)?;
                let request = id.clone();
                session.turns.push_back(Turn { request, text });
                if session.turns.len() == 1 {
                    self.next_turn(key);
                }
            }
            "session/set_config_option" => {
                let option = params.get("configId").and_then(Value::as_str);
                let option = option.ok_or_else(|| bad("configId is missing"))?;
                self.set(id, params, option.into(), "value")?;
            }
            "session/set_mode" => {
                let key = self.find(params)?;
                let options = self.sessions.get(&key).map(|session| &session.options);
                let option = options.and_then(|options| encode::mode_of(options));
                let option = option.ok_or_else(|| bad("this session has no modes"))?;
                self.set(id, params, option.id.clone(), "modeId")?;
            }
            "session/close" | "session/delete" => {
                // One that is not open is closed. One that is about to open too.
                let id_of = session_id(params)?;
                let mut all = self.sessions.iter();
                let found = all.find(|(_, one)| one.id.as_ref() == Some(&id_of));
                let key = found.map(|(key, _)| *key);
                let backend = key.and_then(|key| self.forget(key));
                let (request, sender) = (id.clone(), self.sender.clone());
                let delete = (method == "session/delete").then(|| Arc::clone(&self.host.delete));
                let work = self.pool.work();
                thread::spawn(move || {
                    // Its file is free after that.
                    drop(backend);
                    let result = delete.map_or(Ok(()), |delete| delete(&id_of));
                    drop(work);
                    let result = result.map_err(|why| (INTERNAL_ERROR, why));
                    let _ = sender.send(Input::Answer(request, result.map(|()| json!({}))));
                });
            }
            _ => {
                let why = format!("yach does not know the method {method:?}");
                return Err((METHOD_NOT_FOUND, why));
            }
        }
        Ok(None)
    }

    fn notification(&mut self, method: &str, params: &Value) {
        match method {
            "session/cancel" => {
                if let Ok(key) = self.find(params) {
                    self.cancel(key, 1);
                }
            }
            "$/cancel_request" => {
                let Some(request) = params.get("requestId") else {
                    return;
                };
                let found = self.sessions.iter().find_map(|(key, session)| {
                    let at = session.turns.iter().position(|t| t.request == *request)?;
                    Some((*key, at))
                });
                // Only this one: the others were not cancelled.
                match found {
                    Some((key, 0)) => self.cancel(key, usize::MAX),
                    Some((key, at)) => {
                        let turns = self.sessions.get_mut(&key).map(|s| &mut s.turns);
                        if let Some(turn) = turns.and_then(|turns| turns.remove(at)) {
                            self.end(&turn, StopReason::Cancelled);
                        }
                    }
                    None => {}
                }
            }
            // Unknown ones are ignored, says JSON-RPC.
            _ => {}
        }
    }

    fn initialize(&mut self, params: &Value) -> Value {
        let can = |path: &str| {
            let found = params.pointer(&format!("/clientCapabilities/{path}"));
            found.is_some_and(Value::is_object)
        };
        self.has_forms = can("elicitation/form");
        self.has_notices = can("session/notices");
        json!({
            "protocolVersion": VERSION,
            "agentInfo": {"name": "yach", "title": "yach", "version": env!("CARGO_PKG_VERSION")},
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true},
                "mcpCapabilities": {"http": false, "sse": false},
                "sessionCapabilities": {
                    "list": {}, "resume": {}, "close": {}, "delete": {},
                    "additionalDirectories": {}
                }
            },
            "authMethods": []
        })
    }

    // ----- Sessions -----

    /// The session that a request is about, once the client knows it.
    fn find(&self, params: &Value) -> Result<Key, Refusal> {
        let id = session_id(params)?;
        let mut all = self.sessions.iter();
        let found = all.find(|(_, one)| one.id.as_ref() == Some(&id) && one.opening.is_none());
        found.map(|(key, _)| *key).ok_or_else(unknown)
    }

    fn opening(&mut self, key: Key) -> Option<&mut Opening> {
        self.sessions.get_mut(&key)?.opening.as_mut()
    }

    fn open(&mut self, request: &Value, params: &Value, what: What) -> Result<(), Refusal> {
        let cwd = params.get("cwd").and_then(directory);
        let cwd = cwd.ok_or_else(|| bad("cwd is no absolute path"))?;
        let dirs = list(params, "additionalDirectories")?.iter().map(directory);
        let dirs = dirs.collect::<Option<Vec<_>>>();
        let dirs = dirs.ok_or_else(|| bad("one of additionalDirectories is no absolute path"))?;
        let (mut servers, mut later) = (Vec::new(), Vec::new());
        for value in list(params, "mcpServers")? {
            match server(value) {
                Ok(mut server) => {
                    let name = server.name.clone();
                    let mut number = 2;
                    // Two names can be the same one here.
                    while servers
                        .iter()
                        .any(|one: &mcp::Entry| one.name == server.name)
                    {
                        server.name = format!("{name}_{number}");
                        number += 1;
                    }
                    servers.push(server);
                }
                Err(why) => later.push(AgentEvent::Warning(why)),
            }
        }
        let old = match &what {
            What::New => None,
            What::Load(id) | What::Resume(id) => Some(id.clone()),
        };
        // Nobody can have it twice.
        let mut all = self.sessions.iter();
        let open = all.find(|(_, one)| old.is_some() && one.id == old);
        let open = open.map(|(key, _)| *key);
        let before = open.and_then(|key| self.forget(key));

        self.next += 1;
        let key = self.next;
        let session = Session {
            id: old.clone(),
            cwd,
            opening: Some(Opening {
                request: request.clone(),
                what,
                has_backend: false,
                is_ready: false,
            }),
            later,
            options: Vec::new(),
            turns: VecDeque::new(),
            settings: VecDeque::new(),
            tools: HashMap::new(),
        };
        self.sessions.insert(key, session);
        let (start, list) = (Arc::clone(&self.host.start), Arc::clone(&self.host.list));
        let (pool, sender) = (self.pool.clone(), self.sender.clone());
        // This can look for servers with models.
        thread::spawn(move || {
            drop(before);
            let is_there = |id: &SessionId| list(None).iter().any(|one| one.id == *id);
            let result = if old.is_some_and(|id| !is_there(&id)) {
                Err(unknown())
            } else {
                let events = sender.clone();
                let sink = Box::new(move |event| drop(events.send(Input::Agent(key, event))));
                let started = start(Wanted { servers, dirs }, sink);
                started
                    .map(|backend| pool.add(key, backend))
                    .map_err(|why| (INTERNAL_ERROR, why))
            };
            let _ = sender.send(Input::Started(key, result));
        });
        Ok(())
    }

    fn open_when_ready(&mut self, key: Key) {
        let Some(session) = self.sessions.get(&key) else {
            return;
        };
        let Some(opening) = &session.opening else {
            return;
        };
        if !(opening.is_ready && opening.has_backend) {
            return;
        }
        let cwd = session.cwd.clone();
        let command = match &opening.what {
            What::New => Command::NewSession { cwd },
            What::Load(id) | What::Resume(id) => Command::LoadSession {
                id: id.clone(),
                cwd,
            },
        };
        if let Err(err) = self.pool.submit(key, command) {
            self.not_opened(key, (INTERNAL_ERROR, err.to_string()));
        }
    }

    fn not_opened(&mut self, key: Key, why: Refusal) {
        let session = self.sessions.get_mut(&key);
        let opening = session.and_then(|session| session.opening.take());
        if let Some(backend) = self.forget(key) {
            backend.stop();
        }
        if let Some(opening) = opening {
            self.answer(&opening.request, Err(why));
        }
    }

    /// The session has its options: the client can have it.
    fn opened(&mut self, key: Key) {
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        let (Some(opening), Some(id)) = (session.opening.take(), &session.id) else {
            return;
        };
        let mut result = json!({"configOptions": encode::options(&session.options)});
        if let Some(modes) = encode::mode_of(&session.options) {
            result["modes"] = encode::modes(modes);
        }
        if matches!(opening.what, What::New) {
            result["sessionId"] = json!(id.0);
        }
        let later = std::mem::take(&mut session.later);
        session.tools.clear();
        self.answer(&opening.request, Ok(result));
        for event in later {
            self.event(key, event);
        }
    }

    /// Drop everything about a session, and answer all that waits for it. The backend is for
    /// the caller to stop.
    fn forget(&mut self, key: Key) -> Option<Leaving> {
        self.cancel_questions(key, None);
        if let Some(mut session) = self.sessions.remove(&key) {
            for turn in &session.turns {
                self.end(turn, StopReason::Cancelled);
            }
            let closed = || (INTERNAL_ERROR, "the session was closed".to_string());
            let opening = session.opening.take().map(|opening| opening.request);
            let settings = session.settings.into_iter().map(|one| one.request);
            for request in opening.into_iter().chain(settings) {
                self.answer(&request, Err(closed()));
            }
        }
        self.pool.take(key)
    }

    fn list(&mut self, request: &Value, params: &Value) -> Result<(), Refusal> {
        let cwd = match params.get("cwd") {
            None | Some(Value::Null) => None,
            Some(cwd) => Some(directory(cwd).ok_or_else(|| bad("cwd is no absolute path"))?),
        };
        // It is the number of the first one.
        let start = match params.get("cursor") {
            None | Some(Value::Null) => 0,
            Some(cursor) => cursor
                .as_str()
                .and_then(|cursor| cursor.parse::<usize>().ok())
                .ok_or_else(|| bad("the cursor is not one of yach"))?,
        };
        let (list, sender) = (Arc::clone(&self.host.list), self.sender.clone());
        let request = request.clone();
        thread::spawn(move || {
            let all = list(cwd.as_deref());
            let page = all.iter().skip(start).take(PAGE);
            let mut result = json!({"sessions": page.map(encode::session).collect::<Vec<_>>()});
            let next = start.saturating_add(PAGE);
            if next < all.len() {
                result["nextCursor"] = json!(next.to_string());
            }
            let _ = sender.send(Input::Answer(request, Ok(result)));
        });
        Ok(())
    }

    fn set(
        &mut self,
        request: &Value,
        params: &Value,
        option: String,
        field: &str,
    ) -> Result<(), Refusal> {
        let key = self.find(params)?;
        let session = self.sessions.get_mut(&key).ok_or_else(unknown)?;
        let value = params.get(field).and_then(Value::as_str);
        let value = value.ok_or_else(|| bad(format!("{field} is no text")))?;
        let command = Command::SetOption {
            session: session.id.clone().ok_or_else(unknown)?,
            option: option.clone(),
            value: value.into(),
        };
        self.pool.submit(key, command).map_err(|err| match err {
            BackendError::UnknownOption => bad("there is no such option or value"),
            err => (INTERNAL_ERROR, err.to_string()),
        })?;
        // Leads to `Options`.
        session.settings.push_back(Setting {
            request: request.clone(),
            option,
            value: value.into(),
            is_mode: field == "modeId",
        });
        Ok(())
    }

    // ----- Turns -----

    /// Give the first prompt to the agent. One that it does not take is answered, and the next
    /// one is the first.
    fn next_turn(&mut self, key: Key) {
        while let Some(session) = self.sessions.get_mut(&key) {
            let (Some(turn), Some(id)) = (session.turns.front(), &session.id) else {
                return;
            };
            let command = Command::Prompt {
                session: id.clone(),
                text: turn.text.clone(),
            };
            let Err(err) = self.pool.submit(key, command) else {
                return;
            };
            if let Some(turn) = session.turns.pop_front() {
                self.answer(&turn.request, Err((INTERNAL_ERROR, err.to_string())));
            }
        }
    }

    fn end(&mut self, turn: &Turn, reason: StopReason) {
        let result = match encode::stop_reason(reason) {
            Ok(reason) => Ok(json!({"stopReason": reason})),
            Err(why) => Err((INTERNAL_ERROR, why)),
        };
        self.answer(&turn.request, result);
    }

    /// Stop the turn, and drop the prompts that wait but for the first `keep`, which counts
    /// the one that runs. Its answer comes when the agent has stopped.
    fn cancel(&mut self, key: Key, keep: usize) {
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        let Some(id) = session.id.clone() else {
            return;
        };
        let keep = keep.min(session.turns.len());
        let dropped = session.turns.split_off(keep);
        // If nothing runs there is nothing to stop.
        let _ = self.pool.submit(key, Command::Cancel { session: id });
        for turn in dropped {
            self.end(&turn, StopReason::Cancelled);
        }
    }

    fn turn_ended(&mut self, key: Key, reason: StopReason) {
        self.cancel_questions(key, None);
        self.end_calls(key, None);
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        session.tools.clear();
        if let Some(turn) = session.turns.pop_front() {
            self.end(&turn, reason);
        }
        self.next_turn(key);
    }

    // ----- Events -----

    fn event(&mut self, key: Key, event: AgentEvent) {
        let Some(session) = self.sessions.get_mut(&key) else {
            // Of one that was closed.
            return;
        };
        if let Some(opening) = &session.opening {
            let is_replay = matches!(
                event,
                AgentEvent::Text { .. } | AgentEvent::Tool { .. } | AgentEvent::Plan { .. }
            );
            match (&event, &opening.what) {
                (AgentEvent::Usage { .. } | AgentEvent::Title { .. }, What::Load(_)) => {}
                (_, What::Load(_)) if is_replay => {}
                // Requirement E5.
                (_, What::Resume(_)) if is_replay => return,
                (
                    AgentEvent::Ready { .. }
                    | AgentEvent::SessionStarted { .. }
                    | AgentEvent::Options { .. }
                    | AgentEvent::Failed { .. }
                    | AgentEvent::Log(_)
                    | AgentEvent::Closed(_),
                    _,
                ) => {}
                _ => {
                    session.later.push(event);
                    return;
                }
            }
        }
        match event {
            AgentEvent::Ready { .. } => {
                if let Some(opening) = self.opening(key) {
                    opening.is_ready = true;
                    self.open_when_ready(key);
                }
            }
            AgentEvent::SessionStarted { session: id } => session.id = Some(id),
            AgentEvent::Options { options, .. } => self.options(key, options),
            AgentEvent::Failed { message, .. } => {
                if session.opening.is_some() {
                    self.not_opened(key, (INTERNAL_ERROR, message));
                } else if let Some(setting) = session.settings.pop_front() {
                    self.answer(&setting.request, Err((INTERNAL_ERROR, message)));
                }
            }
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            } => self.turn_ended(key, reason),
            AgentEvent::Text {
                role,
                message,
                text,
                ..
            } => {
                let kind = match role {
                    Role::User => "user_message",
                    Role::Agent => "agent_message",
                    Role::Thought => "agent_thought",
                };
                let message = message.as_ref().map(|message| message.0.as_str());
                self.update(key, encode::chunk(kind, message, &text));
            }
            AgentEvent::Places { places, .. } => {
                let text = Place::list(&places);
                self.update(key, encode::chunk("agent_message", None, &text));
            }
            AgentEvent::Tool { id, patch, .. } => self.tool(key, &id, patch),
            AgentEvent::Helper { tool, event, .. } => {
                // Of these only the calls that needed an answer are shown.
                if let AgentEvent::Tool { id, patch, .. } = *event {
                    let id = call_of(&tool, &id);
                    if session.tools.contains_key(&id) {
                        // The one that it has names the helper.
                        let patch = ToolPatch {
                            title: None,
                            ..patch
                        };
                        self.tool(key, &id, patch);
                    }
                }
            }
            AgentEvent::Plan { entries, .. } => self.update(key, encode::plan(&entries)),
            AgentEvent::Permission { request, ask, .. } => self.ask(key, request, *ask),
            AgentEvent::Commands { commands, .. } => {
                self.update(key, encode::commands(&commands));
            }
            AgentEvent::Usage { usage, .. } => {
                self.update(key, encode::usage(&usage).unwrap_or_default());
            }
            AgentEvent::Title { title, .. } => self.update(key, encode::title(title.as_deref())),
            AgentEvent::Warning(text) => {
                let update = if self.has_notices {
                    encode::notice(&text)
                } else {
                    self.next += 1;
                    encode::warning(&text, self.next)
                };
                self.update(key, update);
            }
            AgentEvent::Log(text) => (self.host.note)(&text),
            AgentEvent::Closed(reason) => {
                let why = match reason {
                    CloseReason::Stopped => "the agent stopped".into(),
                    CloseReason::Failed { message, .. } => message,
                };
                for turn in std::mem::take(&mut session.turns) {
                    self.end(&turn, StopReason::Error(why.clone()));
                }
                self.not_opened(key, (INTERNAL_ERROR, why));
            }
            // The answer to a prompt says the first one, and nobody asked for the others.
            AgentEvent::Turn { .. }
            | AgentEvent::Tokens { .. }
            | AgentEvent::Steered { .. }
            | AgentEvent::Sessions(_)
            | AgentEvent::Deleted(_) => {}
        }
    }

    fn options(&mut self, key: Key, options: Vec<SessionOption>) {
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        let mode = |options| encode::mode_of(options).map(|option| option.current.clone());
        let new_mode = mode(&options).filter(|new| mode(&session.options).as_ref() != Some(new));
        let is_new = session.options != options;
        session.options = options;
        if session.opening.is_some() {
            // Not those that came before the session.
            if session.id.is_some() {
                self.opened(key);
            }
            return;
        }
        // These can also be from before the change. Each change leads to some with its value.
        let has = |setting: &Setting| {
            let mut options = session.options.iter();
            options.any(|one| one.id == setting.option && one.current == setting.value)
        };
        let setting = session.settings.pop_front_if(|setting| has(setting));
        let all = encode::options(&session.options);
        let update = encode::options_update(&session.options);
        let has_all = setting.as_ref().is_some_and(|setting| !setting.is_mode);
        if let Some(setting) = setting {
            let result = match setting.is_mode {
                true => json!({}),
                false => json!({"configOptions": all}),
            };
            self.answer(&setting.request, Ok(result));
        }
        if is_new && !has_all {
            self.update(key, update);
        }
        if let Some(mode) = new_mode {
            self.update(key, encode::mode_update(&mode));
        }
    }

    fn tool(&mut self, key: Key, id: &ToolId, patch: ToolPatch) {
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        let is_new = !session.tools.contains_key(id);
        let shown = session.tools.entry(id.clone()).or_default();
        let update = shown.update(id, patch, is_new, &session.cwd);
        let has_ended = shown.has_ended();
        self.update(key, update);
        if has_ended {
            self.cancel_questions(key, Some(id));
            self.end_calls(key, Some(id));
        }
    }

    /// The calls of helpers that nothing more will come for.
    fn end_calls(&mut self, key: Key, parent: Option<&ToolId>) {
        let Some(session) = self.sessions.get(&key) else {
            return;
        };
        let is_left = |shown: &Shown| {
            let of = shown.parent.as_ref();
            of.is_some() && (parent.is_none() || of == parent) && !shown.has_ended()
        };
        let left = session.tools.iter().filter(|(_, shown)| is_left(shown));
        let left: Vec<_> = left.map(|(id, _)| id.clone()).collect();
        for id in left {
            let patch = ToolPatch {
                status: Some(ToolStatus::Failed),
                ..ToolPatch::default()
            };
            self.tool(key, &id, patch);
        }
    }

    fn has_more_output(&self) -> bool {
        let mut tools = self.sessions.values().flat_map(|one| one.tools.values());
        tools.any(Shown::has_more)
    }

    /// Of the tools that run.
    fn show_output(&mut self) {
        let mut updates = Vec::new();
        for (key, session) in &mut self.sessions {
            // What is replayed has its result.
            if session.opening.is_none() {
                let due = session.tools.iter_mut().filter(|(_, shown)| shown.is_due());
                updates.extend(due.map(|(id, shown)| (*key, shown.live(id, &session.cwd))));
            }
        }
        for (key, update) in updates {
            self.update(key, update);
        }
    }

    // ----- Questions -----

    fn ask(&mut self, key: Key, request: PermissionId, ask: PermissionAsk) {
        let id = match &ask.from {
            None => ask.tool.clone(),
            Some(from) => {
                let id = call_of(&ask.tool, &from.call);
                let title = ask.details.title.as_deref().unwrap_or("a tool");
                let patch = ToolPatch {
                    title: Some(format!("{}: {title}", from.name)),
                    status: Some(ToolStatus::Pending),
                    ..ask.details.clone()
                };
                if let Some(session) = self.sessions.get_mut(&key) {
                    let shown = session.tools.entry(id.clone()).or_default();
                    shown.parent = Some(ask.tool.clone());
                }
                self.tool_call(key, &id, patch);
                id
            }
        };
        let Some(session) = self.sessions.get(&key) else {
            return;
        };
        let Some(session) = &session.id else {
            return;
        };
        let is_form = ask.question.is_some() && self.has_forms;
        let (method, params) = match &ask.question {
            Some(question) if is_form => (
                "elicitation/create",
                json!({"sessionId": session.0, "toolCallId": id.0, "mode": "form",
                       "message": question, "requestedSchema": encode::form(&ask.options)}),
            ),
            question => {
                let mut call = json!({"toolCallId": id.0});
                let mut options = encode::permission_options(&ask);
                if let Some(question) = question {
                    call["title"] = json!(question);
                    if options.is_empty() {
                        // Something has to be there to go on. It is no answer.
                        options.push(json!({"optionId": "", "kind": "reject_once",
                                            "name": "I will answer in the next prompt"}));
                    }
                }
                (
                    "session/request_permission",
                    json!({"sessionId": session.0, "toolCall": call, "options": options}),
                )
            }
        };
        self.next += 1;
        let number = self.next;
        let asked = Asked {
            key,
            request,
            tool: id,
            is_form,
        };
        self.asked.insert(number, asked);
        self.send(&rpc::request(number, method, params));
    }

    /// Show a call that the client does not know yet, or a change to it.
    fn tool_call(&mut self, key: Key, id: &ToolId, patch: ToolPatch) {
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        if let Some(shown) = session.tools.get_mut(id) {
            let update = shown.update(id, patch, true, &session.cwd);
            self.update(key, update);
        }
    }

    /// Nobody waits for these answers any more.
    fn cancel_questions(&mut self, key: Key, tool: Option<&ToolId>) {
        let is_it = |asked: &Asked| asked.key == key && tool.is_none_or(|id| asked.tool == *id);
        let numbers = self.asked.iter().filter(|(_, asked)| is_it(asked));
        let numbers: Vec<_> = numbers.map(|(number, _)| *number).collect();
        for number in numbers {
            self.asked.remove(&number);
            let params = json!({"requestId": number});
            self.send(&rpc::notification("$/cancel_request", params));
        }
    }

    /// An answer of the user, or none. Requirement E4.
    fn response(&mut self, id: &Value, result: &Result<Value, RpcError>) {
        let asked = id.as_u64().and_then(|number| self.asked.remove(&number));
        let Some(asked) = asked else {
            // Too late, that happens.
            return;
        };
        let answer = match result {
            Ok(result) if asked.is_form => form_answer(result),
            Ok(result) => permission_answer(result),
            Err(err) => {
                let text = format!("the client did not answer a question: {}", err.message);
                (self.host.note)(&text);
                PermissionAnswer::Cancelled
            }
        };
        let request = asked.request;
        let submit = |answer| {
            let command = Command::AnswerPermission { request, answer };
            self.pool.submit(asked.key, command)
        };
        if submit(answer) == Err(BackendError::UnknownOption) {
            // The agent must not wait for ever.
            let _ = submit(PermissionAnswer::Cancelled);
        }
    }
}

fn permission_answer(result: &Value) -> PermissionAnswer {
    let get = |key: &str| result.pointer(key).and_then(Value::as_str);
    match (get("/outcome/outcome"), get("/outcome/optionId")) {
        (Some("selected"), Some(option)) => PermissionAnswer::Option(option.into()),
        _ => PermissionAnswer::Cancelled,
    }
}

fn form_answer(result: &Value) -> PermissionAnswer {
    let get = |key: &str| {
        let text = result.get("content")?.get(key)?.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_string())
    };
    if result.get("action").and_then(Value::as_str) != Some("accept") {
        return PermissionAnswer::Cancelled;
    }
    // Who writes something means that.
    let words = get(encode::WORDS).map(PermissionAnswer::Text);
    let choice = || get(encode::CHOICE).map(PermissionAnswer::Option);
    words.or_else(choice).unwrap_or(PermissionAnswer::Cancelled)
}

/// The id for the call of a helper: both have calls with the same ones.
fn call_of(helper: &ToolId, call: &ToolId) -> ToolId {
    ToolId(format!("{}.{}", helper.0, call.0))
}

fn session_id(params: &Value) -> Result<SessionId, Refusal> {
    let id = params.get("sessionId").and_then(Value::as_str);
    id.map(|id| SessionId(id.into()))
        .ok_or_else(|| bad("sessionId is missing"))
}

fn unknown() -> Refusal {
    (NOT_FOUND, "there is no such session".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentInfo, Choice, Features};

    struct Fake;

    impl Backend for Fake {
        fn submit(&mut self, _: Command) -> Result<(), BackendError> {
            Ok(())
        }

        fn shutdown(self: Box<Self>, _: Duration) {}
    }

    /// Options can be on their way when the client changes one: they are no answer to that.
    #[test]
    fn old_options_are_no_answer() {
        let (sender, _inputs) = mpsc::sync_channel(100);
        let pool = Pool::default();
        let host = Host {
            start: Arc::new(|_, _| Ok(Box::new(Fake))),
            list: Arc::new(|_| Vec::new()),
            delete: Arc::new(|_| Ok(())),
            tap: None,
            note: |_| {},
        };
        let mut server = Server::new(Vec::new(), host, pool.clone(), sender);
        let session = SessionId("s".into());
        let choice = |value: &str| Choice {
            value: value.into(),
            name: value.into(),
            description: None,
        };
        let mode = |now: &str| {
            let option = SessionOption {
                id: "mode".into(),
                name: "Mode".into(),
                category: Some("mode".into()),
                current: now.into(),
                choices: vec![choice("ask"), choice("plan")],
            };
            let session = session.clone();
            let options = vec![option];
            Input::Agent(1, AgentEvent::Options { session, options })
        };
        let message = |text: &str| Input::Message(rpc::parse(text.as_bytes()).unwrap());
        let set = |id: u32, value: &str| {
            message(&format!(
                r#"{{"id":{id},"method":"session/set_config_option","params":
                    {{"sessionId":"s","configId":"mode","value":"{value}"}}}}"#
            ))
        };
        server.take(message(
            r#"{"id":1,"method":"session/new","params":{"cwd":"/"}}"#,
        ));
        pool.add(1, Box::new(Fake));
        server.take(Input::Started(1, Ok(())));
        let agent = AgentInfo {
            name: "y".into(),
            version: None,
        };
        let features = Features::default();
        server.take(Input::Agent(1, AgentEvent::Ready { agent, features }));
        let started = session.clone();
        server.take(Input::Agent(
            1,
            AgentEvent::SessionStarted { session: started },
        ));
        server.take(mode("ask"));
        server.out.clear();
        for input in [set(2, "plan"), set(3, "ask"), mode("ask")] {
            server.take(input);
        }
        assert!(server.out.is_empty());
        server.take(mode("plan"));
        server.take(mode("ask"));
        let out = String::from_utf8(server.out).unwrap();
        let lines = out.lines().map(|line| serde_json::from_str(line).unwrap());
        let answers: Vec<(u64, String)> = lines
            .filter(|line: &Value| line["id"].is_u64())
            .map(|line| {
                let now = &line["result"]["configOptions"][0]["currentValue"];
                (line["id"].as_u64().unwrap(), now.as_str().unwrap().into())
            })
            .collect();
        assert_eq!(answers, [(2, "plan".into()), (3, "ask".into())]);
    }
}
