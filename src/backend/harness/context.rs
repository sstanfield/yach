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
use super::model::chat::Reply;
use super::tools;

const INSTRUCTIONS: &str = include_str!("prompt.md");

/// Files with instructions of a project. In a directory only the first one counts.
const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// The most of one of them.
const MAX_FILE: u64 = 64 * 1024;

/// A call as it goes back to the model, with its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub id: String,
    pub name: String,
    /// JSON that is valid: servers read it again.
    pub arguments: String,
    pub result: String,
}

pub struct Context {
    system: String,
    messages: Vec<Value>,
    /// Of all calls. A server may use one twice, and then no longer knows which is meant.
    ids: HashSet<String>,
}

impl Context {
    pub fn new(system: String) -> Self {
        Self {
            system,
            messages: Vec::new(),
            ids: HashSet::new(),
        }
    }

    pub fn user(&mut self, text: &str) {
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
        let id = if id.is_empty() || self.ids.contains(id) {
            format!("call_{}", self.ids.len())
        } else {
            id.to_string()
        };
        self.ids.insert(id.clone());
        id
    }

    /// Add an answer. All its calls have a result, there is no other way to add them:
    /// servers refuse a history where one is missing.
    pub fn answer(&mut self, reply: &Reply, calls: &[Answered], keep_thoughts: bool) {
        if reply.text.is_empty() && calls.is_empty() {
            return;
        }
        let content = match reply.text.as_str() {
            "" => Value::Null,
            text => text.into(),
        };
        let mut message = json!({"role": "assistant", "content": content});
        if let (Some(field), true) = (reply.thoughts_field, keep_thoughts)
            && !reply.thoughts.is_empty()
        {
            message[field] = reply.thoughts.as_str().into();
        }
        if !calls.is_empty() {
            let list = calls.iter().map(|call| {
                json!({"id": call.id, "type": "function",
                       "function": {"name": call.name, "arguments": call.arguments}})
            });
            message["tool_calls"] = list.collect();
        }
        self.messages.push(message);
        for call in calls {
            self.messages
                .push(json!({"role": "tool", "tool_call_id": call.id, "content": call.result}));
        }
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

    fn reply(text: &str) -> Reply {
        Reply {
            text: text.into(),
            thoughts: "hm".into(),
            thoughts_field: Some("reasoning"),
            ..Reply::default()
        }
    }

    #[test]
    fn requests_only_grow() {
        let mut context = Context::new("system".into());
        let mut model = model();
        context.user("hello");
        let messages = |context: &Context, model: &Model| {
            let body: Value = serde_json::from_slice(&context.request(model)).unwrap();
            body["messages"].to_string()
        };
        let mut before = messages(&context, &model);
        assert_eq!(
            before,
            r#"[{"content":"system","role":"system"},{"content":"hello","role":"user"}]"#
        );
        let call = Answered {
            id: context.call_id("a"),
            name: "read".into(),
            arguments: "{}".into(),
            result: "x".into(),
        };
        for step in 0..3 {
            match step {
                0 => context.answer(&reply(""), std::slice::from_ref(&call), true),
                1 => context.answer(&reply("done"), &[], true),
                _ => context.user("more"),
            }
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
        context.user("a");
        context.user("b");
        assert_eq!(
            context.messages,
            [json!({"role": "user", "content": "a\n\nb"})]
        );
    }

    #[test]
    fn ids_are_used_once() {
        let mut context = Context::new(String::new());
        let ids: Vec<_> = ["a", "a", "", "call_1", "b"]
            .map(|id| context.call_id(id))
            .into();
        assert_eq!(ids[0], "a");
        assert_eq!(ids[4], "b");
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 5, "{ids:?}");
    }

    #[test]
    fn nothing_and_no_thoughts() {
        let mut context = Context::new(String::new());
        context.answer(&reply(""), &[], true);
        assert!(context.messages.is_empty());
        context.answer(&reply("a"), &[], false);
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
