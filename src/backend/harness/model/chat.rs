//! OpenAI chat completions, as many servers speak them.
//!
//! The parser takes every form that is known, at any time. It never asks which server or
//! model it is.

use serde_json::{Value, json};

use crate::backend::{Tap, Way};

/// The longest line, and the most of one answer. A server that sends more is broken.
const MAX_LINE: usize = 16 * 1024 * 1024;
const MAX_ANSWER: usize = 64 * 1024 * 1024;

/// The fields in which servers send thoughts.
pub const THOUGHTS: [&str; 3] = ["reasoning_content", "reasoning", "thinking"];

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

/// A call as the model wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RawCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Something new to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delta {
    Text(String),
    Thought(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Count {
    /// Tokens of the request.
    pub read: u64,
    pub written: u64,
}

/// An answer of the model.
#[derive(Debug, PartialEq, Eq, Default)]
pub struct Reply {
    pub text: String,
    pub thoughts: String,
    /// The field they came in, if it was one.
    pub thoughts_field: Option<&'static str>,
    pub calls: Vec<RawCall>,
    /// Why it ended, in the words of the server.
    pub finish: Option<String>,
    pub count: Option<Count>,
    /// What the server wants back as it is, and nobody else understands: for each call its
    /// `extra_content`, or all items of the Responses API.
    pub extra: Vec<Value>,
}

impl Reply {
    /// The limit of tokens was reached.
    pub fn is_cut(&self) -> bool {
        // The next two are from Mistral and Anthropic, through servers that pass them on, and
        // the last one is from the Responses API.
        let words = ["length", "model_length", "max_tokens", "max_output_tokens"];
        self.finish
            .as_deref()
            .is_some_and(|why| words.contains(&why))
    }
}

/// Where the text of an answer is, for thoughts that are in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Place {
    /// Only space so far.
    #[default]
    Start,
    Thoughts,
    Text,
}

/// Why there is no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The server says so. Perhaps with a status, it can come too late for a real one.
    Server(String, Option<u16>),
    /// Another try would not help.
    Useless(String),
    /// It is not complete.
    Cut(String),
}

/// Reads an answer piece by piece.
#[derive(Default)]
pub struct Parser {
    /// The line that is not complete yet. Before it, as long as this may be one JSON
    /// text, all lines so far.
    buffer: Vec<u8>,
    /// Where that line starts, and how far it has no end.
    start: usize,
    searched: usize,
    size: usize,
    pub(super) reply: Reply,
    /// What the server calls each of the calls.
    indexes: Vec<Option<u64>>,
    place: Place,
    /// Text that could be the start of a tag.
    held: String,
    /// Whether an event came. If not it is one JSON text, not a stream.
    is_stream: bool,
    /// The server said that it is done.
    pub(super) is_done: bool,
    /// Text of the item came that is sent now, see `responses.rs`.
    pub(super) has_text: bool,
    tap: Option<Tap>,
}

impl Parser {
    pub fn new(tap: Option<Tap>) -> Self {
        Self {
            tap,
            ..Self::default()
        }
    }

    /// The server has said that nothing follows. It may leave the connection open.
    pub fn is_done(&self) -> bool {
        self.is_done
    }

    /// The text so far.
    pub fn text(&self) -> &str {
        &self.reply.text
    }

    /// Take the next bytes.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Delta>, Fault> {
        self.size += bytes.len();
        self.buffer.extend_from_slice(bytes);
        let mut deltas = Vec::new();
        let mut from = 0;
        while let Some(at) = self
            .buffer
            .get(self.searched..)
            .and_then(|rest| rest.iter().position(|b| *b == b'\n'))
        {
            let end = self.searched + at;
            // Only this line: with those before it a long body would take hours.
            let line = self.buffer.get(self.start..end).unwrap_or_default();
            let line = line.to_vec();
            self.searched = end + 1;
            self.line(&line, &mut deltas)?;
            // Empty lines and comments can come before a JSON text too.
            let is_nothing = line.trim_ascii().is_empty() || line.starts_with(b":");
            if self.is_stream || (from == self.start && is_nothing) {
                from = self.searched;
            }
            self.start = self.searched;
        }
        self.buffer.drain(..from);
        self.start -= from;
        self.searched = self.buffer.len();
        if self.size > MAX_ANSWER || self.buffer.len() > MAX_LINE {
            let why = "the answer of the server is too long".into();
            return Err(Fault::Useless(why));
        }
        Ok(deltas)
    }

    /// Take a line of a stream.
    fn line(&mut self, line: &[u8], deltas: &mut Vec<Delta>) -> Result<(), Fault> {
        // Older versions of llama.cpp.
        if let Some(error) = line.strip_prefix(b"error:")
            && let Ok(error @ Value::Object(_)) = serde_json::from_slice(error)
        {
            return self.event(&json!({ "error": error }), deltas);
        }
        let Some(data) = line.strip_prefix(b"data:") else {
            // An empty line, a comment, a field like "event:", or this is no stream.
            return Ok(());
        };
        self.is_stream = true;
        let data = data.trim_ascii();
        if data == b"[DONE]" {
            self.is_done = true;
        } else if !data.is_empty() {
            if let Some(tap) = &self.tap {
                tap(Way::FromAgent, data);
            }
            let event = serde_json::from_slice(data).map_err(|err| {
                Fault::Useless(format!("the server sent something that is not JSON: {err}"))
            })?;
            self.event(&event, deltas)?;
        }
        Ok(())
    }

    fn event(&mut self, event: &Value, deltas: &mut Vec<Delta>) -> Result<(), Fault> {
        if let Some(done) = self.responses_event(event, deltas) {
            return done;
        }
        if let Some(error) = error_text(event) {
            return Err(Fault::Server(error, error_status(event)));
        }
        if let Some(usage) = event.get("usage").filter(|usage| usage.is_object()) {
            let number = |name| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
            self.reply.count = Some(Count {
                read: number("prompt_tokens"),
                written: number("completion_tokens"),
            });
        }
        let Some(choice) = event.get("choices").and_then(|list| list.get(0)) else {
            return Ok(());
        };
        // Some have an empty one in each piece.
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
            && !reason.is_empty()
        {
            self.reply.finish = Some(reason.into());
        }
        // The second one is an answer in one piece.
        let Some(delta) = choice.get("delta").or(choice.get("message")) else {
            return Ok(());
        };
        for name in THOUGHTS {
            if let Some(text) = delta.get(name).and_then(Value::as_str)
                && !text.is_empty()
            {
                self.reply.thoughts_field = Some(name);
                add(&mut self.reply.thoughts, text, Delta::Thought, deltas);
                // Some servers send the same in two fields.
                break;
            }
        }
        match delta.get("content") {
            Some(Value::String(text)) => self.content(text, deltas),
            // In parts, thoughts can be among them.
            Some(Value::Array(parts)) => {
                for part in parts {
                    let mut thoughts = String::new();
                    text_of_parts(part.get("thinking"), &mut thoughts);
                    let all = &mut self.reply.thoughts;
                    add(all, &thoughts, Delta::Thought, deltas);
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        self.content(text, deltas);
                    }
                }
            }
            _ => {}
        }
        for call in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.call(call);
        }
        Ok(())
    }

    /// Text, which can start with thoughts.
    pub(super) fn content(&mut self, text: &str, deltas: &mut Vec<Delta>) {
        self.held.push_str(text);
        loop {
            match self.place {
                Place::Start => {
                    let start = self.held.trim_start();
                    if let Some(rest) = start.strip_prefix(OPEN) {
                        self.held = rest.into();
                        self.place = Place::Thoughts;
                    } else if start.is_empty() {
                        // Space at the start is not used, and there can be much of it.
                        self.held.clear();
                        return;
                    } else if OPEN.starts_with(start) {
                        return;
                    } else {
                        self.place = Place::Text;
                    }
                }
                Place::Thoughts => {
                    let (end, next) = match self.held.find(CLOSE) {
                        Some(at) => (at, Some(at + CLOSE.len())),
                        None => (self.held.len() - partial(&self.held, CLOSE), None),
                    };
                    let thought = self.held.get(..end).unwrap_or_default().to_string();
                    add(&mut self.reply.thoughts, &thought, Delta::Thought, deltas);
                    self.held.drain(..next.unwrap_or(end));
                    if next.is_none() {
                        return;
                    }
                    self.place = Place::Text;
                }
                Place::Text => {
                    let text = std::mem::take(&mut self.held);
                    add(&mut self.reply.text, &text, Delta::Text, deltas);
                    return;
                }
            }
        }
    }

    fn call(&mut self, piece: &Value) {
        let text = |value: Option<&Value>| match value {
            Some(Value::String(text)) => text.clone(),
            None | Some(Value::Null) => String::new(),
            // Some servers send an object and not a text.
            Some(other) => other.to_string(),
        };
        let function = piece.get("function");
        let id = text(piece.get("id"));
        let name = text(function.and_then(|f| f.get("name")));
        let arguments = text(function.and_then(|f| f.get("arguments")));
        let index = piece.get("index").and_then(Value::as_u64);
        // Google has a signature here, and refuses the call later without it.
        let extra = piece.get("extra_content").filter(|e| !e.is_null()).cloned();
        let at = self.call_of(index, &id, &name, &arguments);
        let place = at.unwrap_or(self.reply.calls.len());
        if let Some(extra) = extra {
            let list = &mut self.reply.extra;
            list.resize(list.len().max(place + 1), Value::Null);
            if let Some(old) = list.get_mut(place) {
                *old = extra;
            }
        }
        match at.and_then(|at| self.reply.calls.get_mut(at)) {
            Some(call) => {
                if call.id.is_empty() {
                    call.id = id;
                }
                // Some repeat the name in each piece.
                if call.name != name {
                    call.name.push_str(&name);
                }
                call.arguments.push_str(&arguments);
            }
            None => {
                self.indexes.push(index);
                self.reply.calls.push(RawCall {
                    id,
                    name,
                    arguments,
                });
            }
        }
    }

    /// The call that a piece belongs to, `None` if it is a new one. The index should say it,
    /// but some servers count from 1, some give every call the index 0, and some have none.
    fn call_of(
        &mut self,
        index: Option<u64>,
        id: &str,
        name: &str,
        arguments: &str,
    ) -> Option<usize> {
        let same_index =
            |other: &Option<u64>| index.is_none() || other.is_none() || *other == index;
        let last = |is_it: &dyn Fn(&RawCall) -> bool| {
            let calls = self.reply.calls.iter().zip(&self.indexes);
            calls
                .enumerate()
                .filter(|(_, (call, at))| same_index(at) && is_it(call))
                .last()
                .map(|(number, _)| number)
        };
        let any = || last(&|_| true);
        let at = match (id.is_empty(), name.is_empty()) {
            (true, _) => any(),
            // Some have another id in each piece. Without a name it is no new call.
            (false, true) => last(&|call| call.id == id).or_else(any),
            // Its id can also come later than the rest.
            (false, false) => {
                last(&|call| call.id == id || (call.id.is_empty() && index.is_some()))
            }
        }?;
        let call = self.reply.calls.get(at)?;
        if !id.is_empty() && index.is_some() {
            return Some(at);
        }
        // A name after the arguments is that of another call.
        let is_whole = || serde_json::from_str::<Value>(&call.arguments).is_ok();
        let is_next = !name.is_empty()
            && !call.arguments.is_empty()
            && (call.name != name || (!arguments.is_empty() && is_whole()));
        (!is_next).then_some(at)
    }

    /// The end of the answer came.
    pub fn finish(mut self) -> Result<(Reply, Vec<Delta>), Fault> {
        let mut deltas = Vec::new();
        let rest = std::mem::take(&mut self.buffer);
        // The last line may have no end, and be the only one with data.
        let last = rest.get(self.start..).unwrap_or_default();
        if self.is_stream || last.starts_with(b"data:") {
            // Without a line end it may be a half one. With one the server would mean it.
            self.line(last, &mut deltas).map_err(|fault| match fault {
                Fault::Useless(_) => Fault::Cut("the server ended its answer in the middle".into()),
                other => other,
            })?;
        } else {
            let whole = serde_json::from_slice(&rest).map_err(|_| {
                Fault::Cut("the server did not send an answer of a chat model".into())
            })?;
            if let Some(tap) = &self.tap {
                tap(Way::FromAgent, &rest);
            }
            self.event(&whole, &mut deltas)?;
            if whole.pointer("/choices/0").is_none() && !self.is_done {
                // An error in a form of its own. Not cut, that could be in the middle of a key.
                let status = error_status(&json!({ "error": whole }));
                return Err(Fault::Server(message(&rest), status));
            }
            self.is_done = true;
        }
        let held = std::mem::take(&mut self.held);
        match self.place {
            Place::Thoughts => add(&mut self.reply.thoughts, &held, Delta::Thought, &mut deltas),
            _ => add(&mut self.reply.text, &held, Delta::Text, &mut deltas),
        }
        if !self.is_done && self.reply.finish.is_none() {
            return Err(Fault::Cut(
                "the server ended its answer in the middle".into(),
            ));
        }
        Ok((self.reply, deltas))
    }
}

/// Add to a text, without space at its start.
pub(super) fn add(
    all: &mut String,
    text: &str,
    delta: fn(String) -> Delta,
    deltas: &mut Vec<Delta>,
) {
    let text = if all.is_empty() {
        text.trim_start()
    } else {
        text
    };
    if !text.is_empty() {
        all.push_str(text);
        deltas.push(delta(text.into()));
    }
}

/// The bytes at the end of a text that could be the start of the tag.
fn partial(text: &str, tag: &str) -> usize {
    let could = |len: &usize| tag.get(..*len).is_some_and(|start| text.ends_with(start));
    (1..tag.len()).rev().find(could).unwrap_or(0)
}

/// The texts in the parts of a thought.
fn text_of_parts(value: Option<&Value>, out: &mut String) {
    match value {
        Some(Value::String(text)) => out.push_str(text),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text")?.as_str())
            .for_each(|text| out.push_str(text)),
        _ => {}
    }
}

/// The error in an event. Some servers have it in the place of the whole event.
fn error_in(value: &Value) -> Option<&Value> {
    // Google sends a list with one.
    let value = value.get(0).unwrap_or(value);
    let is_error = || value.get("object").and_then(Value::as_str) == Some("error");
    let error = value.get("error").filter(|error| !error.is_null());
    error.or_else(|| is_error().then_some(value))
}

/// What a server says is wrong. There are many forms.
pub(super) fn error_text(value: &Value) -> Option<String> {
    let error = error_in(value)?;
    let text = error.get("message").unwrap_or(error);
    Some(
        text.as_str()
            .map_or_else(|| text.to_string(), str::to_string),
    )
}

/// The status that such an error would have had.
fn error_status(value: &Value) -> Option<u16> {
    status_of(error_in(value)?)
}

pub(super) fn status_of(error: &Value) -> Option<u16> {
    let number = ["code", "status"].iter().find_map(|name| {
        let field = error.get(name)?;
        let text = || field.as_str()?.parse().ok();
        field.as_u64().or_else(text)
    });
    if let Some(number) = number.and_then(|number| u16::try_from(number).ok()) {
        return Some(number);
    }
    let is_bad = |name: &str| {
        let word = error.get(name).and_then(Value::as_str).unwrap_or_default();
        ["invalid_request_error", "BadRequestError"].contains(&word)
    };
    ["type", "code"]
        .iter()
        .any(|name| is_bad(name))
        .then_some(400)
}

/// Whether an error says that the request does not fit. Every server has its own words.
pub fn is_too_long(error: &str) -> bool {
    let error = error.to_lowercase();
    let has = |part: &str| error.contains(part);
    // OpenAI, about the id of a call: "string too long".
    let is_id = has("].id");
    let is_size = ["length", "size", "window", "exceed", "too large"];
    (has("too long") && !is_id)
        || has("too many tokens")
        || (has("context") && is_size.into_iter().any(has))
}

/// The message in the body of an answer with an error status.
pub fn error_message(body: &[u8]) -> String {
    message(body).chars().take(500).collect()
}

fn message(body: &[u8]) -> String {
    let value: Value = serde_json::from_slice(body).unwrap_or_default();
    let other = || {
        ["message", "detail"]
            .iter()
            .find_map(|name| value.get(name)?.as_str())
    };
    error_text(&value)
        .or_else(|| other().map(str::to_string))
        .unwrap_or_else(|| match String::from_utf8_lossy(body).trim() {
            // A page for a browser, it says nothing that the status does not.
            page if page.starts_with('<') => String::new(),
            text => text.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// As the servers say it: OpenAI and vLLM, llama.cpp, omlx, and others.
    #[test]
    fn errors_about_the_size() {
        for text in [
            "This model's maximum context length is 8192 tokens. However, you requested 9000",
            "the request exceeds the available context size, try increasing it",
            "Prompt is too long: 300000 tokens > 262144",
            "Prefill context too large for available memory",
            "context_length_exceeded",
        ] {
            assert!(is_too_long(text), "{text}");
        }
        for text in [
            "busy",
            "no such model",
            "invalid tool context",
            "out of memory",
        ] {
            assert!(!is_too_long(text), "{text}");
        }
    }

    /// The body of a recording: all of them have chunks.
    fn body(recorded: &str) -> String {
        let (_, mut rest) = recorded.split_once("\r\n\r\n").unwrap();
        let mut body = String::new();
        while let Some((size, after)) = rest.split_once("\r\n") {
            let size = usize::from_str_radix(size, 16).unwrap();
            if size == 0 {
                break;
            }
            body.push_str(&after[..size]);
            rest = &after[size + 2..];
        }
        body
    }

    fn parse_in(body: &str, step: usize) -> Result<Reply, Fault> {
        let mut parser = Parser::new(None);
        let mut deltas = Vec::new();
        for part in body.as_bytes().chunks(step) {
            deltas.extend(parser.feed(part)?);
        }
        let (reply, last) = parser.finish()?;
        deltas.extend(last);
        let (mut text, mut thoughts) = (String::new(), String::new());
        for delta in deltas {
            match delta {
                Delta::Text(part) => text.push_str(&part),
                Delta::Thought(part) => thoughts.push_str(&part),
            }
        }
        assert_eq!(
            (&text, &thoughts),
            (&reply.text, &reply.thoughts),
            "what is shown"
        );
        Ok(reply)
    }

    fn parse(body: &str) -> Result<Reply, Fault> {
        let whole = parse_in(body, usize::MAX);
        // However the bytes are cut.
        for step in [1, 7] {
            assert_eq!(parse_in(body, step), whole, "{body}");
        }
        whole
    }

    /// A stream of these deltas.
    fn stream(deltas: &[Value]) -> String {
        let mut out: String = deltas
            .iter()
            .map(|delta| {
                format!(
                    "data: {}\n\n",
                    json!({"choices": [{"index": 0, "delta": delta}]})
                )
            })
            .collect();
        out.push_str("data: [DONE]\n\n");
        out
    }

    #[test]
    fn recordings() {
        let text = parse(&body(include_str!(
            "../../../../tests/fixtures/chat/omlx-text.http"
        )));
        let text = text.unwrap();
        assert_eq!(text.text, "Hello there, friend.");
        assert!(!text.thoughts.is_empty() && text.calls.is_empty());
        assert_eq!(text.thoughts_field, Some("reasoning_content"));
        assert!(
            text.count
                .is_some_and(|count| count.read > 500 && count.written > 5)
        );

        let calls = parse(&body(include_str!(
            "../../../../tests/fixtures/chat/omlx-calls.http"
        )));
        let calls = calls.unwrap().calls;
        let arguments: Vec<_> = calls
            .iter()
            .map(|c| (c.name.as_str(), c.arguments.as_str()))
            .collect();
        assert_eq!(
            arguments,
            [
                ("read", "{\"path\": \"a.txt\"}"),
                ("read", "{\"path\": \"b.txt\"}")
            ]
        );

        let cut = parse(&body(include_str!(
            "../../../../tests/fixtures/chat/omlx-cut.http"
        )))
        .unwrap();
        assert!(cut.is_cut() && cut.calls.is_empty() && cut.text.is_empty());
        for recorded in [
            include_str!("../../../../tests/fixtures/chat/omlx-long.http"),
            include_str!("../../../../tests/fixtures/chat/omlx-edit-quotes.http"),
        ] {
            let reply = parse(&body(recorded)).unwrap();
            assert_eq!(reply.calls.len(), 1);
            serde_json::from_str::<Value>(&reply.calls[0].arguments).unwrap();
        }
    }

    /// Made from what is known of other servers, not recorded.
    #[test]
    fn calls_in_all_forms() {
        let call = |id: &str, name: &str, arguments: &str| RawCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        };
        let f = |name: Value, arguments: Value| json!({"name": name, "arguments": arguments});
        let null = Value::Null;
        for (deltas, expected) in [
            // In many pieces, two at a time.
            (
                vec![
                    json!({"tool_calls": [{"index": 0, "id": "a", "function": f(json!("read"), json!(""))}]}),
                    json!({"tool_calls": [{"index": 0, "function": f(null.clone(), json!("{\"x\""))}]}),
                    json!({"tool_calls": [{"index": 1, "id": "b", "function": f(json!("shell"), json!("{}"))}]}),
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": ":1}"}}]}),
                ],
                vec![call("a", "read", "{\"x\":1}"), call("b", "shell", "{}")],
            ),
            // No index.
            (
                vec![
                    json!({"tool_calls": [{"id": "a", "function": f(json!("read"), json!("{"))}]}),
                    json!({"tool_calls": [{"function": {"arguments": "}"}}]}),
                    json!({"tool_calls": [{"id": "b", "function": f(json!("read"), json!("{}"))}]}),
                ],
                vec![call("a", "read", "{}"), call("b", "read", "{}")],
            ),
            // All of them 0, and the name in each piece.
            (
                vec![
                    json!({"tool_calls": [{"index": 0, "id": "a", "function": f(json!("read"), json!("{"))}]}),
                    json!({"tool_calls": [{"index": 0, "id": "a", "function": f(json!("read"), json!("}"))}]}),
                    json!({"tool_calls": [{"index": 0, "id": "b", "function": f(json!("read"), json!("{}"))}]}),
                ],
                vec![call("a", "read", "{}"), call("b", "read", "{}")],
            ),
            // An object, and no id.
            (
                vec![json!({"tool_calls": [{"function": f(json!("read"), json!({"path": "x"}))}]})],
                vec![call("", "read", "{\"path\":\"x\"}")],
            ),
            // Counted from 1.
            (
                vec![
                    json!({"tool_calls": [{"index": 1, "id": "a", "function": f(json!("read"), json!("{"))}]}),
                    json!({"tool_calls": [{"index": 1, "function": {"arguments": "}"}}]}),
                    json!({"tool_calls": [{"index": 2, "id": "b", "function": f(json!("shell"), json!("{}"))}]}),
                ],
                vec![call("a", "read", "{}"), call("b", "shell", "{}")],
            ),
            // All of them 0, and the id only in the first piece.
            (
                vec![
                    json!({"tool_calls": [{"index": 0, "id": "a", "function": f(json!("read"), json!(""))}]}),
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"p\":1}"}}]}),
                    json!({"tool_calls": [{"index": 0, "id": "b", "function": f(json!("read"), json!(""))}]}),
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"p\":2}"}}]}),
                ],
                vec![
                    call("a", "read", "{\"p\":1}"),
                    call("b", "read", "{\"p\":2}"),
                ],
            ),
            // Another id in each piece.
            (
                vec![
                    json!({"tool_calls": [{"index": 0, "id": "a", "function": f(json!("read"), json!(null))}]}),
                    json!({"tool_calls": [{"index": 0, "id": "b", "function": f(json!(null), json!("{\"p\": "))}]}),
                    json!({"tool_calls": [{"index": 0, "id": "c", "function": f(json!(null), json!("1}"))}]}),
                ],
                vec![call("a", "read", "{\"p\": 1}")],
            ),
            // The name of the function as id, and no index.
            (
                vec![
                    json!({"tool_calls": [{"id": "read", "function": f(json!("read"), json!("{\"p\":1}"))},
                        {"id": "read", "function": f(json!("read"), json!("{\"p\":2}"))}]}),
                ],
                vec![
                    call("read", "read", "{\"p\":1}"),
                    call("read", "read", "{\"p\":2}"),
                ],
            ),
            // Neither index nor id, also twice the same tool.
            (
                vec![
                    json!({"tool_calls": [{"function": f(json!("read"), json!({"p": 1}))},
                        {"function": f(json!("shell"), json!({}))},
                        {"function": f(json!("shell"), json!({"p": 2}))}]}),
                ],
                vec![
                    call("", "read", "{\"p\":1}"),
                    call("", "shell", "{}"),
                    call("", "shell", "{\"p\":2}"),
                ],
            ),
            // The same id for all, but an index.
            (
                vec![
                    json!({"tool_calls": [{"index": 0, "id": "a", "function": f(json!("read"), json!("{}"))}]}),
                    json!({"tool_calls": [{"index": 1, "id": "a", "function": f(json!("read"), json!("{}"))}]}),
                ],
                vec![call("a", "read", "{}"), call("a", "read", "{}")],
            ),
            (vec![json!({"tool_calls": null, "content": null})], vec![]),
            (
                vec![json!({"tool_calls": [{"index": u64::MAX, "id": "a"}, 7]})],
                vec![call("a", "", "")],
            ),
        ] {
            assert_eq!(parse(&stream(&deltas)).unwrap().calls, expected);
        }
    }

    #[test]
    fn thoughts_in_all_forms() {
        for (deltas, text, thoughts) in [
            (
                vec![json!({"reasoning": "a"}), json!({"content": "b"})],
                "b",
                "a",
            ),
            (
                vec![json!({"reasoning": "a", "reasoning_content": "a"})],
                "",
                "a",
            ),
            (
                vec![json!({"content": "\n<think>\na < b</think>\n\nc"})],
                "c",
                "a < b",
            ),
            (vec![json!({"content": "<think>a</think>"})], "", "a"),
            // It never ends.
            (vec![json!({"content": "<think>a</thi"})], "", "a</thi"),
            (
                vec![json!({"content": "a <think>b</think>"})],
                "a <think>b</think>",
                "",
            ),
            (vec![json!({"content": "<thin"})], "<thin", ""),
            (
                vec![json!({"content": "<"}), json!({"content": "b>"})],
                "<b>",
                "",
            ),
            // Only a line end, as omlx sends it.
            (
                vec![
                    json!({"reasoning_content": "\n"}),
                    json!({"content": "\n\nhi\n"}),
                ],
                "hi\n",
                "",
            ),
        ] {
            let reply = parse(&stream(&deltas)).unwrap();
            assert_eq!(
                (reply.text.as_str(), reply.thoughts.as_str()),
                (text, thoughts)
            );
        }
    }

    #[test]
    fn other_answers() {
        let whole = json!({"choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
                           "usage": {"prompt_tokens": 3, "completion_tokens": 1}});
        let pretty = serde_json::to_string_pretty(&whole).unwrap();
        for body in [whole.to_string(), pretty] {
            let reply = parse(&body).unwrap();
            assert_eq!((reply.text.as_str(), reply.count.unwrap().read), ("hi", 3));
        }
        // Comments, other fields, no space, no end of the last line, Windows line ends.
        let body = ": waiting\r\n\r\nevent: x\r\ndata:{\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":\"stop\"}]}";
        assert_eq!(parse(body).unwrap().text, "a");
        // Other lines come first, and the stream has more than one event.
        for start in [
            "event: message\n",
            "\n",
            "id: 1\r\nevent: message\r\n",
            ": hi\n\n",
        ] {
            let body =
                start.to_string() + &stream(&[json!({"content": "a"}), json!({"content": "b"})]);
            assert_eq!(parse(&body).unwrap().text, "ab", "{start:?}");
        }
        assert_eq!(
            parse(&format!(": hi\n\n: hi\n{whole}\n")).unwrap().text,
            "hi"
        );
        for (body, part) in [
            ("", "did not send"),
            ("<html>no</html>", "did not send"),
            (
                "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n",
                "in the middle",
            ),
            ("data: {\n\n", "not JSON"),
            (
                "data: {\"error\": {\"message\": \"too long\"}}\n\n",
                "too long",
            ),
            ("{\"error\": \"busy\"}", "busy"),
        ] {
            let (Fault::Server(error, _) | Fault::Useless(error) | Fault::Cut(error)) =
                parse(body).unwrap_err();
            assert!(error.contains(part), "{body}: {error}");
        }
    }

    /// H8: a page instead of an answer took seconds for 1 MiB, and hours at the limit.
    #[test]
    fn time_grows_with_the_size() {
        let start = std::time::Instant::now();
        for body in ["\n", "x\n"] {
            let body = body.repeat(4 * 1024 * 1024 / body.len());
            assert!(parse_in(&body, 16 * 1024).is_err());
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(60));
    }

    #[test]
    fn errors_in_all_forms() {
        for (body, text) in [
            (r#"{"error": {"message": "a", "code": 1}}"#, "a"),
            (r#"{"error": "a"}"#, "a"),
            (r#"{"message": "a"}"#, "a"),
            (r#"{"detail": "a"}"#, "a"),
            ("a\n", "a"),
            ("<!doctype html><html>a</html>", ""),
            ("", ""),
        ] {
            assert_eq!(error_message(body.as_bytes()), text);
        }
    }

    #[test]
    fn strange_events_are_no_panic() {
        for event in [
            "1",
            "[]",
            "null",
            "{\"choices\": 1}",
            "{\"choices\": [1]}",
            "{\"usage\": []}",
            "{\"choices\": [{\"delta\": []}]}",
            "{\"choices\": [{\"delta\": {\"tool_calls\": {}, \"content\": 1}}]}",
        ] {
            let reply = parse(&format!("data: {event}\n\ndata: [DONE]\n\n")).unwrap();
            assert_eq!(reply, Reply::default());
        }
        let mut parser = Parser::new(None);
        let line = vec![b'x'; 1024 * 1024];
        assert!(
            (0..20).any(|_| parser.feed(&line).is_err()),
            "a line without an end"
        );
    }

    #[test]
    fn errors_in_an_answer() {
        for (error, expected) in [
            (json!({"code": 503, "message": "x"}), Some(503)),
            (json!({"status": "429", "message": "x"}), Some(429)),
            (
                json!({"type": "invalid_request_error", "message": "x"}),
                Some(400),
            ),
            (json!({"code": "overloaded", "message": "x"}), None),
            (json!("x"), None),
        ] {
            let body = format!("data: {}\n\n", json!({"error": error}));
            assert_eq!(parse(&body), Err(Fault::Server("x".into(), expected)));
        }
        for (body, text, status) in [
            (
                r#"{"code":500,"msg":"gone","success":false}"#,
                "gone",
                Some(500),
            ),
            (r#"{"detail":"Not Found"}"#, "Not Found", None),
            (
                r#"{"object":"error","message":"boom","code":400}"#,
                "boom",
                Some(400),
            ),
            (
                "data: {\"object\":\"error\",\"message\":\"boom\",\"code\":400}\n\n",
                "boom",
                Some(400),
            ),
            (
                "error: {\"code\":500,\"message\":\"full\"}\n\n",
                "full",
                Some(500),
            ),
        ] {
            let Err(Fault::Server(why, code)) = parse(body) else {
                panic!("{body}");
            };
            assert!(why.contains(text), "{why}");
            assert_eq!(code, status, "{body}");
        }
        assert!(!is_too_long(
            "Invalid 'messages[2].tool_calls[0].id': string too long. Expected maximum length 40"
        ));
        assert!(is_too_long("prompt is too long"));
        // Half an answer, by a server that always has the field.
        let half = json!({"choices": [{"delta": {"content": "a"}, "finish_reason": ""}]});
        assert!(matches!(
            parse(&format!("data: {half}\n\n")),
            Err(Fault::Cut(_))
        ));
        let parts = json!({"choices": [{"finish_reason": "model_length", "delta": {"content": [
            {"type": "thinking", "thinking": [{"type": "text", "text": "hm"}]},
            {"type": "text", "text": "hello"}]}}]});
        let reply = parse(&format!("data: {parts}\n\n")).unwrap();
        assert!(reply.is_cut());
        assert_eq!((&*reply.thoughts, &*reply.text), ("hm", "hello"));
        let mut parser = Parser::default();
        let line = format!("data: {{\"a\": \"{}\"}}\n", "x".repeat(1024 * 1024));
        let fault = (0..100).find_map(|_| parser.feed(line.as_bytes()).err());
        assert!(matches!(fault, Some(Fault::Useless(_))), "{fault:?}");
    }

    /// Google's signatures, with the first of several calls, whenever they come.
    #[test]
    fn what_goes_back_with_a_call() {
        let signature = json!({"google": {"thought_signature": "S"}});
        let call = |index: u64, id: &str, extra: Value| {
            let function = json!({"name": "read", "arguments": "{}"});
            json!({"index": index, "id": id, "function": function, "extra_content": extra})
        };
        let late = json!({"index": 1, "extra_content": signature});
        for (calls, expected) in [
            (
                vec![call(0, "a", signature.clone()), call(0, "b", Value::Null)],
                vec![signature.clone()],
            ),
            (
                vec![call(0, "a", Value::Null), call(1, "b", Value::Null), late],
                vec![Value::Null, signature.clone()],
            ),
            (vec![call(0, "a", Value::Null)], vec![]),
        ] {
            let mut parser = Parser::new(None);
            for call in calls {
                let event = json!({"choices": [{"delta": {"tool_calls": [call]}}]});
                parser
                    .feed(format!("data: {event}\n\n").as_bytes())
                    .unwrap();
            }
            parser.feed(b"data: [DONE]\n\n").unwrap();
            let (reply, _) = parser.finish().unwrap();
            assert_eq!(reply.extra, expected);
            assert!(reply.calls.iter().all(|call| call.arguments == "{}"));
        }
    }

    #[test]
    fn an_error_in_a_list() {
        let body = json!([{"error": {"code": 400, "message": "a valid API key", "status": "X"}}]);
        assert_eq!(
            error_message(body.to_string().as_bytes()),
            "a valid API key"
        );
        let mut parser = Parser::new(None);
        let fault = parser.feed(format!("data: {body}\n\n").as_bytes());
        let expected = Fault::Server("a valid API key".into(), Some(400));
        assert_eq!(fault, Err(expected));
    }
}
