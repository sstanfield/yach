//! Asks a model and shows what comes. The session has one, and each helper.

use std::sync::mpsc::Sender;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use super::Common;
use super::model::chat::{self, Delta, Fault, Parser, Reply};
use super::model::http::{self, Piece};
use super::model::{Api, Model, responses};
use super::tools::work::Work;
use super::tools::{Cancel, TICK};
use crate::backend::Way;
use crate::model::{
    AgentEvent, MessageId, Role, SessionId, StopReason, ToolContent, ToolId, ToolPatch, ToolStatus,
};

/// A server that sends nothing for so long is gone. Some send a call only when it is
/// complete, and a long one takes minutes.
const SILENCE: Duration = Duration::from_secs(10 * 60);

/// The longest pause before the next try.
const MAX_PAUSE: Duration = Duration::from_secs(60);

/// Tries before giving up on a server that never answered: the address is wrong then.
const FIRST_TRIES: u32 = 3;

/// Why there is no answer.
pub enum Failure {
    Cancelled,
    /// The context is larger than the server takes.
    TooLong(String),
    /// It can work the next time. And how long to wait, if the server says so.
    Later(String, Option<Duration>),
    Final(String),
}

impl From<Failure> for StopReason {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Cancelled => Self::Cancelled,
            Failure::TooLong(why) | Failure::Later(why, _) | Failure::Final(why) => {
                Self::Error(why)
            }
        }
    }
}

pub struct Client {
    pub id: SessionId,
    pub common: Arc<Common>,
    pub events: Sender<AgentEvent>,
    pub next_message: u64,
    /// A request has worked. Then a server that does not answer will come back.
    pub has_worked: bool,
    /// Where an answer is shown that is not for the user.
    pub aside: Option<ToolId>,
    /// The tool is a helper: the user can also watch all it does.
    pub is_helper: bool,
    /// Where others see that it is alive, for a helper.
    pub work: Option<Arc<Work>>,
    /// What the user has seen of an answer that was cancelled.
    pub partial: Option<String>,
    /// The user has seen text of this answer.
    pub has_shown: bool,
    /// The status of the last answer, if that was an error.
    pub status: Option<u16>,
}

impl Client {
    /// Another one, for a helper that is shown in this tool.
    pub fn apart(&self, aside: ToolId, work: &Arc<Work>) -> Self {
        Self {
            id: self.id.clone(),
            common: Arc::clone(&self.common),
            events: self.events.clone(),
            next_message: 0,
            has_worked: false,
            aside: Some(aside),
            is_helper: true,
            work: Some(Arc::clone(work)),
            partial: None,
            has_shown: false,
            status: None,
        }
    }

    pub fn send(&self, event: AgentEvent) {
        // Nobody listens any more: the turn is cancelled as well.
        let _ = self.events.send(event);
    }

    pub fn message(&self) -> MessageId {
        MessageId(format!("m{}", self.next_message))
    }

    pub fn tool_event(&self, id: &ToolId, patch: ToolPatch) {
        self.send(AgentEvent::Tool {
            session: self.id.clone(),
            id: id.clone(),
            patch,
        });
    }

    pub fn ended(&self, id: &ToolId, text: String, failed: bool) {
        let status = if failed {
            ToolStatus::Failed
        } else {
            ToolStatus::Completed
        };
        self.tool_event(
            id,
            ToolPatch {
                status: Some(status),
                content: Some(vec![ToolContent::Text(text)]),
                ..ToolPatch::default()
            },
        );
    }

    /// Ask until there is an answer. A server that is away or busy gets time.
    pub fn ask(&mut self, model: &Model, body: &[u8], cancel: &Cancel) -> Result<Reply, Failure> {
        // From the first time that it did not work. An answer can take long.
        let mut start = None;
        let mut tries = 0;
        loop {
            let (why, wait) = match self.ask_once(model, body, cancel) {
                Err(Failure::Later(why, wait)) => (why, wait),
                other => {
                    self.has_worked |= other.is_ok();
                    return other;
                }
            };
            tries += 1;
            let is_hopeless = !self.has_worked && tries >= FIRST_TRIES;
            let pause = self.common.pause * 2_u32.saturating_pow(tries.min(16) - 1);
            // A server may say 0 seconds, again and again.
            let pause = wait.map_or(pause, |wait| wait.max(self.common.pause));
            let pause = pause.min(MAX_PAUSE);
            if is_hopeless
                || start.get_or_insert_with(Instant::now).elapsed() + pause > self.common.patience
            {
                return Err(Failure::Later(why, None));
            }
            if let Some(work) = &self.work {
                work.tries_again();
            }
            let text = format!("{why}. Trying again in {:.0} s", pause.as_secs_f32().ceil());
            // The user needs to know once, and why the answer starts again after a part of it.
            self.send(match tries == 1 || self.has_shown {
                true => AgentEvent::Warning(text),
                false => AgentEvent::Log(text),
            });
            let until = Instant::now() + pause;
            loop {
                if cancel.is_cancelled() {
                    return Err(Failure::Cancelled);
                }
                if Instant::now() >= until {
                    break;
                }
                std::thread::sleep(TICK.min(pause));
            }
        }
    }

    /// Whether this can come from an image in the request. Not if the server was away, or does
    /// not know the user. Some answer with 500 if their model sees none.
    pub fn may_be_the_image(&self, failure: &Failure) -> bool {
        match failure {
            Failure::Final(_) => !matches!(self.status, Some(401..=403)),
            Failure::Later(..) => self.status == Some(500),
            _ => false,
        }
    }

    /// Ask, and say at once if it did not work.
    pub fn ask_once(
        &mut self,
        model: &Model,
        body: &[u8],
        cancel: &Cancel,
    ) -> Result<Reply, Failure> {
        if model.api != Api::Responses {
            return self.request(model, body, cancel);
        }
        let common = Arc::clone(&self.common);
        let plain = || common.plain.lock().unwrap_or_else(PoisonError::into_inner);
        let is_plain = plain().contains(&model.name);
        if is_plain {
            return self.request(model, &responses::without_encrypted(body), cancel);
        }
        // Not every model of OpenAI has such thoughts, and its list does not say which.
        match self.request(model, body, cancel) {
            Err(Failure::Final(why)) if responses::has_no_encrypted(&why) => {
                let body = responses::without_encrypted(body);
                let reply = self.request(model, &body, cancel)?;
                plain().insert(model.name.clone());
                Ok(reply)
            }
            other => other,
        }
    }

    fn request(&mut self, model: &Model, body: &[u8], cancel: &Cancel) -> Result<Reply, Failure> {
        if let Some(tap) = &self.common.tap {
            tap(Way::ToAgent, body);
        }
        self.next_message += 1;
        self.has_shown = false;
        self.status = None;
        let answer = http::post(
            &model.target,
            model.api.path(),
            model.key.as_deref(),
            body.to_vec(),
        );
        let tap = self.common.tap.clone().map(|tap| {
            let model = model.clone();
            let tap: crate::backend::Tap = Arc::new(move |way, bytes| {
                tap(
                    way,
                    model.hide_key(&String::from_utf8_lossy(bytes)).as_bytes(),
                );
            });
            tap
        });
        let mut parser = Parser::new(tap);
        let mut refusal: Option<(u16, Option<Duration>, Vec<u8>)> = None;
        let mut heard = Instant::now();
        loop {
            if cancel.is_cancelled() {
                self.partial = self.aside.is_none().then(|| parser.text().into());
                return Err(Failure::Cancelled);
            }
            let piece = match answer.next(TICK) {
                Some(Ok(piece)) => piece,
                // Why it refuses is known, only its text is not complete.
                Some(Err(why)) => {
                    return Err(match &refusal {
                        Some((status, later, text)) => refused(model, *status, *later, text),
                        None => Failure::Later(why, None),
                    });
                }
                None if heard.elapsed() >= SILENCE => {
                    let minutes = SILENCE.as_secs() / 60;
                    let why = format!("the model server sent nothing for {minutes} minutes");
                    return Err(Failure::Later(why, None));
                }
                None => continue,
            };
            heard = Instant::now();
            if let Some(work) = &self.work {
                work.heard();
            }
            match (piece, &mut refusal) {
                (Piece::Status(200..=299, _), _) => {}
                (Piece::Status(status, later), _) => {
                    self.status = Some(status);
                    // It is the right address, and it says itself that it will come back.
                    self.has_worked |= matches!(status, 429 | 503 | 529);
                    refusal = Some((status, later, Vec::new()));
                }
                (Piece::Data(part), Some((_, _, text))) => {
                    let room = (64 * 1024_usize).saturating_sub(text.len());
                    text.extend(part.into_iter().take(room));
                }
                (Piece::Data(part), None) => {
                    let deltas = parser
                        .feed(&part)
                        .map_err(|fault| self.failed(model, fault))?;
                    // Not every page with the status 200 is from a model.
                    self.has_worked |= !deltas.is_empty();
                    self.show(deltas);
                    if parser.is_done() {
                        return self.complete(model, parser);
                    }
                }
                (Piece::End, None) => return self.complete(model, parser),
                (Piece::End, Some((status, later, text))) => {
                    return Err(refused(model, *status, *later, text));
                }
            }
        }
    }

    /// The error came within an answer, and can have a status there.
    fn failed(&mut self, model: &Model, fault: Fault) -> Failure {
        if let Fault::Server(_, status) = &fault {
            self.status = *status;
        }
        failure(model, fault)
    }

    fn complete(&mut self, model: &Model, parser: Parser) -> Result<Reply, Failure> {
        let (reply, deltas) = parser.finish().map_err(|fault| self.failed(model, fault))?;
        self.show(deltas);
        Ok(reply)
    }

    /// Something in the conversation of a helper.
    pub fn apart_event(&self, event: AgentEvent) {
        if let Some(tool) = self.aside.clone().filter(|_| self.is_helper) {
            self.send(AgentEvent::Helper {
                session: self.id.clone(),
                tool,
                event: Box::new(event),
            });
        }
    }

    pub fn tell(&self, role: Role, text: String) {
        self.apart_event(AgentEvent::Text {
            session: self.id.clone(),
            role,
            message: Some(self.message()),
            text,
        });
    }

    fn show(&mut self, deltas: Vec<Delta>) {
        for delta in deltas {
            let (role, text) = match delta {
                Delta::Text(text) => (Role::Agent, text),
                Delta::Thought(text) => (Role::Thought, text),
            };
            self.has_shown |= role == Role::Agent;
            if self.is_helper {
                self.tell(role, text.clone());
            }
            if let Some(id) = &self.aside {
                if role == Role::Agent {
                    let patch = ToolPatch {
                        live_output: Some(text),
                        ..ToolPatch::default()
                    };
                    self.tool_event(id, patch);
                }
                continue;
            }
            self.send(AgentEvent::Text {
                session: self.id.clone(),
                role,
                message: Some(self.message()),
                text,
            });
        }
    }
}

/// An answer that began well, and whether another try can help.
fn failure(model: &Model, fault: Fault) -> Failure {
    let fault = match fault {
        Fault::Server(why, status) => {
            let why = model.hide_key(&why).chars().take(500).collect();
            Fault::Server(why, status)
        }
        Fault::Useless(why) => Fault::Useless(model.hide_key(&why)),
        Fault::Cut(why) => Fault::Cut(model.hide_key(&why)),
    };
    match fault {
        Fault::Server(why, _) if chat::is_too_long(&why) => Failure::TooLong(why),
        Fault::Server(why, Some(400..=407 | 409..=428 | 430..=499)) | Fault::Useless(why) => {
            Failure::Final(why)
        }
        Fault::Server(why, _) | Fault::Cut(why) => Failure::Later(why, None),
    }
}

/// An error status, and whether another try can help.
fn refused(model: &Model, status: u16, later: Option<Duration>, body: &[u8]) -> Failure {
    let body = model.hide_key(&String::from_utf8_lossy(body));
    let said = match model.hide_key(&chat::error_message(body.as_bytes())) {
        text if text.is_empty() => format!("status {status}"),
        text => format!("status {status}, {text}"),
    };
    let server = model.target.authority();
    match status {
        400 | 413 | 422 | 500 if chat::is_too_long(&said) => Failure::TooLong(format!(
            "{server} says that the context is too long: {said}"
        )),
        // From 520 on they are of proxies whose server is away or slow.
        408 | 429 | 500 | 502..=504 | 520..=524 | 529 => {
            Failure::Later(format!("{server} cannot answer now: {said}"), later)
        }
        401 | 403 => Failure::Final(format!(
            "{server} does not accept the key: {said}. Check \"key\" or \"key_env\" of the model {:?}",
            model.name
        )),
        404 => Failure::Final(format!(
            "{server} does not know this: {said}. Check \"url\" and \"model\" of the model {:?}",
            model.name
        )),
        _ => Failure::Final(format!("{server} refuses the request: {said}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What to do about it: make room, try again, or stop.
    #[test]
    fn what_can_help() {
        let model = Model::new("m", "http://a/v1", "x", None).unwrap();
        let failure = |fault| failure(&model, fault);
        let server = |why: &str, status| failure(Fault::Server(why.into(), status));
        assert!(matches!(
            server("maximum context length is 8", Some(400)),
            Failure::TooLong(_)
        ));
        for status in [None, Some(503), Some(429), Some(408)] {
            assert!(matches!(server("busy", status), Failure::Later(..)));
        }
        assert!(matches!(server("bad", Some(400)), Failure::Final(_)));
        // This is about the answer, not about what we have sent.
        let ours = Fault::Useless("the answer of the server is too long".into());
        assert!(matches!(failure(ours), Failure::Final(_)));
        assert!(matches!(
            failure(Fault::Cut("x".into())),
            Failure::Later(..)
        ));
    }
}
