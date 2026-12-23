//! Shows how a model server speaks the OpenAI chat API, before yach relies on it:
//!
//! ```text
//! YACH_PROBE_KEY=... cargo run --example probe -- URL MODEL [--out DIR] [--only NAME]
//!     [--repeat N] [--extra JSON]
//! ```
//!
//! URL ends before `/chat/completions`. `--extra` is added to each request, for
//! fields that only some servers have. Nothing here depends on a server or a model:
//! it reports the fields it finds. See docs/HARNESS.md, step 0.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "a tool for development, a panic is how it reports"
)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const SYSTEM: &str = "You are a coding agent in a terminal. Use the tools to do what the user \
                      asks. Call several tools at once if they do not depend on each other. Be brief.";

fn tools() -> Value {
    let tool = |name: &str, description: &str, properties: Value, required: Value| {
        json!({"type": "function", "function": {
            "name": name, "description": description,
            "parameters": {"type": "object", "properties": properties, "required": required,
                           "additionalProperties": false}}})
    };
    let text = json!({"type": "string"});
    json!([
        tool(
            "read",
            "Read a text file, or list a directory. Long files are cut; go on with offset.",
            json!({"path": text, "offset": {"type": "integer", "description": "First line, from 1"},
                   "limit": {"type": "integer", "description": "Number of lines"}}),
            json!(["path"]),
        ),
        tool(
            "write",
            "Create a file or replace all of it.",
            json!({"path": text, "content": text}),
            json!(["path", "content"]),
        ),
        tool(
            "edit",
            "Replace text in a file. Each `old` must be in the file exactly once, with the same \
             spaces and line ends. All edits are done, or none.",
            json!({"path": text, "edits": {"type": "array", "items": {
                "type": "object", "properties": {"old": text, "new": text},
                "required": ["old", "new"], "additionalProperties": false}}}),
            json!(["path", "edits"]),
        ),
        tool(
            "shell",
            "Run a command with sh in the project directory.",
            json!({"command": text, "timeout": {"type": "integer", "description": "Seconds"}}),
            json!(["command"]),
        ),
    ])
}

/// What a server sent, put together.
#[derive(Default)]
struct Answer {
    status: String,
    first: Duration,
    total: Duration,
    /// The longest time in which nothing came.
    silence: Duration,
    /// Path of a field and its type, and how often it came.
    fields: BTreeMap<String, usize>,
    content: String,
    /// By the name of the field.
    thoughts: BTreeMap<String, String>,
    /// Id, name, arguments, number of pieces.
    calls: Vec<(String, String, String, usize)>,
    finish: Vec<String>,
    usage: Value,
    done: bool,
    error: String,
}

/// A text as it is quoted in the configuration of curl.
fn quote(text: &str) -> String {
    let text = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", text.replace('\n', "\\n").replace('\r', "\\r"))
}

/// The answer as it came, when its first event and its end came, and its longest pause.
fn send(url: &str, key: Option<&str>, body: &Value) -> (Vec<u8>, [Duration; 3]) {
    let mut config = String::from("header = \"Content-Type: application/json\"\n");
    config += "header = \"Expect:\"\n";
    if let Some(key) = key {
        config += &format!(
            "header = {}\n",
            quote(&format!("Authorization: Bearer {key}"))
        );
    }
    config += &format!("data-binary = {}\n", quote(&body.to_string()));
    let start = Instant::now();
    let mut curl = Command::new("curl")
        .args([
            "-q",
            "-sS",
            "-N",
            "-i",
            "--raw",
            "--http1.1",
            "-m",
            "180",
            "-K",
            "-",
        ])
        .arg(format!("{url}/chat/completions"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    curl.stdin
        .take()
        .unwrap()
        .write_all(config.as_bytes())
        .unwrap();
    let mut out = curl.stdout.take().unwrap();
    let mut all = Vec::new();
    let mut first = None;
    let mut silence = Duration::ZERO;
    let mut last = start;
    let mut buffer = [0; 16 * 1024];
    loop {
        let n = out.read(&mut buffer).unwrap();
        if n == 0 {
            break;
        }
        silence = silence.max(last.elapsed());
        last = Instant::now();
        all.extend_from_slice(&buffer[..n]);
        if first.is_none() && all.windows(5).any(|w| w == b"data:") {
            first = Some(start.elapsed());
        }
    }
    curl.wait().unwrap();
    let times = [first.unwrap_or_default(), start.elapsed(), silence];
    (all, times)
}

/// The body without the framing in chunks.
fn body_of(raw: &[u8]) -> (String, Vec<u8>) {
    let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return (String::from_utf8_lossy(raw).into_owned(), Vec::new());
    };
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut rest = &raw[end + 4..];
    if !head.to_lowercase().contains("transfer-encoding: chunked") {
        return (head, rest.to_vec());
    }
    let mut body = Vec::new();
    while let Some(line) = rest.windows(2).position(|w| w == b"\r\n") {
        let size = String::from_utf8_lossy(&rest[..line]).into_owned();
        let size = usize::from_str_radix(size.split(';').next().unwrap().trim(), 16).unwrap();
        let from = line + 2;
        if size == 0 || rest.len() < from + size + 2 {
            break;
        }
        body.extend_from_slice(&rest[from..from + size]);
        rest = &rest[from + size + 2..];
    }
    (head, body)
}

fn fields(value: &Value, path: &str, into: &mut BTreeMap<String, usize>) {
    let kind = match value {
        Value::Object(map) => {
            for (key, value) in map {
                fields(value, &format!("{path}.{key}"), into);
            }
            return;
        }
        Value::Array(list) => {
            for value in list {
                fields(value, &format!("{path}[]"), into);
            }
            if !list.is_empty() {
                return;
            }
            "empty list"
        }
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(text) if text.is_empty() => "\"\"",
        Value::String(_) => "text",
    };
    *into.entry(format!("{path}: {kind}")).or_default() += 1;
}

fn read(raw: &[u8]) -> Answer {
    let (head, body) = body_of(raw);
    let mut answer = Answer {
        status: head.lines().next().unwrap_or_default().to_string(),
        ..Answer::default()
    };
    let body = String::from_utf8_lossy(&body).into_owned();
    if !body.contains("data:") {
        answer.error = body;
        return answer;
    }
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            if !line.is_empty() {
                let name: String = line.chars().take(20).collect();
                *answer.fields.entry(format!("line {name:?}")).or_default() += 1;
            }
            continue;
        };
        if data == "[DONE]" {
            answer.done = true;
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            answer.error += &format!("not JSON: {data}\n");
            continue;
        };
        fields(&event, "", &mut answer.fields);
        if !event["error"].is_null() {
            answer.error += &event["error"].to_string();
        }
        if event["usage"].is_object() {
            answer.usage = event["usage"].clone();
        }
        let Some(choice) = event["choices"].get(0) else {
            continue;
        };
        if let Some(reason) = choice["finish_reason"].as_str() {
            answer.finish.push(reason.into());
        }
        let Some(delta) = choice["delta"].as_object() else {
            continue;
        };
        for (key, value) in delta {
            match (key.as_str(), value) {
                ("content", Value::String(text)) => answer.content += text,
                ("role", _) | ("tool_calls", Value::Null) => {}
                ("tool_calls", list) => {
                    for (n, piece) in list.as_array().into_iter().flatten().enumerate() {
                        // Not every server sends the index.
                        let at = piece["index"].as_u64().map_or(n, |i| i as usize);
                        while answer.calls.len() <= at {
                            answer.calls.push(Default::default());
                        }
                        let call = &mut answer.calls[at];
                        call.0 += piece["id"].as_str().unwrap_or_default();
                        let function = &piece["function"];
                        call.1 += function["name"].as_str().unwrap_or_default();
                        match &function["arguments"] {
                            Value::String(text) => call.2 += text,
                            Value::Null => {}
                            other => call.2 += &other.to_string(),
                        }
                        call.3 += 1;
                    }
                }
                (_, Value::String(text)) => {
                    answer
                        .thoughts
                        .entry(key.clone())
                        .or_default()
                        .push_str(text);
                }
                _ => {}
            }
        }
    }
    answer
}

/// A call and its result, as they go back to the server.
fn step(id: &str, name: &str, arguments: Value, result: &str) -> [Value; 2] {
    [
        json!({"role": "assistant", "content": null, "tool_calls": [{"id": id, "type": "function",
               "function": {"name": name, "arguments": arguments.to_string()}}]}),
        json!({"role": "tool", "tool_call_id": id, "content": result}),
    ]
}

const PLAIN: &str = "fn main() {\n    let count = 3;\n    println!(\"{count}\");\n}\n";
const QUOTES: &str = "fn f(s: &str) -> String {\n\ts.replace('\\\\', \"\\\\\\\\\").replace('\"', \"\\\\\\\"\")\n}\n// \u{201e}x\u{201c} \u{2013} caf\u{e9}\n";
const TWICE: &str = "[a]\nretries = 3\ntimeout = 10\n\n[b]\nretries = 3\ntimeout = 10\n";

struct Case {
    name: &'static str,
    messages: Vec<Value>,
    limit: u32,
    /// The file, and what it should be after the edit.
    edit: Option<(&'static str, String)>,
}

fn cases() -> Vec<Case> {
    let user = |text: &str| json!({"role": "user", "content": text});
    let ask = |name, text: &str, limit| Case {
        name,
        messages: vec![user(text)],
        limit,
        edit: None,
    };
    let edit = |name, path: &str, file: &'static str, task: &str, expected: String| {
        let mut messages = vec![user(&format!("Read {path}. {task}"))];
        messages.extend(step("call_1", "read", json!({"path": path}), file));
        Case {
            name,
            messages,
            limit: 6000,
            edit: Some((file, expected)),
        }
    };
    let mut cases = vec![
        ask("text", "Say hello in three words. Use no tool.", 3000),
        ask("call", "What is in the file Cargo.toml?", 3000),
        ask("calls", "Compare the files a.txt and b.txt.", 3000),
        ask("long", "Write a poem of 40 lines to poem.txt.", 3000),
        ask("cut", "Write a poem of 40 lines to poem.txt.", 60),
        edit(
            "edit-plain",
            "src/main.rs",
            PLAIN,
            "Rename the variable count to total.",
            PLAIN.replace("count", "total"),
        ),
        edit(
            "edit-quotes",
            "src/f.rs",
            QUOTES,
            "Rename the function f to escape and nothing else.",
            QUOTES.replace("fn f(", "fn escape("),
        ),
        edit(
            "edit-twice",
            "conf.toml",
            TWICE,
            "Set retries to 5 in section b only.",
            TWICE.replace("[b]\nretries = 3", "[b]\nretries = 5"),
        ),
    ];
    let mut result = vec![user("Which version is this package? Look in Cargo.toml.")];
    result.extend(step(
        "call_1",
        "read",
        json!({"path": "Cargo.toml"}),
        "[package]\nname = \"yach\"\nversion = \"0.1.0\"\n",
    ));
    cases.push(Case {
        name: "result",
        messages: result.clone(),
        limit: 3000,
        edit: None,
    });
    // A history that a crash could leave behind.
    result.truncate(2);
    result.push(user("Never mind. Say ok."));
    cases.push(Case {
        name: "no-result",
        messages: result,
        limit: 3000,
        edit: None,
    });
    cases
}

/// What came of an edit, in a word or two.
fn judge(answer: &Answer, file: &str, expected: &str) -> String {
    let Some((_, name, arguments, _)) = answer.calls.first() else {
        return "no call".into();
    };
    let Ok(arguments) = serde_json::from_str::<Value>(arguments) else {
        return "arguments are not JSON".into();
    };
    if name == "write" {
        let same = arguments["content"].as_str() == Some(expected);
        return format!("write, {}", if same { "right" } else { "WRONG" });
    }
    if name != "edit" {
        return format!("used {name}: {arguments}");
    }
    let Some(edits) = arguments["edits"].as_array() else {
        return format!("edits is no list: {arguments}");
    };
    let mut now = file.to_string();
    for edit in edits {
        let (Some(old), Some(new)) = (edit["old"].as_str(), edit["new"].as_str()) else {
            return format!("wrong fields: {edit}");
        };
        match file.matches(old).count() {
            1 => now = now.replacen(old, new, 1),
            n => return format!("old is there {n} times: {old:?}"),
        }
    }
    if now == expected {
        "right".into()
    } else {
        format!("WRONG: {now:?}")
    }
}

fn main() {
    let mut words = std::env::args().skip(1);
    let (mut plain, mut options) = (Vec::new(), BTreeMap::new());
    while let Some(word) = words.next() {
        match word.strip_prefix("--") {
            Some(name) => {
                options.insert(name.to_string(), words.next().unwrap());
            }
            None => plain.push(word),
        }
    }
    let [url, model] = plain.as_slice() else {
        panic!("usage: probe URL MODEL [--out DIR] [--only NAME] [--repeat N] [--extra JSON]");
    };
    let key = std::env::var("YACH_PROBE_KEY").ok();
    let repeat: usize = options.get("repeat").map_or(1, |n| n.parse().unwrap());
    let extra: Value = options
        .get("extra")
        .map_or(json!({}), |text| serde_json::from_str(text).unwrap());
    let mut all_fields = BTreeMap::new();
    for case in cases() {
        if options
            .get("only")
            .is_some_and(|only| !case.name.starts_with(only.as_str()))
        {
            continue;
        }
        let mut messages = vec![json!({"role": "system", "content": SYSTEM})];
        messages.extend(case.messages);
        let mut body = json!({"model": model, "messages": messages, "tools": tools(),
            "stream": true, "stream_options": {"include_usage": true}, "max_tokens": case.limit});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        for round in 0..repeat {
            let (raw, [first, total, silence]) = send(url, key.as_deref(), &body);
            if let Some(dir) = options.get("out").map(PathBuf::from) {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(format!("{}-{round}.http", case.name)), &raw).unwrap();
            }
            let answer = Answer {
                first,
                total,
                silence,
                ..read(&raw)
            };
            let thoughts: Vec<String> = answer
                .thoughts
                .iter()
                .map(|(name, text)| format!("{name} {} bytes", text.len()))
                .collect();
            println!(
                "\n== {} | {} | first {:.1} s, all {:.1} s, silent {:.1} s | finish {:?} done {} | {}",
                case.name,
                answer.status,
                answer.first.as_secs_f32(),
                answer.total.as_secs_f32(),
                answer.silence.as_secs_f32(),
                answer.finish,
                answer.done,
                thoughts.join(", "),
            );
            if !answer.content.is_empty() {
                println!(
                    "   text  {:?}",
                    answer.content.chars().take(160).collect::<String>()
                );
            }
            for (id, name, arguments, pieces) in &answer.calls {
                let valid = serde_json::from_str::<Value>(arguments).is_ok();
                let start: String = arguments.chars().take(200).collect();
                println!("   call  {id} {name} in {pieces} pieces, JSON {valid}: {start}");
            }
            if let Some((file, expected)) = &case.edit {
                println!("   edit  {}", judge(&answer, file, expected));
            }
            if !answer.usage.is_null() {
                println!("   usage {}", answer.usage);
            }
            if !answer.error.is_empty() {
                println!(
                    "   error {}",
                    answer.error.chars().take(400).collect::<String>()
                );
            }
            for (field, n) in answer.fields {
                *all_fields.entry(field).or_insert(0) += n;
            }
        }
    }
    println!("\n== fields");
    for (field, n) in all_fields {
        println!("{n:6} {field}");
    }
}
