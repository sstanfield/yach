//! The Responses API of OpenAI. The parser is the one of `chat.rs`: it takes these events too.
//!
//! The conversation is kept by us and not by the server (`store: false`), as with every other
//! one. For that the server wants its own items back, unchanged and in their order: its
//! thoughts are in them, encrypted.

use serde_json::{Map, Value, json};

use super::chat::{self, Count, Delta, Fault, Parser, RawCall};

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

impl Parser {
    /// Take an event if it is one of this API, or a whole answer.
    pub(super) fn responses_event(
        &mut self,
        event: &Value,
        deltas: &mut Vec<Delta>,
    ) -> Option<Result<(), Fault>> {
        if text(event, "object") == "response" {
            return Some(self.response(event, deltas));
        }
        let kind = text(event, "type");
        if kind == "error" {
            let error = event.get("error").filter(|error| !error.is_null());
            return Some(Err(fault(error.unwrap_or(event))));
        }
        match kind.strip_prefix("response.")? {
            "output_item.added" => {
                self.has_text = false;
                if event.pointer("/item/type") == Some(&"message".into()) {
                    self.paragraph(deltas);
                }
            }
            "output_text.delta" | "refusal.delta" => {
                self.has_text = true;
                self.content(text(event, "delta"), deltas);
            }
            "reasoning_summary_part.added" => {
                if !self.reply.thoughts.is_empty() {
                    self.thought("\n\n", deltas);
                }
            }
            "reasoning_summary_text.delta" | "reasoning_text.delta" => {
                self.has_text = true;
                self.thought(text(event, "delta"), deltas);
            }
            "output_item.done" => {
                if let Some(item) = event.get("item") {
                    self.item(item, deltas);
                }
            }
            "completed" | "incomplete" | "failed" => {
                if let Some(response) = event.get("response") {
                    return Some(self.response(response, deltas));
                }
            }
            _ => {}
        }
        Some(Ok(()))
    }

    /// Of several messages each one is a paragraph.
    fn paragraph(&mut self, deltas: &mut Vec<Delta>) {
        if !self.reply.text.is_empty() && !self.reply.text.ends_with("\n\n") {
            self.content("\n\n", deltas);
        }
    }

    fn thought(&mut self, text: &str, deltas: &mut Vec<Delta>) {
        chat::add(&mut self.reply.thoughts, text, Delta::Thought, deltas);
    }

    /// The end, with everything.
    fn response(&mut self, response: &Value, deltas: &mut Vec<Delta>) -> Result<(), Fault> {
        if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
            return Err(fault(error));
        }
        if self.reply.extra.is_empty() {
            // It was not sent item by item.
            for item in response["output"].as_array().into_iter().flatten() {
                self.has_text = false;
                self.item(item, deltas);
            }
        }
        if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
            let number = |name| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
            self.reply.count = Some(Count {
                read: number("input_tokens"),
                written: number("output_tokens"),
            });
        }
        let why = response.pointer("/incomplete_details/reason");
        let why = why.and_then(Value::as_str).unwrap_or("stop");
        self.reply.finish = Some(why.into());
        self.is_done = true;
        Ok(())
    }

    /// Something that the model has made, complete.
    fn item(&mut self, item: &Value, deltas: &mut Vec<Delta>) {
        self.reply.extra.push(item.clone());
        let texts = |name: &str| -> Vec<String> {
            let parts = item.get(name).and_then(Value::as_array);
            let text = |part: &Value| {
                let text = part.get("text").or(part.get("refusal"))?;
                text.as_str().map(str::to_string)
            };
            parts.into_iter().flatten().filter_map(text).collect()
        };
        match text(item, "type") {
            "function_call" => self.reply.calls.push(RawCall {
                id: text(item, "call_id").into(),
                name: text(item, "name").into(),
                arguments: text(item, "arguments").into(),
            }),
            "message" if !self.has_text => {
                self.paragraph(deltas);
                self.content(&texts("content").concat(), deltas);
            }
            "reasoning" if !self.has_text => {
                let thoughts = [texts("summary"), texts("content")].concat();
                self.thought(&thoughts.join("\n\n"), deltas);
            }
            _ => {}
        }
    }
}

fn fault(error: &Value) -> Fault {
    let code = text(error, "code");
    let said = match (text(error, "message"), code) {
        ("", "") => error.to_string(),
        ("", code) => code.into(),
        (said, _) => said.into(),
    };
    let status = match code {
        "rate_limit_exceeded" => 429,
        "slow_down" => 429,
        "server_is_overloaded" => 503,
        "server_error" => 500,
        // Other servers have a number, or say it in the type.
        "" => chat::status_of(error).unwrap_or(500),
        // About the request: it would be the same again.
        _ => chat::status_of(error).unwrap_or(400),
    };
    Fault::Server(said, Some(status))
}

/// The body of a request of this API, from one for chat completions. An answer of this server has
/// its items in `items`, all the others are made of what everybody understands. With `thoughts` the
/// next request can have those of this answer.
pub fn body(chat: Map<String, Value>, items: Vec<Option<Vec<Value>>>, thoughts: bool) -> Value {
    let mut body = Map::new();
    let mut input = Vec::new();
    let mut items = items.into_iter();
    for (name, value) in chat {
        match (name.as_str(), value) {
            ("messages", Value::Array(messages)) => {
                for message in messages {
                    let own = items.next().flatten();
                    if message["role"] == "system" {
                        body.insert("instructions".into(), message["content"].clone());
                    } else {
                        add_message(&message, own, &mut input);
                    }
                }
            }
            ("tools", Value::Array(tools)) => {
                let tools = tools.into_iter().map(|mut tool| {
                    let mut tool = tool["function"].take();
                    tool["type"] = "function".into();
                    // Without this the server wants to have every argument.
                    tool["strict"] = false.into();
                    tool
                });
                body.insert("tools".into(), tools.collect());
            }
            // The number of tokens is always there.
            ("stream_options", _) => {}
            (_, value) => {
                body.insert(name, value);
            }
        }
    }
    body.insert("input".into(), input.into());
    body.insert("store".into(), false.into());
    if thoughts {
        // Otherwise they come without what is needed to send them back.
        body.insert("include".into(), json!([ENCRYPTED]));
    }
    Value::Object(body)
}

const ENCRYPTED: &str = "reasoning.encrypted_content";

/// The server refuses a request since this model has no such thoughts.
pub fn has_no_encrypted(why: &str) -> bool {
    let why = why.to_lowercase();
    // The second one is about the thoughts of another model, which go with the conversation.
    (why.contains("encrypted") && why.contains("not supported"))
        || why.contains("reasoning input items")
}

/// The same request, without encrypted thoughts and without asking for them.
pub fn without_encrypted(body: &[u8]) -> Vec<u8> {
    let Ok(mut request) = serde_json::from_slice::<Value>(body) else {
        return body.to_vec();
    };
    if let Some(include) = request.get_mut("include").and_then(Value::as_array_mut) {
        include.retain(|name| name != ENCRYPTED);
    }
    if let Some(input) = request.get_mut("input").and_then(Value::as_array_mut) {
        input.retain(|item| item["encrypted_content"].is_null());
    }
    request.to_string().into_bytes()
}

/// What the user adds to requests can be as for chat completions here too.
pub fn with_effort(body: &mut Map<String, Value>) {
    if let Some(effort) = body.remove("reasoning_effort") {
        let reasoning = body.entry("reasoning").or_insert_with(|| json!({}));
        if let Some(reasoning) = reasoning.as_object_mut() {
            reasoning.insert("effort".into(), effort);
        }
    }
}

fn add_message(message: &Value, own: Option<Vec<Value>>, input: &mut Vec<Value>) {
    let content = &message["content"];
    match text(message, "role") {
        "tool" => input.push(json!({"type": "function_call_output",
                                    "call_id": message["tool_call_id"], "output": content})),
        "assistant" => {
            let calls = message["tool_calls"].as_array();
            let calls: Vec<_> = calls.into_iter().flatten().collect();
            if let Some(own) = own.and_then(|own| with_ids(own, &calls)) {
                input.extend(own.into_iter().filter(is_whole));
                return;
            }
            if content.is_string() {
                input.push(json!({"type": "message", "role": "assistant", "content": content}));
            }
            input.extend(calls.into_iter().map(|call| {
                json!({"type": "function_call", "call_id": call["id"],
                       "name": call["function"]["name"],
                       "arguments": call["function"]["arguments"]})
            }));
        }
        role => {
            let part = |part: &Value| match text(part, "type") {
                "image_url" => {
                    json!({"type": "input_image", "image_url": part["image_url"]["url"]})
                }
                _ => json!({"type": "input_text", "text": part["text"]}),
            };
            let content = match content.as_array() {
                Some(parts) => parts.iter().map(part).collect(),
                None => content.clone(),
            };
            input.push(json!({"type": "message", "role": role, "content": content}));
        }
    }
}

/// Thoughts that the server has only kept for itself are of no use to it here.
fn is_whole(item: &Value) -> bool {
    let has = |name: &str| match &item[name] {
        Value::Array(list) => !list.is_empty(),
        other => !other.is_null(),
    };
    text(item, "type") != "reasoning" || has("encrypted_content") || has("content")
}

/// With our own ids of the calls, which are those of the results. `None` if these are other
/// calls. One that was repaired goes back like that: a server can refuse the broken one, again
/// and again.
fn with_ids(mut items: Vec<Value>, calls: &[&Value]) -> Option<Vec<Value>> {
    let mut calls = calls.iter();
    for item in &mut items {
        if text(item, "type") == "function_call" {
            let call = calls.next()?;
            item["call_id"] = call["id"].clone();
            let kept = &call["function"];
            let is_fine = serde_json::from_str::<Value>(text(item, "arguments"));
            let is_fine = is_fine.is_ok_and(|arguments| arguments.is_object());
            if !is_fine || item["name"] != kept["name"] {
                item["name"] = kept["name"].clone();
                item["arguments"] = kept["arguments"].clone();
            }
        }
    }
    calls.next().is_none().then_some(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::model::chat::Reply;

    fn read(events: &[Value]) -> Result<(Reply, Vec<Delta>), Fault> {
        let mut parser = Parser::new(None);
        let mut deltas = Vec::new();
        for event in events {
            let name = text(event, "type");
            // The server names each event twice.
            let lines = format!("event: {name}\ndata: {event}\n\n");
            for part in lines.as_bytes().chunks(7) {
                deltas.extend(parser.feed(part)?);
            }
        }
        let is_done = parser.is_done();
        let (reply, last) = parser.finish()?;
        assert!(is_done);
        deltas.extend(last);
        Ok((reply, deltas))
    }

    fn items() -> [Value; 4] {
        let message = |phase: &str, text: &str| {
            json!({"type": "message", "role": "assistant", "phase": phase,
                   "content": [{"type": "output_text", "text": text}]})
        };
        [
            json!({"type": "reasoning", "id": "r", "encrypted_content": "E",
                   "summary": [{"type": "summary_text", "text": "hm"}]}),
            message("commentary", "I look"),
            message("final_answer", "at it"),
            json!({"type": "function_call", "id": "f", "call_id": "c", "name": "read",
                   "arguments": "{\"path\":\"x\"}"}),
        ]
    }

    fn end(kind: &str, more: Value) -> Value {
        let mut response = json!({"object": "response", "error": null, "output": items(),
            "usage": {"input_tokens": 7, "output_tokens": 3}});
        response
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        json!({"type": format!("response.{kind}"), "response": response})
    }

    fn check(reply: &Reply, deltas: &[Delta]) {
        assert_eq!(reply.text, "I look\n\nat it");
        assert_eq!(reply.thoughts, "hm");
        assert_eq!(reply.thoughts_field, None);
        assert_eq!(reply.extra, items());
        let call = RawCall {
            id: "c".into(),
            name: "read".into(),
            arguments: "{\"path\":\"x\"}".into(),
        };
        assert_eq!(reply.calls, [call]);
        assert_eq!(
            reply.count,
            Some(Count {
                read: 7,
                written: 3
            })
        );
        assert!(!reply.is_cut());
        let shown = deltas.iter().filter_map(|delta| match delta {
            Delta::Text(text) => Some(text.as_str()),
            Delta::Thought(_) => None,
        });
        assert_eq!(shown.collect::<String>(), reply.text);
    }

    #[test]
    fn an_answer() {
        let mut events = vec![json!({"type": "response.created", "response": {"error": null}})];
        for (at, item) in items().into_iter().enumerate() {
            events.push(
                json!({"type": "response.output_item.added", "output_index": at,
                               "item": {"type": item["type"]}}),
            );
            let delta = |kind: &str, text: &str| json!({"type": kind, "delta": text});
            match at {
                0 => events.extend([
                    json!({"type": "response.reasoning_summary_part.added"}),
                    delta("response.reasoning_summary_text.delta", "h"),
                    delta("response.reasoning_summary_text.delta", "m"),
                ]),
                1 => events.extend([
                    delta("response.output_text.delta", "I "),
                    delta("response.output_text.delta", "look"),
                    json!({"type": "response.output_text.done", "text": "I look"}),
                ]),
                // Without a delta it is only in the item.
                2 => {}
                _ => events.push(delta("response.function_call_arguments.delta", "{")),
            }
            events.push(json!({"type": "response.output_item.done", "item": item}));
        }
        events.push(end("completed", json!({})));
        let (reply, deltas) = read(&events).unwrap();
        check(&reply, &deltas);

        // Everything at the end, and an answer that is no stream.
        let last = end("completed", json!({}));
        let (reply, deltas) = read(std::slice::from_ref(&last)).unwrap();
        check(&reply, &deltas);
        let mut parser = Parser::new(None);
        parser
            .feed(last["response"].to_string().as_bytes())
            .unwrap();
        let (reply, deltas) = parser.finish().unwrap();
        check(&reply, &deltas);
    }

    #[test]
    fn answers_that_do_not_end_well() {
        let why = |reason: &str| json!({"incomplete_details": {"reason": reason}});
        let (reply, _) = read(&[end("incomplete", why("max_output_tokens"))]).unwrap();
        assert!(reply.is_cut());
        let (reply, _) = read(&[end("incomplete", why("content_filter"))]).unwrap();
        assert_eq!(reply.finish.as_deref(), Some("content_filter"));

        let error = |code: &str| json!({"error": {"code": code, "message": "no"}});
        for (event, status) in [
            (end("failed", error("server_error")), 500),
            (end("failed", error("rate_limit_exceeded")), 429),
            (end("failed", error("server_is_overloaded")), 503),
            (end("failed", error("slow_down")), 429),
            (end("failed", error("invalid_prompt")), 400),
            (
                json!({"type": "error", "error": {"code": null, "message": "no",
                                                  "type": "invalid_request_error"}}),
                400,
            ),
            (
                json!({"type": "error", "error": {"code": 422, "message": "no"}}),
                422,
            ),
            (
                json!({"type": "error", "error": {"type": "overloaded_error", "message": "no"}}),
                500,
            ),
            (
                json!({"type": "error", "code": "server_error", "message": "no"}),
                500,
            ),
            (
                json!({"type": "error", "error": {"code": "invalid_prompt", "message": "no"}}),
                400,
            ),
        ] {
            let fault = read(&[event]).unwrap_err();
            assert_eq!(fault, Fault::Server("no".into(), Some(status)));
        }
        // The connection ends too early.
        let mut parser = Parser::new(None);
        let event = json!({"type": "response.output_text.delta", "delta": "x"});
        parser
            .feed(format!("data: {event}\n\n").as_bytes())
            .unwrap();
        assert!(matches!(parser.finish(), Err(Fault::Cut(_))));
    }

    #[test]
    fn a_broken_call_goes_back_repaired() {
        let item = |name: &str, arguments: &str| json!({"type": "function_call", "call_id": "x", "name": name, "arguments": arguments});
        let call = json!({"id": "c", "function": {"name": "read", "arguments": "{}"}});
        for (own, name, arguments) in [
            (item("read<|x|>", "{\"a\": 1}"), "read", "{}"),
            (item("read", "{\"path\": "), "read", "{}"),
            // Without need it stays as it was, word by word.
            (item("read", "{ \"a\": 1 }"), "read", "{ \"a\": 1 }"),
        ] {
            let sent = with_ids(vec![own], &[&call]).unwrap();
            let mut expected = item(name, arguments);
            expected["call_id"] = json!("c");
            assert_eq!(sent, [expected]);
        }
    }

    #[test]
    fn a_model_without_encrypted_thoughts() {
        assert!(has_no_encrypted(
            "Encrypted content is not supported with this model."
        ));
        assert!(has_no_encrypted(
            "Reasoning input items can only be provided to a reasoning model"
        ));
        assert!(!has_no_encrypted("The encrypted content is not valid"));
        let own = json!({"type": "reasoning", "encrypted_content": "E"});
        let user = json!({"type": "message", "role": "user", "content": "x"});
        let body = json!({"include": [ENCRYPTED, "other"], "input": [own, user]});
        let sent = without_encrypted(body.to_string().as_bytes());
        let sent: Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(sent, json!({"include": ["other"], "input": [user]}));
        assert_eq!(without_encrypted(b"{}"), b"{}");
    }
}
