//! An MCP server for tests, good or bad. The first argument says which protocol it speaks:
//! `old`, `new`, or another word for a way to fail at the start.
#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a panic is one more way for a server to fail"
)]

use std::io::{self, BufRead, Write};
use std::process::exit;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const VERSION: &str = "io.modelcontextprotocol/protocolVersion";

fn send(message: &Value) {
    let mut out = io::stdout().lock();
    // Who asked may be gone.
    if writeln!(out, "{message}")
        .and_then(|()| out.flush())
        .is_err()
    {
        exit(0);
    }
}

fn forever() -> ! {
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

/// The next message, also written to the file in `MCP_LOG`.
fn receive() -> Value {
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).unwrap() == 0 {
        exit(0);
    }
    if let Some(log) = std::env::var_os("MCP_LOG") {
        let mut options = std::fs::OpenOptions::new();
        let mut log = options.create(true).append(true).open(log).unwrap();
        log.write_all(line.as_bytes()).unwrap();
    }
    serde_json::from_str(&line).unwrap()
}

fn answer(id: &Value, result: Value) {
    let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
    match std::env::args().nth(1).as_deref() {
        Some("batch") => {
            let note = json!({"jsonrpc": "2.0", "method": "notifications/message"});
            send(&json!([note, message]));
        }
        _ => send(&message),
    }
}

fn refuse(id: &Value, code: i64, message: &str) {
    send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
}

fn text(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

fn list(cursor: &Value) -> Value {
    let tool = |name: &str| {
        json!({"name": name, "description": format!("does {name}"), "inputSchema": {
            "type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
            "annotations": {"readOnlyHint": true}})
    };
    // Two pages, and the cursor is a text that looks like nothing.
    match cursor.as_str() {
        None => {
            let names = ["echo", "write", "fail", "slow", "die", "flood", "env"];
            json!({"tools": names.map(tool), "nextCursor": ""})
        }
        Some(_) => {
            let any = json!({"name": "any.thing", "inputSchema": {"type": "object"}});
            json!({"tools": [tool("again"), tool("ask"), tool("big"), tool("line"), tool("deaf"), any]})
        }
    }
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    match mode.as_str() {
        "silent" => forever(),
        "dead" => {
            eprintln!("no\x1b[31m database");
            exit(3);
        }
        "noise" => loop {
            send(
                &json!({"jsonrpc": "2.0", "method": "notifications/message", "params": "x"
                .repeat(10_000)}),
            );
        },
        "strange" => println!("Welcome to this server!"),
        _ => {}
    }
    let is_new = mode == "new";
    if !is_new {
        let first = receive();
        if first["method"] != "initialize" {
            // As some do that wait for this one.
            forever();
        }
        assert!(first["params"]["capabilities"].is_object());
        let version = match mode.as_str() {
            "future" => "2099-01-01",
            "batch" => "2025-03-26",
            _ => "2025-06-18",
        };
        let info = json!({"name": "test", "version": "1"});
        let result =
            json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": info});
        answer(&first["id"], result);
        assert_eq!(receive()["method"], "notifications/initialized");
        // What this one may ask.
        send(&json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}));
        send(&json!({"jsonrpc": "2.0", "id": 1, "method": "roots/list"}));
    }
    let mut again = 0;
    loop {
        let message = receive();
        let (id, params) = (&message["id"], &message["params"]);
        if message.get("method").is_none() {
            assert!(!is_new, "a response to a server that asked nothing");
            let is_ping = *id == json!("p") && message["result"] == json!({});
            assert!(is_ping || message["error"]["code"] == -32601, "{message}");
            continue;
        }
        if id.is_null() {
            continue;
        }
        if is_new {
            if message["method"] == "initialize" {
                refuse(id, -32601, "Method not found");
                continue;
            }
            let meta = &params["_meta"];
            let has_all = meta[VERSION] == "2026-07-28"
                && meta["io.modelcontextprotocol/clientCapabilities"].is_object();
            if !has_all {
                refuse(id, -32602, "Invalid params: _meta");
                continue;
            }
        }
        match message["method"].as_str().unwrap() {
            "server/discover" if is_new => answer(
                id,
                json!({"resultType": "complete", "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}}, "ttlMs": 0, "cacheScope": "private"}),
            ),
            "tools/list" => answer(id, list(&params["cursor"])),
            "tools/call" => call(id, params, &mut again),
            _ => refuse(id, -32601, "Method not found"),
        }
    }
}

fn call(id: &Value, params: &Value, again: &mut u32) {
    let argument = params["arguments"]["text"].as_str().unwrap_or_default();
    match params["name"].as_str().unwrap() {
        "echo" => answer(id, text(argument)),
        "write" => answer(
            id,
            match std::fs::write(argument, "x") {
                Ok(()) => text("written"),
                Err(err) => {
                    let mut result = text(&err.to_string());
                    result["isError"] = true.into();
                    result
                }
            },
        ),
        "fail" => refuse(id, -32602, "Unknown tool: fail"),
        "slow" => {}
        "die" => {
            eprintln!("it was too much");
            exit(1);
        }
        "flood" => loop {
            send(
                &json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": "x"
                .repeat(100_000)}),
            );
        },
        "env" => answer(
            id,
            text(&std::env::var(argument).unwrap_or("not set".into())),
        ),
        "again" => {
            *again += 1;
            // Only what it said itself comes back.
            let state = params["requestState"].as_str().unwrap_or("0");
            let count: u32 = state.parse().unwrap();
            let result = match count {
                2 => {
                    json!({"resultType": "complete", "content": [{"type": "text", "text": "after 2"}]})
                }
                _ => {
                    json!({"resultType": "input_required", "requestState": (count + 1).to_string()})
                }
            };
            answer(id, result);
        }
        "ask" => {
            let wants = json!({"name": {"method": "elicitation/create", "params": {}}});
            answer(
                id,
                json!({"resultType": "input_required", "inputRequests": wants}),
            );
        }
        "big" => answer(id, text(&"a line of text\n".repeat(100_000))),
        "line" => {
            let mut out = io::stdout().lock();
            while out.write_all(&[b'x'; 65536]).is_ok() {}
            exit(0);
        }
        "deaf" => forever(),
        _ => answer(id, text(&params["arguments"].to_string())),
    }
}
