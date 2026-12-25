//! The client side of ACP version 1 without any I/O: lines and commands go in,
//! lines and events come out.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::decode::{self, Steering, Update, quoted};
use crate::backend::BackendError;
use crate::model::{
    AgentEvent, Command, Fate, Features, MessageId, PermissionAnswer, PermissionId, Request, Role,
    SessionId, SessionOption, SessionSummary, SteerId, StopReason, TurnState,
};
use crate::rpc::{self, Message, RpcError};

/// The ACP version we speak.
const VERSION: u64 = 1;

/// The agent needs the user to sign in.
const AUTH_REQUIRED: i64 = -32000;

/// Give up after this many lines in a row that are not messages.
const MAX_BAD_LINES: u32 = 100;

/// What to do after something went in.
#[derive(Debug, Default, PartialEq)]
pub struct Output {
    /// Lines for the agent.
    pub lines: Vec<Vec<u8>>,
    /// Events for the user interface.
    pub events: Vec<AgentEvent>,
    /// The connection is of no use any more, and why.
    pub fail: Option<String>,
}

impl Output {
    fn event(event: AgentEvent) -> Self {
        Self {
            events: vec![event],
            ..Self::default()
        }
    }

    fn log(text: String) -> Self {
        Self::event(AgentEvent::Log(text))
    }

    fn fail(why: String) -> Self {
        Self {
            fail: Some(why),
            ..Self::default()
        }
    }
}

/// The most pages of a list of sessions. It is sorted, so older ones are missing then.
const MAX_PAGES: usize = 20;

/// The code of ACP for a session that does not exist.
const NOT_FOUND: i64 = -32002;

/// A request to the agent that has no response yet.
#[derive(Debug)]
enum Pending {
    Initialize,
    NewSession,
    LoadSession(SessionId),
    /// With the question and what is known from the pages before.
    ListSessions {
        params: Value,
        found: Vec<SessionSummary>,
        pages: usize,
    },
    DeleteSession(SessionId),
    SetOption(SessionId),
    /// The older way to change the mode, its response is empty.
    SetMode(SessionId, String),
    Prompt(SessionId),
    Steer(SessionId, SteerId),
}

/// A permission request that the user has not answered.
#[derive(Debug)]
struct OpenPermission {
    session: SessionId,
    /// The id of the agent's request.
    id: Value,
    options: Vec<String>,
}

#[derive(Debug, Default)]
struct Session {
    running: bool,
    cancelled: bool,
    options: Vec<SessionOption>,
    /// The agent has only the older modes, the option for it is made up.
    only_modes: bool,
    /// The run of goose.
    run: Option<String>,
    /// Prompts for that run, until its id is known.
    held: Vec<(SteerId, String)>,
    /// Prompts that goose has, and the ids of their messages.
    steers: HashMap<String, SteerId>,
    /// Prompts that the agent keeps for its next step.
    kept: Vec<SteerId>,
    /// The message that the model writes.
    message: Option<String>,
}

/// The state of a connection.
#[derive(Debug, Default)]
pub struct Connection {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    permissions: BTreeMap<PermissionId, OpenPermission>,
    /// The sessions we started or loaded.
    sessions: HashMap<SessionId, Session>,
    /// `None` until the agent is ready.
    features: Option<Features>,
    steering: Option<Steering>,
    sign_in_help: String,
    bad_lines: u32,
    closed: bool,
}

impl Connection {
    /// The first line to send.
    pub fn start(&mut self) -> Vec<u8> {
        let params = json!({
            "protocolVersion": VERSION,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
                "session": {"notices": {}},
            },
            "clientInfo": {
                "name": "yach",
                "title": "yach",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        self.request("initialize", params, Pending::Initialize)
    }

    /// Whether the agent has answered the first request.
    pub fn is_ready(&self) -> bool {
        self.features.is_some()
    }

    fn request(&mut self, method: &str, params: Value, pending: Pending) -> Vec<u8> {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, pending);
        rpc::request(id, method, params)
    }

    /// Take a command from the user.
    pub fn submit(&mut self, command: Command) -> Result<Output, BackendError> {
        if self.closed {
            return Err(BackendError::Closed);
        }
        let Some(features) = self.features else {
            return Err(BackendError::NotReady);
        };
        let mut output = Output::default();
        match command {
            Command::NewSession { cwd } => {
                let params = json!({"cwd": cwd.to_string_lossy(), "mcpServers": []});
                let line = self.request("session/new", params, Pending::NewSession);
                output.lines.push(line);
            }
            Command::LoadSession { id, cwd } => {
                if !features.load_session {
                    return Err(BackendError::Unsupported);
                }
                let params =
                    json!({"sessionId": id.0, "cwd": cwd.to_string_lossy(), "mcpServers": []});
                let line = self.request("session/load", params, Pending::LoadSession(id));
                output.lines.push(line);
            }
            Command::ListSessions { cwd } => {
                if !features.list_sessions {
                    return Err(BackendError::Unsupported);
                }
                let params = match cwd {
                    Some(cwd) => json!({"cwd": cwd.to_string_lossy()}),
                    None => json!({}),
                };
                let pending = Pending::ListSessions {
                    params: params.clone(),
                    found: Vec::new(),
                    pages: 1,
                };
                let line = self.request("session/list", params, pending);
                output.lines.push(line);
            }
            Command::DeleteSession { id } => {
                if !features.delete_sessions {
                    return Err(BackendError::Unsupported);
                }
                let params = json!({"sessionId": id.0});
                let line = self.request("session/delete", params, Pending::DeleteSession(id));
                output.lines.push(line);
            }
            Command::Prompt { session, text } => {
                let state = self.sessions.entry(session.clone()).or_default();
                if state.running {
                    return Err(BackendError::Busy);
                }
                state.running = true;
                state.cancelled = false;
                let params =
                    json!({"sessionId": session.0, "prompt": [{"type": "text", "text": text}]});
                let line = self.request("session/prompt", params, Pending::Prompt(session.clone()));
                output.lines.push(line);
                output.events.push(AgentEvent::Turn {
                    session,
                    state: TurnState::Running,
                });
            }
            Command::Steer { session, id, text } => {
                let steering = self.steering.ok_or(BackendError::Unsupported)?;
                let state = self.sessions.entry(session.clone()).or_default();
                if !state.running || state.cancelled {
                    // The turn has ended just now.
                    let fate = Fate::Refused;
                    let event = AgentEvent::Steered { session, id, fate };
                    output.events.push(event);
                } else if steering == Steering::Goose && state.run.is_none() {
                    state.held.push((id, text));
                } else {
                    output.lines.push(self.steer(session, id, &text));
                }
            }
            Command::OpenSide { .. }
            | Command::Close { .. }
            | Command::Run { .. }
            | Command::StopHelper { .. } => {
                return Err(BackendError::Unsupported);
            }
            Command::Cancel { session } => {
                // It may have ended just now, that is no error.
                if let Some(state) = self.sessions.get_mut(&session)
                    && state.running
                {
                    state.cancelled = true;
                    // The agent never gets them. They go back at the end of the turn.
                    state.held.clear();
                    let params = json!({"sessionId": session.0});
                    let line = rpc::notification("session/cancel", params);
                    output.lines.push(line);
                    output.lines.extend(self.cancel_permissions(&session));
                }
            }
            Command::AnswerPermission { request, answer } => {
                let open = self.permissions.get(&request);
                let open = open.ok_or(BackendError::UnknownRequest)?;
                let outcome = match answer {
                    PermissionAnswer::Option(id) if open.options.contains(&id) => {
                        json!({"outcome": "selected", "optionId": id})
                    }
                    PermissionAnswer::Option(_) | PermissionAnswer::Text(_) => {
                        return Err(BackendError::UnknownOption);
                    }
                    PermissionAnswer::Cancelled => json!({"outcome": "cancelled"}),
                };
                let line = rpc::response(&open.id, json!({"outcome": outcome}));
                output.lines.push(line);
                self.permissions.remove(&request);
            }
            Command::SetOption {
                session,
                option,
                value,
            } => {
                let known = self.sessions.get(&session);
                let only_modes = known.is_some_and(|s| s.only_modes);
                output.lines.push(if only_modes {
                    let params = json!({"sessionId": session.0, "modeId": value});
                    self.request("session/set_mode", params, Pending::SetMode(session, value))
                } else {
                    let params =
                        json!({"sessionId": session.0, "configId": option, "value": value});
                    self.request(
                        "session/set_config_option",
                        params,
                        Pending::SetOption(session),
                    )
                });
            }
        }
        Ok(output)
    }

    /// The request to take in a prompt now.
    fn steer(&mut self, session: SessionId, id: SteerId, text: &str) -> Vec<u8> {
        let prompt = json!([{"type": "text", "text": text}]);
        let mut params = json!({"sessionId": session.0, "prompt": prompt});
        let run = self.sessions.get(&session).and_then(|s| s.run.clone());
        let method = match self.steering {
            Some(Steering::Goose) => {
                if let Some(params) = params.as_object_mut() {
                    params.insert("expectedRunId".into(), json!(run));
                }
                "_goose/unstable/session/steer"
            }
            _ => "_session/steering",
        };
        self.request(method, params, Pending::Steer(session, id))
    }

    /// Goose has started a run or ended one. Returns what waited for it.
    fn run_changed(&mut self, session: &SessionId, run: Option<String>) -> Vec<Vec<u8>> {
        let state = self.sessions.entry(session.clone()).or_default();
        state.run = run;
        if state.run.is_none() {
            return Vec::new();
        }
        let held = std::mem::take(&mut state.held).into_iter();
        held.map(|(id, text)| self.steer(session.clone(), id, &text))
            .collect()
    }

    /// The prompt from `Steer` that this update repeats: goose has taken it in.
    fn steered(&self, session: &SessionId, update: &Value) -> Option<SteerId> {
        let message = decode::prompt_message(update)?;
        self.sessions.get(session)?.steers.get(&message).copied()
    }

    /// Answer the open permission requests of a session with "cancelled".
    fn cancel_permissions(&mut self, session: &SessionId) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        self.permissions.retain(|_, open| {
            if open.session != *session {
                return true;
            }
            let outcome = json!({"outcome": {"outcome": "cancelled"}});
            lines.push(rpc::response(&open.id, outcome));
            false
        });
        lines
    }

    /// Take a line from the agent.
    pub fn receive(&mut self, line: &[u8]) -> Output {
        if self.closed || line.trim_ascii().is_empty() {
            return Output::default();
        }
        let message = match rpc::parse(line) {
            Ok(message) => message,
            Err(err) => {
                self.bad_lines += 1;
                if self.bad_lines > MAX_BAD_LINES {
                    return Output::fail(
                        "the agent does not speak ACP, check the command that starts it".into(),
                    );
                }
                return Output::log(format!("skipped a line from the agent: {err}"));
            }
        };
        self.bad_lines = 0;
        match message {
            Message::Request { id, method, params } => self.agent_request(id, &method, &params),
            Message::Notification { method, params } => self.notification(&method, &params),
            Message::Response { id, result } => {
                match id.as_u64().and_then(|id| self.pending.remove(&id)) {
                    Some(pending) => self.response(pending, result),
                    None => Output::log("a response to nothing we asked".into()),
                }
            }
        }
    }

    fn agent_request(&mut self, id: Value, method: &str, params: &Value) -> Output {
        let refuse = |code, message: &str, log| Output {
            lines: vec![rpc::error_response(&id, code, message)],
            events: vec![AgentEvent::Log(log)],
            fail: None,
        };
        if method != "session/request_permission" {
            let log = format!("the agent asked for {}, not supported", quoted(method));
            return refuse(rpc::METHOD_NOT_FOUND, "Method not found", log);
        }
        let Some((session, ask)) = decode::permission(params) else {
            let log = "a permission request without session or tool".into();
            return refuse(-32602, "Invalid params", log);
        };
        let state = self.sessions.get(&session);
        let was_cancelled = state.is_some_and(|s| s.cancelled);
        let is_working = state.is_some_and(|s| s.running) && !was_cancelled;
        if !is_working {
            // It was sent before the agent knew of a cancel. Or it is for a session that is
            // not on the screen: nobody would see the question, and the agent would wait.
            let outcome = json!({"outcome": {"outcome": "cancelled"}});
            let log = "a permission request outside of a turn is cancelled";
            let log = (!was_cancelled).then(|| AgentEvent::Log(log.into()));
            return Output {
                lines: vec![rpc::response(&id, outcome)],
                events: log.into_iter().collect(),
                fail: None,
            };
        }
        let request = PermissionId::new_one();
        self.permissions.insert(
            request,
            OpenPermission {
                session: session.clone(),
                id,
                options: ask.options.iter().map(|o| o.id.clone()).collect(),
            },
        );
        Output::event(AgentEvent::Permission {
            session,
            request,
            ask: ask.into(),
        })
    }

    fn notification(&mut self, method: &str, params: &Value) -> Output {
        // Names that start with $/ may be ignored.
        if method != "session/update" {
            return Output::log(format!("an unknown notification {}", quoted(method)));
        }
        let (Some(session), Some(update)) = (decode::session_id(params), params.get("update"))
        else {
            return Output::log("an update without session or content".into());
        };
        if let Some(id) = self.steered(&session, update) {
            // It is said for each piece of it, the first one counts.
            let fate = Fate::Taken;
            return Output::event(AgentEvent::Steered { session, id, fate });
        }
        let run = decode::run(update);
        let lines = run.map(|run| self.run_changed(&session, run));
        let output = self.update(session, update);
        Output {
            lines: lines.unwrap_or_default(),
            ..output
        }
    }

    fn update(&mut self, session: SessionId, update: &Value) -> Output {
        match decode::update(session.clone(), update) {
            Update::Event(event) => {
                if let AgentEvent::Text { role, message, .. } = &event
                    && *role != Role::User
                {
                    let mut events = self.new_step(&session, message.as_ref());
                    events.push(event);
                    return Output {
                        events,
                        ..Output::default()
                    };
                }
                if let AgentEvent::Options { options, .. } = &event {
                    // Also while it is loaded, then nothing else is known of it.
                    let state = self.sessions.entry(session).or_default();
                    state.options.clone_from(options);
                    state.only_modes = false;
                }
                Output::event(event)
            }
            Update::Mode(mode) => self.mode_changed(session, mode),
            Update::Nothing => Output::default(),
            Update::Unknown(what) => Output::log(format!("ignored {what}")),
        }
    }

    /// The model writes a piece of this message. If it is a new one, the model has read
    /// what the agent kept for it: nobody says so.
    fn new_step(&mut self, session: &SessionId, message: Option<&MessageId>) -> Vec<AgentEvent> {
        let Some(state) = self.sessions.get_mut(session) else {
            return Vec::new();
        };
        // The id of thoughts can be that of the message with something added.
        let is_same = match (&state.message, message) {
            (Some(old), Some(MessageId(new))) => old.starts_with(new) || new.starts_with(old),
            _ => false,
        };
        state.message = message.map(|id| id.0.clone());
        if is_same {
            return Vec::new();
        }
        let taken = state.kept.drain(..).map(|id| AgentEvent::Steered {
            session: session.clone(),
            id,
            fate: Fate::Taken,
        });
        taken.collect()
    }

    fn mode_changed(&mut self, session: SessionId, mode: String) -> Output {
        let options = self.sessions.get_mut(&session).map(|s| &mut s.options);
        let is_mode = |o: &&mut SessionOption| o.category.as_deref() == Some("mode");
        let Some(options) = options else {
            return Output::log("a mode for an unknown session".into());
        };
        let Some(option) = options.iter_mut().find(is_mode) else {
            return Output::log("a mode for a session without modes".into());
        };
        option.current = mode;
        Output::event(AgentEvent::Options {
            options: options.clone(),
            session,
        })
    }

    fn explain(&self, error: &RpcError) -> String {
        let said = match &error.data {
            Some(data) if *data != error.message => format!("{}: {data}", error.message),
            _ => error.message.clone(),
        };
        let help = &self.sign_in_help;
        // Others use this number for anything.
        if error.code == AUTH_REQUIRED && !help.is_empty() {
            return format!("the agent is not signed in. {help}. It says: {said}");
        }
        said
    }

    fn response(&mut self, pending: Pending, result: Result<Value, RpcError>) -> Output {
        let failed =
            |request| move |message| Output::event(AgentEvent::Failed { request, message });
        let result = result.map_err(|err| (self.explain(&err), err.code));
        match pending {
            Pending::Initialize => match result {
                Ok(result) => self.initialized(&result),
                Err((why, _)) => Output::fail(format!("the agent refused to start: {why}")),
            },
            Pending::NewSession => match result {
                Ok(result) => match decode::session_id(&result) {
                    Some(session) => self.session_started(session, &result),
                    None => failed(Request::NewSession)("the agent gave no session id".into()),
                },
                Err((why, _)) => failed(Request::NewSession)(why),
            },
            Pending::LoadSession(session) => match result {
                Ok(result) => self.session_started(session, &result),
                Err((why, _)) => failed(Request::LoadSession)(why),
            },
            Pending::ListSessions {
                mut params,
                mut found,
                pages,
            } => match result {
                Ok(result) => {
                    found.extend(decode::sessions(&result));
                    let next = result.get("nextCursor").filter(|next| next.is_string());
                    match next
                        .filter(|next| pages < MAX_PAGES && params.get("cursor") != Some(next))
                    {
                        Some(next) => {
                            params["cursor"] = next.clone();
                            let pending = Pending::ListSessions {
                                params: params.clone(),
                                found,
                                pages: pages + 1,
                            };
                            Output {
                                lines: vec![self.request("session/list", params, pending)],
                                ..Output::default()
                            }
                        }
                        None => Output::event(AgentEvent::Sessions(found)),
                    }
                }
                // Those of the pages before are better than nothing.
                Err(_) if !found.is_empty() => Output::event(AgentEvent::Sessions(found)),
                Err((why, _)) => failed(Request::ListSessions)(why),
            },
            Pending::DeleteSession(session) => match result {
                // It is gone already, says ACP.
                Ok(_) | Err((_, NOT_FOUND)) => Output::event(AgentEvent::Deleted(session)),
                Err((why, _)) => failed(Request::DeleteSession)(why),
            },
            Pending::SetOption(session) => match result {
                Ok(result) => match decode::options(&result) {
                    Some(options) => self.options(session, options),
                    None => failed(Request::SetOption)("the agent gave no options".into()),
                },
                Err((why, _)) => failed(Request::SetOption)(why),
            },
            Pending::SetMode(session, mode) => match result {
                Ok(_) => self.mode_changed(session, mode),
                Err((why, _)) => failed(Request::SetOption)(why),
            },
            Pending::Steer(session, id) => {
                let answer = result.as_ref().ok();
                let message = answer.and_then(|r| r.get("messageId")?.as_str());
                if let Some(message) = message
                    && self.steering == Some(Steering::Goose)
                {
                    let state = self.sessions.entry(session).or_default();
                    state.steers.insert(message.into(), id);
                    return Output::default();
                }
                let outcome = answer.and_then(|r| r.get("outcome")?.as_str());
                let fate = if outcome == Some("injected") {
                    let state = self.sessions.entry(session.clone()).or_default();
                    state.kept.push(id);
                    Fate::Kept
                } else {
                    Fate::Refused
                };
                let mut output = Output::event(AgentEvent::Steered { session, id, fate });
                if let Err((why, _)) = &result {
                    let text = format!("the agent took no prompt while it works: {why}");
                    output.events.push(AgentEvent::Log(text));
                }
                output
            }
            Pending::Prompt(session) => {
                let state = self.sessions.entry(session.clone()).or_default();
                state.running = false;
                state.held.clear();
                state.steers.clear();
                state.kept.clear();
                state.message = None;
                let mut events = Vec::new();
                let reason = match result {
                    Ok(result) => {
                        let tokens = decode::tokens(&result);
                        events.extend(tokens.map(|tokens| AgentEvent::Tokens {
                            session: session.clone(),
                            tokens,
                        }));
                        decode::stop_reason(&result)
                    }
                    // Some agents answer a cancelled prompt with an error.
                    Err(_) if state.cancelled => StopReason::Cancelled,
                    Err((why, _)) => StopReason::Error(why),
                };
                let lines = self.cancel_permissions(&session);
                events.push(AgentEvent::Turn {
                    session,
                    state: TurnState::Idle(reason),
                });
                Output {
                    lines,
                    events,
                    fail: None,
                }
            }
        }
    }

    fn initialized(&mut self, result: &Value) -> Output {
        let version = result.get("protocolVersion").and_then(Value::as_u64);
        if version != Some(VERSION) {
            let theirs = version.map_or("an unknown version".into(), |v| format!("version {v}"));
            return Output::fail(format!(
                "the agent speaks {theirs} of ACP, yach needs version {VERSION}"
            ));
        }
        let features = decode::features(result);
        self.features = Some(features);
        self.steering = decode::steering(result);
        self.sign_in_help = decode::sign_in_help(result);
        Output::event(AgentEvent::Ready {
            agent: decode::agent_info(result),
            features,
        })
    }

    fn session_started(&mut self, session: SessionId, result: &Value) -> Output {
        let state = self.sessions.entry(session.clone()).or_default();
        // Agents send both for older clients.
        let (options, only_modes) = match (decode::options(result), decode::modes(result)) {
            (Some(options), _) if !options.is_empty() => (options, false),
            (_, Some(modes)) => (vec![modes], true),
            (Some(none), None) => (none, false),
            // They may have come before this answer.
            (None, None) => (state.options.clone(), state.only_modes),
        };
        state.options.clone_from(&options);
        state.only_modes = only_modes;
        let mut output = Output::event(AgentEvent::SessionStarted {
            session: session.clone(),
        });
        if !options.is_empty() {
            output.events.push(AgentEvent::Options { session, options });
        }
        output
    }

    fn options(&mut self, session: SessionId, options: Vec<SessionOption>) -> Output {
        let state = self.sessions.entry(session.clone()).or_default();
        state.options.clone_from(&options);
        Output::event(AgentEvent::Options { session, options })
    }

    /// The agent is gone. Returns the end of the turns that were running.
    pub fn close(&mut self) -> Vec<AgentEvent> {
        self.closed = true;
        self.permissions.clear();
        let prompts = self.pending.drain().filter_map(|(_, p)| match p {
            Pending::Prompt(session) => Some(session),
            _ => None,
        });
        prompts
            .map(|session| AgentEvent::Turn {
                session,
                state: TurnState::Idle(StopReason::Error("the agent stopped".into())),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
