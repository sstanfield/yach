//! The file of a session: one JSON object on a line, only ever added to. What it has is
//! what the model was told, so a session goes on where it was, also after a crash.

use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read as _, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::image::Image;
use super::tools::TICK;
use crate::clock::{today, utc};
use crate::model::{SessionId, SessionSummary};

/// A file with a larger one was made by a later yach.
const VERSION: u64 = 1;

/// How much of a file is read to find its title.
/// Only a prompt that long needs so much.
const HEAD: u64 = 4 * 1024 * 1024;

const MAX_TITLE: usize = 80;

/// How long another thread of ours may take to leave the session.
const LEAVE: Duration = Duration::from_secs(5);

/// The same before it is deleted. The user waits for that, and it may well be open.
const LEAVE_TO_DELETE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub id: String,
    pub name: String,
    /// JSON that is valid: servers read it again.
    pub arguments: String,
}

/// Data of a server that it wants back as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extra {
    /// `Model::home` of the model that has sent it. Nobody else gets it.
    pub home: String,
    pub items: Vec<Value>,
}

/// Something that the model was told, or said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// By the user.
    Prompt(String),
    /// The user ran a command, without the model. That reads it with the next prompt.
    Ran {
        command: String,
        text: String,
        failed: bool,
    },
    /// By yach, the user does not see it.
    Note(String),
    /// The user added a project, or removed it. The model gets a note.
    Project { dir: PathBuf, added: bool },
    Answer {
        text: String,
        thoughts: String,
        /// The field that thoughts came in, if it was one.
        field: Option<String>,
        /// What it wants to run. Written before anything runs.
        calls: Vec<Call>,
        /// The name of the model.
        model: String,
        /// Tokens in the context after it.
        used: Option<u64>,
        /// What only its server understands and wants back.
        extra: Option<Extra>,
    },
    Result {
        id: String,
        text: String,
        failed: bool,
    },
    /// Something to see, after the results of all calls.
    Image(Image),
    /// The answer of a helper that worked in the background, to the call with this id.
    Helper {
        id: String,
        task: String,
        text: String,
        failed: bool,
    },
    /// The server did not take the images since the last answer.
    Unseen,
    /// Results before the last `keep` messages were left out from here on.
    Cleared { keep: usize },
    /// This took the place of everything before the last `keep` messages.
    Summary { text: String, keep: usize },
    /// The user wants to find the place after the first `to` entries again. Without a name it is
    /// the start of something that will be taken out.
    Mark { name: String, to: usize },
    /// The conversation goes on after the first `to` entries, with this note.
    Back {
        to: usize,
        /// For the user.
        title: String,
        /// Empty if there is nothing to say.
        note: String,
        /// What the model has written of it, for the next note if this one is taken out too.
        kept: String,
    },
    /// A line that cannot be read, or that a newer yach wrote. It keeps the numbers right.
    Lost,
}

impl Entry {
    fn to_json(&self) -> Value {
        match self {
            Self::Prompt(text) => json!({"type": "prompt", "text": text}),
            Self::Note(text) => json!({"type": "note", "text": text}),
            Self::Ran {
                command,
                text,
                failed,
            } => json!({"type": "ran", "command": command, "text": text, "failed": failed}),
            Self::Project { dir, added } => {
                json!({"type": "project", "text": dir.to_string_lossy(), "added": added})
            }
            Self::Answer {
                text,
                thoughts,
                field,
                calls,
                model,
                used,
                extra,
            } => {
                let call = |call: &Call| json!({"id": call.id, "name": call.name, "arguments": call.arguments});
                let calls: Vec<_> = calls.iter().map(call).collect();
                let mut answer = json!({"type": "answer", "text": text, "thoughts": thoughts,
                       "field": field, "calls": calls, "model": model, "used": used});
                if let Some(extra) = extra {
                    answer["extra"] = json!({"home": extra.home, "items": extra.items});
                }
                answer
            }
            Self::Image(image) => json!({"type": "image", "text": image.name, "mime": image.mime,
                                         "data": image.data}),
            Self::Helper {
                id,
                task,
                text,
                failed,
            } => json!({"type": "helper", "id": id, "task": task, "text": text,
                        "failed": failed}),
            Self::Unseen => json!({"type": "unseen", "text": ""}),
            Self::Cleared { keep } => json!({"type": "cleared", "text": "", "keep": keep}),
            Self::Summary { text, keep } => {
                json!({"type": "summary", "text": text, "keep": keep})
            }
            Self::Mark { name, to } => json!({"type": "mark", "text": name, "to": to}),
            Self::Back {
                to,
                title,
                note,
                kept,
            } => json!({"type": "back", "text": note, "to": to, "title": title, "kept": kept}),
            Self::Lost => json!({"type": "lost", "text": ""}),
            Self::Result { id, text, failed } => {
                json!({"type": "result", "id": id, "text": text, "failed": failed})
            }
        }
    }

    /// `None` for what this version does not know.
    fn from_json(value: &Value) -> Option<Self> {
        let of = |value: &Value, name: &str| Some(value.get(name)?.as_str()?.to_string());
        let text = of(value, "text")?;
        let number = |name: &str| usize::try_from(value.get(name)?.as_u64()?).ok();
        let keep = || number("keep");
        Some(match value.get("type")?.as_str()? {
            "prompt" => Self::Prompt(text),
            "note" => Self::Note(text),
            "ran" => Self::Ran {
                command: of(value, "command")?,
                text,
                failed: value.get("failed")?.as_bool()?,
            },
            "image" => Self::Image(Image {
                name: text,
                mime: of(value, "mime")?,
                data: of(value, "data")?,
            }),
            "helper" => Self::Helper {
                id: of(value, "id")?,
                task: of(value, "task")?,
                text,
                failed: value.get("failed")?.as_bool()?,
            },
            "unseen" => Self::Unseen,
            "cleared" => Self::Cleared { keep: keep()? },
            "summary" => Self::Summary {
                text,
                keep: keep()?,
            },
            "mark" => Self::Mark {
                name: text,
                to: number("to")?,
            },
            "back" => Self::Back {
                to: number("to")?,
                title: of(value, "title")?,
                note: text,
                kept: of(value, "kept").unwrap_or_default(),
            },
            "project" => Self::Project {
                dir: text.into(),
                added: value.get("added")?.as_bool()?,
            },
            "answer" => {
                let call = |call: &Value| {
                    let arguments = of(call, "arguments")?;
                    let is_object = serde_json::from_str::<Value>(&arguments).ok()?.is_object();
                    is_object.then_some(Call {
                        id: of(call, "id")?,
                        name: of(call, "name")?,
                        arguments,
                    })
                };
                let calls = value.get("calls")?.as_array()?;
                Self::Answer {
                    text,
                    thoughts: of(value, "thoughts").unwrap_or_default(),
                    field: of(value, "field"),
                    calls: calls.iter().map(call).collect::<Option<_>>()?,
                    model: of(value, "model").unwrap_or_default(),
                    used: value.get("used").and_then(Value::as_u64),
                    extra: value.get("extra").and_then(|extra| {
                        let items = extra.get("items")?.as_array()?.clone();
                        Some(Extra {
                            home: of(extra, "home")?,
                            items,
                        })
                    }),
                }
            }
            "result" => Self::Result {
                id: of(value, "id")?,
                text,
                failed: value.get("failed").and_then(Value::as_bool).unwrap_or(true),
            },
            _ => return None,
        })
    }
}

/// The first line of a prompt.
pub fn title(prompt: &str) -> String {
    let line = prompt.trim().lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX_TITLE) {
        Some((at, _)) => format!("{}…", line.get(..at).unwrap_or_default().trim_end()),
        None => line.into(),
    }
}

/// Where a session is written. Nobody else has the file at the same time.
#[derive(Debug)]
pub struct Journal {
    /// `None` keeps nothing.
    dir: Option<PathBuf>,
    id: SessionId,
    cwd: PathBuf,
    /// When it began. The instructions say so, and have to stay the same.
    day: String,
    /// Made with the first entry: a session where nothing was said is not worth a file.
    file: Option<File>,
}

/// What a file has.
#[derive(Debug)]
pub struct Loaded {
    pub journal: Journal,
    pub entries: Vec<Entry>,
}

/// An id that no other session has.
pub fn new_id() -> SessionId {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let time = utc(SystemTime::now()).replace(['-', ':'], "");
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    SessionId(format!("{time}-{}-{number}", std::process::id()))
}

fn path_of(dir: &Path, id: &SessionId) -> Option<PathBuf> {
    // It comes from the command line too, and must not lead somewhere else.
    let is_ours = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let is_id = !id.0.is_empty() && id.0.chars().all(is_ours);
    is_id.then(|| dir.join(format!("{}.jsonl", id.0)))
}

fn parse(line: &[u8]) -> Option<Value> {
    serde_json::from_slice(line).ok()
}

/// The directory of a session, from its first line.
fn cwd_of(meta: &Value) -> Option<PathBuf> {
    (meta.get("type")?.as_str()? == "meta").then_some(())?;
    Some(meta.get("cwd")?.as_str()?.into())
}

/// The day that it began. Older files have only the time, in UTC.
fn day_of(meta: &Value) -> Option<String> {
    let day = meta.get("day").or(meta.get("created"))?.as_str()?;
    Some(day.split('T').next()?.into())
}

impl Journal {
    pub fn new(dir: Option<PathBuf>, id: SessionId, cwd: PathBuf) -> Self {
        Self {
            dir,
            id,
            cwd,
            day: today(),
            file: None,
        }
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn day(&self) -> &str {
        &self.day
    }

    /// Have a file, also without an entry. The error is for the user, as in `add`.
    pub fn keep(&mut self) -> Result<(), String> {
        self.write(None)
    }

    /// Add an entry. The error is for the user, and comes once: nothing is written after.
    pub fn add(&mut self, entry: &Entry) -> Result<(), String> {
        self.write(Some(entry))
    }

    fn write(&mut self, entry: Option<&Entry>) -> Result<(), String> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let write = |file: &mut File| entry.map_or(Ok(()), |e| write_line(file, &e.to_json()));
        let written = match &mut self.file {
            Some(file) => write(file),
            None => create(dir, &self.id, &self.cwd, &self.day).and_then(|mut file| {
                write(&mut file)?;
                self.file = Some(file);
                Ok(())
            }),
        };
        let Err(err) = written else {
            return Ok(());
        };
        let why = format!(
            "this session is no longer saved, cannot write to {}: {err}",
            dir.display()
        );
        self.dir = None;
        self.file = None;
        Err(why)
    }

    /// Open a session to go on with it. The error is for the user.
    /// Nobody waits for it any more if `is_over`.
    pub fn load(dir: &Path, id: &SessionId, is_over: impl Fn() -> bool) -> Result<Loaded, String> {
        let path = path_of(dir, id).ok_or("this is no id of a session")?;
        let failed = |err: io::Error| match err.kind() {
            io::ErrorKind::NotFound => format!("there is no session {}", id.0),
            _ => format!("cannot open {}: {err}", path.display()),
        };
        let mut options = OpenOptions::new();
        let mut file = options
            .read(true)
            .append(true)
            .open(&path)
            .map_err(failed)?;
        // This thread or program may be about to leave it.
        if let Err(TryLockError::WouldBlock) = lock(&file, LEAVE, is_over) {
            return Err("another yach works in this session".into());
        }
        if file.metadata().is_ok_and(|data| data.nlink() == 0) {
            // While this one waited. All that is written would be lost.
            return Err(format!("the session {} was just deleted", id.0));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(failed)?;
        // The number of an entry is its line, so each one counts.
        let all = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let mut lines = all.split(|b| *b == b'\n');
        let meta = lines.next().and_then(parse);
        let version = meta.as_ref().and_then(|meta| meta.get("version")?.as_u64());
        if version.is_some_and(|version| version > VERSION) {
            return Err("a newer yach wrote this session".into());
        }
        let cwd = meta.as_ref().and_then(cwd_of);
        let cwd = cwd.ok_or(format!("{} is damaged", path.display()))?;
        let day = meta.as_ref().and_then(day_of).unwrap_or_else(today);
        if bytes.last() != Some(&b'\n') {
            // A crash cut the last line. What follows must not become part of it.
            file.write_all(b"\n").map_err(failed)?;
        }
        Ok(Loaded {
            // A line that cannot be read is left out: results without a call are not used,
            // and a call without a result gets one.
            entries: lines
                .map(|line| parse(line).as_ref().and_then(Entry::from_json))
                .map(|entry| entry.unwrap_or(Entry::Lost))
                .collect(),
            journal: Self {
                dir: Some(dir.into()),
                id: id.clone(),
                cwd,
                day,
                file: Some(file),
            },
        })
    }
}

/// Wait at most so long until nobody else has the file.
fn lock(file: &File, most: Duration, is_over: impl Fn() -> bool) -> Result<(), TryLockError> {
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) if start.elapsed() < most && !is_over() => {
                thread::sleep(TICK);
            }
            result => return result,
        }
    }
}

/// Delete a session that nobody has open. One that is not there is deleted. The error is for the
/// user.
pub fn delete(dir: &Path, id: &SessionId) -> Result<(), String> {
    remove(dir, id, LEAVE_TO_DELETE, |_| true).map(|_| ())
}

/// Delete all that were not changed for so long, and nobody has open. How many that were.
pub fn delete_older(dir: &Path, keep: Duration) -> usize {
    let Some(oldest) = SystemTime::now().checked_sub(keep) else {
        return 0;
    };
    let is_old = |file: &File| {
        let time = file.metadata().and_then(|data| data.modified());
        time.is_ok_and(|time| time < oldest)
    };
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let removed = entries.filter(|entry| {
        let path = entry.path();
        let id = SessionId(
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
        );
        path_of(dir, &id).is_some_and(|known| known == path)
            && remove(dir, &id, Duration::ZERO, is_old) == Ok(true)
    });
    removed.count()
}

/// Whether it was there and was the right one.
fn remove(
    dir: &Path,
    id: &SessionId,
    patience: Duration,
    is_it: impl Fn(&File) -> bool,
) -> Result<bool, String> {
    let path = path_of(dir, id).ok_or("this is no id of a session")?;
    let failed = |err: io::Error| format!("cannot delete {}: {err}", path.display());
    match path.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(failed(err)),
        Ok(data) if !data.is_file() => {
            return Err(format!("{} is no file of yach", path.display()));
        }
        Ok(_) => {}
    }
    // As for `load`: some systems lock only what can be written.
    let file = match OpenOptions::new().read(true).append(true).open(&path) {
        // Another one was faster, here and below.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        file => file.map_err(failed)?,
    };
    let mut first = Vec::new();
    let mut start = BufReader::new((&file).take(HEAD));
    start.read_until(b'\n', &mut first).map_err(failed)?;
    if parse(&first).as_ref().and_then(cwd_of).is_none() {
        return Err(format!("{} is no session, or damaged", path.display()));
    }
    if !is_it(&file) {
        return Ok(false);
    }
    match lock(&file, patience, || false) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err("it is open, in this yach or another one".into());
        }
        Err(TryLockError::Error(err)) => {
            // Without locks nobody knows who writes to it.
            return Err(format!(
                "cannot see whether it is open: {err}. Its file is {}",
                path.display()
            ));
        }
    }
    // Somebody may have worked in it until now.
    if !is_it(&file) {
        return Ok(false);
    }
    match fs::remove_file(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        removed => removed.map(|()| true).map_err(failed),
    }
}

fn write_line(file: &mut File, value: &Value) -> io::Result<()> {
    // In one piece, so that a crash cuts at most this line.
    file.write_all(format!("{value}\n").as_bytes())
}

fn create(dir: &Path, id: &SessionId, cwd: &Path, day: &str) -> io::Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let path = path_of(dir, id).ok_or(io::ErrorKind::InvalidInput)?;
    let mut options = OpenOptions::new();
    let mut file = options
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    // Some network file systems have no locks, that is no reason to lose the session.
    let _ = file.try_lock();
    let meta = json!({"type": "meta", "version": VERSION, "id": id.0,
                      "cwd": cwd.to_string_lossy(), "day": day,
                      "created": utc(SystemTime::now())});
    write_line(&mut file, &meta)?;
    Ok(file)
}

/// The sessions of a directory, or all. The last one is first.
pub fn list(dir: &Path, cwd: Option<&Path>) -> Vec<SessionSummary> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        let id = SessionId(id.into_owned());
        // Only what can be loaded.
        let is_ours = path_of(dir, &id).is_some_and(|known| known == path);
        let data = entry
            .metadata()
            .ok()
            .filter(|data| data.is_file() && is_ours);
        let Some(data) = data else {
            continue;
        };
        let Some((session_cwd, title)) = head(&path) else {
            continue;
        };
        if cwd.is_some_and(|cwd| cwd != session_cwd) {
            continue;
        }
        let updated = data.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let summary = SessionSummary {
            id,
            cwd: session_cwd,
            title,
            updated: Some(utc(updated)),
            size: Some(data.len()),
        };
        found.push((updated, summary));
    }
    found.sort_by(|(a, one), (b, other)| b.cmp(a).then_with(|| other.id.cmp(&one.id)));
    found.into_iter().map(|(_, summary)| summary).collect()
}

/// The directory and the title.
fn head(path: &Path) -> Option<(PathBuf, Option<String>)> {
    let mut reader = BufReader::new(File::open(path).ok()?.take(HEAD));
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).ok()?;
    let cwd = cwd_of(&parse(&line)?)?;
    // Commands of the user can come before the first prompt.
    let mut ran = None;
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            // Without a title nothing was said in it.
            return ran.map(|ran| (cwd, Some(ran)));
        }
        match parse(&line).as_ref().and_then(Entry::from_json) {
            Some(Entry::Prompt(text)) => return Some((cwd, Some(title(&text)))),
            Some(Entry::Ran { command, .. }) => {
                ran.get_or_insert_with(|| title(&format!("!{command}")));
            }
            Some(Entry::Answer { .. }) => return Some((cwd, ran)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::Project;
    use std::os::unix::fs::PermissionsExt;

    fn entries() -> Vec<Entry> {
        let call = |id: &str| Call {
            id: id.into(),
            name: "shell".into(),
            arguments: r#"{"command":"ä\n"}"#.into(),
        };
        let result = |id: &str| Entry::Result {
            id: id.into(),
            text: "x\ny \u{1f600}".into(),
            failed: false,
        };
        vec![
            Entry::Prompt("do\nit".into()),
            Entry::Answer {
                text: String::new(),
                thoughts: "hm".into(),
                field: Some("reasoning".into()),
                calls: vec![call("a"), call("b")],
                model: "m".into(),
                used: Some(7),
                extra: Some(Extra {
                    home: "h/responses".into(),
                    items: vec![json!({"type": "reasoning"})],
                }),
            },
            result("a"),
            result("b"),
            Entry::Note("told".into()),
            Entry::Cleared { keep: 2 },
            Entry::Summary {
                text: "short".into(),
                keep: 1,
            },
            Entry::Answer {
                text: "done".into(),
                thoughts: String::new(),
                field: None,
                calls: Vec::new(),
                model: "m".into(),
                used: None,
                extra: None,
            },
        ]
    }

    fn written(dir: &Path, cwd: &Path) -> SessionId {
        let id = new_id();
        let mut journal = Journal::new(Some(dir.into()), id.clone(), cwd.into());
        entries()
            .iter()
            .for_each(|entry| journal.add(entry).unwrap());
        id
    }

    #[test]
    fn comes_back_as_it_was() {
        let p = Project::new();
        let dir = p.base.join("sessions");
        let id = written(&dir, Path::new("/x"));
        let Loaded {
            mut journal,
            entries: found,
        } = Journal::load(&dir, &id, || false).unwrap();
        assert_eq!((found, journal.cwd()), (entries(), Path::new("/x")));
        journal.add(&Entry::Prompt("more".into())).unwrap();
        drop(journal);
        assert_eq!(Journal::load(&dir, &id, || false).unwrap().entries.len(), 9);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (mode(&dir), mode(&path_of(&dir, &id).unwrap())),
            (0o700, 0o600)
        );
    }

    /// H14: it loads after a crash at any byte, and goes on.
    #[test]
    fn a_crash_at_any_byte() {
        let p = Project::new();
        let dir = p.base.join("sessions");
        let id = written(&dir, Path::new("/x"));
        let path = path_of(&dir, &id).unwrap();
        let whole = fs::read(&path).unwrap();
        let first = whole.iter().position(|b| *b == b'\n').unwrap();
        for end in 0..=whole.len() {
            fs::write(&path, &whole[..end]).unwrap();
            let loaded = Journal::load(&dir, &id, || false);
            if end < first {
                assert!(loaded.unwrap_err().contains("is damaged"), "{end}");
                continue;
            }
            let Loaded {
                mut journal,
                entries: found,
            } = loaded.unwrap();
            // The line that was cut keeps its number.
            let good = found.strip_suffix(&[Entry::Lost]).unwrap_or(&found);
            assert!(entries().starts_with(good), "{end}: {found:?}");
            // Every line that is whole counts.
            let lines = whole[..end].iter().filter(|b| **b == b'\n').count();
            assert!(found.len() + 1 >= lines, "{end}");
            let more = Entry::Prompt("more".into());
            journal.add(&more).unwrap();
            drop(journal);
            let again = Journal::load(&dir, &id, || false).unwrap().entries;
            assert_eq!(again, [found, vec![more]].concat(), "{end}");
        }
    }

    #[test]
    fn what_cannot_be_opened() {
        let p = Project::new();
        let dir = p.base.join("sessions");
        let id = written(&dir, Path::new("/x"));
        let error = |id: &str| Journal::load(&dir, &SessionId(id.into()), || false).unwrap_err();
        fs::write(p.base.join("x.jsonl"), "{}").unwrap();
        for bad in ["", "../x", "/etc/passwd", "a.b"] {
            assert!(error(bad).contains("no id"), "{bad}");
        }
        assert!(error("nothing").contains("there is no session nothing"));
        fs::write(dir.join("new.jsonl"), "{\"type\":\"meta\",\"version\":2}\n").unwrap();
        assert!(error("new").contains("newer yach"));
        fs::write(dir.join("bad.jsonl"), b"\xff\0\n{}\n[]\n").unwrap();
        assert!(error("bad").contains("damaged"));
        // Only one at a time, and it waits a moment for the other one.
        let first = Journal::load(&dir, &id, || false).unwrap();
        let leaves = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(first);
        });
        let start = Instant::now();
        assert!(Journal::load(&dir, &id, || false).is_ok() && start.elapsed() > TICK);
        leaves.join().unwrap();
    }

    /// Two would write into one file.
    #[test]
    fn one_that_is_open() {
        let p = Project::new();
        let id = new_id();
        let mut journal = Journal::new(Some(p.base.clone()), id.clone(), "/".into());
        journal.keep().unwrap();
        let why = Journal::load(&p.base, &id, || false).err().unwrap();
        assert!(why.contains("another yach works"), "{why}");
        drop(journal);
        assert!(Journal::load(&p.base, &id, || false).is_ok());
    }

    #[test]
    fn deleting() {
        let p = Project::new();
        let dir = p.base.join("sessions");
        let id = |id: &str| SessionId(id.into());
        // One that is not there, or no session at all.
        assert_eq!(delete(&dir, &id("nothing")), Ok(()));
        let one = written(&dir, Path::new("/x"));
        fs::write(p.base.join("x.jsonl"), "{}").unwrap();
        fs::write(dir.join("other.jsonl"), "mine\n").unwrap();
        fs::create_dir(dir.join("dir.jsonl")).unwrap();
        let real = path_of(&dir, &one).unwrap();
        std::os::unix::fs::symlink(&real, dir.join("link.jsonl")).unwrap();
        for (bad, why) in [
            ("../x", "no id"),
            ("", "no id"),
            ("other", "no session"),
            ("dir", "no file of yach"),
            ("link", "no file of yach"),
        ] {
            let error = delete(&dir, &id(bad)).unwrap_err();
            assert!(error.contains(why), "{bad}: {error}");
        }
        assert!(p.base.join("x.jsonl").exists() && dir.join("other.jsonl").exists());
        assert!(dir.join("link.jsonl").exists());

        let open = Journal::load(&dir, &one, || false).unwrap();
        assert!(delete(&dir, &one).unwrap_err().contains("it is open"));
        assert!(real.exists());
        // It waits a moment for a session that was just left.
        let leaves = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(open);
        });
        assert_eq!(delete(&dir, &one), Ok(()));
        leaves.join().unwrap();
        assert!(!real.exists() && list(&dir, None).is_empty());
    }

    /// Whoever waits for a file that is deleted meanwhile must not write into nothing.
    #[test]
    fn deleted_while_another_one_waits() {
        let p = Project::new();
        let id = written(&p.base, Path::new("/x"));
        let path = path_of(&p.base, &id).unwrap();
        let file = OpenOptions::new().append(true).open(&path).unwrap();
        file.lock().unwrap();
        let (dir, wanted) = (p.base.clone(), id.clone());
        let waits = thread::spawn(move || Journal::load(&dir, &wanted, || false));
        thread::sleep(Duration::from_millis(300));
        fs::remove_file(&path).unwrap();
        drop(file);
        let why = waits.join().unwrap().unwrap_err();
        assert!(why.contains("was just deleted"), "{why}");
    }

    #[test]
    fn old_ones_go() {
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let p = Project::new();
        let of_age = |days: u32| {
            let id = written(&p.base, Path::new("/x"));
            let file = File::open(path_of(&p.base, &id).unwrap()).unwrap();
            file.set_modified(SystemTime::now() - DAY * days).unwrap();
            id
        };
        let (_old, kept, open, new) = (of_age(31), of_age(29), of_age(90), of_age(0));
        let other = p.base.join("notes.jsonl");
        fs::write(&other, "mine\n").unwrap();
        File::open(&other)
            .unwrap()
            .set_modified(SystemTime::now() - DAY * 90)
            .unwrap();
        let _journal = Journal::load(&p.base, &open, || false).unwrap();
        assert_eq!(delete_older(&p.base, Duration::MAX), 0);
        // A program that another test starts right now has the lock too, for a moment. In use the
        // file would go the next time.
        let start = std::time::Instant::now();
        let mut count = 0;
        while count == 0 && start.elapsed() < Duration::from_secs(5) {
            count = delete_older(&p.base, DAY * 30);
        }
        assert_eq!(count, 1);
        let left: Vec<_> = list(&p.base, None).into_iter().map(|one| one.id).collect();
        assert_eq!(left, [new, kept, open]);
        assert!(other.exists());
        assert_eq!(delete_older(&p.base.join("nothing"), DAY), 0);
    }

    #[test]
    fn a_full_disk_is_no_end() {
        let p = Project::new();
        // A file where the directory should be.
        let dir = p.base.join("sessions");
        fs::write(&dir, "").unwrap();
        let mut journal = Journal::new(Some(dir), new_id(), "/".into());
        let error = journal.add(&Entry::Prompt("a".into())).unwrap_err();
        assert!(error.contains("no longer saved"), "{error}");
        assert_eq!(journal.add(&Entry::Prompt("b".into())), Ok(()), "said once");
    }

    #[test]
    fn lists() {
        let p = Project::new();
        let dir = p.base.join("sessions");
        assert_eq!(list(&dir, None), []);
        let ids = ["/a", "/b", "/a"].map(|cwd| written(&dir, Path::new(cwd)));
        fs::write(dir.join("bad.jsonl"), "no").unwrap();
        fs::write(dir.join("other.txt"), "no").unwrap();
        // A copy that a user made: its name is no id.
        let copy = dir.join("a.b.jsonl");
        fs::copy(path_of(&dir, &ids[0]).unwrap(), copy).unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400);
        let first = File::options()
            .append(true)
            .open(path_of(&dir, &ids[2]).unwrap());
        first.unwrap().set_modified(old).unwrap();
        let of = |cwd: Option<&str>| {
            let list = list(&dir, cwd.map(Path::new));
            list.into_iter().map(|s| s.id).collect::<Vec<_>>()
        };
        assert_eq!(of(Some("/a")), [ids[0].clone(), ids[2].clone()]);
        assert_eq!(of(None).len(), 3);
        let last = list(&dir, None).pop().unwrap();
        assert_eq!(last.title.as_deref(), Some("do"));
        assert_eq!(last.updated.as_deref(), Some("1970-01-02T00:00:00Z"));
        assert_eq!(title(&"ä".repeat(100)).chars().count(), MAX_TITLE + 1);
    }
}
