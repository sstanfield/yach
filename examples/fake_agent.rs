//! An agent for tests: speaks ACP and does what the prompt says, good or bad.
#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a panic is one more way for an agent to fail"
)]

use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

fn send(message: Value) {
    let mut out = io::stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

fn update(update: Value) {
    let params = json!({"sessionId": "s1", "update": update});
    send(json!({"jsonrpc": "2.0", "method": "session/update", "params": params}));
}

fn say(text: &str) {
    let content = json!({"type": "text", "text": text});
    update(json!({"sessionUpdate": "agent_message_chunk", "content": content}));
}

fn is(message: &Value, method: &str) -> bool {
    message["method"] == method
}

/// Do what the prompt says. Returns the result for it.
fn prompt(text: &str, input: &Receiver<Value>) -> Value {
    let (word, rest) = text.split_once(' ').unwrap_or((text, ""));
    let done = json!({"stopReason": "end_turn"});
    let cancelled = json!({"stopReason": "cancelled"});
    match word {
        "hello" => {
            say("hello ");
            say("there");
        }
        // The rest is JSON for the text.
        "say" => say(serde_json::from_str::<Value>(rest)
            .unwrap()
            .as_str()
            .unwrap()),
        "tool" => {
            update(json!({"sessionUpdate": "tool_call", "toolCallId": "t", "title": "ls"}));
            update(
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "t",
                "status": "completed"}),
            );
        }
        "ask" => {
            let options = json!([
                {"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                {"optionId": "no", "name": "No", "kind": "reject_once"}
            ]);
            send(
                json!({"jsonrpc": "2.0", "id": "ask-1", "method": "session/request_permission",
                "params": {"sessionId": "s1", "options": options,
                "toolCall": {"toolCallId": "t", "title": "rm -rf /tmp/x"}}}),
            );
            loop {
                let message = input.recv().unwrap();
                if message["id"] == "ask-1" {
                    let outcome = &message["result"]["outcome"];
                    if outcome["outcome"] == "cancelled" {
                        return cancelled;
                    }
                    say(&format!(
                        "answer: {}",
                        outcome["optionId"].as_str().unwrap()
                    ));
                    return done;
                }
            }
        }
        // Until it is cancelled.
        "slow" => loop {
            say("tick ");
            if let Ok(message) = input.recv_timeout(Duration::from_millis(5))
                && is(&message, "session/cancel")
            {
                return cancelled;
            }
        },
        "flood" => {
            for n in 0..rest.parse::<u32>().unwrap() {
                say(&format!("{n}\n"));
            }
        }
        // Nothing of this is in the protocol.
        "unknown" => {
            update(json!({"sessionUpdate": "from_the_future", "x": 1}));
            update(json!([1]));
            send(json!({"jsonrpc": "2.0", "method": "new/thing"}));
            send(json!({"jsonrpc": "2.0", "id": 77, "result": {}}));
            println!("not json");
            send(json!({"jsonrpc": "2.0", "id": 5, "method": "fs/read_text_file"}));
            let refused = input.recv().unwrap();
            say(&format!("{}", refused["error"]["code"]));
        }
        // A process in a group of its own that holds our stderr open.
        "spawn" => {
            let mut sh = Command::new("sh");
            sh.args(["-c", "set -m; trap '' TERM; sleep 300 >&2 & echo $!"]);
            let out = sh.stdout(Stdio::piped()).stderr(Stdio::inherit()).output();
            say(String::from_utf8(out.unwrap().stdout).unwrap().trim());
        }
        // Reads nothing more: the input channel is full after this, then the pipe.
        "deaf" => loop {
            say("still here");
            thread::sleep(Duration::from_millis(1));
        },
        "silent" => loop {
            thread::sleep(Duration::from_secs(1));
        },
        "garbage" => loop {
            println!("garbage");
        },
        "huge" => {
            let mut out = io::stdout().lock();
            let part = [b'x'; 1024 * 1024];
            while out.write_all(&part).is_ok() {}
        }
        "exit" => {
            eprintln!("last words");
            std::process::exit(rest.parse().unwrap());
        }
        "abort" => std::process::abort(),
        _ => say(&format!("you said: {text}")),
    }
    done
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    // Small, so that an agent that does not work through its input stops reading.
    let (sender, input) = mpsc::sync_channel::<Value>(1);
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            sender
                .send(serde_json::from_str(&line.unwrap()).unwrap())
                .unwrap();
        }
        // stdin is closed. A good agent ends now, also during a prompt.
        if std::env::args().nth(1).as_deref() != Some("stubborn") {
            std::process::exit(0);
        }
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    });
    while let Ok(message) = input.recv() {
        let id = message["id"].clone();
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" if mode == "mute" => continue,
            "initialize" => json!({
                "protocolVersion": if mode == "v2" { 2 } else { 1 },
                "agentCapabilities": {"loadSession": true, "sessionCapabilities": {"list": {}}},
                "agentInfo": {"name": "fake", "version": "1"},
                "authMethods": [{"id": "x", "name": "X", "description": "Run `fake login`"}],
            }),
            "session/new" if mode == "signed-out" => {
                let error = json!({"code": -32000, "message": "Authentication required"});
                send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
                continue;
            }
            "session/new" => json!({"sessionId": "s1"}),
            "session/prompt" => {
                let text = params["prompt"][0]["text"].as_str().unwrap().to_string();
                if text == "error" {
                    let error = json!({"code": -32603, "message": "Internal error",
                        "data": "no model"});
                    send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
                    continue;
                }
                prompt(&text, &input)
            }
            // Notifications that come too late, and answers.
            _ => continue,
        };
        send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
}
