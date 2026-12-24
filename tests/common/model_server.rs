//! A server that speaks OpenAI chat completions, with a script for the model.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use yach::backend::harness::Settings;
use yach::backend::harness::model::Model;

/// A part of an answer. It ends as it should unless the last part says something else.
#[derive(Debug, Clone)]
pub enum Say {
    Text(&'static str),
    /// A call: id, name and arguments.
    Call(String, String, String),
    /// The tokens of the request, as the server has counted them.
    Count(usize),
    /// End with this reason instead of the right one.
    Finish(&'static str),
    /// Nothing more until the other side goes away.
    Hang,
    /// Cut the connection.
    Drop,
    /// Instead of everything else: a status and a body.
    Status(u16, &'static str),
    /// Too many requests, try again after so many seconds.
    Later(u64),
    /// These bytes and no more, as a complete answer.
    Raw(Vec<u8>),
}

impl Say {
    pub fn call(name: &str, arguments: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = format!("id{}", NEXT.fetch_add(1, Ordering::Relaxed));
        Self::Call(id, name.into(), arguments.into())
    }
}

/// The role and the text of the last message.
pub fn last(request: &Value) -> (&str, &str) {
    let last = request["messages"].as_array().unwrap().last().unwrap();
    (
        last["role"].as_str().unwrap(),
        last["content"].as_str().unwrap(),
    )
}

type Script = dyn Fn(&Value) -> Vec<Say> + Send + Sync;

#[derive(Clone)]
pub struct ModelServer {
    pub port: u16,
    /// The head and the body of every request.
    requests: Arc<Mutex<Vec<(String, String)>>>,
    /// The answer to `GET /models`, a status and a body. None of these requests is in
    /// `requests`.
    pub models: Arc<Mutex<(u16, String)>>,
    /// Connections that ended while the answer hung.
    pub left: Arc<AtomicUsize>,
}

impl ModelServer {
    pub fn start(script: impl Fn(&Value) -> Vec<Say> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Self {
            port: listener.local_addr().unwrap().port(),
            requests: Arc::default(),
            models: Arc::new(Mutex::new((404, String::new()))),
            left: Arc::default(),
        };
        let script: Arc<Script> = Arc::new(script);
        let this = server.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let (this, script) = (this.clone(), Arc::clone(&script));
                thread::spawn(move || this.serve(stream.unwrap(), &*script));
            }
        });
        server
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    /// For a backend with this model. Does not wait long.
    pub fn settings(&self) -> Settings {
        let model = Model::new("m", &self.url(), "model-id", None).unwrap();
        let mut settings = Settings::new(vec![model]);
        settings.pause = Duration::from_millis(10);
        settings.patience = Duration::from_secs(5);
        settings
    }

    pub fn heads(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.0.clone())
            .collect()
    }

    pub fn bodies(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.1.clone())
            .collect()
    }

    fn serve(&self, stream: TcpStream, script: &Script) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if reader.read_line(&mut head).unwrap_or(0) == 0 {
                return;
            }
        }
        if head.starts_with("GET /v1/models ") {
            let (status, body) = self.models.lock().unwrap().clone();
            let length = body.len();
            let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n\r\n");
            let _ = { &stream }.write_all((head + &body).as_bytes());
            return;
        }
        let lower = head.to_lowercase();
        let length = lower.split("content-length: ").nth(1).unwrap();
        let mut body = vec![0; length.lines().next().unwrap().parse().unwrap()];
        reader.read_exact(&mut body).unwrap();
        let body = String::from_utf8(body).unwrap();
        let request = serde_json::from_str(&body).unwrap();
        self.requests.lock().unwrap().push((head, body));
        // The other side may go away at any time.
        let _ = self.answer(stream, reader, script(&request));
    }

    fn answer(
        &self,
        mut stream: TcpStream,
        mut reader: BufReader<TcpStream>,
        parts: Vec<Say>,
    ) -> std::io::Result<()> {
        if let Some(Say::Later(seconds)) = parts.first() {
            return write!(
                stream,
                "HTTP/1.1 429 X\r\nRetry-After: {seconds}\r\nContent-Length: 0\r\n\r\n"
            );
        }
        if let Some(Say::Status(status, body)) = parts.first() {
            let length = body.len();
            return write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n\r\n{body}"
            );
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Transfer-Encoding: chunked\r\n\r\n"
        )?;
        let mut chunk = |bytes: &[u8]| {
            write!(stream, "{:x}\r\n", bytes.len())?;
            stream.write_all(bytes)?;
            stream.write_all(b"\r\n")
        };
        let mut event = |event: Value| chunk(format!("data: {event}\n\n").as_bytes());
        let mut finish = "stop";
        let mut count = 100;
        let mut calls = 0;
        for part in parts {
            let delta = match part {
                Say::Text(text) => json!({"content": text}),
                Say::Call(id, name, arguments) => {
                    finish = "tool_calls";
                    calls += 1;
                    json!({"tool_calls": [{"index": calls - 1, "id": id, "type": "function",
                           "function": {"name": name, "arguments": arguments}}]})
                }
                Say::Count(tokens) => {
                    count = tokens;
                    continue;
                }
                Say::Finish(reason) => {
                    finish = reason;
                    continue;
                }
                Say::Hang => {
                    let _ = reader.read(&mut [0]);
                    self.left.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                Say::Drop => return Ok(()),
                Say::Raw(bytes) => {
                    if !bytes.is_empty() {
                        chunk(&bytes)?;
                    }
                    return stream.write_all(b"0\r\n\r\n");
                }
                Say::Status(..) | Say::Later(_) => panic!("only as the first part"),
            };
            event(json!({"choices": [{"delta": delta}]}))?;
        }
        event(json!({"choices": [{"delta": {}, "finish_reason": finish}],
                     "usage": {"prompt_tokens": count, "completion_tokens": 10}}))?;
        chunk(b"data: [DONE]\n\n")?;
        stream.write_all(b"0\r\n\r\n")
    }
}
