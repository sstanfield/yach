//! One request to a model server, and its answer as it arrives.
//!
//! There are three ways to connect: TCP, TLS, and the program curl for `https` without
//! the feature `tls`. All of them give the same bytes, and the same code reads them.
//!
//! A thread of its own does the work. It ends when the [`Answer`] is dropped, which also
//! closes the connection: a server stops writing an answer that nobody wants.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::process::{Pipes, Process};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The most bytes of all header lines.
const MAX_HEAD: u64 = 64 * 1024;

/// Pieces that may wait to be read.
const QUEUE: usize = 64;

const JSON: &str = "application/json";
const STREAM: &str = "text/event-stream";

/// How long curl has to end after `SIGTERM`.
const TERM: Duration = Duration::from_millis(200);

/// Where a server is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub tls: bool,
    host: String,
    port: u16,
    /// Without a `/` at the end.
    path: String,
}

impl Target {
    pub fn parse(url: &str) -> Result<Self, String> {
        let wrong = |why: &str| format!("{url:?} is no address of a server: {why}");
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| wrong("it has to start with http:// or https://"))?;
        let tls = match scheme {
            "http" => false,
            "https" => true,
            _ => return Err(wrong("it has to start with http:// or https://")),
        };
        // All of it goes into lines of a request.
        if !rest.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(wrong("it has a character that does not belong there"));
        }
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        if path.contains(['?', '#']) || authority.contains(['@', '?', '#']) {
            return Err(wrong("it can only have a host, a port and a path"));
        }
        // An IPv6 address is in brackets.
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => {
                (host, Some(port.parse().map_err(|_| wrong("the port"))?))
            }
            _ => (authority, None),
        };
        if host.is_empty() {
            return Err(wrong("there is no host"));
        }
        Ok(Self {
            tls,
            host: host.into(),
            port: port.unwrap_or(if tls { 443 } else { 80 }),
            path: path.trim_end_matches('/').into(),
        })
    }

    fn bare_host(&self) -> &str {
        self.host.trim_start_matches('[').trim_end_matches(']')
    }

    /// As in the address: with the port only if it is not the usual one.
    pub fn authority(&self) -> String {
        match (self.tls, self.port) {
            (true, 443) | (false, 80) => self.host.clone(),
            _ => format!("{}:{}", self.host, self.port),
        }
    }

    fn url(&self, path: &str) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{}{path}", self.authority(), self.path)
    }
}

/// A part of an answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece {
    /// The status, the first piece. And how long to wait before the next request, if the
    /// server says so.
    Status(u16, Option<Duration>),
    Data(Vec<u8>),
    /// The answer is complete.
    End,
}

/// What can be closed to end a connection.
enum Line {
    Connecting,
    Socket(TcpStream),
    Program(Process),
    Dropped,
}

type SharedLine = Arc<Mutex<Line>>;

fn close(line: Line) {
    match line {
        Line::Socket(socket) => drop(socket.shutdown(Shutdown::Both)),
        Line::Program(process) => drop(process.stop(Duration::ZERO, TERM)),
        Line::Connecting | Line::Dropped => {}
    }
}

/// Say what to close. False if nobody wants the answer any more.
fn opened(shared: &SharedLine, line: Line) -> bool {
    let mut now = shared.lock().unwrap_or_else(PoisonError::into_inner);
    if matches!(*now, Line::Dropped) {
        drop(now);
        close(line);
        return false;
    }
    *now = line;
    true
}

/// An answer that arrives.
pub struct Answer {
    pieces: Receiver<Result<Piece, String>>,
    line: SharedLine,
}

impl Answer {
    /// The next piece, `None` if there is none in this time. The error is for the user.
    pub fn next(&self, wait: Duration) -> Option<Result<Piece, String>> {
        match self.pieces.recv_timeout(wait) {
            Ok(piece) => Some(piece),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Err("the connection ended".into())),
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        let mut line = self.line.lock().unwrap_or_else(PoisonError::into_inner);
        let line = std::mem::replace(&mut *line, Line::Dropped);
        close(line);
    }
}

/// Send JSON. Returns at once.
pub fn post(target: &Target, path: &str, key: Option<&str>, body: Vec<u8>) -> Answer {
    start(target, path, key, Some(body))
}

/// Ask for something. Returns at once.
pub fn get(target: &Target, path: &str, key: Option<&str>) -> Answer {
    start(target, path, key, None)
}

/// With a body it is a `POST`, else a `GET`.
fn start(target: &Target, path: &str, key: Option<&str>, body: Option<Vec<u8>>) -> Answer {
    let (sender, pieces) = mpsc::sync_channel(QUEUE);
    let line = Arc::new(Mutex::new(Line::Connecting));
    let answer = Answer {
        pieces,
        line: Arc::clone(&line),
    };
    let (target, path) = (target.clone(), path.to_string());
    let key = key.map(str::to_string);
    thread::spawn(move || {
        let done = if target.tls && cfg!(not(feature = "tls")) {
            by_curl(
                &target,
                &path,
                key.as_deref(),
                body.as_deref(),
                &line,
                &sender,
            )
        } else {
            by_socket(
                &target,
                &path,
                key.as_deref(),
                body.as_deref(),
                &line,
                &sender,
            )
        };
        let _ = sender.send(done.map(|()| Piece::End));
    });
    answer
}

fn connect(target: &Target) -> Result<TcpStream, String> {
    let name = target.authority();
    let addresses = (target.bare_host(), target.port)
        .to_socket_addrs()
        .map_err(|err| format!("cannot find {name}: {err}"))?;
    let mut last = format!("cannot find {name}: no address");
    for address in addresses {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(socket) => return Ok(socket),
            Err(err) => last = format!("cannot connect to {name}: {err}"),
        }
    }
    Err(last)
}

fn by_socket(
    target: &Target,
    path: &str,
    key: Option<&str>,
    body: Option<&[u8]>,
    line: &SharedLine,
    sender: &SyncSender<Result<Piece, String>>,
) -> Result<(), String> {
    let socket = connect(target)?;
    let to_close = socket.try_clone().map_err(|err| err.to_string())?;
    if !opened(line, Line::Socket(to_close)) {
        return Ok(());
    }
    let _ = socket.set_nodelay(true);
    let (method, accept) = match body {
        Some(_) => ("POST", STREAM),
        None => ("GET", JSON),
    };
    let mut request = format!(
        "{method} {}{path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: yach\r\nConnection: close\r\n\
         Accept: {accept}\r\n",
        target.path,
        target.authority(),
    );
    if let Some(body) = body {
        let length = body.len();
        request.push_str(&format!(
            "Content-Type: {JSON}\r\nContent-Length: {length}\r\n"
        ));
    }
    if let Some(key) = key {
        request.push_str(&format!("Authorization: Bearer {key}\r\n"));
    }
    request.push_str("\r\n");
    let mut request = request.into_bytes();
    request.extend_from_slice(body.unwrap_or_default());
    if target.tls {
        exchange(secure(target, socket)?, target, &request, sender)
    } else {
        exchange(socket, target, &request, sender)
    }
}

fn exchange(
    mut stream: impl Read + Write,
    target: &Target,
    request: &[u8],
    sender: &SyncSender<Result<Piece, String>>,
) -> Result<(), String> {
    let sent = stream.write_all(request).and_then(|()| stream.flush());
    // A server that refuses may answer before it has read everything.
    match (sent, read_answer(BufReader::new(stream), sender)) {
        (_, Ok(())) => Ok(()),
        (Err(err), Err(_)) => Err(format!("cannot send to {}: {err}", target.authority())),
        (Ok(()), Err(why)) => Err(why),
    }
}

#[cfg(feature = "tls")]
fn secure(target: &Target, socket: TcpStream) -> Result<impl Read + Write + use<>, String> {
    use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, pki_types};

    let wrong = |err: &dyn std::fmt::Display| {
        format!("no secure connection to {}: {err}", target.authority())
    };
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| wrong(&err))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = pki_types::ServerName::try_from(target.bare_host().to_string())
        .map_err(|err| wrong(&err))?;
    let mut connection =
        ClientConnection::new(Arc::new(config), name).map_err(|err| wrong(&err))?;
    let mut socket = socket;
    // Here, so that a wrong certificate is called that.
    while connection.is_handshaking() {
        connection
            .complete_io(&mut socket)
            .map_err(|err| wrong(&err))?;
    }
    Ok(StreamOwned::new(connection, socket))
}

/// Nobody gets here: curl does it.
#[cfg(not(feature = "tls"))]
fn secure(_: &Target, _: TcpStream) -> Result<TcpStream, String> {
    Err("this yach was built without https".into())
}

/// A text in the configuration of curl.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// curl does not take longer lines in its configuration than 10 MB.
const MAX_CONFIG: usize = 4 * 1024 * 1024;

/// A body for curl that is too large for its configuration. Only the user can read it.
struct BodyFile(PathBuf);

impl BodyFile {
    fn new(body: &[u8]) -> Result<Self, String> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("yach-{}-request-{number}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let failed = |err| format!("cannot write the request for curl: {err}");
        let mut options = OpenOptions::new();
        let options = options.write(true).create_new(true).mode(0o600);
        let mut file = options.open(&path).map_err(failed)?;
        let this = Self(path);
        file.write_all(body).map_err(failed)?;
        Ok(this)
    }
}

impl Drop for BodyFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// curl gets everything on stdin: arguments can be seen by all users.
fn by_curl(
    target: &Target,
    path: &str,
    key: Option<&str>,
    body: Option<&[u8]>,
    line: &SharedLine,
    sender: &SyncSender<Result<Piece, String>>,
) -> Result<(), String> {
    let command: Vec<String> =
        "curl -q -sS -N -i -g --raw --http1.1 --suppress-connect-headers -K -"
            .split(' ')
            .map(str::to_string)
            .collect();
    let (process, pipes) = Process::start(&command, Path::new("/"), &[])
        .map_err(|err| format!("cannot run curl, which this yach needs for https: {err}"))?;
    if !opened(line, Line::Program(process)) {
        return Ok(());
    }
    let Pipes {
        mut stdin,
        stdout,
        stderr,
    } = pipes;
    let mut config = format!(
        "url = {}\nconnect-timeout = {}\nheader = \"Expect:\"\nheader = \"User-Agent: yach\"\n\
         header = \"Accept: {}\"\n",
        quoted(&target.url(path)),
        CONNECT_TIMEOUT.as_secs(),
        if body.is_some() { STREAM } else { JSON },
    );
    if let Some(key) = key {
        let header = quoted(&format!("Authorization: Bearer {key}"));
        config.push_str(&format!("header = {header}\n"));
    }
    // Removed when curl is done with it.
    let mut file = None;
    if let Some(body) = body {
        let body = if body.len() > MAX_CONFIG {
            let path = &file.insert(BodyFile::new(body)?).0;
            quoted(&format!("@{}", path.display()))
        } else {
            // JSON is always UTF-8.
            quoted(&String::from_utf8_lossy(body))
        };
        config.push_str(&format!(
            "header = \"Content-Type: {JSON}\"\ndata-binary = {body}\n"
        ));
    }
    // It reads all of this before it does anything.
    let _ = stdin.write_all(config.as_bytes());
    drop(stdin);
    let said = start_of(stderr);
    let result = read_answer(BufReader::new(stdout), sender);
    let said = said.join().unwrap_or_default();
    match said.trim() {
        "" => result,
        said => Err(format!("cannot reach {}: {said}", target.authority())),
    }
}

/// The first part of what comes. All of it is read, at the same time as something else, or
/// the other side would wait for us.
fn start_of(mut from: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut start = Vec::new();
        let _ = from.by_ref().take(4096).read_to_end(&mut start);
        let _ = io::copy(&mut from, &mut io::sink());
        String::from_utf8_lossy(&start).into_owned()
    })
}

/// A line without its end.
fn read_line(reader: &mut impl BufRead, left: &mut u64) -> Result<String, String> {
    let mut line = Vec::new();
    let read = reader
        .take(*left)
        .read_until(b'\n', &mut line)
        .map_err(|err| format!("the connection broke: {err}"))?;
    *left -= read as u64;
    if line.pop() != Some(b'\n') {
        return Err(if *left == 0 {
            "the server sends too many headers".into()
        } else {
            "the server ended the connection too early".into()
        });
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

fn read_answer(
    mut reader: impl BufRead,
    sender: &SyncSender<Result<Piece, String>>,
) -> Result<(), String> {
    let mut left = MAX_HEAD;
    let (mut chunked, mut length, mut later);
    let status = loop {
        (chunked, length, later) = (false, None, None);
        let first = read_line(&mut reader, &mut left)?;
        let mut words = first.split_ascii_whitespace();
        let status = words
            .next()
            .filter(|version| version.starts_with("HTTP/"))
            .and_then(|_| words.next()?.parse::<u16>().ok())
            .ok_or("this is not a web server, its answer is not HTTP")?;
        loop {
            let line = read_line(&mut reader, &mut left)?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').unwrap_or((&line, ""));
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "transfer-encoding" => {
                    chunked = value.to_ascii_lowercase().ends_with("chunked");
                }
                "content-length" => {
                    length = Some(value.parse::<u64>().map_err(|_| "a wrong Content-Length")?);
                }
                "retry-after" => later = value.parse().ok().map(Duration::from_secs),
                _ => {}
            }
        }
        // 1xx come before the real one.
        if status >= 200 {
            break status;
        }
    };
    let send = |piece| sender.send(Ok(piece)).is_ok();
    if !send(Piece::Status(status, later)) {
        return Ok(());
    }
    if !chunked {
        return copy(&mut reader, length, &send).map(drop);
    }
    loop {
        // The size in hex, and extensions that nobody uses.
        let line = read_line(&mut reader, &mut 1024)?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size, 16).map_err(|_| "a wrong size of a chunk")?;
        if size == 0 {
            return Ok(());
        }
        if !copy(&mut reader, Some(size), &send)? {
            return Ok(());
        }
        if !read_line(&mut reader, &mut 1024)?.is_empty() {
            return Err("a chunk is longer than its size".into());
        }
    }
}

/// Pass on this many bytes, or all there are, as they come. False if nobody wants them.
fn copy(
    reader: &mut impl BufRead,
    length: Option<u64>,
    send: &impl Fn(Piece) -> bool,
) -> Result<bool, String> {
    let mut left = length.unwrap_or(u64::MAX);
    while left > 0 {
        let bytes = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            // Without a length the end of the connection is the end, also a rude one.
            Err(err) if length.is_none() && err.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(true);
            }
            Err(err) => return Err(format!("the connection broke: {err}")),
        };
        if bytes.is_empty() {
            return match length {
                None => Ok(true),
                Some(_) => Err("the server ended the connection too early".into()),
            };
        }
        let count = bytes.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let part = bytes.get(..count).unwrap_or_default().to_vec();
        reader.consume(count);
        left -= count as u64;
        if !send(Piece::Data(part)) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    const LIMIT: Duration = Duration::from_secs(20);

    #[test]
    fn addresses() {
        let parse = |url: &str| Target::parse(url).map(|t| (t.tls, t.authority(), t.port, t.path));
        let ok = |tls, name: &str, port, path: &str| Ok((tls, name.into(), port, path.into()));
        assert_eq!(
            parse("http://127.0.0.1:8000/v1"),
            ok(false, "127.0.0.1:8000", 8000, "/v1")
        );
        assert_eq!(
            parse("https://a.b/api/v1/"),
            ok(true, "a.b", 443, "/api/v1")
        );
        assert_eq!(parse("http://[::1]:80"), ok(false, "[::1]", 80, ""));
        assert_eq!(parse("http://[::1]/v1"), ok(false, "[::1]", 80, "/v1"));
        for wrong in [
            "",
            "localhost:8000",
            "ftp://x",
            "http://",
            "http://:80",
            "http://a:b/",
            "http://a:99999",
            "http://u:p@a/",
            "http://a/b?c",
            "http://a/\r\nX: y",
            "http://a b/",
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }

    /// All pieces of an answer that is these bytes.
    fn read(answer: &[u8]) -> (u16, Vec<u8>, Result<(), String>) {
        let (sender, pieces) = mpsc::sync_channel(100_000);
        let end = read_answer(answer, &sender);
        let (mut status, mut data) = (0, Vec::new());
        for piece in pieces.try_iter() {
            match piece.unwrap() {
                Piece::Status(code, _) => status = code,
                Piece::Data(part) => data.extend(part),
                Piece::End => {}
            }
        }
        (status, data, end)
    }

    #[test]
    fn framings() {
        for (answer, status, data) in [
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n1;x=y\r\nd\r\n0\r\n\r\n",
                200,
                "abcd",
            ),
            (
                "HTTP/1.1 404 No\r\ncontent-length: 2\r\n\r\nabcd",
                404,
                "ab",
            ),
            ("HTTP/1.0 200\nX: y\n\nrest", 200, "rest"),
            (
                "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 x\r\n\r\n",
                201,
                "",
            ),
        ] {
            assert_eq!(
                read(answer.as_bytes()),
                (status, data.into(), Ok(())),
                "{answer:?}"
            );
        }
        for wrong in [
            "",
            "SSH-2.0-x\r\n\r\n",
            "HTTP/1.1\r\n\r\n",
            "HTTP/1.1 200 OK\r\nX",
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc",
            "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\nabc",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabc",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nabc",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nabc\r\n0\r\n\r\n",
        ] {
            assert!(read(wrong.as_bytes()).2.is_err(), "{wrong:?}");
        }
        let endless = format!("HTTP/1.1 200 OK\r\nX: {}", "x".repeat(100_000));
        assert!(read(endless.as_bytes()).2.unwrap_err().contains("too many"));
    }

    /// Any cut and any changed byte of a recorded answer is an error or less data.
    #[test]
    fn broken_bytes_are_no_panic() {
        let whole = include_bytes!("../../../../tests/fixtures/chat/omlx-calls.http");
        let (_, data, end) = read(whole);
        assert!(end.is_ok() && data.ends_with(b"data: [DONE]\n\n"));
        for at in (0..whole.len()).step_by(7) {
            let _ = read(&whole[..at]);
            let mut changed = whole.to_vec();
            changed[at] ^= 0x15;
            let _ = read(&changed);
        }
    }

    #[test]
    fn dropping_it_closes_the_connection() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let answer = post(
            &Target::parse(&url).unwrap(),
            "/x",
            Some("k"),
            b"{}".to_vec(),
        );
        let (mut socket, _) = server.accept().unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"{}") {
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let request = String::from_utf8(request).unwrap();
        assert!(request.starts_with("POST /x HTTP/1.1\r\n"), "{request}");
        assert!(
            request.contains("\r\nAuthorization: Bearer k\r\n"),
            "{request}"
        );
        socket.write_all(b"HTTP/1.1 200 OK\r\n\r\nab").unwrap();
        assert_eq!(answer.next(LIMIT), Some(Ok(Piece::Status(200, None))));
        assert_eq!(answer.next(LIMIT), Some(Ok(Piece::Data(b"ab".into()))));
        assert_eq!(answer.next(Duration::from_millis(20)), None);
        let start = Instant::now();
        drop(answer);
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn nobody_is_there() {
        // Not one that was free a moment ago: another test may have it now.
        let target = Target::parse("http://127.0.0.1:1").unwrap();
        let answer = post(&target, "/x", None, Vec::new());
        let error = answer.next(LIMIT).unwrap().unwrap_err();
        assert!(error.starts_with("cannot connect to 127.0.0.1"), "{error}");
    }

    #[test]
    fn long_errors_of_curl() {
        let (reader, mut writer) = io::pipe().unwrap();
        let said = start_of(reader);
        // More than a pipe holds, and cut inside of a character.
        let text = format!("why{}", "\u{e4}".repeat(200_000));
        writer.write_all(text.as_bytes()).unwrap();
        drop(writer);
        let said = said.join().unwrap();
        assert!(said.starts_with("why\u{e4}") && said.len() < 5000);
    }

    /// The way that is taken for https without the feature `tls`, here without TLS.
    #[test]
    fn curl_gives_the_same() {
        // The second one does not fit into its configuration.
        for lines in [20_000, 1_000_000] {
            curl_with(lines);
        }
    }

    fn curl_with(lines: usize) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = Target::parse(&format!("http://{}/v1", server.local_addr().unwrap())).unwrap();
        let body = "{\"a\": \"\\\"\\\\ \u{e4}\\n\"}\n".repeat(lines);
        let expected = body.clone();
        let serve = thread::spawn(move || {
            let (socket, _) = server.accept().unwrap();
            // H10: everybody can see the arguments of a program.
            let mut ps = std::process::Command::new("ps");
            let ps = ps.args(["-axww", "-o", "command="]).output().unwrap();
            let ps = String::from_utf8_lossy(&ps.stdout).into_owned();
            assert!(ps.contains("--suppress-connect-headers"));
            assert!(!ps.contains("Bearer k\"\\"));
            let mut reader = BufReader::new(socket);
            let (mut head, mut length) = (String::new(), 0);
            while !head.ends_with("\r\n\r\n") {
                let from = head.len();
                reader.read_line(&mut head).unwrap();
                if let Some(n) = head[from..].strip_prefix("Content-Length: ") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut got = vec![0; length];
            reader.read_exact(&mut got).unwrap();
            assert_eq!(String::from_utf8(got).unwrap(), expected);
            let answer = include_bytes!("../../../../tests/fixtures/chat/omlx-text.http");
            reader.get_mut().write_all(answer).unwrap();
            head
        });
        let (sender, pieces) = mpsc::sync_channel(1000);
        let line = Arc::new(Mutex::new(Line::Connecting));
        by_curl(
            &target,
            "/x",
            Some("k\"\\"),
            Some(body.as_bytes()),
            &line,
            &sender,
        )
        .unwrap();
        let head = serve.join().unwrap();
        assert!(head.starts_with("POST /v1/x HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("Authorization: Bearer k\"\\\r\n"), "{head}");
        assert_eq!(pieces.recv().unwrap(), Ok(Piece::Status(200, None)));
        drop(sender);
        let data = pieces.iter().flat_map(|piece| match piece.unwrap() {
            Piece::Data(data) => data,
            other => panic!("{other:?}"),
        });
        let expected = read(include_bytes!(
            "../../../../tests/fixtures/chat/omlx-text.http"
        ))
        .1;
        assert_eq!(data.collect::<Vec<_>>(), expected);
        // Its own words when it does not work.
        let error = by_curl(&target, "/x", None, Some(b"{}"), &line, &sender_of()).unwrap_err();
        assert!(error.contains("curl"), "{error}");
    }

    /// Both ways ask in the same words, and send no body.
    #[test]
    fn asking_for_something() {
        for by_program in [false, true] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1", server.local_addr().unwrap());
            let target = Target::parse(&url).unwrap();
            let serve = thread::spawn(move || {
                let mut reader = BufReader::new(server.accept().unwrap().0);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut head).unwrap() > 0);
                }
                let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]";
                reader.get_mut().write_all(answer).unwrap();
                head.to_lowercase()
            });
            let (sender, pieces) = mpsc::sync_channel(10);
            let line = Arc::new(Mutex::new(Line::Connecting));
            let way = if by_program { by_curl } else { by_socket };
            way(&target, "/models", Some("k"), None, &line, &sender).unwrap();
            let head = serve.join().unwrap();
            assert!(head.starts_with("get /v1/models http/1.1\r\n"), "{head}");
            assert!(head.contains("\r\naccept: application/json\r\n"), "{head}");
            assert!(head.contains("\r\nauthorization: bearer k\r\n"), "{head}");
            assert!(!head.contains("content-"), "{head}");
            assert_eq!(pieces.recv().unwrap(), Ok(Piece::Status(200, None)));
            assert_eq!(pieces.recv().unwrap(), Ok(Piece::Data(b"[]".into())));
        }
    }

    fn sender_of() -> SyncSender<Result<Piece, String>> {
        mpsc::sync_channel(10).0
    }
}
