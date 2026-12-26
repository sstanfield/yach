//! From ACP version 1 JSON to the model. Everything is optional and may have any
//! type: what does not fit is left out.

use std::path::PathBuf;

use serde_json::Value;

use crate::model::{
    AgentCommand, AgentEvent, AgentInfo, Choice, Cost, Diff, Features, Location, MessageId,
    PermissionAsk, PermissionKind, PermissionOption, PlanEntry, PlanState, Role, SessionId,
    SessionOption, SessionSummary, StopReason, Tokens, ToolContent, ToolId, ToolKind, ToolPatch,
    ToolStatus, Usage,
};

/// What a `session/update` means.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Event(AgentEvent),
    /// The session has another mode now.
    Mode(String),
    /// Nothing for the user.
    Nothing,
    /// Not known or not usable, for the log.
    Unknown(String),
}

/// A string from the agent for a log line: short and escaped.
pub fn quoted(text: &str) -> String {
    let short: String = text.chars().take(60).collect();
    format!("{short:?}")
}

fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn number(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// The elements of an array, none if it is something else.
fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    optional_list(value, key).unwrap_or_default()
}

fn optional_list<'a>(value: &'a Value, key: &str) -> Option<&'a [Value]> {
    value.get(key).and_then(Value::as_array).map(Vec::as_slice)
}

pub fn session_id(value: &Value) -> Option<SessionId> {
    string(value, "sessionId").map(SessionId)
}

pub fn agent_info(result: &Value) -> AgentInfo {
    let info = result.get("agentInfo").unwrap_or(&Value::Null);
    AgentInfo {
        name: string(info, "title")
            .or_else(|| string(info, "name"))
            .unwrap_or_else(|| "agent".into()),
        version: string(info, "version"),
    }
}

pub fn features(result: &Value) -> Features {
    let capabilities = result.get("agentCapabilities").unwrap_or(&Value::Null);
    let can = |what| {
        let found = capabilities
            .get("sessionCapabilities")
            .and_then(|all| all.get(what));
        found.is_some_and(Value::is_object)
    };
    Features {
        load_session: capabilities.get("loadSession") == Some(&Value::Bool(true)),
        list_sessions: can("list"),
        delete_sessions: can("delete"),
        steer: steering(result).is_some(),
        stop_helper: false,
        // ACP has nothing for it.
        side: false,
        run: false,
        all_tokens: false,
    }
}

/// How an agent takes a prompt while it works. ACP v1 has nothing for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steering {
    /// `_session/steering`, as opencode 2.5 has it. The answer says whether the prompt
    /// was taken in.
    Announced,
    /// The way of goose 1.64: it needs the id of the run, and later says that the
    /// prompt was taken in.
    Goose,
}

/// From the answer to `initialize`.
pub fn steering(result: &Value) -> Option<Steering> {
    if result.pointer("/_meta/steering/supported") == Some(&Value::Bool(true)) {
        return Some(Steering::Announced);
    }
    let goose = result.pointer("/agentCapabilities/_meta/goose");
    goose.map(|_| Steering::Goose)
}

/// The run of goose that an update is about, `Some(None)` when it ended.
pub fn run(update: &Value) -> Option<Option<String>> {
    let run = update.pointer("/_meta/goose/activeRunId")?;
    Some(run.as_str().map(str::to_string))
}

/// The id of the message that this piece of a prompt belongs to.
pub fn prompt_message(update: &Value) -> Option<String> {
    let is_prompt = update.get("sessionUpdate")?.as_str()? == "user_message_chunk";
    is_prompt.then(|| string(update, "messageId")).flatten()
}

/// How to sign in, in the agent's own words.
pub fn sign_in_help(result: &Value) -> String {
    let methods = list(result, "authMethods");
    let texts = methods
        .iter()
        .filter_map(|m| string(m, "description").or_else(|| string(m, "name")));
    texts.collect::<Vec<_>>().join(", or ")
}

pub fn sessions(result: &Value) -> Vec<SessionSummary> {
    let summary = |s: &Value| {
        Some(SessionSummary {
            id: session_id(s)?,
            cwd: PathBuf::from(string(s, "cwd").unwrap_or_default()),
            title: string(s, "title"),
            updated: string(s, "updatedAt"),
            size: None,
        })
    };
    list(result, "sessions")
        .iter()
        .filter_map(summary)
        .collect()
}

pub fn stop_reason(result: &Value) -> StopReason {
    match result.get("stopReason").and_then(Value::as_str) {
        Some("end_turn") => StopReason::Done,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("max_turn_requests") => StopReason::MaxRequests,
        Some("refusal") => StopReason::Refused,
        Some("cancelled") => StopReason::Cancelled,
        Some(other) => StopReason::Other(other.to_string()),
        None => StopReason::Other("no reason given".into()),
    }
}

/// The tokens of a turn, in the answer to its prompt.
pub fn tokens(result: &Value) -> Option<Tokens> {
    let usage = result.get("usage")?;
    let get = |key| number(usage, key).unwrap_or(0);
    let (output, thoughts) = (get("outputTokens"), get("thoughtTokens"));
    let read = [
        get("inputTokens"),
        get("cachedReadTokens"),
        get("cachedWriteTokens"),
    ];
    let read = read.into_iter().fold(0, u64::saturating_add);
    let all = read.saturating_add(output).saturating_add(thoughts);
    let total = number(usage, "totalTokens").unwrap_or(all);
    // Some count the thoughts as output too. Then the sum is too large.
    let written = if all <= total {
        output.saturating_add(thoughts)
    } else {
        output
    };
    (total > 0).then_some(Tokens { total, written })
}

/// The `configOptions` of a session, `None` if there are none.
pub fn options(value: &Value) -> Option<Vec<SessionOption>> {
    let option = |o: &Value| {
        // Others are only sent to clients that ask for them.
        if o.get("type").and_then(Value::as_str) != Some("select") {
            return None;
        }
        let id = string(o, "id")?;
        let choices = list(o, "options").iter().flat_map(|c| {
            // A group of choices or a choice.
            optional_list(c, "options").unwrap_or(std::slice::from_ref(c))
        });
        Some(SessionOption {
            name: string(o, "name").unwrap_or_else(|| id.clone()),
            id,
            category: string(o, "category"),
            current: string(o, "currentValue")?,
            choices: choices.filter_map(|c| choice(c, "value")).collect(),
        })
    };
    let options = optional_list(value, "configOptions")?;
    Some(options.iter().filter_map(option).collect())
}

fn choice(value: &Value, id: &str) -> Option<Choice> {
    let id = string(value, id)?;
    Some(Choice {
        name: string(value, "name").unwrap_or_else(|| id.clone()),
        value: id,
        description: string(value, "description"),
    })
}

/// The older `modes` of a session as an option.
pub fn modes(value: &Value) -> Option<SessionOption> {
    let modes = value.get("modes")?;
    Some(SessionOption {
        id: "mode".into(),
        name: "Mode".into(),
        category: Some("mode".into()),
        current: string(modes, "currentModeId")?,
        choices: list(modes, "availableModes")
            .iter()
            .filter_map(|m| choice(m, "id"))
            .collect(),
    })
}

/// A content block as text.
fn block(value: &Value) -> String {
    let named = |what: &str, key: &str| match string(value, key) {
        Some(name) => format!("[{what}: {name}]"),
        None => format!("[{what}]"),
    };
    match value.get("type").and_then(Value::as_str) {
        Some("text") => string(value, "text").unwrap_or_default(),
        Some("image") => named("image", "mimeType"),
        Some("audio") => named("audio", "mimeType"),
        Some("resource_link") => named("link", "uri"),
        Some("resource") => {
            let resource = value.get("resource").unwrap_or(&Value::Null);
            string(resource, "text").unwrap_or_else(|| {
                let uri = string(resource, "uri").unwrap_or_default();
                format!("[resource: {uri}]")
            })
        }
        Some(other) => format!("[{other}]"),
        None => String::new(),
    }
}

fn tool_content(value: &Value) -> ToolContent {
    match value.get("type").and_then(Value::as_str) {
        Some("content") => ToolContent::Text(block(value.get("content").unwrap_or(&Value::Null))),
        Some("diff") => ToolContent::Diff(Diff {
            path: string(value, "path").unwrap_or_default(),
            old: string(value, "oldText"),
            new: string(value, "newText").unwrap_or_default(),
            is_part: false,
        }),
        Some(other) => ToolContent::Text(format!("[{other}]")),
        None => ToolContent::Text(String::new()),
    }
}

fn tool_kind(kind: &str) -> ToolKind {
    match kind {
        "read" => ToolKind::Read,
        "edit" => ToolKind::Edit,
        "delete" => ToolKind::Delete,
        "move" => ToolKind::Move,
        "search" => ToolKind::Search,
        "execute" => ToolKind::Execute,
        "think" => ToolKind::Think,
        "fetch" => ToolKind::Fetch,
        "switch_mode" => ToolKind::SwitchMode,
        _ => ToolKind::Other,
    }
}

fn tool_status(status: &str) -> Option<ToolStatus> {
    match status {
        "pending" => Some(ToolStatus::Pending),
        "in_progress" => Some(ToolStatus::Running),
        "completed" => Some(ToolStatus::Completed),
        "failed" => Some(ToolStatus::Failed),
        _ => None,
    }
}

/// The arguments of a tool, each as text.
fn tool_input(value: &Value) -> Option<Vec<(String, String)>> {
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    match value.get("rawInput")? {
        Value::Null => None,
        Value::Object(fields) => Some(fields.iter().map(|(k, v)| (k.clone(), text(v))).collect()),
        other => Some(vec![("input".into(), text(other))]),
    }
}

/// goose sends an edit as arguments: a file, and a text in it before and after.
/// These are all, so nothing is left out when they are shown as a change.
fn edit_of(input: &[(String, String)]) -> Option<Diff> {
    let get = |name: &str| input.iter().find(|(n, _)| n == name).map(|(_, v)| v);
    let (path, before, after) = (get("path")?, get("before")?, get("after")?);
    (input.len() == 3).then(|| Diff {
        path: path.clone(),
        old: Some(before.clone()),
        new: after.clone(),
        is_part: true,
    })
}

/// goose sends the output of a running tool like this.
fn live_output(value: &Value) -> Option<String> {
    let notification = value.pointer("/_meta/toolNotification")?;
    if notification.get("type").and_then(Value::as_str) != Some("live_output") {
        return None;
    }
    let chunks = list(notification.get("params")?, "chunks");
    Some(chunks.iter().filter_map(|c| string(c, "output")).collect())
}

/// goose sends no kind, but the names of its own tools.
fn goose_kind(value: &Value) -> Option<ToolKind> {
    let tool = value.pointer("/_meta/goose/toolCall")?;
    if tool.get("extensionName").and_then(Value::as_str) != Some("developer") {
        return None;
    }
    match tool.get("toolName").and_then(Value::as_str)? {
        "edit" | "write" => Some(ToolKind::Edit),
        "shell" => Some(ToolKind::Execute),
        _ => None,
    }
}

fn tool_patch(value: &Value) -> ToolPatch {
    let locations = optional_list(value, "locations").map(|all| {
        let location = |l: &Value| {
            Some(Location {
                path: string(l, "path")?,
                line: number(l, "line"),
            })
        };
        all.iter().filter_map(location).collect()
    });
    let input = tool_input(value);
    let kind = string(value, "kind").as_deref().map(tool_kind);
    let kind = kind.or_else(|| goose_kind(value));
    // goose names the file of an edit only in the arguments, until it is done.
    let locations = locations.or_else(|| {
        let input = input.as_ref().filter(|_| kind == Some(ToolKind::Edit))?;
        let (_, path) = input.iter().find(|(name, _)| name == "path")?;
        Some(vec![Location {
            path: path.clone(),
            line: None,
        }])
    });
    let edit = input.as_deref().and_then(edit_of);
    let input = input.map(|input| if edit.is_some() { Vec::new() } else { input });
    ToolPatch {
        title: string(value, "title"),
        kind,
        status: string(value, "status").as_deref().and_then(tool_status),
        content: optional_list(value, "content").map(|c| c.iter().map(tool_content).collect()),
        live_output: live_output(value),
        locations,
        // Other arguments take the place of an edit.
        edits: input.is_some().then(|| edit.into_iter().collect()),
        input,
    }
}

/// The parameters of `session/request_permission`.
pub fn permission(params: &Value) -> Option<(SessionId, PermissionAsk)> {
    let call = params.get("toolCall")?;
    let option = |o: &Value| {
        let id = string(o, "optionId")?;
        Some(PermissionOption {
            name: string(o, "name").unwrap_or_else(|| id.clone()),
            id,
            kind: match o.get("kind").and_then(Value::as_str) {
                Some("allow_once") => PermissionKind::AllowOnce,
                Some("allow_always") => PermissionKind::AllowAlways,
                Some("reject_once") => PermissionKind::RejectOnce,
                Some("reject_always") => PermissionKind::RejectAlways,
                _ => PermissionKind::Unknown,
            },
        })
    };
    let ask = PermissionAsk {
        question: None,
        from: None,
        tool: ToolId(string(call, "toolCallId")?),
        details: tool_patch(call),
        options: list(params, "options").iter().filter_map(option).collect(),
    };
    Some((session_id(params)?, ask))
}

/// Decode the `update` of a `session/update`.
pub fn update(session: SessionId, update: &Value) -> Update {
    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return Update::Unknown("an update without a kind".into());
    };
    let unusable = || Update::Unknown(format!("a {kind} without its content"));
    let text = |role| {
        let Some(content) = update.get("content") else {
            return unusable();
        };
        Update::Event(AgentEvent::Text {
            session: session.clone(),
            role,
            message: string(update, "messageId").map(MessageId),
            text: block(content),
        })
    };
    match kind {
        "user_message_chunk" => text(Role::User),
        "agent_message_chunk" => text(Role::Agent),
        "agent_thought_chunk" => text(Role::Thought),
        "tool_call" | "tool_call_update" => {
            let Some(id) = string(update, "toolCallId") else {
                return unusable();
            };
            let mut patch = tool_patch(update);
            if kind == "tool_call" {
                // The default of a new one.
                patch.status = patch.status.or(Some(ToolStatus::Pending));
            }
            Update::Event(AgentEvent::Tool {
                session,
                id: ToolId(id),
                patch,
            })
        }
        "plan" => {
            let entry = |e: &Value| PlanEntry {
                text: string(e, "content").unwrap_or_default(),
                state: match e.get("status").and_then(Value::as_str) {
                    Some("in_progress") => PlanState::Running,
                    Some("completed") => PlanState::Completed,
                    _ => PlanState::Pending,
                },
            };
            Update::Event(AgentEvent::Plan {
                session,
                entries: list(update, "entries").iter().map(entry).collect(),
            })
        }
        "available_commands_update" => {
            let command = |c: &Value| {
                Some(AgentCommand {
                    name: string(c, "name")?,
                    description: string(c, "description").unwrap_or_default(),
                    hint: c.get("input").and_then(|i| string(i, "hint")),
                })
            };
            let commands = list(update, "availableCommands");
            Update::Event(AgentEvent::Commands {
                session,
                commands: commands.iter().filter_map(command).collect(),
            })
        }
        "current_mode_update" => match string(update, "currentModeId") {
            Some(mode) => Update::Mode(mode),
            None => unusable(),
        },
        "config_option_update" => match options(update) {
            Some(options) => Update::Event(AgentEvent::Options { session, options }),
            None => unusable(),
        },
        "session_info_update" => match update.get("title") {
            Some(Value::String(title)) => Update::Event(AgentEvent::Title {
                session,
                title: Some(title.clone()),
            }),
            Some(Value::Null) => Update::Event(AgentEvent::Title {
                session,
                title: None,
            }),
            _ => Update::Nothing,
        },
        "usage_update" => {
            let cost = update.get("cost").and_then(|cost| {
                Some(Cost {
                    amount: cost.get("amount")?.as_f64()?,
                    currency: string(cost, "currency")?,
                })
            });
            Update::Event(AgentEvent::Usage {
                session,
                usage: Usage {
                    used: number(update, "used"),
                    size: number(update, "size"),
                    cost,
                    mark: None,
                },
            })
        }
        "notice" => {
            let parts = [string(update, "title"), string(update, "description")];
            let text: Vec<_> = parts.into_iter().flatten().collect();
            match text.is_empty() {
                true => unusable(),
                false => Update::Event(AgentEvent::Warning(text.join(": "))),
            }
        }
        other => Update::Unknown(format!("an unknown update {}", quoted(other))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decode(value: Value) -> Update {
        update(SessionId("s".into()), &value)
    }

    #[test]
    fn notices() {
        let notice = |mut value: Value| {
            value["sessionUpdate"] = json!("notice");
            decode(value)
        };
        let warning = |text: &str| Update::Event(AgentEvent::Warning(text.into()));
        assert_eq!(notice(json!({"title": "a"})), warning("a"));
        let both = json!({"severity": "info", "title": "a", "description": "b"});
        assert_eq!(notice(both), warning("a: b"));
        assert!(matches!(notice(json!({"title": 1})), Update::Unknown(_)));
    }

    #[test]
    fn edits_by_goose() {
        let call = |name: &str, extension: &str| {
            tool(
                json!({"sessionUpdate": "tool_call", "toolCallId": "1", "title": "x",
                "rawInput": {"path": "a.rs", "after": "b"},
                "_meta": {"goose": {"toolCall":
                    {"toolName": name, "extensionName": extension}}}}),
            )
        };
        let edit = call("edit", "developer");
        assert_eq!(edit.kind, Some(ToolKind::Edit));
        assert_eq!(edit.locations.unwrap()[0].path, "a.rs");
        let shell = call("shell", "developer");
        assert_eq!(
            (shell.kind, shell.locations),
            (Some(ToolKind::Execute), None)
        );
        // Other arguments take its place, so no old change stays next to them.
        let patch = tool(json!({"sessionUpdate": "tool_call", "toolCallId": "1",
            "rawInput": {"path": "a.rs", "before": "a", "after": "b"}}));
        assert_eq!(patch.edits.map(|e| e.len()), Some(1));
        assert_eq!(patch.input, Some(vec![]));
        let patch = tool(json!({"sessionUpdate": "tool_call", "toolCallId": "1",
            "rawInput": {"path": "a.rs"}}));
        assert_eq!(patch.edits, Some(vec![]));
        let patch = tool(json!({"sessionUpdate": "tool_call", "toolCallId": "1"}));
        assert_eq!((patch.edits, patch.input), (None, None));
        // Other extensions can have an edit that is something else.
        assert_eq!(call("edit", "calendar").kind, None);
    }

    fn tool(value: Value) -> ToolPatch {
        match decode(value) {
            Update::Event(AgentEvent::Tool { patch, .. }) => patch,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn missing_tool_fields_are_unchanged() {
        let patch = tool(json!({"sessionUpdate": "tool_call_update", "toolCallId": "t"}));
        assert_eq!(patch, ToolPatch::default());
        let patch = tool(json!({"sessionUpdate": "tool_call", "toolCallId": "t"}));
        assert_eq!(patch.status, Some(ToolStatus::Pending));
        // Empty is not missing, and new values do not break anything.
        let patch = tool(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t",
            "content": [], "status": "dreaming", "kind": "new", "rawInput": null}),
        );
        assert_eq!(patch.content, Some(vec![]));
        assert_eq!((patch.status, patch.kind), (None, Some(ToolKind::Other)));
        assert_eq!(patch.input, None);
    }

    #[test]
    fn tool_contents() {
        let patch = tool(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t",
            "rawInput": {"command": "ls\n-l", "n": 3, "deep": {"a": [1]}},
            "locations": [{"path": "/a", "line": 4}, {"line": 1}, 7],
            "content": [
                {"type": "content", "content": {"type": "text", "text": "x"}},
                {"type": "content", "content": {"type": "image", "mimeType": "image/png"}},
                {"type": "diff", "path": "/a", "newText": "n"},
                {"type": "terminal", "terminalId": "1"},
                5
            ]}),
        );
        let input = patch.input.unwrap();
        assert!(input.contains(&("command".into(), "ls\n-l".into())));
        assert!(input.contains(&("n".into(), "3".into())));
        assert!(input.contains(&("deep".into(), r#"{"a":[1]}"#.into())));
        let location = Location {
            path: "/a".into(),
            line: Some(4),
        };
        assert_eq!(patch.locations, Some(vec![location]));
        let text = |t: &str| ToolContent::Text(t.into());
        let diff = ToolContent::Diff(Diff {
            path: "/a".into(),
            old: None,
            new: "n".into(),
            is_part: false,
        });
        assert_eq!(
            patch.content.unwrap(),
            [
                text("x"),
                text("[image: image/png]"),
                diff,
                text("[terminal]"),
                text("")
            ]
        );
    }

    #[test]
    fn tokens_of_a_turn() {
        let of = |usage: Value| tokens(&json!({"usage": usage})).map(|t| (t.total, t.written));
        // opencode 2.5.1 and goose 1.64.0.
        let opencode = json!({"inputTokens": 841, "outputTokens": 37, "totalTokens": 9972,
            "thoughtTokens": 143, "cachedReadTokens": 8951});
        assert_eq!(of(opencode), Some((9972, 180)));
        let goose = json!({"totalTokens": 6961, "inputTokens": 6931, "outputTokens": 30});
        assert_eq!(of(goose), Some((6961, 30)));
        let both = json!({"totalTokens": 15, "inputTokens": 5, "outputTokens": 10,
            "thoughtTokens": 4});
        assert_eq!(of(both), Some((15, 10)));
        assert_eq!(
            of(json!({"inputTokens": u64::MAX, "outputTokens": 1}))
                .unwrap()
                .1,
            1
        );
        assert_eq!(of(json!("much")), None);
        assert_eq!(tokens(&json!({})), None);
    }

    #[test]
    fn grouped_and_unknown_options() {
        let found = options(&json!({"configOptions": [
            {"id": "model", "type": "select", "currentValue": "b", "options": [
                {"group": "g", "name": "G", "options": [{"value": "a", "name": "A"}]},
                {"value": "b"}]},
            {"id": "x", "type": "boolean", "currentValue": true},
            {"id": "y", "type": "slider"}]}))
        .unwrap();
        assert_eq!(found.len(), 1);
        let choices: Vec<_> = found[0].choices.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(choices, ["A", "b"]);
    }

    #[test]
    fn unknown_updates() {
        for value in [
            json!({"sessionUpdate": "new_thing", "secret": 1}),
            json!({"sessionUpdate": "agent_message_chunk"}),
            json!({"sessionUpdate": "tool_call"}),
            json!({"sessionUpdate": 4}),
            json!([]),
        ] {
            let Update::Unknown(log) = decode(value.clone()) else {
                panic!("{value}");
            };
            assert!(!log.contains("secret"), "{log}");
        }
    }

    #[test]
    fn title_is_set_cleared_or_unchanged() {
        let title = |v| decode(json!({"sessionUpdate": "session_info_update", "title": v}));
        let event = |title| {
            Update::Event(AgentEvent::Title {
                session: SessionId("s".into()),
                title,
            })
        };
        assert_eq!(title(json!("x")), event(Some("x".into())));
        assert_eq!(title(Value::Null), event(None));
        let other = decode(json!({"sessionUpdate": "session_info_update", "updatedAt": "x"}));
        assert_eq!(other, Update::Nothing);
    }
}
