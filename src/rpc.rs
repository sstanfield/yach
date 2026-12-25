//! JSON-RPC 2.0 over lines of text, as used by ACP and by MCP over stdio.

use std::io::{self, BufRead};

use serde_json::{Value, json};

/// The method is not supported.
pub const METHOD_NOT_FOUND: i64 = -32601;

/// The error object of a response.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    /// Extra information, if it is text.
    pub data: Option<String>,
}

/// A message from the other side.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: Value,
        result: Result<Value, RpcError>,
    },
}

/// Parse one line. The error says what is wrong with it, without its content.
pub fn parse(line: &[u8]) -> Result<Message, String> {
    message(serde_json::from_slice(line).map_err(|err| format!("not JSON: {err}"))?)
}

/// The messages of a line that can be a batch. Only the MCP of 2025-03-26 has them.
pub fn parse_batch(line: &[u8]) -> Vec<Result<Message, String>> {
    match serde_json::from_slice(line) {
        Ok(Value::Array(all)) => all.into_iter().map(message).collect(),
        Ok(one) => vec![message(one)],
        Err(err) => vec![Err(format!("not JSON: {err}"))],
    }
}

fn message(value: Value) -> Result<Message, String> {
    let Value::Object(mut object) = value else {
        return Err("not a JSON object".into());
    };
    let id = object.remove("id");
    if let Some(method) = object.remove("method") {
        let Value::String(method) = method else {
            return Err("the method is not a string".into());
        };
        let params = object.remove("params").unwrap_or(Value::Null);
        return Ok(match id {
            Some(id) => Message::Request { id, method, params },
            None => Message::Notification { method, params },
        });
    }
    let Some(id) = id else {
        return Err("neither a method nor an id".into());
    };
    let result = match (object.remove("error"), object.remove("result")) {
        (Some(error), _) if !error.is_null() => Err(RpcError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: text(&error, "message").unwrap_or_else(|| "unknown error".into()),
            data: text(&error, "data"),
        }),
        (_, Some(result)) => Ok(result),
        _ => return Err("a response without result or error".into()),
    };
    Ok(Message::Response { id, result })
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn line(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// A request as a line to send.
pub fn request(id: u64, method: &str, params: Value) -> Vec<u8> {
    line(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
}

/// A notification as a line to send.
pub fn notification(method: &str, params: Value) -> Vec<u8> {
    line(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
}

/// The answer to a request as a line to send.
pub fn response(id: &Value, result: Value) -> Vec<u8> {
    line(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// The refusal of a request as a line to send.
pub fn error_response(id: &Value, code: i64, message: &str) -> Vec<u8> {
    line(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
}

/// What [`read_line`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnd {
    /// The buffer has a line, without the newline.
    Line,
    /// The end. The buffer has what came after the last newline.
    Eof,
    /// The line is longer than allowed, the buffer has its start. The next call
    /// returns the rest of the same line, as if it were another one. That is fine for
    /// text, but a message is lost and what follows is none: give up then.
    TooLong,
}

/// Read a line of at most max bytes into buf, which is cleared first.
pub fn read_line(reader: &mut impl BufRead, buf: &mut Vec<u8>, max: usize) -> io::Result<LineEnd> {
    buf.clear();
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(LineEnd::Eof);
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let part = newline.unwrap_or(available.len());
        let room = max - buf.len();
        if part > room {
            buf.extend(available.iter().take(room));
            reader.consume(room);
            return Ok(LineEnd::TooLong);
        }
        buf.extend(available.iter().take(part));
        reader.consume(part + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(LineEnd::Line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn messages() {
        assert_eq!(
            parse(br#"{"jsonrpc":"2.0","id":"a","method":"m","params":{"x":1}}"#),
            Ok(Message::Request {
                id: json!("a"),
                method: "m".into(),
                params: json!({"x": 1})
            })
        );
        assert_eq!(
            parse(br#"{"method":"m"}"#),
            Ok(Message::Notification {
                method: "m".into(),
                params: Value::Null
            })
        );
        // Some agents send both.
        assert_eq!(
            parse(br#"{"id":1,"result":null,"error":null}"#),
            Ok(Message::Response {
                id: json!(1),
                result: Ok(Value::Null)
            })
        );
        assert_eq!(
            parse(br#"{"id":1,"error":{"code":-32000,"message":"no","data":{"a":1}}}"#),
            Ok(Message::Response {
                id: json!(1),
                result: Err(RpcError {
                    code: -32000,
                    message: "no".into(),
                    data: None
                })
            })
        );
    }

    #[test]
    fn bad_messages() {
        let deep = "[".repeat(100_000);
        for bad in [
            "",
            "hello",
            "[]",
            "{}",
            "1",
            r#"{"id":1}"#,
            r#"{"method":1}"#,
            r#"{"id":1,"method":"m""#,
            deep.as_str(),
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad:.20}");
        }
        assert!(parse(b"{\"method\":\"\xff\"}").is_err());
        let err = parse(br#"{"secret"}"#).unwrap_err();
        assert!(!err.contains("secret"), "{err}");
    }

    #[test]
    fn sent_lines_parse_back() {
        // A newline in the content must not end the line.
        let sent = request(7, "m", json!({"t": "a\nb"}));
        assert_eq!(sent.iter().filter(|b| **b == b'\n').count(), 1);
        let Ok(Message::Request { id, params, .. }) = parse(&sent) else {
            panic!("a request");
        };
        assert_eq!((id, params), (json!(7), json!({"t": "a\nb"})));
        assert!(matches!(
            parse(&notification("m", Value::Null)),
            Ok(Message::Notification { .. })
        ));
        assert!(matches!(
            parse(&response(&json!("x"), json!({}))),
            Ok(Message::Response { result: Ok(_), .. })
        ));
        assert!(matches!(
            parse(&error_response(&json!(1), METHOD_NOT_FOUND, "no")),
            Ok(Message::Response { result: Err(_), .. })
        ));
    }

    #[test]
    fn lines() {
        // A tiny buffer, so that lines span several reads.
        let mut reader = BufReader::with_capacity(3, &b"hello\n\n12345678\nrest"[..]);
        let mut buf = Vec::new();
        let mut next = |max| {
            let end = read_line(&mut reader, &mut buf, max).unwrap();
            (end, String::from_utf8(buf.clone()).unwrap())
        };
        assert_eq!(next(5), (LineEnd::Line, "hello".into()));
        assert_eq!(next(5), (LineEnd::Line, String::new()));
        assert_eq!(next(8), (LineEnd::Line, "12345678".into()));
        assert_eq!(next(8), (LineEnd::Eof, "rest".into()));
        assert_eq!(next(8), (LineEnd::Eof, String::new()));
        let mut reader = BufReader::with_capacity(3, &b"123456\n"[..]);
        let end = read_line(&mut reader, &mut buf, 5).unwrap();
        assert_eq!(end, LineEnd::TooLong);
        assert_eq!(buf, b"12345");
        let end = read_line(&mut reader, &mut buf, 5).unwrap();
        assert_eq!((end, buf.as_slice()), (LineEnd::Line, &b"6"[..]));
    }
}
