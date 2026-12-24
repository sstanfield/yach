//! Calls that are not quite right. Small models make many of these mistakes.
//!
//! A repair happens before anybody is asked, so the user sees what will run. Only the
//! form is repaired, where there is one way to read it. A text is never changed: half a
//! command or half a path is an error.

use serde_json::{Map, Value};

/// Names that models know from other programs.
const ALIASES: &[(&str, &[&str])] = &[
    (
        "read",
        &[
            "read_file",
            "readfile",
            "view",
            "view_file",
            "open_file",
            "cat",
            "ls",
            "list_dir",
        ],
    ),
    (
        "write",
        &["write_file", "writefile", "create_file", "create"],
    ),
    (
        "edit",
        &[
            "edit_file",
            "multi_edit",
            "multiedit",
            "replace",
            "str_replace",
        ],
    ),
    (
        "grep",
        &[
            "search",
            "search_files",
            "search_code",
            "search_file_content",
            "grep_search",
            "ripgrep",
            "rg",
        ],
    ),
    (
        "find",
        &["glob", "find_files", "file_search", "glob_file_search"],
    ),
    (
        "plan",
        &["update_plan", "todo_write", "todowrite", "write_todos"],
    ),
    (
        "shell",
        &[
            "bash",
            "sh",
            "zsh",
            "terminal",
            "exec",
            "exec_command",
            "execute_command",
            "run_command",
            "run_shell_command",
            "run_terminal_cmd",
        ],
    ),
];

/// The same for arguments. Models learned these from the edit tools of other harnesses, and
/// do not see the difference when the error tells them.
const FIELDS: &[(&str, &[&str])] = &[
    (
        "old",
        &["old_text", "old_string", "old_str", "oldText", "oldString"],
    ),
    (
        "new",
        &["new_text", "new_string", "new_str", "newText", "newString"],
    ),
    ("path", &["file_path", "filePath"]),
    ("command", &["cmd"]),
];

/// Give arguments the names of the schema: only for one that must be there and is not, and
/// only if a single other name for it is given. What the schema knows keeps its name.
fn rename(fields: &mut Map<String, Value>, known: &Map<String, Value>, required: &[&str]) {
    for (name, others) in FIELDS {
        if !required.contains(name) || !known.contains_key(*name) || fields.contains_key(*name) {
            continue;
        }
        let is_given = |other: &&&str| fields.contains_key(**other) && !known.contains_key(**other);
        let mut given = others.iter().filter(is_given);
        if let (Some(other), None) = (given.next(), given.next())
            && let Some(value) = fields.remove(*other)
        {
            fields.insert((*name).into(), value);
        }
    }
}

/// The tool that a name means.
pub fn tool_name<'a>(name: &str, tools: &[&'a str]) -> Option<&'a str> {
    // Some models write their own markup after it.
    let name = name.split("<|").next().unwrap_or_default().trim();
    let name = name.strip_prefix("functions.").unwrap_or(name);
    // The user can have a tool with one of the names below.
    let is_it = |wanted: &str| tools.iter().copied().find(|tool| *tool == wanted);
    if let Some(tool) = is_it(name) {
        return Some(tool);
    }
    let name = name.to_ascii_lowercase();
    let alias = ALIASES
        .iter()
        .find(|(_, others)| others.contains(&name.as_str()));
    let name = alias.map_or(name.as_str(), |(name, _)| name);
    is_it(name)
}

/// The arguments as an object that fits the schema. The error is for the model.
pub fn arguments(text: &str, schema: &Value) -> Result<Value, String> {
    let text = text.trim();
    let mut value = if text.is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        serde_json::from_str(text).or_else(|err| {
            closed(text)
                .and_then(|text| serde_json::from_str(&text).ok())
                .ok_or(format!("The arguments are not valid JSON: {err}."))
        })?
    };
    fit(&mut value, schema, "")?;
    Ok(value)
}

/// JSON with its brackets closed and without a comma before a closing one. `None` if it
/// ends inside of a text: nobody knows how that goes on.
fn closed(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 4);
    let mut open = Vec::new();
    let (mut in_text, mut escaped) = (false, false);
    let without_comma = |out: &mut String| {
        let len = out.trim_end().trim_end_matches(',').len();
        out.truncate(len);
    };
    for c in text.chars() {
        if in_text {
            in_text = c != '"' || escaped;
            escaped = c == '\\' && !escaped;
        } else {
            match c {
                '"' => in_text = true,
                '{' => open.push('}'),
                '[' => open.push(']'),
                '}' | ']' => {
                    if open.pop() != Some(c) {
                        return None;
                    }
                    without_comma(&mut out);
                }
                _ => {}
            }
        }
        out.push(c);
    }
    if in_text {
        return None;
    }
    if !open.is_empty() {
        without_comma(&mut out);
    }
    out.extend(open.iter().rev());
    Some(out)
}

/// Whether a value has a type of JSON Schema.
fn is_a(value: &Value, kind: &str) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        _ => true,
    }
}

/// Whether a schema names `null`.
fn takes_null(schema: &Value) -> bool {
    let list = |name: &str| {
        schema
            .get(name)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    schema.get("type").is_some_and(|kind| kind == "null")
        || list("type").any(|kind| kind == "null")
        || list("enum").any(Value::is_null)
        || list("anyOf").chain(list("oneOf")).any(takes_null)
}

/// Make a value fit a schema, or say why it does not. Knows the part of JSON Schema that
/// our tools use: type, enum, properties, required, items. Fields that are not in the schema are
/// an error: to leave out a "directory" could do something in the wrong one.
fn fit(value: &mut Value, schema: &Value, path: &str) -> Result<(), String> {
    let kind = schema
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !is_a(value, kind) {
        let is_text = |schema: &Value| schema.pointer("/items/type") == Some(&"string".into());
        let other = match (&*value, kind) {
            // One for a list of them, unless it is the list as text.
            (Value::String(text), "array")
                if is_text(schema) && !text.trim().starts_with('[') && text.trim() != "null" =>
            {
                Some(Value::Array(vec![value.clone()]))
            }
            (Value::String(text), "integer" | "number" | "boolean" | "array" | "object") => {
                serde_json::from_str(text.trim()).ok()
            }
            // 20.0
            (Value::Number(n), "integer") => n
                .as_f64()
                .filter(|n| n.fract() == 0.0 && n.abs() < 1e15)
                .map(|n| Value::from(n as i64)),
            (_, "array") => Some(Value::Array(vec![value.clone()])),
            _ => None,
        };
        match other.filter(|other| is_a(other, kind)) {
            Some(other) => *value = other,
            None => {
                let name = if path.is_empty() {
                    "The arguments"
                } else {
                    path
                };
                return Err(format!("{name} must be of type {kind}."));
            }
        }
    }
    let choices = schema.get("enum").and_then(Value::as_array);
    if let Some(choices) = choices.filter(|choices| !choices.contains(value)) {
        let choices: Vec<String> = choices.iter().map(Value::to_string).collect();
        return Err(format!("{path} must be one of {}.", choices.join(", ")));
    }
    match value {
        Value::Object(fields) => {
            let Some(known) = schema.get("properties").and_then(Value::as_object) else {
                return Ok(());
            };
            let list = schema.get("required").and_then(Value::as_array);
            let must: Vec<&str> = list
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let required = |name: &str| must.contains(&name);
            // Some models send all fields. Where a `null` can be right it stays: for some servers
            // it means to clear something.
            let is_right = |name: &str| known.get(name).is_some_and(takes_null);
            fields.retain(|name, value| !value.is_null() || required(name) || is_right(name));
            let more = schema.get("additionalProperties");
            // Tools of others can say that they take more.
            let takes_more = more.is_some_and(|more| *more != Value::Bool(false));
            if !takes_more {
                rename(fields, known, &must);
            }
            let within = |name: &str| match path {
                "" => name.to_string(),
                path => format!("{path}.{name}"),
            };
            let names = || {
                known
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            for (name, value) in fields.iter_mut() {
                let Some(schema) = known.get(name) else {
                    if takes_more {
                        continue;
                    }
                    let names = names();
                    return Err(format!(
                        "There is no argument {}, only: {names}.",
                        within(name)
                    ));
                };
                fit(value, schema, &within(name))?;
            }
            let missing = known
                .keys()
                .find(|name| required(name) && !fields.contains_key(*name));
            missing.map_or(Ok(()), |name| {
                Err(format!("The argument {} is missing.", within(name)))
            })
        }
        Value::Array(list) => {
            let Some(schema) = schema.get("items") else {
                return Ok(());
            };
            let mut numbered = list.iter_mut().enumerate();
            numbered.try_for_each(|(at, item)| fit(item, schema, &format!("{path}[{at}]")))
        }
        _ => Ok(()),
    }
}

/// Whether an answer is only a call that the model wrote as text. It thinks then that
/// something ran.
pub fn is_call_in_text(text: &str, tools: &[&str]) -> bool {
    let text = text.trim();
    if ["<tool_call>", "<function=", "<|tool_call"]
        .iter()
        .any(|tag| text.starts_with(tag))
    {
        return true;
    }
    let inner = text
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```")?.split_once('\n'))
        .map_or(text, |(_, inner)| inner);
    let Ok(Value::Object(call)) = serde_json::from_str(inner) else {
        return false;
    };
    let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
    tool_name(name, tools).is_some()
        && ["arguments", "parameters", "input"]
            .iter()
            .any(|field| call.contains_key(*field))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOOLS: [&str; 5] = ["read", "write", "edit", "grep", "shell"];

    #[test]
    fn names() {
        for (name, tool) in [
            ("read", Some("read")),
            ("Read", Some("read")),
            ("Bash", Some("shell")),
            ("search_files", Some("grep")),
            ("functions.shell", Some("shell")),
            ("read<|channel|>json", Some("read")),
            ("rm", None),
            ("", None),
        ] {
            assert_eq!(tool_name(name, &TOOLS), tool, "{name}");
        }
        let own = ["grep", "search", "Deploy"];
        assert_eq!(tool_name("search", &own), Some("search"));
        assert_eq!(tool_name("rg", &own), Some("grep"));
        assert_eq!(tool_name("Deploy", &own), Some("Deploy"));
        // Every alias is one of a single tool, and is no other tool.
        for (at, (tool, names)) in ALIASES.iter().enumerate() {
            for name in *names {
                let others = ALIASES.iter().enumerate().filter(|(n, _)| *n != at);
                assert!(name != tool);
                assert!(
                    others
                        .clone()
                        .all(|(_, (t, n))| t != name && !n.contains(name))
                );
            }
        }
    }

    fn schema() -> Value {
        json!({"type": "object", "required": ["path"], "properties": {
            "path": {"type": "string"},
            "limit": {"type": "integer"},
            "all": {"type": "boolean"},
            "edits": {"type": "array", "items": {"type": "object", "required": ["old"],
                "properties": {"old": {"type": "string"}}}}}})
    }

    #[test]
    fn one_way_to_read_it() {
        for (text, expected) in [
            (r#"{"path": "a"}"#, json!({"path": "a"})),
            (
                r#"{"path": "a", "limit": "20", "all": "false"}"#,
                json!({"path": "a", "limit": 20, "all": false}),
            ),
            (
                r#"{"path": "a", "limit": 20.0}"#,
                json!({"path": "a", "limit": 20}),
            ),
            (r#"{"path": "a", "limit": null}"#, json!({"path": "a"})),
            (
                r#"{"path": "a", "edits": {"old": "x"}}"#,
                json!({"path": "a", "edits": [{"old": "x"}]}),
            ),
            (
                r#"{"path": "a", "edits": "[{\"old\": \"x\"}]"}"#,
                json!({"path": "a", "edits": [{"old": "x"}]}),
            ),
            (
                r#"{"path": "a,}", "edits": [{"old": "\"]"},"#,
                json!({"path": "a,}", "edits": [{"old": "\"]"}]}),
            ),
            (r#"{"path": "a",}"#, json!({"path": "a"})),
            // A text stays as it is, also one that looks like something else.
            (r#"{"path": " 20 "}"#, json!({"path": " 20 "})),
        ] {
            assert_eq!(arguments(text, &schema()), Ok(expected), "{text}");
        }
    }

    #[test]
    fn names_from_other_harnesses() {
        let edit = json!({"type": "object", "required": ["path", "edits"],
            "additionalProperties": false, "properties": {
            "path": {"type": "string"},
            "edits": {"type": "array", "items": {"type": "object", "required": ["old", "new"],
                "additionalProperties": false,
                "properties": {"old": {"type": "string"}, "new": {"type": "string"}}}}}});
        let right = json!({"path": "a", "edits": [{"old": "x", "new": "y"}]});
        for text in [
            // As Qwen4 sent it, six times in a session.
            r#"{"edits": [{"new_text": "y", "old": "x"}], "path": "a"}"#,
            r#"{"edits": [{"new_string": "y", "old_string": "x"}], "file_path": "a"}"#,
        ] {
            assert_eq!(arguments(text, &edit), Ok(right.clone()), "{text}");
        }
        for (text, part) in [
            // Which one is meant?
            (
                r#"{"path": "a", "edits": [{"old": "x", "new": "y", "new_text": "z"}]}"#,
                "no argument edits[0].new_text",
            ),
            (
                r#"{"path": "a", "edits": [{"old": "x", "new_str": "y", "new_text": "z"}]}"#,
                "no argument edits[0].new_",
            ),
            (
                r#"{"path": "a", "edits": [{"old": "x", "new_text": 7}]}"#,
                "edits[0].new must be of type string",
            ),
        ] {
            let error = arguments(text, &edit).unwrap_err();
            assert!(error.contains(part), "{text}: {error}");
        }
        // A tool of others that has both, does not need it, or takes anything.
        let text = r#"{"file_path": "a"}"#;
        let both = json!({"type": "object", "required": ["path"], "properties": {
            "path": {"type": "string"}, "file_path": {"type": "string"}}});
        let optional = json!({"type": "object", "properties": {"path": {"type": "string"}}});
        let open = json!({"type": "object", "required": ["path"], "additionalProperties": true,
            "properties": {"path": {"type": "string"}}});
        for schema in [both, optional, open] {
            assert!(arguments(text, &schema).is_err(), "{schema}");
        }
    }

    #[test]
    fn a_null_that_means_something() {
        let schema = json!({"type": "object", "properties": {
            "a": {"type": "string"},
            "b": {"type": ["string", "null"]},
            "c": {"anyOf": [{"type": "null"}, {"type": "string"}]},
            "d": {"enum": ["x", null]},
            "e": {"enum": ["x"]},
            "f": {"type": ["string", "integer"]},
            "g": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
        }});
        let text =
            r#"{"a": null, "b": null, "c": null, "d": null, "e": null, "f": null, "g": null}"#;
        let expected = json!({"b": null, "c": null, "d": null});
        assert_eq!(arguments(text, &schema), Ok(expected));
    }

    #[test]
    fn what_stays_wrong() {
        for (text, part) in [
            // Half a command could do anything.
            (r#"{"path": "/tmp/a"#, "not valid JSON"),
            (r#"{"path": "a"]"#, "not valid JSON"),
            ("path: a", "not valid JSON"),
            ("[1]", "of type object"),
            ("", "argument path is missing"),
            (r#"{"path": null}"#, "path must be of type string"),
            (r#"{"path": 7}"#, "path must be of type string"),
            (
                r#"{"path": "a", "limit": "many"}"#,
                "limit must be of type integer",
            ),
            (r#"{"path": "a", "limit": 1.5}"#, "limit must be"),
            (
                r#"{"path": "a", "dir": "/"}"#,
                "no argument dir, only: all, edits, limit, path",
            ),
            (
                r#"{"path": "a", "edits": [{"old": "x"}, {}]}"#,
                "edits[1].old is missing",
            ),
        ] {
            let error = arguments(text, &schema()).unwrap_err();
            assert!(error.contains(part), "{text}: {error}");
        }
        let deep = "[".repeat(100_000);
        assert!(arguments(&deep, &schema()).is_err());
    }

    #[test]
    fn calls_in_a_text() {
        for (text, is_call) in [
            ("<tool_call>\n{\"name\": \"read\"}", true),
            (
                "```json\n{\"name\": \"bash\", \"arguments\": {}}\n```",
                true,
            ),
            (
                "{\"name\": \"read\", \"parameters\": {\"path\": \"x\"}}",
                true,
            ),
            ("{\"name\": \"yach\", \"arguments\": {}}", false),
            ("{\"name\": \"read\"}", false),
            ("Use <tool_call> for that.", false),
            ("", false),
        ] {
            assert_eq!(is_call_in_text(text, &TOOLS), is_call, "{text}");
        }
    }

    #[test]
    fn one_for_a_list() {
        let texts = json!({"type": "array", "items": {"type": "string"}});
        for (given, expected) in [
            (json!("a.txt"), json!(["a.txt"])),
            (json!("[\"a\", \"b\"]"), json!(["a", "b"])),
            (json!("7"), json!(["7"])),
        ] {
            let mut value = given;
            fit(&mut value, &texts, "x").unwrap();
            assert_eq!(value, expected);
        }
        // Nobody knows what was meant.
        for given in ["['a', 'b']", "[\"a\", \"b\"", "null"] {
            assert!(fit(&mut json!(given), &texts, "x").is_err(), "{given}");
        }
        let numbers = json!({"type": "array", "items": {"type": "integer"}});
        assert!(fit(&mut json!("a"), &numbers, "x").is_err());
    }
}
