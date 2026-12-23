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
use super::tools;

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
    messages: Vec<Value>,
    /// Of all calls. A server may use one twice, and then no longer knows which is meant.
    ids: HashSet<String>,
    /// Calls without a result.
    open: Vec<String>,
}

impl Context {
    pub fn new(system: String) -> Self {
        Self {
            system,
            messages: Vec::new(),
            ids: HashSet::new(),
            open: Vec::new(),
        }
    }

    /// Add what comes next, while it happens or from the file of a session. Whatever that
    /// has, each call gets exactly one result, right after it: servers refuse a history
    /// where one is missing.
    pub fn add(&mut self, entry: &Entry, keep_thoughts: bool) {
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
                ..
            } => {
                self.close();
                let thoughts = field.as_ref().filter(|_| keep_thoughts).zip(Some(thoughts));
                self.answer(text, thoughts, calls);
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

    fn result(&mut self, id: &str, text: &str) {
        self.messages
            .push(json!({"role": "tool", "tool_call_id": id, "content": text}));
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
            last["content"] = format!("{before}\n\n{text}").into();
            return;
        }
        self.messages.push(json!({"role": "user", "content": text}));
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
        self.messages.push(message);
    }

    /// The body of a request.
    pub fn request(&self, model: &Model) -> Vec<u8> {
        let mut messages = vec![json!({"role": "system", "content": self.system})];
        messages.extend_from_slice(&self.messages);
        let mut body = json!({
            "model": model.id,
            "messages": messages,
            "tools": tools::declared(),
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
        body.to_string().into_bytes()
    }
}

/// The instructions for a project, and what the user should know about them.
pub fn instructions(cwd: &Path) -> (String, Vec<String>) {
    let mut out = INSTRUCTIONS.to_string();
    out.push_str(&format!(
        "\nThe project is in {}. The system is {}.\n",
        cwd.display(),
        std::env::consts::OS
    ));
    let (texts, warnings) = of_project(cwd);
    out.push_str(&texts);
    (out, warnings)
}

/// What the files with instructions of a project say, and what the user should know.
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
    (out, warnings)
}

/// From the root of the repository down to the directory: the last one counts most.
fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    let root = root.unwrap_or(cwd);
    let dirs = cwd.ancestors().take_while(|dir| dir.starts_with(root));
    let file = |dir: &Path| {
        let mut files = PROJECT_FILES.iter().map(|name| dir.join(name));
        files.find(|path| path.is_file())
    };
    let mut files: Vec<PathBuf> = dirs.filter_map(file).collect();
    files.reverse();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let mut context = Context::new("system".into());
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
        let mut context = Context::new(String::new());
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
            let mut context = Context::new(String::new());
            entries.iter().for_each(|entry| context.add(entry, true));
            let role = |m: &Value| m["role"].as_str().unwrap()[..1].to_uppercase();
            let found: String = context.messages.iter().map(role).collect();
            assert_eq!(found, roles, "{entries:?}");
            assert!(context.open().is_empty());
        }
    }

    #[test]
    fn ids_are_used_once() {
        let mut context = Context::new(String::new());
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
        let mut context = Context::new(String::new());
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
        let (text, _) = instructions(&dir);
        assert!(text.contains("deep") && !text.contains("top"), "{text}");
        fs::create_dir(p.place.cwd.join(".git")).unwrap();
        let (text, warnings) = instructions(&dir);
        let at = |part| text.find(part);
        assert!(at("top").unwrap() < at("deep").unwrap(), "{text}");
        assert!(at("hidden").is_none() && at("not ours").is_none() && warnings.is_empty());

        fs::write(dir.join("AGENTS.md"), "x".repeat(100_000)).unwrap();
        let (text, warnings) = instructions(&dir);
        assert!(text.len() < 70_000 && warnings.len() == 1);
    }

    /// H12
    #[test]
    fn instructions_and_tools_are_short() {
        let size = INSTRUCTIONS.len() + tools::declared().to_string().len();
        assert!(size / 4 <= 1500, "{} tokens", size / 4);
    }
}
