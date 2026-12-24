//! What the model gets to read.
//!
//! It only grows at its end. The server keeps what it has read before, and that is of use
//! only while the start stays the same, byte by byte.

use std::collections::HashSet;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::model::Model;
use super::session::{Call, Entry};
use super::skills;

const INSTRUCTIONS: &str = include_str!("prompt.md");

/// Files with instructions of a project. In a directory only the first one counts.
const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// The most of one of them.
const MAX_FILE: u64 = 64 * 1024;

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
        self.window - self.window / 16
    }

    /// What stays word for word.
    pub fn keep(self) -> u64 {
        (self.window / 4).min(20_000)
    }

    /// The most of one result, in bytes.
    pub fn result(self) -> usize {
        usize::try_from(self.window / 4).map_or(usize::MAX, |tokens| tokens * PER_TOKEN)
    }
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
            Entry::Project { .. } => {}
            Entry::Answer {
                text,
                thoughts,
                field,
                calls,
                used,
                ..
            } => {
                self.close();
                let thoughts = field.as_ref().filter(|_| keep_thoughts).zip(Some(thoughts));
                self.answer(text, thoughts, calls);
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

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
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
        self.push(json!({"role": "tool", "tool_call_id": id, "content": text}));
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

    /// Tokens of a part of it, in the proportion that the server has counted.
    fn share(&self, bytes: usize) -> u64 {
        let all = (self.fixed + self.bytes).max(1) as u64;
        self.size().saturating_mul(bytes as u64) / all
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

    /// How many messages stay when room is made, and whether anything goes then.
    pub fn keep(&self, room: Room) -> Option<usize> {
        let start = self.tail(room.keep());
        (start > 0).then(|| self.messages.len() - start)
    }

    /// How many messages keep their results when just enough of the old ones are left out,
    /// or `None` if that is not enough. The model may not have used the last ones yet.
    pub fn clear_some(&self, room: Room) -> Option<usize> {
        let most = room.limit() / 3 * 2;
        let (all, before) = (self.messages.len(), self.size());
        let mut freed = 0;
        for (at, message) in self
            .messages
            .iter()
            .enumerate()
            .take(self.tail(room.keep()))
        {
            if let Some(short) = cleared(message) {
                freed += size(message) - size(&short);
                if before.saturating_sub(self.share(freed)) <= most {
                    return Some(all - at - 1);
                }
            }
        }
        None
    }

    fn clear(&mut self, keep: usize) {
        let old = self.messages.len().saturating_sub(keep);
        let mut messages = std::mem::take(&mut self.messages);
        for message in messages.iter_mut().take(old) {
            if let Some(short) = cleared(message) {
                *message = short;
            }
        }
        let left = messages.iter().map(size).sum();
        self.counted = Some((self.share(self.fixed + left), left));
        (self.messages, self.bytes) = (messages, left);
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
            match message["content"].as_str() {
                Some(text) if message["role"] == "user" => self.user(text),
                _ => self.push(message),
            }
        }
        self.bytes = self.messages.iter().map(size).sum();
        let left = (self.fixed + self.bytes) as u64;
        self.counted = Some((before.saturating_mul(left) / all, self.bytes));
    }

    /// The request for a summary: everything, so that the server knows its start, or as much
    /// of the end as fits.
    pub fn ask_for_summary(&self, model: &Model, question: &str, room: Option<Room>) -> Value {
        let mut all = self.copy();
        if let Some(room) = room.filter(|room| self.size() > room.most()) {
            all.clear(0);
            let fixed = all.share(all.fixed + question.len());
            let start = all.tail(room.limit().saturating_sub(fixed));
            if start > 0 {
                let keep = all.messages.len() - start;
                all.replace("[yach: what was before this is left out.]", keep);
            }
        }
        all.user(question);
        all.body(model)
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

    /// What the user has asked and the last messages do not have, word for word. The last
    /// words count most.
    pub fn old_prompts(&self, keep: usize, room: Room) -> String {
        let start = self.messages.len().saturating_sub(keep);
        let tail = self.messages.get(start..).unwrap_or_default();
        let is_there = |prompt: &str| {
            let mut texts = tail.iter().filter(|m| m["role"] == "user");
            texts.any(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(prompt))
            })
        };
        let mut room = MAX_PROMPTS.min(room.result() / 4);
        let mut found = Vec::new();
        for prompt in self.prompts.iter().rev().filter(|text| !is_there(text)) {
            let end = prompt.floor_char_boundary(room);
            room -= end;
            let is_cut = end < prompt.len();
            let more = if is_cut { " [… cut off]" } else { "" };
            if end > 0 {
                found.push(format!("- {}{more}", prompt.get(..end).unwrap_or_default()));
            }
            if is_cut {
                break;
            }
        }
        found.reverse();
        found.join("\n")
    }

    fn user(&mut self, text: &str) {
        // Two in a row, after an error or a cancel: some models know only one after the
        // other, and refuse that.
        if let Some(last) = self
            .messages
            .last_mut()
            .filter(|last| last["role"] == "user")
        {
            let before = last["content"].as_str().unwrap_or_default();
            let old = size(last);
            last["content"] = format!("{before}\n\n{text}").into();
            self.bytes += size(last) - old;
            return;
        }
        self.push(json!({"role": "user", "content": text}));
    }

    /// An id for a call: the one of the server, or a new one if that is of no use.
    pub fn call_id(&mut self, id: &str) -> String {
        let mut number = self.ids.len();
        let mut new = id.to_string();
        while new.is_empty() || self.ids.contains(&new) {
            new = format!("call_{number}");
            number += 1;
        }
        self.ids.insert(new.clone());
        new
    }

    fn answer(&mut self, text: &str, thoughts: Option<(&String, &String)>, calls: &[Call]) {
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
        self.push(message);
    }

    /// The body of a request.
    pub fn request(&self, model: &Model) -> Vec<u8> {
        self.body(model).to_string().into_bytes()
    }

    fn body(&self, model: &Model) -> Value {
        let mut messages = vec![json!({"role": "system", "content": self.system})];
        messages.extend_from_slice(&self.messages);
        let mut body = json!({
            "model": model.id,
            "messages": messages,
            "tools": self.tools,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if let Some(body) = body.as_object_mut() {
            for (name, value) in &model.request {
                if value.is_null() {
                    body.remove(name);
                } else {
                    body.insert(name.clone(), value.clone());
                }
            }
        }
        body
    }
}

fn size(message: &Value) -> usize {
    message.to_string().len()
}

fn tokens(bytes: usize) -> u64 {
    (bytes / PER_TOKEN) as u64
}

/// The message without its long result. The same each time, also when a session is loaded.
fn cleared(message: &Value) -> Option<Value> {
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
pub fn instructions(cwd: &Path, skills: &[PathBuf]) -> (String, Vec<String>) {
    let mut out = INSTRUCTIONS.to_string();
    out.push_str(&format!(
        "\nThe project is in {}. The system is {}.\n",
        cwd.display(),
        std::env::consts::OS
    ));
    let (texts, mut warnings) = of_project(cwd);
    out.push_str(&texts);
    let (list, more) = skills::list(skills);
    out.push_str(&list);
    warnings.extend(more);
    (out, warnings)
}

/// What the files with instructions of a project say, its skills, and what the user should know.
pub fn of_project(cwd: &Path) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut warnings = Vec::new();
    for path in project_files(cwd) {
        let mut text = Vec::new();
        let read = fs::File::open(&path).and_then(|file| {
            // One more, to see that there is more.
            file.take(MAX_FILE + 1).read_to_end(&mut text)
        });
        if let Err(err) = read {
            warnings.push(format!("cannot read {}: {err}", path.display()));
            continue;
        }
        if text.len() as u64 > MAX_FILE {
            text.truncate(MAX_FILE as usize);
            warnings.push(format!(
                "{} is long, the model gets only its first {} KiB",
                path.display(),
                MAX_FILE >> 10
            ));
        }
        out.push_str(&format!(
            "\nInstructions of the project, from {}:\n\n{}\n",
            path.display(),
            String::from_utf8_lossy(&text).trim()
        ));
    }
    let dirs: Vec<_> = project_dirs(cwd).map(|dir| dir.join(skills::DIR)).collect();
    let (list, more) = skills::list(&dirs);
    out.push_str(&list);
    warnings.extend(more);
    (out, warnings)
}

/// The directory, and those above it up to the root of the repository.
fn project_dirs(cwd: &Path) -> impl Iterator<Item = &Path> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    let root = root.unwrap_or(cwd);
    cwd.ancestors().take_while(move |dir| dir.starts_with(root))
}

/// From the root of the repository down to the directory: the last one counts most.
fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let file = |dir: &Path| {
        let mut files = PROJECT_FILES.iter().map(|name| dir.join(name));
        files.find(|path| path.is_file())
    };
    let mut files: Vec<PathBuf> = project_dirs(cwd).filter_map(file).collect();
    files.reverse();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::Tools;
    use crate::backend::harness::tools::tests::Project;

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
        fs::write(p.base.join("AGENTS.md"), "not ours").unwrap();
        fs::write(p.place.cwd.join("CLAUDE.md"), "top").unwrap();
        fs::write(dir.join("CLAUDE.md"), "hidden").unwrap();
        fs::write(dir.join("AGENTS.md"), "deep").unwrap();
        // Without a repository only the directory itself.
        let (text, _) = instructions(&dir, &[]);
        assert!(text.contains("deep") && !text.contains("top"), "{text}");
        fs::create_dir(p.place.cwd.join(".git")).unwrap();
        let (text, _) = instructions(&dir, &[]);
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
        let (text, _) = instructions(&dir, &[p.base.join("home")]);
        let at_skill = |part| text.find(part).unwrap();
        assert!(
            at_skill("what theirs does") < at_skill("what mine does"),
            "{text}"
        );
        let (text, warnings) = instructions(&dir, &[]);
        let at = |part| text.find(part);
        assert!(
            at("what mine").is_none()
                && at("hidden").is_none()
                && at("not ours").is_none()
                && warnings.is_empty()
        );

        fs::write(dir.join("AGENTS.md"), "x".repeat(100_000)).unwrap();
        let (text, warnings) = instructions(&dir, &[]);
        assert!(text.len() < 70_000 && warnings.len() == 1);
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
                if let (Some(keep), 0) = (context.keep(room), random(5)) {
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
        // The last one is still there. Of the long one there is a part, and nothing before.
        let said = context.old_prompts(2, room);
        assert!(
            said.starts_with("- \u{e4}") && said.ends_with("[… cut off]\n- third"),
            "{said}"
        );
        assert!(said.len() < MAX_PROMPTS + 100);
    }

    /// H12
    #[test]
    fn instructions_and_tools_are_short() {
        let size = INSTRUCTIONS.len() + Tools::new(true, &[]).declared().to_string().len();
        assert!(size / 4 <= 1500, "{} tokens", size / 4);
    }
}
