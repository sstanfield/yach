//! From the model to ACP version 1 JSON: the other way of `backend/acp/decode.rs`.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::prompt::fenced;
use crate::model::{
    AgentCommand, Diff, Location, PermissionAsk, PermissionKind, PermissionOption, PlanEntry,
    PlanState, SessionOption, SessionSummary, StopReason, ToolContent, ToolId, ToolKind, ToolPatch,
    ToolStatus, Usage,
};

/// The field that names the kind of an update.
const KIND: &str = "sessionUpdate";

/// How often the output of a running tool is sent. Each time it is all of it.
pub const LIVE: Duration = Duration::from_millis(250);

/// The most of the output of a tool while it runs, its end.
const MAX_LIVE: usize = 16 * 1024;

/// A piece of a message. `kind` is `user_message`, `agent_message` or `agent_thought`.
pub fn chunk(kind: &str, message: Option<&str>, text: &str) -> Value {
    let mut update = json!({KIND: format!("{kind}_chunk"),
                            "content": {"type": "text", "text": text}});
    if let Some(message) = message {
        // The harness has one id for an answer with its thoughts.
        update["messageId"] = json!(format!("{message}-{kind}"));
    }
    update
}

pub fn plan(entries: &[PlanEntry]) -> Value {
    let entry = |entry: &PlanEntry| {
        let status = match entry.state {
            PlanState::Pending => "pending",
            PlanState::Running => "in_progress",
            PlanState::Completed => "completed",
        };
        json!({"content": entry.text, "priority": "medium", "status": status})
    };
    json!({KIND: "plan", "entries": entries.iter().map(entry).collect::<Vec<_>>()})
}

pub fn commands(commands: &[AgentCommand]) -> Value {
    let command = |command: &AgentCommand| {
        let mut value = json!({"name": command.name, "description": command.description});
        if let Some(hint) = &command.hint {
            value["input"] = json!({"hint": hint});
        }
        value
    };
    let commands: Vec<_> = commands.iter().map(command).collect();
    json!({KIND: "available_commands_update", "availableCommands": commands})
}

/// `None` if a number is missing: both have to be there.
pub fn usage(usage: &Usage) -> Option<Value> {
    let mut value = json!({KIND: "usage_update", "used": usage.used?, "size": usage.size?});
    if let Some(cost) = &usage.cost {
        value["cost"] = json!({"amount": cost.amount, "currency": cost.currency});
    }
    Some(value)
}

pub fn title(title: Option<&str>) -> Value {
    json!({KIND: "session_info_update", "title": title})
}

/// The longest title of a notice. What is longer is its description.
const NOTICE: usize = 100;

/// Something that the user should know and that is no part of the conversation.
pub fn notice(text: &str) -> Value {
    let mut value = json!({KIND: "notice", "severity": "warning", "title": text});
    if text.chars().count() > NOTICE || text.contains('\n') {
        value["title"] = json!("yach has a note");
        value["description"] = json!(text);
    }
    value
}

/// The same for a client that has no notices.
pub fn warning(text: &str, number: u64) -> Value {
    let text = text.replace('\n', "\n> ");
    let id = format!("w{number}");
    chunk(
        "agent_message",
        Some(&id),
        &format!("\n\n> yach: {text}\n\n"),
    )
}

pub fn options(options: &[SessionOption]) -> Value {
    let option = |option: &SessionOption| {
        let choice = |choice: &crate::model::Choice| {
            let mut value = json!({"value": choice.value, "name": choice.name});
            if let Some(description) = &choice.description {
                value["description"] = json!(description);
            }
            value
        };
        let choices: Vec<_> = option.choices.iter().map(choice).collect();
        let mut value = json!({"id": option.id, "name": option.name, "type": "select",
                               "currentValue": option.current, "options": choices});
        if let Some(category) = &option.category {
            let known = ["mode", "model", "model_config", "speed", "thought_level"];
            // Other names without the _ belong to the protocol.
            value["category"] = match known.contains(&category.as_str()) {
                true => json!(category),
                false => json!(format!("_{category}")),
            };
        }
        value
    };
    options.iter().map(option).collect()
}

pub fn options_update(all: &[SessionOption]) -> Value {
    json!({KIND: "config_option_update", "configOptions": options(all)})
}

/// The option with the modes, for the older way to show them.
pub fn mode_of(options: &[SessionOption]) -> Option<&SessionOption> {
    let is_mode = |option: &&SessionOption| option.category.as_deref() == Some("mode");
    options.iter().find(is_mode)
}

pub fn modes(option: &SessionOption) -> Value {
    let mode = |choice: &crate::model::Choice| json!({"id": choice.value, "name": choice.name, "description": choice.description});
    let modes: Vec<_> = option.choices.iter().map(mode).collect();
    json!({"currentModeId": option.current, "availableModes": modes})
}

pub fn mode_update(mode: &str) -> Value {
    json!({KIND: "current_mode_update", "currentModeId": mode})
}

pub fn session(session: &SessionSummary) -> Value {
    let mut value = json!({"sessionId": session.id.0, "cwd": session.cwd});
    if let Some(title) = &session.title {
        value["title"] = json!(title);
    }
    if let Some(updated) = &session.updated {
        value["updatedAt"] = json!(updated);
    }
    value
}

/// The error is for a turn that did not end as it should.
pub fn stop_reason(reason: StopReason) -> Result<&'static str, String> {
    Ok(match reason {
        StopReason::Done => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::MaxRequests => "max_turn_requests",
        StopReason::Refused => "refusal",
        StopReason::Cancelled => "cancelled",
        StopReason::Other(why) | StopReason::Error(why) => return Err(why),
    })
}

/// The options of a permission request. Those of a question go the same way when the client
/// has nothing better.
pub fn permission_options(ask: &PermissionAsk) -> Vec<Value> {
    // A choice that says nothing about itself is a no if another one is the yes.
    let has_yes = ask.options.iter().any(|option| {
        matches!(
            option.kind,
            PermissionKind::AllowOnce | PermissionKind::AllowAlways
        )
    });
    let option = |option: &PermissionOption| {
        let kind = match option.kind {
            PermissionKind::AllowOnce => "allow_once",
            PermissionKind::AllowAlways => "allow_always",
            PermissionKind::RejectOnce => "reject_once",
            PermissionKind::RejectAlways => "reject_always",
            PermissionKind::Unknown if has_yes => "reject_once",
            PermissionKind::Unknown => "allow_once",
        };
        json!({"optionId": option.id, "name": option.name, "kind": kind})
    };
    ask.options.iter().map(option).collect()
}

/// The fields of the form for a question.
pub const CHOICE: &str = "choice";
pub const WORDS: &str = "words";

/// What the client asks the user, for a question of the model.
pub fn form(options: &[PermissionOption]) -> Value {
    let mut fields = Map::new();
    if !options.is_empty() {
        let choice = |option: &PermissionOption| json!({"const": option.id, "title": option.name});
        let choices: Vec<_> = options.iter().map(choice).collect();
        fields.insert(
            CHOICE.into(),
            json!({"type": "string", "title": "Choose one", "oneOf": choices}),
        );
    }
    let title = match options.is_empty() {
        true => "Your answer",
        false => "Or answer in your own words",
    };
    fields.insert(WORDS.into(), json!({"type": "string", "title": title}));
    json!({"type": "object", "properties": fields})
}

/// A tool call as the client knows it. An update has all of the content each time, so
/// this has to be kept.
#[derive(Debug, Default)]
pub struct Shown {
    kind: Option<ToolKind>,
    status: Option<ToolStatus>,
    content: Vec<ToolContent>,
    edits: Vec<Diff>,
    live: String,
    /// When the output was sent, and whether there is more by now.
    sent: Option<Instant>,
    has_more: bool,
    /// The tool that it belongs to, if it is a call of a helper.
    pub parent: Option<ToolId>,
}

impl Shown {
    pub fn has_ended(&self) -> bool {
        matches!(
            self.status,
            Some(ToolStatus::Completed | ToolStatus::Failed)
        )
    }

    /// Whether [`Shown::live`] has something to send now.
    pub fn is_due(&self) -> bool {
        self.has_more && self.sent.is_none_or(|sent| sent.elapsed() >= LIVE)
    }

    pub fn has_more(&self) -> bool {
        self.has_more
    }

    /// Take a change in. The rest is what to send: nothing if it is only output, that is up
    /// to [`Shown::live`].
    pub fn update(&mut self, id: &ToolId, patch: ToolPatch, is_new: bool, cwd: &Path) -> Value {
        let mut update = json!({"toolCallId": id.0});
        let mut has_news = false;
        let mut set = |key: &str, value: Value| {
            update[key] = value;
            has_news = true;
        };
        // Without a title it is not known what it is about: then it only adds to something.
        let is_call = is_new && patch.title.is_some();
        if let Some(title) = patch.title {
            set("title", json!(title));
        }
        if let Some(kind) = patch.kind {
            self.kind = Some(kind);
            set("kind", json!(tool_kind(kind)));
        }
        if let Some(status) = patch.status {
            self.status = Some(status);
            set("status", json!(tool_status(status)));
        }
        if let Some(locations) = patch.locations {
            set("locations", places(&locations, cwd));
        }
        if let Some(input) = patch.input {
            let input = input.into_iter().map(|(key, text)| (key, json!(text)));
            set("rawInput", Value::Object(input.collect()));
        }
        let mut has_content = patch.edits.is_some() || patch.content.is_some();
        if let Some(edits) = patch.edits {
            self.edits = edits;
        }
        if let Some(content) = patch.content {
            self.content = content;
            self.live.clear();
            self.has_more = false;
        }
        if let Some(live) = patch.live_output {
            self.live.push_str(&live);
            let too_many = self.live.len().saturating_sub(MAX_LIVE);
            // Only now and then, and at the start of a line if there is one.
            if too_many > MAX_LIVE / 4 {
                let at = self.live.ceil_char_boundary(too_many);
                let line = self.live.get(at..).and_then(|rest| rest.find('\n'));
                self.live.drain(..line.map_or(at, |line| at + line + 1));
            }
            self.has_more = true;
        }
        // The last output is not lost if there is no result.
        has_content |= self.has_ended() && self.has_more;
        if has_content {
            self.has_more = false;
            set("content", self.content(cwd));
        }
        if !has_news {
            return Value::Null;
        }
        let kind = if is_call {
            "tool_call"
        } else {
            "tool_call_update"
        };
        update[KIND] = json!(kind);
        update
    }

    /// The output until now.
    pub fn live(&mut self, id: &ToolId, cwd: &Path) -> Value {
        self.has_more = false;
        self.sent = Some(Instant::now());
        json!({KIND: "tool_call_update", "toolCallId": id.0, "content": self.content(cwd)})
    }

    fn content(&self, cwd: &Path) -> Value {
        let is_edit = !self.edits.is_empty();
        let mut content: Vec<_> = self.edits.iter().map(|edit| diff(edit, cwd)).collect();
        for part in &self.content {
            match part {
                ToolContent::Diff(edit) => content.push(diff(edit, cwd)),
                // That the edit was made is what the diff says.
                ToolContent::Text(_) if is_edit && self.status == Some(ToolStatus::Completed) => {}
                ToolContent::Text(text) => content.extend(self.text(text)),
            }
        }
        content.extend(self.text(&self.live));
        content.into()
    }

    fn text(&self, text: &str) -> Option<Value> {
        if text.trim().is_empty() {
            return None;
        }
        let text = match self.kind {
            // It writes Markdown.
            Some(ToolKind::Agent | ToolKind::Think) => text.to_string(),
            _ => fenced(text),
        };
        Some(json!({"type": "content", "content": {"type": "text", "text": text}}))
    }
}

fn tool_kind(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think | ToolKind::Agent => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "switch_mode",
        ToolKind::Other => "other",
    }
}

fn tool_status(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "pending",
        ToolStatus::Running => "in_progress",
        ToolStatus::Completed => "completed",
        ToolStatus::Failed => "failed",
    }
}

/// Requirement E7.
fn absolute(path: &str, cwd: &Path) -> String {
    match path {
        "." => cwd.display().to_string(),
        path => cwd.join(path).display().to_string(),
    }
}

fn places(locations: &[Location], cwd: &Path) -> Value {
    let place = |location: &Location| {
        let mut value = json!({"path": absolute(&location.path, cwd)});
        if let Some(line) = location.line {
            value["line"] = json!(line);
        }
        value
    };
    locations.iter().map(place).collect()
}

fn diff(diff: &Diff, cwd: &Path) -> Value {
    json!({"type": "diff", "path": absolute(&diff.path, cwd), "oldText": diff.old,
           "newText": diff.new})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(live: &str) -> ToolPatch {
        ToolPatch {
            live_output: Some(live.into()),
            ..ToolPatch::default()
        }
    }

    fn texts(update: &Value) -> Vec<&str> {
        let content = update["content"].as_array().unwrap().iter();
        let text = |part: &Value| part["content"]["text"].is_string();
        content
            .filter(|part| text(part))
            .map(|part| part["content"]["text"].as_str().unwrap())
            .collect()
    }

    /// Requirement E7.
    #[test]
    fn an_edit() {
        let (id, cwd) = (ToolId("t1".into()), Path::new("/p"));
        let mut shown = Shown::default();
        let call = ToolPatch {
            title: Some("a.rs".into()),
            kind: Some(ToolKind::Edit),
            status: Some(ToolStatus::Pending),
            locations: Some(vec![
                Location {
                    path: "a.rs".into(),
                    line: Some(3),
                },
                Location {
                    path: "/x/b".into(),
                    line: None,
                },
                Location {
                    path: ".".into(),
                    line: None,
                },
            ]),
            input: Some(vec![("a".into(), "b".into())]),
            edits: Some(vec![Diff {
                path: "a.rs".into(),
                old: None,
                new: "x\n".into(),
                is_part: false,
            }]),
            ..ToolPatch::default()
        };
        let diff = json!({"type": "diff", "path": "/p/a.rs", "oldText": null, "newText": "x\n"});
        assert_eq!(
            shown.update(&id, call, true, cwd),
            json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "a.rs",
                   "kind": "edit", "status": "pending", "rawInput": {"a": "b"},
                   "locations": [{"path": "/p/a.rs", "line": 3}, {"path": "/x/b"}, {"path": "/p"}],
                   "content": [diff]})
        );
        // The diff stays, and a result says something only if it did not work.
        let mut end = |status| {
            let end = ToolPatch {
                status: Some(status),
                content: Some(vec![ToolContent::Text("done".into())]),
                ..ToolPatch::default()
            };
            shown.update(&id, end, false, cwd)["content"].clone()
        };
        assert_eq!(end(ToolStatus::Completed), json!([diff]));
        let failed = end(ToolStatus::Failed);
        assert_eq!(failed.as_array().unwrap().len(), 2);
        assert_eq!(failed[0], diff);
    }

    #[test]
    fn output() {
        let (id, cwd) = (ToolId("t1".into()), Path::new("/p"));
        let mut shown = Shown::default();
        assert_eq!(shown.update(&id, patch("a\n"), true, cwd), Value::Null);
        assert!(shown.is_due());
        assert_eq!(texts(&shown.live(&id, cwd)), ["```\na\n```"]);
        shown.update(&id, patch("b"), false, cwd);
        assert!(shown.has_more() && !shown.is_due(), "too soon");
        assert_eq!(texts(&shown.live(&id, cwd)), ["```\na\nb\n```"]);

        // Only its end, and whole characters.
        for _ in 0..MAX_LIVE {
            shown.update(&id, patch("ä\n"), false, cwd);
        }
        assert!(shown.live.len() <= MAX_LIVE / 4 * 5);
        assert!(shown.live.starts_with('ä'));
        for _ in 0..MAX_LIVE {
            shown.update(&id, patch("ä"), false, cwd);
        }
        assert!(shown.live.len() <= MAX_LIVE / 4 * 5);

        // It ends without a result.
        let end = ToolPatch {
            status: Some(ToolStatus::Failed),
            ..ToolPatch::default()
        };
        assert_eq!(texts(&shown.update(&id, end, false, cwd)).len(), 1);
        assert!(!shown.has_more());
    }

    #[test]
    fn a_no_is_a_no() {
        let ask = |kinds: &[PermissionKind]| {
            let option = |kind: &PermissionKind| PermissionOption {
                id: String::new(),
                name: String::new(),
                kind: *kind,
            };
            let ask = PermissionAsk {
                tool: ToolId(String::new()),
                details: ToolPatch::default(),
                options: kinds.iter().map(option).collect(),
                question: None,
                from: None,
            };
            let options = permission_options(&ask).into_iter();
            options
                .map(|option| option["kind"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        use PermissionKind::{AllowOnce, Unknown};
        assert_eq!(ask(&[AllowOnce, Unknown]), ["allow_once", "reject_once"]);
        assert_eq!(ask(&[Unknown, Unknown]), ["allow_once", "allow_once"]);
    }
}
