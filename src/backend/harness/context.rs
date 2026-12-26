//! What the model gets to read.
//!
//! It only grows at its end. The server keeps what it has read before, and that is of use
//! only while the start stays the same, byte by byte.

use std::collections::HashSet;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::model::chat::THOUGHTS;
use super::model::{Api, Model, responses};
use super::session::{Call, Entry, Extra};
use super::tools::{Place, files};
use super::{places, skills};

const INSTRUCTIONS: &str = include_str!("prompt.md");

/// Files with instructions of a project. In a directory only the first one counts.
const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// The most of one of them.
const MAX_FILE: u64 = 64 * 1024;

/// What the user has for all projects.
#[derive(Debug, Clone, Default)]
pub struct User {
    pub skills: Vec<PathBuf>,
    /// A file with instructions. It does not have to be there.
    pub file: Option<PathBuf>,
}

/// The field of a message with what only its server understands.
const EXTRA: &str = "extra";

/// The result of a call for a conversation on the side, until it has one.
const RUNNING: &str = "[yach: this has not ended yet.]";

/// The result of a call that has none, because yach was stopped.
pub const LOST: &str = "yach was stopped before this ended. Nobody knows whether it ran, or how \
                        much of it: look before you do it again.";

pub struct Context {
    system: String,
    /// The declarations.
    tools: Value,
    messages: Vec<Value>,
    /// Of all calls. A server may use one twice, and then no longer knows which is meant.
    ids: HashSet<String>,
    /// Calls without a result.
    open: Vec<String>,
    /// What the user has asked, all of it.
    prompts: Vec<String>,
    /// The size of the messages, and of what comes before them.
    bytes: usize,
    fixed: usize,
    /// Tokens that the server has counted, and the bytes of the messages then.
    counted: Option<(u64, usize)>,
}

/// Bytes in a token. More for plain English, less for code and numbers: rather make room too
/// early.
const PER_TOKEN: usize = 3;

/// No model has tokens that are so long on average.
const MOST_PER_TOKEN: usize = 16;

/// Results up to this size stay, "Changed 2 places" for example.
const SMALL: usize = 300;

/// The most tokens that the server may have to read again only because old results went. A
/// local one reads some hundred in a second. A summary costs less than more of that.
const MAX_AGAIN: u64 = 40_000;

/// For the question for a summary, when not all fits.
const SHORTER: &str = "\nTo make room for the summary, results and thoughts of the last steps are not \
                       shown here. You have seen them, and your answers after them are right. Do not \
                       write that something was not read or not done because of that.";

/// The most of the user's own words that a summary has besides the text of the model.
const MAX_PROMPTS: usize = 8 * 1024;

/// How large the messages of a request may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Tokens that the model can read.
    pub window: u64,
}

impl Room {
    /// Above this it is time to make room: the answer needs some, and a summary too.
    pub fn limit(self) -> u64 {
        self.window - (self.window / 4).min(16 * 1024)
    }

    /// The most that still leaves room for a summary.
    fn most(self) -> u64 {
        self.window - (self.window / 16).min(16 * 1024)
    }

    /// What stays word for word.
    pub fn keep(self) -> u64 {
        (self.window / 4).min(20_000)
    }

    /// The most of one result, in bytes.
    pub fn result(self) -> usize {
        usize::try_from(self.window / 4).map_or(usize::MAX, |t| t.saturating_mul(PER_TOKEN))
    }

    /// The same when others of the same answer have used so much, `None` if there is hardly any
    /// left. All of them have to fit, or they would go before the model has read them.
    pub fn next_result(self, used: usize) -> Option<usize> {
        let all = self.result().saturating_mul(2);
        let left = all.saturating_sub(used);
        (left >= self.least()).then(|| left.min(self.result()))
    }

    /// What helps nobody, if it is less.
    pub fn least(self) -> usize {
        self.result() / 16
    }
}

/// The start and the end of a text that is longer.
fn without_middle(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.into();
    }
    let start = text.floor_char_boundary(most / 2);
    let end = text.ceil_char_boundary(text.len() - most / 2);
    let (start, end) = (text.get(..start), text.get(end..));
    let (start, end) = (start.unwrap_or_default(), end.unwrap_or_default());
    format!("{start}\n[… yach: the middle was too long …]\n{end}")
}

/// A message of the user without the middle of its texts, if those are longer.
fn shorter(message: &Value, most: usize) -> Option<Value> {
    if message["role"] != "user" || size(message) <= most {
        return None;
    }
    let mut message = message.clone();
    let cut = |text: &mut Value| {
        if let Some(short) = text.as_str().map(|text| without_middle(text, most)) {
            *text = short.into();
        }
    };
    match &mut message["content"] {
        Value::Array(parts) => {
            let texts = parts.iter_mut().filter_map(|part| part.get_mut("text"));
            texts.for_each(cut);
        }
        text => cut(text),
    }
    Some(message)
}

impl Context {
    pub fn new(system: String, tools: Value) -> Self {
        Self {
            fixed: system.len() + tools.to_string().len(),
            system,
            tools,
            messages: Vec::new(),
            ids: HashSet::new(),
            open: Vec::new(),
            prompts: Vec::new(),
            bytes: 0,
            counted: None,
        }
    }

    /// The same instructions and tools, and nothing said.
    pub fn empty(&self) -> Self {
        Self::new(self.system.clone(), self.tools.clone())
    }

    /// Other tools from now on. The server has to read everything again.
    pub fn set_tools(&mut self, tools: Value) {
        self.fixed = self.system.len() + tools.to_string().len();
        self.tools = tools;
    }

    /// Add what comes next, while it happens or from the file of a session. Whatever that
    /// has, each call gets exactly one result, right after it: servers refuse a history
    /// where one is missing.
    pub fn add(&mut self, entry: &Entry, keep_thoughts: bool) {
        if let Entry::Prompt(text) = entry {
            self.prompts.push(text.clone());
        }
        match entry {
            Entry::Prompt(text) | Entry::Note(text) => {
                self.close();
                self.user(text);
            }
            Entry::Project { .. } | Entry::Mark { .. } | Entry::Lost => {}
            // What is before it was taken out already, only the note is new.
            Entry::Back { note, .. } => {
                self.close();
                if !note.is_empty() {
                    self.user(note);
                }
            }
            Entry::Ran { command, text, .. } => {
                self.close();
                self.user(&format!(
                    "[yach: the user ran this command. It is for you to know, not a request:]\n\
                     $ {command}\n{text}"
                ));
            }
            Entry::Helper { task, text, .. } => {
                self.close();
                self.user(&format!(
                    "[yach: a helper has ended. Its task: {task}]\n{text}"
                ));
            }
            Entry::Image(image) => {
                self.close();
                let about = format!("[yach: the image {}]", image.name);
                self.join(json!([
                    {"type": "text", "text": about},
                    {"type": "image_url", "image_url": {"url": image.url()}},
                ]));
            }
            Entry::Unseen => {
                let old = self.last_answer();
                self.leave_out(old.., |message| without_images(message, UNSEEN));
            }
            Entry::Answer {
                text,
                thoughts,
                field,
                calls,
                used,
                extra,
                ..
            } => {
                self.close();
                let thoughts = field.as_ref().filter(|_| keep_thoughts).zip(Some(thoughts));
                self.answer(text, thoughts, calls, extra.as_ref());
                // Some servers may leave out what they had read before.
                let least = ((self.fixed + self.bytes) / MOST_PER_TOKEN) as u64;
                let used = used.filter(|used| *used >= least);
                self.counted = used.map(|used| (used, self.bytes)).or(self.counted);
            }
            Entry::Cleared { keep } => {
                self.close();
                self.clear(*keep);
            }
            Entry::Summary { text, keep } => {
                self.close();
                self.replace(text, *keep);
            }
            Entry::Result { id, text, .. } => {
                if let Some(at) = self.open.iter().position(|open| open == id) {
                    self.open.remove(at);
                    self.result(id, text);
                }
            }
        }
    }

    /// Whether the model was told this, and still has it.
    pub fn has(&self, text: &str) -> bool {
        let is_in = |message: &Value| text_in(&message["content"]).contains(text);
        self.system.contains(text) || self.messages.iter().any(is_in)
    }

    /// The first one is the title.
    pub fn has_prompt(&self) -> bool {
        !self.prompts.is_empty()
    }

    /// Calls that wait for their result.
    pub fn open(&self) -> &[String] {
        &self.open
    }

    fn close(&mut self) {
        for id in std::mem::take(&mut self.open) {
            self.result(&id, LOST);
        }
    }

    fn push(&mut self, message: Value) {
        self.bytes += size(&message);
        self.messages.push(message);
    }

    fn result(&mut self, id: &str, text: &str) {
        let message = json!({"role": "tool", "tool_call_id": id, "content": text});
        // Calls can end in any order, but some servers do not look at the ids.
        let last = self.last_answer();
        let calls = last.checked_sub(1).and_then(|at| self.messages.get(at));
        let calls = calls.and_then(|answer| answer["tool_calls"].as_array());
        let place = |id: &Value| calls?.iter().position(|call| call["id"] == *id);
        let own = place(&message["tool_call_id"]);
        let after = self.messages.get(last..).unwrap_or_default().iter();
        let before = after.take_while(|other| place(&other["tool_call_id"]) < own);
        let at = last + before.count();
        self.bytes += size(&message);
        self.messages.insert(at, message);
    }

    // ----- the size -----

    /// Tokens of the next request, as the server has counted and estimated for what is new.
    pub fn size(&self) -> u64 {
        let (counted, bytes) = match self.counted {
            Some((tokens, then)) => (tokens, self.bytes.saturating_sub(then)),
            None => (0, self.fixed + self.bytes),
        };
        counted + tokens(bytes)
    }

    /// Of a whole request.
    fn all(&self) -> usize {
        self.fixed + self.bytes
    }

    /// Of the messages. The tools can change after this was asked.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Nothing in it was counted, but the server has counted the other one, which has more.
    pub fn count_like(&mut self, other: &Self) {
        if self.counted.is_none() && other.counted.is_some() {
            self.counted = Some((other.share(self.all()), self.bytes));
        }
    }

    /// Tokens of a part of it, in the proportion that the server has counted.
    fn share(&self, bytes: usize) -> u64 {
        self.part(self.size(), bytes)
    }

    /// Tokens of a request with only the first messages, of so many bytes, when this one has so
    /// many tokens.
    pub fn start(&self, tokens: u64, bytes: usize) -> u64 {
        self.part(tokens, self.fixed + bytes)
    }

    fn part(&self, tokens: u64, bytes: usize) -> u64 {
        tokens.saturating_mul(bytes as u64) / self.all().max(1) as u64
    }

    /// Where the last messages start that are together at most so large. Never between a
    /// call and its result.
    fn tail(&self, most: u64) -> usize {
        let mut sum = 0;
        let mut start = self.messages.len();
        for (at, message) in self.messages.iter().enumerate().rev() {
            sum += size(message);
            if self.share(sum) > most {
                break;
            }
            if message["role"] != "tool" {
                start = at;
            }
        }
        start
    }

    /// Where that starts what the model has not read yet: results with the answer that wanted
    /// them, a prompt, or what helpers have found.
    fn unread(&self) -> Option<usize> {
        let last = self.last_answer();
        let first = self.messages.get(last)?;
        Some(last - usize::from(first["role"] == "tool" && last > 0))
    }

    /// The last prompt, if the model has not answered since.
    pub fn new_prompt(&self) -> Option<&String> {
        let new = self.messages.get(self.last_answer()..)?;
        let is_in = |text: &&String| {
            let mut texts = new.iter().map(|message| text_in(&message["content"]));
            texts.any(|new| new.contains(text.as_str()))
        };
        self.prompts.last().filter(is_in)
    }

    /// The size without the messages before this one.
    fn without(&self, start: usize) -> u64 {
        let before = self.messages.iter().take(start).map(size).sum();
        self.size().saturating_sub(self.share(before))
    }

    /// Whether to make room before the next request. If only results that the model has not
    /// read take it up, they are read first.
    pub fn is_full(&self, room: Room) -> bool {
        let size = self.size();
        size > room.limit()
            && (size > room.most()
                || self.unread().is_none_or(|answer| {
                    self.clear_some(room).is_some() || self.without(answer) <= room.limit()
                }))
    }

    /// Whether what is left can be asked after room was made.
    pub fn fits(&self, room: Room) -> bool {
        self.size() <= room.limit() || (self.unread().is_some() && self.size() <= room.most())
    }

    /// How many messages keep their results when all that were read go.
    pub fn clear_read(&self) -> usize {
        self.messages.len() - self.last_answer()
    }

    /// How many messages stay when room is made, and whether anything goes then. If it is known how
    /// much fits, results that the model has not read stay too.
    pub fn keep(&self, room: Room, keeps_unread: bool) -> Option<usize> {
        let mut start = self.tail(room.keep());
        if let Some(answer) = self.unread().filter(|answer| keeps_unread && *answer < start)
            // With room for a summary.
            && self.without(answer) + room.window / 16 <= room.most()
        {
            start = answer;
        }
        (start > 0).then(|| self.messages.len() - start)
    }

    /// How many messages keep their results when just enough of the old ones are left out,
    /// or `None` if that is not enough, or if the server would have to read too much again. The
    /// model may not have used the last ones yet.
    pub fn clear_some(&self, room: Room) -> Option<usize> {
        // Those of the last answer can be larger than what stays.
        let old = self.tail(room.keep()).min(self.last_answer());
        let most = room.limit() / 3 * 2;
        let (all, before) = (self.messages.len(), self.size());
        let (mut freed, mut known, mut same) = (0, self.fixed, None);
        for (at, message) in self.messages.iter().enumerate().take(old) {
            if let Some(short) = cleared(message) {
                // From the first one on nothing is as the server knows it.
                let same = *same.get_or_insert(known);
                freed += size(message) - size(&short);
                let left = before.saturating_sub(self.share(freed));
                if left <= most {
                    let again = left.saturating_sub(self.share(same));
                    return (again <= MAX_AGAIN).then(|| all - at - 1);
                }
            }
            known += size(message);
        }
        None
    }

    fn clear(&mut self, keep: usize) {
        let old = self.messages.len().saturating_sub(keep);
        self.leave_out(..old, cleared);
    }

    /// Put something shorter in the place of messages.
    fn leave_out(
        &mut self,
        range: impl std::slice::SliceIndex<[Value], Output = [Value]>,
        short: impl Fn(&Value) -> Option<Value>,
    ) {
        let mut messages = std::mem::take(&mut self.messages);
        for message in messages.get_mut(range).into_iter().flatten() {
            if let Some(short) = short(message) {
                *message = short;
            }
        }
        self.now(messages);
    }

    /// Other messages, that are less than before.
    fn now(&mut self, messages: Vec<Value>) {
        let left = messages.iter().map(size).sum();
        self.counted = Some((self.share(self.fixed + left), left));
        (self.messages, self.bytes) = (messages, left);
    }

    // ----- images -----

    /// Where the messages start that no answer has followed.
    fn last_answer(&self) -> usize {
        let last = self.messages.iter().rposition(|m| m["role"] == "assistant");
        last.map_or(0, |at| at + 1)
    }

    /// The model was not asked yet with some images.
    pub fn has_new_images(&self) -> bool {
        let new = self.messages.get(self.last_answer()..);
        new.into_iter()
            .flatten()
            .any(|m| images(m).next().is_some())
    }

    /// The bytes of all images, as base64.
    pub fn image_bytes(&self) -> usize {
        self.messages.iter().flat_map(images).map(str::len).sum()
    }

    /// The text takes the place of all but the last messages.
    fn replace(&mut self, text: &str, keep: usize) {
        let start = self.messages.len().saturating_sub(keep);
        let tail = self.messages.split_off(start);
        let (before, all) = (self.size(), (self.fixed + self.bytes).max(1) as u64);
        self.messages.clear();
        self.user(text);
        // Results whose call is gone: only in a file that is damaged.
        for message in tail.into_iter().skip_while(|m| m["role"] == "tool") {
            match message["role"].as_str() {
                Some("user") => self.join(message["content"].clone()),
                _ => self.push(message),
            }
        }
        self.bytes = self.messages.iter().map(size).sum();
        let left = (self.fixed + self.bytes) as u64;
        self.counted = Some((before.saturating_mul(left) / all, self.bytes));
    }

    /// The request for a summary: everything, or as much as fits. The server knows it already, as
    /// long as its start is the same. So first results and thoughts go at the end.
    pub fn ask_for_summary(&self, model: &Model, question: &str, room: Option<Room>) -> Value {
        let mut all = self.copy();
        let mut question = question.to_string();
        let most = |room: Room| {
            let question = tokens(question.len() + SHORTER.len());
            room.most().saturating_sub(question)
        };
        if let Some((room, most)) = room.map(|room| (room, most(room)))
            && self.size() > most
        {
            all.shorten_end(most);
            if all.size() <= most {
                question.push_str(SHORTER);
            } else {
                // Too much for that. The end counts most then.
                all = self.copy();
                all.clear(0);
                // One that is larger than all may be is no reason to leave out what is before it.
                let most = room.result();
                all.leave_out(.., |message| shorter(message, most));
                let fixed = all.share(all.fixed + question.len());
                let start = all.tail(room.limit().saturating_sub(fixed));
                if start > 0 {
                    let keep = all.messages.len() - start;
                    all.replace("[yach: what was before this is left out.]", keep);
                }
            }
        }
        all.user(&question);
        all.body(model)
    }

    /// Leave out results and thoughts, the last ones first, until it has at most so many tokens.
    fn shorten_end(&mut self, most: u64) {
        let (before, mut freed) = (self.size(), 0);
        let mut messages = self.messages.clone();
        for message in messages.iter_mut().rev() {
            // One less, since each division can lose one.
            if before.saturating_sub(self.share(freed)) < most {
                break;
            }
            if let Some(short) = cleared(message).or_else(|| without_thoughts(message)) {
                freed += size(message).saturating_sub(size(&short));
                *message = short;
            }
        }
        self.now(messages);
    }

    fn copy(&self) -> Self {
        Self {
            system: self.system.clone(),
            tools: self.tools.clone(),
            messages: self.messages.clone(),
            ids: HashSet::new(),
            open: Vec::new(),
            prompts: Vec::new(),
            ..*self
        }
    }

    /// For a conversation on the side: the same start, so the server knows it already.
    pub fn fork(&self) -> Self {
        let mut all = Self {
            ids: self.ids.clone(),
            prompts: self.prompts.clone(),
            ..self.copy()
        };
        for id in &self.open {
            all.result(id, RUNNING);
        }
        all
    }

    /// What the user has asked and the last messages do not have, word for word. The last
    /// ones count most, and of a long one its start and its end.
    pub fn old_prompts(&self, keep: usize, room: Room) -> String {
        let start = self.messages.len().saturating_sub(keep);
        let tail = self.messages.get(start..).unwrap_or_default();
        let is_there = |prompt: &str| {
            let mut texts = tail.iter().filter(|m| m["role"] == "user");
            texts.any(|m| text_in(&m["content"]).contains(prompt))
        };
        let mut room = MAX_PROMPTS.min(room.result() / 4);
        let mut found = Vec::new();
        for prompt in self.prompts.iter().rev().filter(|text| !is_there(text)) {
            if prompt.len() <= room {
                room -= prompt.len();
                found.push(format!("- {prompt}"));
                continue;
            }
            // The rest is for those before it.
            room /= 2;
            if room < SMALL {
                break;
            }
            found.push(format!("- {}", without_middle(prompt, room)));
        }
        found.reverse();
        found.join("\n")
    }

    fn user(&mut self, text: &str) {
        self.join(text.into());
    }

    /// Something from the user: a text, or a list of parts.
    fn join(&mut self, content: Value) {
        // Two in a row, after an error or a cancel: some models know only one after the
        // other, and refuse that.
        if let Some(last) = self
            .messages
            .last_mut()
            .filter(|last| last["role"] == "user")
        {
            let old = size(last);
            let before = last["content"].take();
            last["content"] = match (before.as_str(), content.as_str()) {
                (Some(before), Some(text)) => format!("{before}\n\n{text}").into(),
                _ => [parts(before), parts(content)].concat().into(),
            };
            self.bytes += size(last) - old;
            return;
        }
        self.push(json!({"role": "user", "content": content}));
    }

    /// An id for a call: the one of the server, or a new one if that is of no use.
    pub fn call_id(&mut self, id: &str) -> String {
        // The most that OpenAI takes. The user can change to it later.
        const LONGEST: usize = 40;
        let mut number = self.ids.len();
        let mut new = String::new();
        if id.len() <= LONGEST {
            new.push_str(id);
        }
        while new.is_empty() || self.ids.contains(&new) {
            new = format!("call_{number}");
            number += 1;
        }
        self.ids.insert(new.clone());
        new
    }

    fn answer(
        &mut self,
        text: &str,
        thoughts: Option<(&String, &String)>,
        calls: &[Call],
        extra: Option<&Extra>,
    ) {
        if text.is_empty() && calls.is_empty() {
            return;
        }
        let content = match text {
            "" => Value::Null,
            text => text.into(),
        };
        let mut message = json!({"role": "assistant", "content": content});
        if let Some((field, thoughts)) = thoughts
            && !thoughts.is_empty()
        {
            message[field] = thoughts.as_str().into();
        }
        if !calls.is_empty() {
            let list = calls.iter().map(|call| {
                json!({"id": call.id, "type": "function",
                       "function": {"name": call.name, "arguments": call.arguments}})
            });
            message["tool_calls"] = list.collect();
            self.open = calls.iter().map(|call| call.id.clone()).collect();
            self.ids.extend(self.open.iter().cloned());
        }
        if let Some(extra) = extra {
            // Not for the server like this, `body` puts it where it belongs.
            message[EXTRA] = json!({"home": extra.home, "items": extra.items});
        }
        self.push(message);
    }

    /// The body of a request.
    pub fn request(&self, model: &Model) -> Vec<u8> {
        self.body(model).to_string().into_bytes()
    }

    fn body(&self, model: &Model) -> Value {
        let mut messages = vec![json!({"role": "system", "content": self.system})];
        let home = model.home();
        // For each message.
        let mut items = vec![None];
        // It may be another one than before, which knows no images or no thoughts.
        messages.extend(self.messages.iter().map(|message| {
            let mut message = match model.images {
                true => message.clone(),
                false => only_text(message),
            };
            if !model.thoughts
                && let Some(short) = without_thoughts(&message)
            {
                message = short;
            }
            let extra = message.as_object_mut().and_then(|m| m.remove(EXTRA));
            let extra = extra.filter(|extra| extra["home"] == home.as_str());
            let extra = extra.and_then(|extra| extra["items"].as_array().cloned());
            if model.api == Api::Chat
                && let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut)
            {
                for (call, extra) in calls.iter_mut().zip(extra.iter().flatten()) {
                    if !extra.is_null() {
                        call["extra_content"] = extra.clone();
                    }
                }
            }
            items.push(extra.map(|mut items: Vec<Value>| {
                items.retain(|item| model.thoughts || item["type"] != "reasoning");
                items
            }));
            message
        }));
        let mut body = json!({
            "model": model.id,
            "messages": messages,
            "tools": self.tools,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if model.api == Api::Responses
            && let Value::Object(chat) = body
        {
            body = responses::body(chat, items, model.thoughts);
        }
        if let Some(body) = body.as_object_mut() {
            for (name, value) in &model.request {
                if value.is_null() {
                    body.remove(name);
                } else {
                    body.insert(name.clone(), value.clone());
                }
            }
            if model.api == Api::Responses {
                responses::with_effort(body);
            }
        }
        body
    }
}

/// What an image counts, in bytes. Servers make 1,000 to 2,000 tokens of a large one, and it
/// has nothing to do with its size.
pub const IMAGE: usize = 1600 * PER_TOKEN;

const UNSEEN: &str = "[yach: the server of the model did not take this image. Go on without it.]";
const OLD_IMAGE: &str = "[yach: the image was left out to make room. Read it again if you need \
                         it.]";

fn size(message: &Value) -> usize {
    let data: usize = images(message).map(str::len).sum();
    let count = images(message).count();
    message.to_string().len() - data + count * IMAGE
}

/// The addresses of the images in a message, which have all their data.
fn images(message: &Value) -> impl Iterator<Item = &str> {
    let parts = message["content"].as_array().into_iter().flatten();
    parts.filter_map(|part| part["image_url"]["url"].as_str())
}

fn parts(content: Value) -> Vec<Value> {
    match content {
        Value::Array(parts) => parts,
        text => vec![json!({"type": "text", "text": text})],
    }
}

/// All text of a content.
fn text_in(content: &Value) -> String {
    match content {
        Value::Array(parts) => {
            let texts = parts.iter().filter_map(|part| part["text"].as_str());
            texts.collect::<Vec<_>>().join("\n\n")
        }
        content => content.as_str().unwrap_or_default().into(),
    }
}

/// The message with this text for each image, if it has any.
fn without_images(message: &Value, text: &str) -> Option<Value> {
    images(message).next()?;
    let mut short = message.clone();
    for part in short["content"].as_array_mut().into_iter().flatten() {
        if part.get("image_url").is_some() {
            *part = json!({"type": "text", "text": text});
        }
    }
    Some(short)
}

/// The message for a model that knows no images, and no lists of parts.
fn only_text(message: &Value) -> Value {
    let mut message = message.clone();
    if message["content"].is_array() {
        let short = without_images(&message, "[yach: you cannot see this image.]");
        message["content"] = text_in(&short.as_ref().unwrap_or(&message)["content"]).into();
    }
    message
}

/// The answer without its thoughts, if it has any.
fn without_thoughts(message: &Value) -> Option<Value> {
    let mut short = message.clone();
    let fields = short.as_object_mut()?;
    let before = fields.len();
    fields.retain(|name, _| !THOUGHTS.contains(&name.as_str()));
    (message["role"] == "assistant" && fields.len() < before).then_some(short)
}

pub fn tokens(bytes: usize) -> u64 {
    (bytes / PER_TOKEN) as u64
}

/// The message without its long result. The same each time, also when a session is loaded.
fn cleared(message: &Value) -> Option<Value> {
    if let Some(short) = without_images(message, OLD_IMAGE) {
        return Some(short);
    }
    let text = message["content"].as_str()?;
    if message["role"] != "tool" || text.len() <= SMALL {
        return None;
    }
    let mut short = message.clone();
    let lines = text.lines().count();
    short["content"] = format!(
        "[yach: this result had {lines} lines and was left out to make room. If you need it do \
         the call again, do not guess what it was.]"
    )
    .into();
    Some(short)
}

/// The instructions for a project, and what the user should know about them.
pub fn instructions(place: &Place, user: &User, day: &str) -> (String, Vec<String>) {
    instructions_with(INSTRUCTIONS, place, user, day)
}

/// The same with another start, for a helper that writes.
pub fn instructions_with(
    start: &str,
    place: &Place,
    user: &User,
    day: &str,
) -> (String, Vec<String>) {
    let mut out = start.to_string();
    out.push_str(&format!(
        "\nThe project is in {}. The system is {}. Today is {day}.\n",
        place.cwd.display(),
        std::env::consts::OS
    ));
    let mut warnings = Vec::new();
    // Before those of the project, which know more about it.
    if let Some(file) = user.file.as_ref().filter(|file| file.is_file())
        && let Some(text) = text_of(file, &mut warnings)
    {
        let file = file.display();
        out.push_str(&format!(
            "\nInstructions of the user for all projects, from {file}:\n\n{text}\n"
        ));
    }
    let (texts, more) = of_project(&place.cwd, place);
    warnings.extend(more);
    out.push_str(&texts);
    for dir in &place.configured {
        out.push_str(&format!(
            "\nThere is another project in {}. You may work in it as in the first one. Commands \
             start in the first one.\n",
            dir.display()
        ));
        let (texts, more) = of_project(dir, place);
        out.push_str(&texts);
        warnings.extend(more);
    }
    let (list, more) = skills::list(&user.skills, &|_| None);
    out.push_str(&list);
    warnings.extend(more);
    (out, warnings)
}

/// What the files with instructions of a project say, its skills, and what the user should
/// know. Not what the model has from a project before it, in the same repository.
pub fn of_project(project: &Path, place: &Place) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut warnings = Vec::new();
    let all = std::iter::once(&place.cwd).chain(&place.others);
    let known: HashSet<&Path> = all
        .take_while(|dir| *dir != project)
        .flat_map(|dir| project_dirs(dir))
        .collect();
    let dirs: Vec<&Path> = project_dirs(project)
        .filter(|dir| !known.contains(dir))
        .collect();
    for path in project_files(&dirs) {
        out.extend(of_file(&path, project, place, &mut warnings));
    }
    let skills: Vec<_> = dirs.iter().map(|dir| dir.join(skills::DIR)).collect();
    let (list, more) = skills::list(&skills, &|file| skill_leads_out(file, project, place));
    out.push_str(&list);
    warnings.extend(more);
    (out, warnings)
}

/// What starts the instructions from this file, wherever the model gets them.
pub fn heading(file: &Path) -> String {
    format!("Instructions of the project, from {}:", file.display())
}

/// A file with instructions as the model gets it.
pub fn of_file(
    path: &Path,
    project: &Path,
    place: &Place,
    warnings: &mut Vec<String>,
) -> Option<String> {
    if let Some(real) = leads_out(path, project, place) {
        warnings.push(format!(
            "{} is not used: it is a link to {}, which is not free to read. A directory in \
             \"read\" of the configuration is",
            path.display(),
            real.display()
        ));
        return None;
    }
    let text = text_of(path, warnings)?;
    Some(format!("\n{}\n\n{text}\n", heading(path)))
}

fn text_of(path: &Path, warnings: &mut Vec<String>) -> Option<String> {
    let mut text = Vec::new();
    let read = fs::File::open(path).and_then(|file| {
        // One more, to see that there is more.
        file.take(MAX_FILE + 1).read_to_end(&mut text)
    });
    if let Err(err) = read {
        warnings.push(format!("cannot read {}: {err}", path.display()));
        return None;
    }
    if text.len() as u64 > MAX_FILE {
        text.truncate(MAX_FILE as usize);
        warnings.push(format!(
            "{} is long, the model gets only its first {} KiB",
            path.display(),
            MAX_FILE >> 10
        ));
    }
    Some(String::from_utf8_lossy(&text).trim().into())
}

/// The files with instructions for a path in a project, from those directories that are below
/// the project, and the project. The nearest one is last and counts most.
pub fn below(path: &Path, place: &Place) -> Option<(PathBuf, Vec<PathBuf>)> {
    let projects = place.projects().filter(|dir| path.starts_with(dir));
    let project = projects.max_by_key(|dir| dir.as_os_str().len())?;
    let dirs = path.ancestors().skip(usize::from(!path.is_dir()));
    let dirs: Vec<&Path> = dirs.take_while(|dir| *dir != project).collect();
    Some((project.into(), project_files(&dirs)))
}

/// Where a link leads, if `read` would ask before it reads that. Nobody is asked here, and
/// who made the project may have made the link.
pub fn leads_out(path: &Path, project: &Path, place: &Place) -> Option<PathBuf> {
    let real = path.canonicalize().ok().filter(|real| real != path)?;
    let is_ours = places::repository(project).is_some_and(|root| real.starts_with(root));
    let is_free = if is_ours {
        !files::is_secret(&real)
    } else {
        files::why_not_read("", &real, place).is_none()
    };
    (!is_free).then_some(real)
}

/// The same for a skill, as a reason.
pub fn skill_leads_out(file: &Path, project: &Path, place: &Place) -> Option<String> {
    let real = leads_out(file, project, place)?;
    let real = real.display();
    Some(format!("it is a link to {real}, which is not free to read"))
}

/// Where the skills of a project are.
pub fn skill_dirs(cwd: &Path) -> Vec<PathBuf> {
    let dirs = project_dirs(cwd).map(|dir| dir.join(skills::DIR));
    dirs.collect()
}

/// The directory, and those above it up to the root of the repository.
fn project_dirs(cwd: &Path) -> impl Iterator<Item = &Path> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    let root = root.unwrap_or(cwd);
    cwd.ancestors().take_while(move |dir| dir.starts_with(root))
}

/// From the root of the repository down to the directory: the last one counts most.
fn project_files(dirs: &[&Path]) -> Vec<PathBuf> {
    let file = |dir: &Path| {
        let mut files = PROJECT_FILES.iter().map(|name| dir.join(name));
        files.find(|path| path.is_file())
    };
    let mut files: Vec<PathBuf> = dirs.iter().copied().filter_map(file).collect();
    files.reverse();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::image::Image;
    use crate::backend::harness::tools::Tools;
    use crate::backend::harness::tools::tests::Project;

    fn told(place: &Place, skills: &[PathBuf]) -> (String, Vec<String>) {
        let user = User {
            skills: skills.into(),
            file: None,
        };
        instructions(place, &user, "2026-12-24")
    }

    fn model() -> Model {
        Model::new("m", "http://localhost/v1", "id", None).unwrap()
    }

    fn prompt(text: &str) -> Entry {
        Entry::Prompt(text.into())
    }

    fn answer(text: &str, calls: &[&str]) -> Entry {
        let call = |id: &&str| Call {
            id: (*id).into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        Entry::Answer {
            text: text.into(),
            thoughts: "hm".into(),
            field: Some("reasoning".into()),
            calls: calls.iter().map(call).collect(),
            model: String::new(),
            used: None,
            extra: None,
        }
    }

    fn result(id: &str) -> Entry {
        Entry::Result {
            id: id.into(),
            text: "x".into(),
            failed: false,
        }
    }

    #[test]
    fn requests_only_grow() {
        let mut context = Context::new("system".into(), json!([]));
        let mut model = model();
        context.add(&prompt("hello"), true);
        let messages = |context: &Context, model: &Model| {
            let body: Value = serde_json::from_slice(&context.request(model)).unwrap();
            body["messages"].to_string()
        };
        let mut before = messages(&context, &model);
        assert_eq!(
            before,
            r#"[{"content":"system","role":"system"},{"content":"hello","role":"user"}]"#
        );
        for entry in [
            answer("", &["a"]),
            result("a"),
            answer("done", &[]),
            prompt("more"),
        ] {
            context.add(&entry, true);
            let now = messages(&context, &model);
            assert!(now.starts_with(before.trim_end_matches(']')), "{now}");
            before = now;
        }
        assert!(before.contains(r#""content":null,"reasoning":"hm","role":"assistant","tool_calls":[{"function":{"arguments":"{}","name":"read"},"id":"a","type":"function"}]"#), "{before}");

        // What the user adds and takes away.
        model.request.insert("temperature".into(), 0.into());
        model.request.insert("stream_options".into(), Value::Null);
        let body: Value = serde_json::from_slice(&context.request(&model)).unwrap();
        assert_eq!(
            (&body["temperature"], &body["model"]),
            (&json!(0), &json!("id"))
        );
        assert!(body.get("stream_options").is_none());
    }

    #[test]
    fn users_and_the_model_take_turns() {
        let mut context = Context::new(String::new(), json!([]));
        context.add(&prompt("a"), true);
        context.add(&Entry::Note("b".into()), true);
        assert_eq!(
            context.messages,
            [json!({"role": "user", "content": "a\n\nb"})]
        );
    }

    /// H2: also from a file where lines are missing.
    #[test]
    fn each_call_has_one_result() {
        for (entries, roles) in [
            (
                vec![answer("", &["a", "b"]), result("b"), prompt("p")],
                "ATTU",
            ),
            (
                vec![
                    answer("", &["a"]),
                    answer("", &["b"]),
                    result("a"),
                    result("b"),
                ],
                "ATAT",
            ),
            (
                vec![answer("", &["a"]), result("a"), result("a"), prompt("p")],
                "ATU",
            ),
            (vec![result("a"), prompt("p"), result("b")], "U"),
        ] {
            let mut context = Context::new(String::new(), json!([]));
            entries.iter().for_each(|entry| context.add(entry, true));
            let role = |m: &Value| m["role"].as_str().unwrap()[..1].to_uppercase();
            let found: String = context.messages.iter().map(role).collect();
            assert_eq!(found, roles, "{entries:?}");
            assert!(context.open().is_empty());
        }
    }

    #[test]
    fn ids_are_used_once() {
        let mut context = Context::new(String::new(), json!([]));
        let ids: Vec<_> = ["a", "call_2", "a", "", "call_1", "b"]
            .map(|id| context.call_id(id))
            .into();
        assert_eq!((ids[0].as_str(), ids[5].as_str()), ("a", "b"));
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 6, "{ids:?}");
        // Those of a file count too.
        context.add(&answer("", &["old"]), true);
        assert_ne!(context.call_id("old"), "old");
    }

    #[test]
    fn nothing_and_no_thoughts() {
        let mut context = Context::new(String::new(), json!([]));
        context.add(&answer("", &[]), true);
        assert!(context.messages.is_empty());
        context.add(&answer("a", &[]), false);
        assert_eq!(
            context.messages[0],
            json!({"role": "assistant", "content": "a"})
        );
    }

    #[test]
    fn instructions_of_a_project() {
        let p = Project::new();
        let dir = p.place.cwd.join("a/b");
        fs::create_dir_all(&dir).unwrap();
        let mut place = p.place.apart();
        place.cwd = dir.clone();
        fs::write(p.base.join("AGENTS.md"), "not ours").unwrap();
        fs::write(p.place.cwd.join("CLAUDE.md"), "top").unwrap();
        fs::write(dir.join("CLAUDE.md"), "hidden").unwrap();
        fs::write(dir.join("AGENTS.md"), "deep").unwrap();
        // Without a repository only the directory itself.
        let (text, _) = told(&place, &[]);
        assert!(text.contains("deep") && !text.contains("top"), "{text}");
        fs::create_dir(p.place.cwd.join(".git")).unwrap();
        let (text, _) = told(&place, &[]);
        let at = |part| text.find(part);
        assert!(at("top").unwrap() < at("deep").unwrap(), "{text}");
        // Skills of the project and of the user.
        assert!(!text.contains("Skills are"));
        let skill = |dir: &Path, name: &str| {
            let dir = dir.join(name);
            fs::create_dir_all(&dir).unwrap();
            let text = format!("---\ndescription: what {name} does\n---\n");
            fs::write(dir.join("SKILL.md"), text).unwrap();
        };
        skill(&p.place.cwd.join(skills::DIR), "theirs");
        skill(&p.base.join("home"), "mine");
        let (text, _) = told(&place, &[p.base.join("home")]);
        let at_skill = |part| text.find(part).unwrap();
        assert!(
            at_skill("what theirs does") < at_skill("what mine does"),
            "{text}"
        );
        let (text, warnings) = told(&place, &[]);
        let at = |part| text.find(part);
        assert!(
            at("what mine").is_none()
                && at("hidden").is_none()
                && at("not ours").is_none()
                && warnings.is_empty()
        );

        fs::write(dir.join("AGENTS.md"), "x".repeat(100_000)).unwrap();
        let (text, warnings) = told(&place, &[]);
        assert!(text.len() < 70_000 && warnings.len() == 1);
    }

    /// A link gives the model only what `read` would give it without a question.
    #[test]
    fn instructions_that_are_a_link() {
        let mut p = Project::new();
        let file = p.place.cwd.join("AGENTS.md");
        let link = |to: &Path| {
            let _ = fs::remove_file(&file);
            std::os::unix::fs::symlink(to, &file).unwrap();
        };
        fs::write(p.base.join("private"), "a secret").unwrap();
        fs::create_dir(p.place.cwd.join(".git")).unwrap();
        fs::write(p.place.cwd.join("CLAUDE.md"), "be kind").unwrap();
        fs::write(p.place.cwd.join(".env"), "a secret").unwrap();
        link(Path::new("CLAUDE.md"));
        let (text, warnings) = told(&p.place, &[]);
        assert!(text.contains("be kind") && warnings.is_empty());
        for to in ["../private", ".env"] {
            link(Path::new(to));
            let (text, warnings) = told(&p.place, &[]);
            assert!(!text.contains("a secret"), "{to}: {text}");
            assert!(warnings[0].contains("is a link to"), "{warnings:?}");
        }
        fs::remove_file(&file).unwrap();
        let skill = p.place.cwd.join(skills::DIR).join("x");
        fs::create_dir_all(&skill).unwrap();
        fs::write(p.base.join("skill"), "---\ndescription: a secret\n---\n").unwrap();
        std::os::unix::fs::symlink(p.base.join("skill"), skill.join("SKILL.md")).unwrap();
        let (text, warnings) = told(&p.place, &[]);
        assert!(!text.contains("a secret"), "{text}");
        assert!(warnings[0].contains("is a link to"), "{warnings:?}");
        link(Path::new("../private"));
        p.place.readable = vec![p.base.clone()];
        let (text, warnings) = told(&p.place, &[]);
        assert!(text.contains("a secret") && warnings.is_empty());
    }

    /// Of two directories in one repository the model gets what they share once.
    #[test]
    fn instructions_of_more_projects() {
        let mut p = Project::new();
        fs::create_dir(p.base.join(".git")).unwrap();
        fs::create_dir(p.base.join("other")).unwrap();
        fs::write(p.base.join("AGENTS.md"), "for both").unwrap();
        fs::write(p.base.join("other/AGENTS.md"), "for one").unwrap();
        p.place.others = vec![p.base.join("other")];
        p.place.configured = p.place.others.clone();
        let (text, _) = told(&p.place, &[]);
        assert_eq!(text.matches("for both").count(), 1, "{text}");
        let at = |part: &str| text.find(part).unwrap();
        assert!(at("another project in") < at("for one"));
    }

    /// H2 and H11: whatever is left out and when, the history stays right, and a session that
    /// is loaded gives the same bytes.
    #[test]
    fn making_room_at_any_time() {
        let long = |id: String| Entry::Result {
            id,
            text: "line\n".repeat(200),
            failed: false,
        };
        let mut seed = 7_u64;
        let mut random = |most: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % most
        };
        for _ in 0..50 {
            let room = Room {
                window: 1000 + random(20_000),
            };
            let mut context = Context::new("system".into(), json!([]));
            let mut entries = Vec::new();
            for step in 0..60 {
                let ids: Vec<_> = (0..random(4)).map(|n| format!("{step}-{n}")).collect();
                let names: Vec<_> = ids.iter().map(String::as_str).collect();
                let mut new = match random(4) {
                    0 => vec![prompt(&format!("prompt {step}"))],
                    1 => vec![Entry::Note("note".into())],
                    _ => vec![answer("text", &names)],
                };
                if matches!(new[0], Entry::Answer { .. }) {
                    new.extend(ids.into_iter().map(long));
                }
                if let (Some(keep), 0) = (context.keep(room, random(2) == 0), random(5)) {
                    // A result without its call would be lost.
                    let first = context.messages.get(context.messages.len() - keep);
                    assert!(first.is_none_or(|m| m["role"] != "tool"));
                    new = vec![match random(2) {
                        0 => Entry::Cleared { keep },
                        _ => Entry::Summary {
                            text: context.old_prompts(keep, room),
                            keep,
                        },
                    }];
                }
                if let (Some(keep), 0) = (context.clear_some(room), random(5)) {
                    new = vec![Entry::Cleared { keep }];
                    // One less would not be enough. Each division can lose one.
                    let most = room.limit() / 3 * 2;
                    let mut less = context.copy();
                    less.clear(keep + 1);
                    assert!(less.size() + 2 >= most || context.size() <= most);
                    less.clear(keep);
                    assert!(less.size() <= most + 2);
                }
                new.iter().for_each(|entry| context.add(entry, true));
                entries.extend(new);
                let bytes: usize = context.messages.iter().map(size).sum();
                assert_eq!(bytes, context.bytes);
                let mut open = 0;
                for pair in context.messages.windows(2) {
                    let role = |at: usize| pair[at]["role"].as_str().unwrap();
                    assert!(role(0) != "user" || role(1) != "user");
                    let calls = pair[0]["tool_calls"].as_array().map_or(0, Vec::len);
                    if role(0) != "tool" {
                        assert_eq!(open, 0, "a call has no result");
                        open = calls;
                    }
                    if role(1) == "tool" {
                        assert!(open > 0, "a result has no call");
                        open -= 1;
                    }
                }
                assert_ne!(
                    context.messages.first().map(|m| &m["role"]),
                    Some(&json!("tool"))
                );
            }
            let mut loaded = Context::new("system".into(), json!([]));
            entries.iter().for_each(|entry| loaded.add(entry, true));
            assert_eq!(loaded.request(&model()), context.request(&model()));
            // The question for a summary fits as well.
            let asked = context.ask_for_summary(&model(), "?", Some(room));
            let messages = asked["messages"].as_array().unwrap();
            assert_eq!(messages.last().unwrap()["role"], "user");
            assert!(tokens(messages.iter().map(size).sum()) <= room.window);
        }
    }

    /// The server has read the start already, and at some hundred tokens in a second it matters
    /// whether it can use that.
    #[test]
    fn a_summary_starts_with_what_the_server_knows() {
        let calls = |step: usize, thoughts: usize, bytes: usize| {
            let id = step.to_string();
            let mut answer = answer("I read on.", &[&id]);
            if let Entry::Answer { thoughts: all, .. } = &mut answer {
                *all = "hm ".repeat(thoughts / 3);
            }
            let text = "x".repeat(bytes);
            let failed = false;
            [answer, Entry::Result { id, text, failed }]
        };
        for window in [100_000, 262_144, 1_000_000] {
            // The last answer is as usual, or larger than all that may be left.
            for last in [30, usize::try_from(window).unwrap() / 3] {
                let room = Room { window };
                let mut context = Context::new("system".into(), json!([]));
                context.add(&prompt("go"), true);
                let mut step = 0;
                while context.size() + 5000 < room.limit() {
                    step += 1;
                    let new = calls(step, 3000, 9000);
                    new.iter().for_each(|entry| context.add(entry, true));
                }
                let new = calls(step + 1, last, 20_000);
                new.iter().for_each(|entry| context.add(entry, true));
                assert!(context.is_full(room), "{window}");
                assert_eq!(context.clear_some(room), None, "that is too much again");

                let question = "What was it?";
                let body = context.ask_for_summary(&model(), question, Some(room));
                let asked = body["messages"].as_array().unwrap();
                let size = asked.iter().map(size).sum();
                assert!(tokens(size) <= room.most(), "{window} {last}");
                let (question_there, asked) = asked.split_last().unwrap();
                assert!(text_in(&question_there["content"]).starts_with(question));
                let known: Value = serde_json::from_slice(&context.request(&model())).unwrap();
                let known = known["messages"].as_array().unwrap();
                let same = asked.iter().zip(known).take_while(|(a, b)| a == b).count();
                // Nothing is missing, and only the last ones are shorter.
                assert_eq!(asked.len(), known.len());
                assert!(same + 12 >= known.len(), "{window} {last}: {same}");
            }
        }
    }

    /// Old results go without a summary only where the server has little to read again.
    #[test]
    fn when_old_results_go() {
        let mut context = Context::new("system".into(), json!([]));
        context.add(&prompt("go"), true);
        let mut add = |bytes: usize, steps: std::ops::Range<usize>| {
            for step in steps {
                let id = step.to_string();
                context.add(&answer("", &[&id]), true);
                let text = "x".repeat(bytes);
                let failed = false;
                context.add(&Entry::Result { id, text, failed }, true);
            }
            context.copy()
        };
        let small = add(9000, 0..17);
        assert!(small.clear_some(Room { window: 64_000 }).is_some());
        // The same results, but far more after them.
        let large = add(9000, 17..40);
        assert_eq!(large.clear_some(Room { window: 132_000 }), None);
    }

    /// The server knows better how many tokens a text has, also after room was made.
    #[test]
    fn counts_as_the_server_does() {
        let mut context = Context::new(String::new(), json!([]));
        for step in 0..20 {
            let id = step.to_string();
            context.add(&answer("", &[&id]), true);
            let text = "easy words ".repeat(500);
            let failed = false;
            context.add(&Entry::Result { id, text, failed }, true);
        }
        let bytes = context.fixed + context.bytes;
        context.add(&prompt("p"), true);
        let mut last = answer("a", &[]);
        if let Entry::Answer { used, .. } = &mut last {
            *used = Some(bytes as u64 / 6);
        }
        context.add(&last, true);
        let room = Room { window: 20_000 };
        assert!(context.size() > room.limit());
        // This cannot be true.
        let before = context.size();
        if let Entry::Answer { used, .. } = &mut last {
            *used = Some(100);
        }
        context.add(&last, true);
        assert!((before..before + 100).contains(&context.size()));
        let keep = context.clear_some(room).unwrap();
        for entry in [
            Entry::Cleared { keep },
            Entry::Summary {
                text: "s".into(),
                keep: 9,
            },
        ] {
            context.add(&entry, true);
            let right = (context.fixed + context.bytes) as u64 / 6;
            assert!(
                context.size().abs_diff(right) < 20,
                "{} {right}",
                context.size()
            );
        }
    }

    #[test]
    fn what_the_user_said_stays() {
        let mut context = Context::new(String::new(), json!([]));
        let long = "\u{e4}".repeat(MAX_PROMPTS);
        for text in ["first", &long, "third", "fourth"] {
            context.add(&prompt(text), true);
            context.add(&answer("ok", &[]), true);
        }
        let room = Room { window: 100_000 };
        // The last one is still there. Of the long one there are both ends, and it leaves room
        // for what was before it.
        let said = context.old_prompts(2, room);
        assert!(
            said.starts_with("- first\n- \u{e4}") && said.ends_with("\u{e4}\n- third"),
            "{said}"
        );
        assert!(said.contains("the middle was too long"));
        assert!(said.len() < MAX_PROMPTS + 100);
    }

    fn image(size: usize) -> Entry {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(size, 0);
        let image = Image::new("a.png".into(), &bytes, Some(usize::MAX));
        Entry::Image(image.unwrap())
    }

    /// An image counts as so many tokens, not by its bytes. It goes with the old results, and
    /// a model that cannot see gets only texts.
    #[test]
    fn images_in_the_context() {
        let mut model = Model::new("m", "http://localhost/v1", "id", None).unwrap();
        let mut context = Context::new("s".into(), json!([]));
        context.add(&prompt("look"), true);
        let empty = context.size();
        context.add(&image(1_000_000), true);
        assert!(context.has_new_images() && context.image_bytes() > 1_300_000);
        let size = context.size() - empty;
        assert!((1600..1700).contains(&size), "{size}");
        context.add(&prompt("and?"), true);
        let sent = |context: &Context, model: &Model| {
            let body: Value = serde_json::from_slice(&context.request(model)).unwrap();
            body["messages"].as_array().unwrap()[1..].to_vec()
        };
        // One message, and no image for this model.
        let said = sent(&context, &model);
        assert_eq!(said.len(), 1);
        let text = said[0]["content"].as_str().unwrap();
        assert!(text.starts_with("look\n\n[yach: the image a.png]\n\n[yach: you cannot"));
        assert!(text.ends_with("\n\nand?"), "{text}");
        model.images = true;
        let parts = sent(&context, &model)[0]["content"].clone();
        let kinds: Vec<_> = parts
            .as_array()
            .unwrap()
            .iter()
            .map(|p| &p["type"])
            .collect();
        assert_eq!(kinds, ["text", "text", "image_url", "text"]);

        context.add(&answer("I see", &[]), true);
        assert!(!context.has_new_images());
        // Only what no answer has followed.
        context.add(&image(100), true);
        context.add(&Entry::Unseen, true);
        assert!(!context.has_new_images() && context.image_bytes() > 1_300_000);
        assert!(
            sent(&context, &model)[2]
                .to_string()
                .contains("did not take this image")
        );
        context.add(&Entry::Cleared { keep: 1 }, true);
        assert_eq!(context.image_bytes(), 0);
        assert!(
            sent(&context, &model)[0]
                .to_string()
                .contains("to make room")
        );
        // The user's words are found in such a message too.
        let room = Room { window: 100_000 };
        assert_eq!(context.old_prompts(3, room), "");
    }

    /// H12
    #[test]
    fn instructions_and_tools_are_short() {
        let size = INSTRUCTIONS.len() + Tools::new(true, &[], &[]).declared().to_string().len();
        assert!(size / 4 <= 1500, "{} tokens", size / 4);
    }

    /// What a server wants back goes to that server, in its place, and to nobody else.
    #[test]
    fn data_of_a_server_goes_home() {
        let mut google = model();
        google.api = Api::Chat;
        let mut context = Context::new("system".into(), json!([]));
        context.add(&prompt("go"), true);
        let mut entry = answer("", &["a", "b"]);
        if let Entry::Answer { extra, .. } = &mut entry {
            let signature = json!({"google": {"thought_signature": "S"}});
            let items = vec![signature];
            *extra = Some(Extra {
                home: google.home(),
                items,
            });
        }
        context.add(&entry, true);
        let calls = |model: &Model| {
            let body: Value = serde_json::from_slice(&context.request(model)).unwrap();
            assert!(!body.to_string().contains("\"home\""), "{body}");
            body["messages"][2]["tool_calls"].clone()
        };
        let sent = calls(&google);
        assert_eq!(sent[0]["extra_content"]["google"]["thought_signature"], "S");
        assert!(sent[1].get("extra_content").is_none());
        let other = Model::new("o", "http://other/v1", "id", None).unwrap();
        assert!(calls(&other)[0].get("extra_content").is_none());
    }

    #[test]
    fn a_request_of_the_other_api() {
        let mut model = model();
        model.api = Api::Responses;
        model.images = true;
        model
            .request
            .insert("reasoning_effort".into(), "high".into());
        model
            .request
            .insert("reasoning".into(), json!({"summary": "auto"}));
        let function = json!({"name": "read", "description": "d", "parameters": {}});
        let tools = json!([{"type": "function", "function": function}]);
        let mut context = Context::new("system".into(), tools);
        context.add(&prompt("go"), true);
        context.add(&answer("first", &["a"]), true);
        context.add(&result("a"), true);
        let own = vec![
            json!({"type": "reasoning", "id": "r", "summary": [], "encrypted_content": "E"}),
            json!({"type": "reasoning", "id": "useless", "summary": []}),
            json!({"type": "message", "id": "m", "role": "assistant", "phase": "commentary",
                   "content": [{"type": "output_text", "text": "second"}]}),
            json!({"type": "function_call", "id": "f", "call_id": "its own", "name": "read",
                   "arguments": "{ }"}),
        ];
        let mut entry = answer("second", &["b"]);
        if let Entry::Answer { extra, .. } = &mut entry {
            *extra = Some(Extra {
                home: model.home(),
                items: own.clone(),
            });
        }
        context.add(&entry, true);
        context.add(&result("b"), true);
        let image = Image {
            name: "x.png".into(),
            mime: "image/png".into(),
            data: "AA==".into(),
        };
        context.add(&Entry::Image(image), true);
        let body =
            |model: &Model| -> Value { serde_json::from_slice(&context.request(model)).unwrap() };
        let sent = body(&model);
        assert_eq!(sent["instructions"], "system");
        assert_eq!(
            sent["reasoning"],
            json!({"effort": "high", "summary": "auto"})
        );
        assert_eq!(
            (&sent["store"], &sent["stream"]),
            (&json!(false), &json!(true))
        );
        assert_eq!(sent["include"], json!(["reasoning.encrypted_content"]));
        for name in ["messages", "stream_options", "reasoning_effort"] {
            assert!(sent.get(name).is_none(), "{name}");
        }
        let tool = json!({"type": "function", "name": "read", "description": "d",
                          "parameters": {}, "strict": false});
        assert_eq!(sent["tools"], json!([tool]));
        let mut call = own[3].clone();
        call["call_id"] = "b".into();
        let input = sent["input"].as_array().unwrap();
        assert_eq!(
            input[0],
            json!({"type": "message", "role": "user", "content": "go"})
        );
        assert_eq!(
            input[1],
            json!({"type": "message", "role": "assistant", "content": "first"})
        );
        assert_eq!(
            input[2],
            json!({"type": "function_call", "call_id": "a", "name": "read",
                                    "arguments": "{}"})
        );
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "a");
        assert_eq!(input[4..7], [own[0].clone(), own[2].clone(), call]);
        assert_eq!(input[7]["call_id"], "b");
        assert_eq!(
            input[8]["content"][1],
            json!({"type": "input_image", "image_url": "data:image/png;base64,AA=="})
        );
        assert_eq!(input.len(), 9);

        // Another server gets what everybody understands, and with "thoughts: false" none go back.
        let mut other = model.clone();
        other.target = Model::new("o", "http://other/v1", "x", None)
            .unwrap()
            .target;
        let sent = body(&other).to_string();
        assert!(
            !sent.contains("encrypted_content\":") && sent.contains("second"),
            "{sent}"
        );
        model.thoughts = false;
        let sent = body(&model).to_string();
        assert!(
            !sent.contains("encrypted_content") && sent.contains("commentary"),
            "{sent}"
        );
    }
}
