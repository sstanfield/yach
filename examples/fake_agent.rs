//! An agent for tests: speaks ACP and does what the prompt says, good or bad.
#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a panic is one more way for an agent to fail"
)]

use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

thread_local! {
    /// The session of the prompt.
    static SESSION: RefCell<String> = RefCell::default();
}

fn send(message: Value) {
    let mut out = io::stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

fn update(update: Value) {
    let session = SESSION.with_borrow(Clone::clone);
    let params = json!({"sessionId": session, "update": update});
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
        "ask" | "ask soon" => {
            if text == "ask soon" {
                say("tick ");
                thread::sleep(Duration::from_secs(2));
            }
            let options = json!([
                {"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                {"optionId": "no", "name": "No", "kind": "reject_once"}
            ]);
            send(
                json!({"jsonrpc": "2.0", "id": "ask-1", "method": "session/request_permission",
                "params": {"sessionId": SESSION.with_borrow(Clone::clone), "options": options,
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
            match input.recv_timeout(Duration::from_millis(5)) {
                Ok(message) if is(&message, "session/cancel") => return cancelled,
                Ok(message) if is(&message, "_session/steering") => {
                    let result = json!({"outcome": "injected"});
                    send(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
                    let text = message["params"]["prompt"][0]["text"].as_str().unwrap();
                    if text == "later" {
                        // Nothing more is said: it is not read in this turn.
                        loop {
                            if is(&input.recv().unwrap(), "session/cancel") {
                                return cancelled;
                            }
                        }
                    }
                    if text == "enough" {
                        return done;
                    }
                    say(&format!("\nI heard {text}\n"));
                }
                _ => {}
            }
        },
        "flood" => {
            for n in 0..rest.parse::<u32>().unwrap() {
                say(&format!("{n}\n"));
            }
        }
        // Nothing of this is in the protocol.
        "edit" => update(json!({"sessionUpdate": "tool_call", "toolCallId": "e",
            "title": "edit", "kind": "edit", "status": "completed",
            "locations": [{"path": "src/a.rs"}]})),
        "code" => say("Like this:\n\n```rust\nfn a() {}\n```\n"),
        "where" => say(&format!("in {}", SESSION.with_borrow(Clone::clone))),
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

/// The settings, for the modes that need them.
fn options(mode: &str, current: &str, effort: &str) -> Value {
    if !["options", "forgets", "no-list"].contains(&mode) {
        return Value::Null;
    }
    let choice = |v: &str, what: &str| json!({"value": v, "name": v, "description": what});
    json!([{"id": "m", "name": "Mode", "category": "mode", "type": "select",
        "currentValue": current,
        "options": [choice("ask", "Ask first"), choice("trust", "Never ask")]},
        {"id": "e", "name": "Effort", "category": "thought_level", "type": "select",
        "currentValue": effort, "options": [choice("low", "Quick"), choice("high", "Slow")]}])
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
    let mut sessions = 0;
    let mut mode_now = "ask".to_string();
    let mut effort = "low".to_string();
    while let Ok(message) = input.recv() {
        let id = message["id"].clone();
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" if mode == "mute" => continue,
            "initialize" => json!({
                "protocolVersion": if mode == "v2" { 2 } else { 1 },
                "agentCapabilities": {"loadSession": true, "sessionCapabilities":
                    if mode == "slow-list" { json!({"list": {}, "delete": {}}) }
                    else { json!({"list": {}}) }},
                "agentInfo": {"name": "fake", "version": "1"},
                "_meta": {"steering": {"supported": mode == "steer"}},
                "authMethods": [{"id": "x", "name": "X", "description": "Run `fake login`"}],
            }),
            "session/new" if mode == "signed-out" => {
                let error = json!({"code": -32000, "message": "Authentication required"});
                send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
                continue;
            }
            "session/new" => {
                sessions += 1;
                mode_now = "ask".to_string();
                json!({"sessionId": format!("s{sessions}"), "configOptions": options(&mode, &mode_now, &effort)})
            }
            "session/list" if mode == "no-list" => {
                let error = json!({"code": -32603, "message": "the disk is gone"});
                send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
                continue;
            }
            "session/list" if mode == "slow-list" => {
                thread::sleep(Duration::from_secs(1));
                let one = |name: &&str| json!({"sessionId": name, "cwd": "/x", "title": name});
                let all = ["alpha", "beta", "gamma", "delta"];
                json!({"sessions": all.iter().map(one).collect::<Vec<_>>()})
            }
            "session/delete" => {
                // The test does several things in this time.
                thread::sleep(Duration::from_secs(4));
                json!({})
            }
            "session/list" => json!({"sessions": [
                {"sessionId": "old", "cwd": params["cwd"].as_str().unwrap_or("/elsewhere"),
                 "title": "an old one", "updatedAt": "2026-12-01T10:20:30Z"},
                {"sessionId": "gone", "cwd": "/elsewhere", "title": "a lost one"},
            ]}),
            "session/load" if params["sessionId"] == "gone" || mode == "forgets" => {
                let error = json!({"code": -32602, "message": "no such session"});
                send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
                continue;
            }
            "session/load" => {
                let session = params["sessionId"].as_str().unwrap();
                let say = |kind: &str, text: &str| {
                    let content = json!({"type": "text", "text": text});
                    let update = json!({"sessionUpdate": kind, "content": content});
                    let params = json!({"sessionId": session, "update": update});
                    send(json!({"jsonrpc": "2.0", "method": "session/update", "params": params}));
                };
                say("user_message_chunk", "old question");
                say("agent_message_chunk", "old answer");
                if session != "old" {
                    // Late words of another session are nobody's business.
                    let content = json!({"type": "text", "text": "stray words"});
                    let update =
                        json!({"sessionUpdate": "agent_message_chunk", "content": content});
                    let params = json!({"sessionId": "stray", "update": update});
                    send(json!({"jsonrpc": "2.0", "method": "session/update", "params": params}));
                }
                json!({"configOptions": options(&mode, &mode_now, &effort)})
            }
            "session/set_config_option" => {
                let is_effort = params["configId"] == "e";
                let option = if is_effort {
                    &mut effort
                } else {
                    &mut mode_now
                };
                *option = params["value"].as_str().unwrap().to_string();
                json!({"configOptions": options(&mode, &mode_now, &effort)})
            }
            "session/prompt" => {
                let text = params["prompt"][0]["text"].as_str().unwrap().to_string();
                if text == "error" {
                    let error = json!({"code": -32603, "message": "Internal error",
                        "data": "no model"});
                    send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
                    continue;
                }
                SESSION.with_borrow_mut(|s| *s = params["sessionId"].as_str().unwrap().into());
                prompt(&text, &input)
            }
            // Notifications that come too late, and answers.
            _ => continue,
        };
        send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
}
