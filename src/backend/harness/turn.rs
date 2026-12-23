//! A session: it takes prompts, asks the model, runs what it calls, and goes on until the
//! model has nothing more to call.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use super::context::{Answered, Context};
use super::model::Model;
use super::model::chat::{self, Delta, Parser, RawCall, Reply};
use super::model::http::{self, Piece};
use super::permission::{self, Decision, Rules};
use super::repair;
use super::tools::{self, Cancel, Intent, Job, Place, TICK, Tool, ToolError};
use super::{Common, Prompt, Session};
use crate::backend::Way;
use crate::model::{
    AgentEvent, Fate, MessageId, PermissionAsk, Role, SessionId, SteerId, StopReason, Tokens,
    ToolContent, ToolId, ToolKind, ToolPatch, ToolStatus, TurnState, Usage,
};

/// A server that sends nothing for so long is gone. Some send a call only when it is
/// complete, and a long one takes minutes.
const SILENCE: Duration = Duration::from_secs(10 * 60);

/// The longest pause before the next try.
const MAX_PAUSE: Duration = Duration::from_secs(60);

/// Tries before giving up on a server that never answered: the address is wrong then.
const FIRST_TRIES: u32 = 3;

/// The same call with the same result: so many of the last ones, then the model is told,
/// and at the second number the turn ends.
const LAST_CALLS: usize = 10;
const SAME_TOLD: usize = 4;
const SAME_END: usize = 7;

/// How often in a row the model is told that its answer was cut off.
const MAX_CUT: u32 = 2;

const CUT: &str = "[yach: your answer reached the limit of tokens before anything in it was \
                   complete, so nothing happened. Do it in smaller steps.]";
const IN_TEXT: &str = "[yach: you wrote a tool call as text, nothing ran. Call the tool itself.]";
const LOOP: &str = "[yach: this call gave the same result several times. Do something else.]";

/// Why there is no answer.
enum Failure {
    Cancelled,
    /// It can work the next time. And how long to wait, if the server says so.
    Later(String, Option<Duration>),
    Final(String),
}

/// A call that is understood: the tool, its arguments, and what it would do.
type Planned = (&'static dyn Tool, serde_json::Value, Intent);

pub struct Turns {
    pub id: SessionId,
    pub session: Arc<Session>,
    pub common: Arc<Common>,
    pub events: Sender<AgentEvent>,
    pub place: Place,
    pub context: Context,
    pub rules: Rules,
    pub next_message: u64,
    pub next_tool: u64,
    /// A request has worked. Then a server that does not answer will come back.
    pub has_worked: bool,
}

impl Turns {
    pub fn send(&self, event: AgentEvent) {
        // Nobody listens any more: the turn is cancelled as well.
        let _ = self.events.send(event);
    }

    /// Work until the session is closed.
    pub fn run(mut self) {
        while let Some(prompt) = self.session.next_prompt() {
            let Prompt {
                before,
                text,
                cancel,
            } = prompt;
            self.send(AgentEvent::Turn {
                session: self.id.clone(),
                state: TurnState::Running,
            });
            let mut tokens = Tokens::default();
            self.take(before);
            self.context.user(&text);
            let reason = loop {
                let reason = self.turn(&cancel, &mut tokens);
                // Prompts that came with the last answer go on in the same turn.
                let goes_on = reason == StopReason::Done && !cancel.is_cancelled();
                if self.session.end_turn(goes_on) {
                    break reason;
                }
                self.take_steers();
            };
            if reason != StopReason::Cancelled {
                // Nothing goes on by itself: they are the next prompt.
                for (id, _) in self.session.take_steers() {
                    self.steered(id, Fate::Refused);
                }
            }
            if tokens.total > 0 {
                self.send(AgentEvent::Tokens {
                    session: self.id.clone(),
                    tokens,
                });
            }
            self.send(AgentEvent::Turn {
                session: self.id.clone(),
                state: TurnState::Idle(reason),
            });
        }
    }

    fn take_steers(&mut self) {
        let steers = self.session.take_steers();
        self.take(steers);
    }

    fn take(&mut self, steers: Vec<(SteerId, String)>) {
        for (id, text) in steers {
            self.context.user(&text);
            self.steered(id, Fate::Taken);
        }
    }

    fn steered(&self, id: SteerId, fate: Fate) {
        self.send(AgentEvent::Steered {
            session: self.id.clone(),
            id,
            fate,
        });
    }

    fn turn(&mut self, cancel: &Cancel, tokens: &mut Tokens) -> StopReason {
        let mut last = VecDeque::new();
        let (mut cut, mut told_in_text) = (0, false);
        let mut steps = 0;
        loop {
            let settings = self.session.settings();
            let limit = (settings.mode == permission::Mode::Ask).then_some(self.common.max_steps);
            if limit.is_some_and(|limit| steps >= limit) {
                return StopReason::MaxRequests;
            }
            steps += 1;
            let common = Arc::clone(&self.common);
            let Some(model) = common.models.get(settings.model) else {
                return StopReason::Error("there is no model".into());
            };
            let reply = match self.ask(model, cancel) {
                Ok(reply) => reply,
                Err(Failure::Cancelled) => return StopReason::Cancelled,
                Err(Failure::Later(why, _) | Failure::Final(why)) => {
                    return StopReason::Error(why);
                }
            };
            if let Some(count) = reply.count {
                tokens.total += count.read + count.written;
                tokens.written += count.written;
                self.usage(Some(count.read + count.written), model.context);
            }
            if reply.calls.is_empty() {
                self.context.answer(&reply, &[], model.thoughts);
                if reply.is_cut() {
                    cut += 1;
                    if !reply.text.is_empty() || cut > MAX_CUT {
                        return StopReason::MaxTokens;
                    }
                    self.context.user(CUT);
                } else if !told_in_text && repair::is_call_in_text(&reply.text, &tools::names()) {
                    told_in_text = true;
                    self.context.user(IN_TEXT);
                } else if reply.finish.as_deref() == Some("content_filter") {
                    return StopReason::Refused;
                } else {
                    if reply.text.is_empty() {
                        self.send(AgentEvent::Warning("the model gave an empty answer".into()));
                    }
                    return StopReason::Done;
                }
                continue;
            }
            cut = 0;
            let calls = self.calls(&reply, cancel, &mut last);
            self.context.answer(&reply, &calls, model.thoughts);
            if cancel.is_cancelled() {
                return StopReason::Cancelled;
            }
            if last.iter().any(|call| same(&last, call) >= SAME_END) {
                return StopReason::Other("the model repeats the same call".into());
            }
            self.take_steers();
        }
    }

    fn usage(&self, used: Option<u64>, size: Option<u64>) {
        self.send(AgentEvent::Usage {
            session: self.id.clone(),
            usage: Usage {
                used,
                size,
                cost: None,
            },
        });
    }

    // ----- the model -----

    /// Ask until there is an answer. A server that is away or busy gets time.
    fn ask(&mut self, model: &Model, cancel: &Cancel) -> Result<Reply, Failure> {
        let body = self.context.request(model);
        let start = Instant::now();
        let mut tries = 0;
        loop {
            let (why, wait) = match self.ask_once(model, &body, cancel) {
                Err(Failure::Later(why, wait)) => (why, wait),
                other => {
                    self.has_worked |= other.is_ok();
                    return other;
                }
            };
            tries += 1;
            let is_hopeless = !self.has_worked && tries >= FIRST_TRIES;
            let pause = self.common.pause * 2_u32.saturating_pow(tries.min(16) - 1);
            let pause = wait.unwrap_or(pause).min(MAX_PAUSE);
            if is_hopeless || start.elapsed() + pause > self.common.patience {
                return Err(Failure::Final(why));
            }
            let text = format!("{why}. Trying again in {:.0} s", pause.as_secs_f32().ceil());
            // The user needs to know once.
            self.send(match tries {
                1 => AgentEvent::Warning(text),
                _ => AgentEvent::Log(text),
            });
            let until = Instant::now() + pause;
            while Instant::now() < until {
                if cancel.is_cancelled() {
                    return Err(Failure::Cancelled);
                }
                std::thread::sleep(TICK.min(pause));
            }
        }
    }

    fn ask_once(&mut self, model: &Model, body: &[u8], cancel: &Cancel) -> Result<Reply, Failure> {
        if let Some(tap) = &self.common.tap {
            tap(Way::ToAgent, body);
        }
        self.next_message += 1;
        let answer = http::post(
            &model.target,
            "/chat/completions",
            model.key.as_deref(),
            body.to_vec(),
        );
        let mut parser = Parser::new(self.common.tap.clone());
        let mut refusal: Option<(u16, Option<Duration>, Vec<u8>)> = None;
        let mut heard = Instant::now();
        loop {
            if cancel.is_cancelled() {
                // The user has seen this part, so the model should know it too.
                let reply = Reply {
                    text: parser.text().into(),
                    ..Reply::default()
                };
                self.context.answer(&reply, &[], false);
                return Err(Failure::Cancelled);
            }
            let piece = match answer.next(TICK) {
                Some(piece) => piece.map_err(|why| Failure::Later(why, None))?,
                None if heard.elapsed() >= SILENCE => {
                    let minutes = SILENCE.as_secs() / 60;
                    let why = format!("the model server sent nothing for {minutes} minutes");
                    return Err(Failure::Later(why, None));
                }
                None => continue,
            };
            heard = Instant::now();
            match (piece, &mut refusal) {
                (Piece::Status(200..=299, _), _) => {}
                (Piece::Status(status, later), _) => refusal = Some((status, later, Vec::new())),
                (Piece::Data(part), Some((_, _, text))) => {
                    let room = (64 * 1024_usize).saturating_sub(text.len());
                    text.extend(part.into_iter().take(room));
                }
                (Piece::Data(part), None) => {
                    let deltas = parser.feed(&part).map_err(Failure::Final)?;
                    self.show(deltas);
                }
                (Piece::End, None) => {
                    let (reply, deltas) =
                        parser.finish().map_err(|why| Failure::Later(why, None))?;
                    self.show(deltas);
                    return Ok(reply);
                }
                (Piece::End, Some((status, later, text))) => {
                    return Err(refused(model, *status, *later, text));
                }
            }
        }
    }

    fn show(&self, deltas: Vec<Delta>) {
        for delta in deltas {
            let (role, text) = match delta {
                Delta::Text(text) => (Role::Agent, text),
                Delta::Thought(text) => (Role::Thought, text),
            };
            self.send(AgentEvent::Text {
                session: self.id.clone(),
                role,
                message: Some(MessageId(format!("m{}", self.next_message))),
                text,
            });
        }
    }

    // ----- tools -----

    fn tool_event(&self, id: &ToolId, patch: ToolPatch) {
        self.send(AgentEvent::Tool {
            session: self.id.clone(),
            id: id.clone(),
            patch,
        });
    }

    /// Run the calls of an answer, one after another. Each one gets a result.
    fn calls(&mut self, reply: &Reply, cancel: &Cancel, last: &mut VecDeque<u64>) -> Vec<Answered> {
        // First all of them are shown.
        let calls: Vec<_> = reply
            .calls
            .iter()
            .map(|call| {
                self.next_tool += 1;
                let id = ToolId(format!("t{}", self.next_tool));
                let planned = if reply.is_cut() {
                    let text = "Not run: your answer reached the limit of tokens, this call may \
                                not be complete. Do it in smaller steps.";
                    Err(ToolError(text.into()))
                } else {
                    plan(call, &self.place)
                };
                self.tool_event(&id, announced(call, &planned));
                (call, id, planned)
            })
            .collect();
        let mut answered = Vec::new();
        for (call, id, planned) in calls {
            let (name, arguments) = match &planned {
                Ok((tool, args, _)) => (tool.spec().name.to_string(), args.to_string()),
                Err(_) => (call.name.clone(), valid(&call.arguments)),
            };
            let (status, mut result) = self.call(&id, planned, cancel);
            self.tool_event(
                &id,
                ToolPatch {
                    status: Some(status),
                    content: Some(vec![ToolContent::Text(result.clone())]),
                    ..ToolPatch::default()
                },
            );
            let mut hasher = DefaultHasher::new();
            (&name, &arguments, &result).hash(&mut hasher);
            let hash = hasher.finish();
            last.push_back(hash);
            if last.len() > LAST_CALLS {
                last.pop_front();
            }
            if same(last, &hash) >= SAME_TOLD {
                result.push_str(&format!("\n{LOOP}"));
            }
            answered.push(Answered {
                id: self.context.call_id(&call.id),
                name,
                arguments,
                result,
            });
        }
        answered
    }

    /// Ask if needed, and run it. The status and the result.
    fn call(
        &mut self,
        id: &ToolId,
        planned: Result<Planned, ToolError>,
        cancel: &Cancel,
    ) -> (ToolStatus, String) {
        let failed = |text: String| (ToolStatus::Failed, text);
        let (tool, args, intent) = match planned {
            Ok(planned) => planned,
            Err(ToolError(text)) => return failed(text),
        };
        if cancel.is_cancelled() {
            return failed("Not run: the user stopped the turn.".into());
        }
        let name = tool.spec().name;
        // The mode as it is now, the user may have changed it a moment ago.
        match self
            .rules
            .decide(self.session.settings().mode, name, &intent)
        {
            Decision::Run => {}
            Decision::Refuse(why) => return failed(why),
            Decision::Ask => {
                let options = permission::options(name, &intent);
                let ids = options.iter().map(|option| option.id.clone()).collect();
                let request = self.common.next_permission();
                self.session.open(request, ids);
                self.send(AgentEvent::Permission {
                    session: self.id.clone(),
                    request,
                    ask: Box::new(PermissionAsk {
                        tool: id.clone(),
                        details: details(tool.spec().kind, &intent),
                        options,
                    }),
                });
                let answer = self.session.wait_for_answer(cancel);
                if cancel.is_cancelled() {
                    return failed("Not run: the user stopped the turn.".into());
                }
                if !self.rules.answer(answer.as_deref(), name, &intent) {
                    return failed("The user did not allow this. It did not run.".into());
                }
            }
        }
        self.tool_event(
            id,
            ToolPatch {
                status: Some(ToolStatus::Running),
                ..ToolPatch::default()
            },
        );
        let live = |text| {
            self.tool_event(
                id,
                ToolPatch {
                    live_output: Some(text),
                    ..ToolPatch::default()
                },
            );
        };
        let job = Job {
            cancel,
            place: &self.place,
            live: &live,
        };
        match tool.run(&args, &intent, &job) {
            Ok(output) if output.is_stopped => failed(output.text),
            Ok(output) => (ToolStatus::Completed, output.text),
            Err(ToolError(text)) => failed(text),
        }
    }
}

fn same(last: &VecDeque<u64>, call: &u64) -> usize {
    last.iter().filter(|other| *other == call).count()
}

/// An error status, and whether another try can help.
fn refused(model: &Model, status: u16, later: Option<Duration>, body: &[u8]) -> Failure {
    let said = match chat::error_message(body) {
        text if text.is_empty() => format!("status {status}"),
        text => format!("status {status}, {text}"),
    };
    let server = model.target.authority();
    match status {
        408 | 429 | 500 | 502..=504 | 529 => {
            Failure::Later(format!("{server} cannot answer now: {said}"), later)
        }
        401 | 403 => Failure::Final(format!(
            "{server} does not accept the key: {said}. Check \"key_env\" of the model {:?}",
            model.name
        )),
        404 => Failure::Final(format!(
            "{server} does not know this: {said}. Check \"url\" and \"model\" of the model {:?}",
            model.name
        )),
        _ => Failure::Final(format!("{server} refuses the request: {said}")),
    }
}

/// Find the tool, repair the arguments, and see what it would do.
fn plan(call: &RawCall, place: &Place) -> Result<Planned, ToolError> {
    let names = tools::names();
    let name = repair::tool_name(&call.name, &names);
    let tool = name.and_then(|name| tools::all().iter().find(|tool| tool.spec().name == name));
    let tool = tool.ok_or_else(|| {
        let names = names.join(", ");
        ToolError(format!("There is no tool {:?}, only: {names}.", call.name))
    })?;
    let args = repair::arguments(&call.arguments, &tool.spec().input).map_err(ToolError)?;
    let intent = tool.plan(&args, place)?;
    Ok((tool.as_ref(), args, intent))
}

/// Arguments that could not be used, in a form that servers accept.
fn valid(arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(value) if value.is_object() => arguments.into(),
        _ => "{}".into(),
    }
}

fn details(kind: ToolKind, intent: &Intent) -> ToolPatch {
    ToolPatch {
        title: Some(intent.title.clone()),
        kind: Some(kind),
        locations: Some(intent.locations.clone()),
        input: Some(intent.input.clone()),
        ..ToolPatch::default()
    }
}

/// How a call is shown first.
fn announced(call: &RawCall, planned: &Result<Planned, ToolError>) -> ToolPatch {
    let patch = match planned {
        Ok((tool, _, intent)) => details(tool.spec().kind, intent),
        Err(_) => ToolPatch {
            title: Some(call.name.clone()),
            kind: Some(ToolKind::Other),
            input: Some(vec![("arguments".into(), call.arguments.clone())]),
            ..ToolPatch::default()
        },
    };
    ToolPatch {
        status: Some(ToolStatus::Pending),
        ..patch
    }
}
