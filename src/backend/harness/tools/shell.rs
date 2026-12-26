//! Run a command.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read as _, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    Intent, Job, MAX_BYTES, MAX_LINES, Need, Output, Place, Spec, TICK, Tool, ToolError, text_of,
};
use crate::backend::harness::places;
use crate::backend::harness::sandbox::{self, State};
use crate::model::ToolKind;
use crate::process::Process;

pub const TIMEOUT: u64 = 120;
pub const MAX_TIMEOUT: u64 = 3600;

/// From `SIGTERM` to `SIGKILL`. A cancelled turn has to end within a second.
pub const TERM: Duration = Duration::from_millis(300);

/// How long to wait for the last output of a command that is gone. A process that left
/// its session can keep the pipe open.
pub const LAST_OUTPUT: Duration = Duration::from_millis(500);

/// How often output is shown, and how much of it at once.
const SHOW: Duration = Duration::from_millis(100);
const MAX_SHOWN: usize = 16 * 1024;

/// The most that is kept in a file.
const MAX_FILE: u64 = 256 * 1024 * 1024;

/// So that programs do not wait for a person or draw for one.
const ENVIRONMENT: [(&str, Option<&str>); 6] = [
    ("PAGER", Some("cat")),
    ("GIT_PAGER", Some("cat")),
    ("GIT_TERMINAL_PROMPT", Some("0")),
    ("GIT_EDITOR", Some("true")),
    ("TERM", Some("dumb")),
    ("NO_COLOR", Some("1")),
];

/// What is different in the environment of a program that yach starts for the model.
pub fn environment(place: &Place, sandboxed: State) -> Vec<(&str, Option<&str>)> {
    let mut env = ENVIRONMENT.to_vec();
    env.extend(place.hidden.iter().map(|name| (name.as_str(), None)));
    let temp = place.temp.as_deref().and_then(Path::to_str);
    env.extend(temp.map(|dir| ("TMPDIR", Some(dir))));
    env.push(("YACH_MODEL", Some(&place.model)));
    if sandboxed != State::Off {
        // The one of clang and Swift is in a place that cannot be changed.
        env.extend(places::clang_cache().map(|dir| (places::CLANG_CACHE, Some(dir))));
        // With the socket of the user's tmux or pitter a command could start others outside.
        env.extend([("TMUX", None), ("TMUX_TMPDIR", temp), ("PITTER", None)]);
    }
    env
}

pub struct Shell(Spec);

impl Shell {
    pub fn new() -> Self {
        Self(Spec {
            name: "shell".into(),
            description: "Run a command with sh in the project directory. Each call is a new \
                          shell without input, and what it leaves running is stopped. For a server \
                          or a long build use background: it goes on, and the tool job looks after \
                          it."
            .into(),
            input: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout": {"type": "integer", "description": "Seconds, 120 if not given"},
                    "background": {"type": "boolean"}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            kind: ToolKind::Execute,
        })
    }
}

/// The argument `timeout`.
pub fn seconds(args: &Value, usual: u64, most: u64) -> Result<u64, ToolError> {
    match args.get("timeout") {
        None => Ok(usual),
        Some(value) => value
            .as_u64()
            .filter(|seconds| (1..=most).contains(seconds))
            .ok_or_else(|| ToolError(format!("timeout must be from 1 to {most} seconds."))),
    }
}

/// Whether it goes on while the model does something else.
pub fn is_background(args: &Value) -> bool {
    args.get("background").and_then(Value::as_bool) == Some(true)
}

/// Something from the threads that watch a command.
enum Seen {
    Output(Vec<u8>),
    /// Nobody can write any more.
    PipeEnded,
    Exited,
}

impl Tool for Shell {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn view(&self, args: &Value, _: &Place) -> Intent {
        let command = text_of(args, "command");
        let mut input = vec![("command".to_string(), command.to_string())];
        // In the background it does not count.
        let seconds = args.get("timeout").and_then(Value::as_u64);
        if let Some(seconds) = seconds.filter(|_| !is_background(args)) {
            input.push(("timeout".into(), format!("{seconds} s")));
        }
        let mut title = command.to_string();
        if is_background(args) {
            input.push((
                "background".into(),
                "it goes on until the session ends".into(),
            ));
            title.push_str(" (in the background)");
        }
        Intent {
            input,
            ..Intent::new(title, Need::Run)
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let command = text_of(args, "command");
        if command.trim().is_empty() {
            return Err(ToolError("The command is empty.".into()));
        }
        if command.contains('\0') {
            return Err(ToolError("The command has a zero byte.".into()));
        }
        seconds(args, TIMEOUT, MAX_TIMEOUT)?;
        Ok(Intent {
            exact: command.into(),
            ..self.view(args, place)
        })
    }

    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError> {
        if is_background(args) {
            let mut text = job.place.jobs.start(&intent.exact, job.place)?;
            if args.get("timeout").is_some() {
                text.push_str("\n[timeout does not count in the background]");
            }
            return Ok(Output::text(text));
        }
        let seconds = seconds(args, TIMEOUT, MAX_TIMEOUT)?;
        let command = ["sh", "-c", &intent.exact].map(str::to_string);
        execute(command.into(), job.place.sandboxed, seconds, None, job)
    }
}

/// Run what the user has typed. That needs no question and no sandbox: it is what they could
/// do in any other terminal.
pub fn run_for_user(command: &str, job: &Job) -> Result<Output, ToolError> {
    if command.contains('\0') {
        return Err(ToolError("The command has a zero byte.".into()));
    }
    let command = ["sh", "-c", command].map(str::to_string);
    execute(command.into(), State::Off, MAX_TIMEOUT, None, job)
}

/// Run a program until it ends, or is stopped. Without `input` it gets none.
pub fn execute(
    command: Vec<String>,
    sandboxed: State,
    seconds: u64,
    input: Option<Vec<u8>>,
    job: &Job,
) -> Result<Output, ToolError> {
    let command = job.place.sandbox.command(sandboxed, command, job.place);
    let command = command.map_err(ToolError)?;
    let started = {
        let env = environment(job.place, sandboxed);
        Process::start_merged(&command, &job.place.cwd, &env, input)
    };
    let (process, mut pipe) =
        started.map_err(|err| ToolError(format!("Cannot run a command here: {err}.")))?;

    // It has a limit: a command that writes faster than we read has to wait.
    let (sender, seen) = mpsc::sync_channel(16);
    let waiter = process.exit_waiter();
    let exited = sender.clone();
    thread::spawn(move || {
        waiter();
        let _ = exited.send(Seen::Exited);
    });
    thread::spawn(move || {
        let mut buffer = [0; 16 * 1024];
        while let Ok(count @ 1..) = pipe.read(&mut buffer) {
            let part = buffer.get(..count).unwrap_or_default().to_vec();
            if sender.send(Seen::Output(part)).is_err() {
                return;
            }
        }
        let _ = sender.send(Seen::PipeEnded);
    });

    let mut kept = Kept::new(job.place.outputs.as_deref());
    let mut fresh = Fresh::default();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let (mut pipe_ended, mut why) = (false, None);
    loop {
        match seen.recv_timeout(TICK) {
            Ok(Seen::Output(part)) => {
                kept.add(&part);
                fresh.add(&part);
            }
            Ok(Seen::PipeEnded) => pipe_ended = true,
            Ok(Seen::Exited) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        fresh.show(job.live);
        if job.cancel.is_cancelled() {
            why = Some("the user stopped it".to_string());
            break;
        }
        if Instant::now() >= deadline {
            // Models looked for a lock or took a higher limit, and it was an endless loop.
            why = Some(format!(
                "stopped after {seconds} s, the limit, with all it started. If it should be quick, \
                 it hangs: look for an endless loop, or something it waits for"
            ));
            break;
        }
    }
    // Everything it started goes too.
    let status = process.stop(Duration::ZERO, TERM);
    let last = Instant::now() + LAST_OUTPUT;
    while !pipe_ended {
        let left = last.saturating_duration_since(Instant::now());
        match seen.recv_timeout(left) {
            Ok(Seen::Output(part)) => kept.add(&part),
            Ok(Seen::Exited) => {}
            Ok(Seen::PipeEnded) | Err(_) => pipe_ended = true,
        }
    }
    let mut text = kept.finish();
    let end = how_it_ended(why.as_deref(), status);
    let hint = match &why {
        None if end.is_some() => sandbox::hint(sandboxed, &text),
        _ => None,
    };
    match end {
        Some(end) => {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            let hint = hint.map_or(String::new(), |hint| format!("; {hint}"));
            text.push_str(&format!("[{end}{hint}]"));
        }
        None if text.is_empty() => text.push_str("[no output]"),
        None => {}
    }
    Ok(Output {
        text,
        is_stopped: why.is_some(),
        images: Vec::new(),
    })
}

/// `None` if all is well.
pub fn how_it_ended(why: Option<&str>, status: io::Result<ExitStatus>) -> Option<String> {
    match (why, status) {
        (Some(why), _) => Some(why.into()),
        (None, Err(err)) => Some(format!("cannot tell how it ended: {err}")),
        (None, Ok(status)) => match (status.code(), status.signal()) {
            (Some(0), _) => None,
            (Some(code), _) => Some(format!("exit code {code}")),
            (None, signal) => Some(format!("ended by signal {}", signal.unwrap_or(0))),
        },
    }
}

/// Output that was not shown yet.
struct Fresh {
    bytes: Vec<u8>,
    shown: Instant,
}

impl Default for Fresh {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            shown: Instant::now(),
        }
    }
}

impl Fresh {
    fn add(&mut self, part: &[u8]) {
        self.bytes.extend_from_slice(part);
        // Nobody can read more than that in this time.
        let too_many = self.bytes.len().saturating_sub(MAX_SHOWN);
        self.bytes.drain(..too_many);
    }

    fn show(&mut self, live: &dyn Fn(String)) {
        if self.bytes.is_empty() || self.shown.elapsed() < SHOW {
            return;
        }
        self.shown = Instant::now();
        // The last character may not be complete.
        let end = match std::str::from_utf8(&self.bytes) {
            Err(err) if err.error_len().is_none() => err.valid_up_to(),
            _ => self.bytes.len(),
        };
        let part: Vec<u8> = self.bytes.drain(..end).collect();
        if !part.is_empty() {
            live(String::from_utf8_lossy(&part).into_owned());
        }
    }
}

/// A text within the limits: all of it, or its end with the name of a file that has all.
pub fn kept(text: &str, place: &Place) -> String {
    let mut kept = Kept::new(place.outputs.as_deref());
    kept.add(text.as_bytes());
    kept.finish()
}

/// The end of the output, and a file with all of it if that is too long.
#[derive(Debug)]
pub struct Kept {
    dir: Option<PathBuf>,
    /// The end of it. All of it until there is a file.
    tail: Vec<u8>,
    total: u64,
    file: Option<(File, PathBuf)>,
    /// Why there is no file.
    problem: Option<String>,
}

impl Kept {
    pub fn new(dir: Option<&Path>) -> Self {
        Self {
            dir: dir.map(Path::to_path_buf),
            tail: Vec::new(),
            total: 0,
            file: None,
            problem: None,
        }
    }

    pub fn add(&mut self, part: &[u8]) {
        self.total += part.len() as u64;
        self.tail.extend_from_slice(part);
        if self.tail.len() <= 2 * MAX_BYTES {
            // With a file the part has to be in it too.
            if self.file.is_some() {
                self.write(part);
            }
            return;
        }
        if self.file.is_none() {
            self.save();
        } else {
            self.write(part);
        }
        let too_many = self.tail.len() - MAX_BYTES;
        self.tail.drain(..too_many);
    }

    /// Start the file, with everything so far.
    fn save(&mut self) {
        if self.problem.is_some() {
            return;
        }
        let Some(dir) = &self.dir else {
            self.problem = Some("there is no directory for it".into());
            return;
        };
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let made = DirBuilder::new().recursive(true).mode(0o700).create(dir);
        let file = made.and_then(|()| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            loop {
                let number = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = dir.join(format!("output-{}-{number}", std::process::id()));
                match options.open(&path) {
                    // Of an older yach with the same number, and a session can name it.
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    file => break file.map(|file| (file, path)),
                }
            }
        });
        match file {
            Ok((file, path)) => {
                self.file = Some((file, path));
                let all = std::mem::take(&mut self.tail);
                self.write(&all);
                self.tail = all;
            }
            Err(err) => self.problem = Some(format!("it cannot be saved: {err}")),
        }
    }

    fn write(&mut self, part: &[u8]) {
        if self.total > MAX_FILE {
            self.problem.get_or_insert_with(|| {
                format!("the file has only the first {} MiB", MAX_FILE >> 20)
            });
            return;
        }
        if let Some((file, _)) = &mut self.file
            && let Err(err) = file.write_all(part)
        {
            self.problem
                .get_or_insert(format!("it cannot be saved: {err}"));
        }
    }

    /// The text for the model.
    pub fn finish(mut self) -> String {
        let lines = self.tail.iter().filter(|b| **b == b'\n').count();
        let is_long = self.file.is_some()
            || self.problem.is_some()
            || self.tail.len() > MAX_BYTES
            || lines > MAX_LINES;
        if !is_long {
            return String::from_utf8_lossy(&self.tail).into_owned();
        }
        if self.file.is_none() {
            self.save();
        }
        let from = self.tail.len().saturating_sub(MAX_BYTES);
        let tail = self.tail.get(from..).unwrap_or_default();
        // The last lines, and whole ones if there is more than one.
        let ends = tail.iter().enumerate().rev().filter(|(_, b)| **b == b'\n');
        let by_lines = ends.skip(1).nth(MAX_LINES - 1).map_or(0, |(at, _)| at + 1);
        let from = match tail.iter().position(|b| *b == b'\n') {
            _ if by_lines > 0 => by_lines,
            Some(at) if at + 1 < tail.len() => at + 1,
            _ => 0,
        };
        let tail = tail.get(from..).unwrap_or_default();
        let mut place = match &self.file {
            Some((_, path)) => format!("all of it is in {}", path.display()),
            None => String::new(),
        };
        if let Some(problem) = &self.problem {
            let and = if place.is_empty() { "" } else { ", but " };
            place.push_str(&format!("{and}{problem}"));
        }
        format!(
            "[This is the end of {} bytes of output, {place}]\n{}",
            self.total,
            String::from_utf8_lossy(tail)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::Cancel;
    use crate::backend::harness::tools::tests::{Project, run, tool};
    use std::sync::Mutex;

    fn sh(project: &Project, command: &str) -> String {
        run("shell", json!({"command": command}), &project.place)
            .unwrap()
            .text
    }

    #[test]
    fn results() {
        let p = Project::new();
        let dir = p.place.cwd.display();
        assert_eq!(
            sh(&p, "pwd -P; echo x >&2; printf y"),
            format!("{dir}\nx\ny")
        );
        assert_eq!(sh(&p, "true"), "[no output]");
        assert_eq!(sh(&p, "echo a; exit 3"), "a\n[exit code 3]");
        assert_eq!(sh(&p, "printf a; kill -9 $$"), "a\n[ended by signal 9]");
        // Nothing waits for input, and the terminal is not there.
        assert_eq!(
            sh(&p, "cat; read x; echo $? $PAGER; : > /dev/tty || echo none"),
            "1 cat\n".to_string() + &sh(&p, ": > /dev/tty || echo none")
        );
        for (args, part) in [
            (json!({"command": " \n"}), "empty"),
            (json!({"command": "a\0b"}), "zero byte"),
            (json!({"command": "ls", "timeout": 0}), "timeout must be"),
            (
                json!({"command": "ls", "timeout": 99_999}),
                "timeout must be",
            ),
        ] {
            let ToolError(text) = run("shell", args, &p.place).unwrap_err();
            assert!(text.contains(part), "{text}");
        }
    }

    /// H10
    #[test]
    fn keys_stay_with_us() {
        let mut p = Project::new();
        // One that every process has, tests must not change their own environment.
        p.place.hidden = vec!["PATH".into()];
        assert_eq!(
            sh(&p, "/usr/bin/env | /usr/bin/grep -c '^PATH=.*cargo'"),
            "0\n[exit code 1]"
        );
    }

    #[test]
    fn long_output_is_in_a_file() {
        let p = Project::new();
        let all: String = (1..=100_000).map(|n| format!("{n}\n")).collect();
        let text = sh(&p, "seq 1 100000");
        assert!(
            text.len() < MAX_BYTES + 300 && text.ends_with("\n99999\n100000\n"),
            "{}",
            text.len()
        );
        let (note, rest) = text.split_once("]\n").unwrap();
        assert!(note.contains("588895 bytes"), "{note}");
        assert!(
            rest.lines().count() <= MAX_LINES,
            "{}",
            rest.lines().count()
        );
        assert!(all.ends_with(&format!("\n{rest}")), "whole lines");
        let path = note.split(" is in ").nth(1).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), all);
        // The model may read it.
        let args = json!({"path": path, "limit": 1});
        assert_eq!(
            tool("read").plan(&args, &p.place).unwrap().need,
            Need::Nothing
        );

        // Few bytes, many lines. And one line.
        let text = sh(&p, "yes | head -n 2001");
        assert_eq!(text.lines().count(), 2001, "2000 and the note");
        assert_eq!(sh(&p, "yes | head -n 2000").lines().count(), 2000);
        let text = sh(&p, "head -c 200000 /dev/zero | tr '\\0' x");
        assert!(text.len() < MAX_BYTES + 300 && text.ends_with("xxx"));
        // Without a place for it.
        let mut p = Project::new();
        p.place.outputs = None;
        assert!(sh(&p, "seq 1 100000").contains("no directory"));
    }

    /// H9: a flood is neither kept in memory nor passed on.
    #[test]
    fn a_flood() {
        let p = Project::new();
        let shown = Mutex::new((0, 0));
        let live = |part: String| {
            let mut shown = shown.lock().unwrap();
            *shown = (shown.0 + 1, shown.1 + part.len());
        };
        let args = json!({"command": "yes 0123456789 | head -c 100000000"});
        let intent = tool("shell").plan(&args, &p.place).unwrap();
        let cancel = Cancel::default();
        let job = Job {
            cancel: &cancel,
            place: &p.place,
            live: &live,
            is_called: &|| false,
        };
        let start = Instant::now();
        let output = tool("shell").run(&args, &intent, &job).unwrap();
        assert!(output.text.len() < MAX_BYTES + 300);
        let path = output
            .text
            .split(" is in ")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        assert_eq!(std::fs::metadata(path).unwrap().len(), 100_000_000);
        let (times, bytes) = *shown.lock().unwrap();
        let most = start.elapsed().as_millis() / SHOW.as_millis() + 1;
        assert!(
            u128::from(times as u32) <= most && bytes <= times * MAX_SHOWN,
            "{times} {bytes}"
        );
    }

    /// H3: also what ignores `SIGTERM` or went to the background.
    #[test]
    fn it_can_be_stopped() {
        let p = Project::new();
        let script = "trap '' TERM; (trap '' TERM; while :; do sleep 60; done) & \
                      echo $$ $!; while :; do sleep 60; done";
        let args = json!({"command": script});
        let intent = tool("shell").plan(&args, &p.place).unwrap();
        let cancel = Cancel::default();
        let session = Mutex::new(String::new());
        // The first output says that it runs.
        let live = |part: String| {
            session.lock().unwrap().push_str(&part);
            cancel.cancel();
        };
        let job = Job {
            cancel: &cancel,
            place: &p.place,
            live: &live,
            is_called: &|| false,
        };
        let start = Instant::now();
        let output = tool("shell").run(&args, &intent, &job).unwrap();
        assert!(
            output.is_stopped && output.text.ends_with("[the user stopped it]"),
            "{output:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        let started = session.lock().unwrap().clone();
        let started: Vec<_> = started.split_whitespace().collect();
        assert_eq!(started.len(), 2, "{started:?}");
        let left = || {
            let ps = std::process::Command::new("ps")
                .args(["-axo", "pid=,ppid="])
                .output()
                .unwrap();
            let ps = String::from_utf8(ps.stdout).unwrap();
            ps.lines()
                .filter(|l| l.split_whitespace().any(|pid| started.contains(&pid)))
                .count()
        };
        // They are dead, but on a busy machine the system still lists them for a moment.
        while left() > 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "{started:?}");
            std::thread::sleep(Duration::from_millis(20));
        }

        let start = Instant::now();
        let args = json!({"command": "echo a; sleep 60", "timeout": 1});
        let output = run("shell", args, &p.place).unwrap();
        assert!(
            output
                .text
                .starts_with("a\n[stopped after 1 s, the limit, with all it started. If"),
            "{output:?}"
        );
        assert!(output.is_stopped && start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn what_it_leaves_running_does_not_hold_us() {
        let p = Project::new();
        let start = Instant::now();
        assert_eq!(sh(&p, "sleep 60 & echo ok"), "ok\n");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// It is made once, but a command or the system can delete it.
    #[test]
    fn a_new_directory_for_temporary_files() {
        let p = Project::new();
        let temp = p.place.temp.clone().unwrap();
        sh(&p, "rm -rf \"$TMPDIR\"");
        assert!(!temp.exists());
        assert_eq!(sh(&p, "echo a > \"$TMPDIR/a\" && cat \"$TMPDIR/a\""), "a\n");
        let mode = std::os::unix::fs::PermissionsExt::mode(&temp.metadata().unwrap().permissions());
        assert_eq!(mode & 0o777, 0o700);
        // What took its place is not used.
        std::fs::remove_dir_all(&temp).unwrap();
        std::os::unix::fs::symlink(&p.place.cwd, &temp).unwrap();
        let ToolError(why) = run("shell", json!({"command": "ls"}), &p.place).unwrap_err();
        assert!(why.contains("somebody else"), "{why}");
        std::fs::remove_file(&temp).unwrap();
    }

    /// A model gives it out of habit, and a server must not end by that.
    #[test]
    fn no_limit_in_the_background() {
        let p = Project::new();
        let args = json!({"command": "sleep 60", "background": true, "timeout": 1});
        let intent = tool("shell").plan(&args, &p.place).unwrap();
        assert!(intent.input.iter().all(|(name, _)| name != "timeout"));
        let text = run("shell", args, &p.place).unwrap().text;
        assert!(
            text.contains("job 1") && text.contains("does not count"),
            "{text}"
        );
        p.place.jobs.stop(1).unwrap();
    }
}
