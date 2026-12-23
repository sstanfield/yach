//! Read a file or list a directory.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read as _, Seek};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Intent, Job, MAX_BYTES, MAX_LINES, Need, Output, Place, Spec, Tool, ToolError};
use crate::model::{Location, ToolKind};

/// What we look at to see whether it is text.
const PROBE: u64 = 8 * 1024;

pub struct Read(Spec);

impl Read {
    pub fn new() -> Self {
        Self(Spec {
            name: "read",
            description: "Read a text file, or list a directory. A long file is cut after 2000 \
                          lines or 50 KiB, go on with offset.",
            input: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Relative to the project, or absolute"},
                    "offset": {"type": "integer", "description": "First line to read, from 1"},
                    "limit": {"type": "integer", "description": "Number of lines"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            kind: ToolKind::Read,
        })
    }
}

fn error(path: &Path, err: &io::Error) -> ToolError {
    ToolError(match err.kind() {
        io::ErrorKind::NotFound => format!("There is no {}.", path.display()),
        _ => format!("Cannot read {}: {err}.", path.display()),
    })
}

/// Files that usually have passwords. Examples of them do not.
fn is_secret(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let example = [".example", ".sample", ".template"];
    (name == ".env" || name.starts_with(".env.")) && !example.iter().any(|e| name.ends_with(e))
}

/// A number of lines, at least 1.
fn count(args: &Value, name: &str) -> Result<Option<usize>, ToolError> {
    match args.get(name).and_then(Value::as_i64) {
        None => Ok(None),
        Some(n) => usize::try_from(n)
            .ok()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| ToolError(format!("{name} must be 1 or more."))),
    }
}

impl Tool for Read {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let given = args.get("path").and_then(Value::as_str).unwrap_or_default();
        let (offset, limit) = (count(args, "offset")?, count(args, "limit")?);
        // Without links and "..": what counts is where it really is.
        let path = place.cwd.join(given);
        let path = path
            .canonicalize()
            .map_err(|err| error(Path::new(given), &err))?;
        let is_inside = |dir: &PathBuf| path.starts_with(dir);
        let is_output = place
            .outputs
            .as_ref()
            .and_then(|dir| dir.canonicalize().ok());
        let need = if is_secret(&path) || is_secret(Path::new(given)) {
            Need::ReadOutside(format!("{given} may have passwords"))
        } else if is_inside(&place.cwd) || is_output.as_ref().is_some_and(is_inside) {
            Need::Nothing
        } else {
            Need::ReadOutside(format!("{} is outside of the project", path.display()))
        };
        let shown = path.strip_prefix(&place.cwd).unwrap_or(&path);
        let shown = if shown.as_os_str().is_empty() {
            Path::new(".")
        } else {
            shown
        };
        let shown = shown.display().to_string();
        let mut input = vec![("path".to_string(), path.display().to_string())];
        for (name, value) in [("offset", offset), ("limit", limit)] {
            input.extend(value.map(|value| (name.to_string(), value.to_string())));
        }
        Ok(Intent {
            title: shown.clone(),
            need,
            exact: path.display().to_string(),
            locations: vec![Location {
                path: shown,
                line: offset.map(|line| line as u64),
            }],
            input,
            path,
        })
    }

    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError> {
        let path = intent.path.as_path();
        let failed = |err| error(path, &err);
        // A pipe or a device could block for ever, it is not opened.
        let data = fs::symlink_metadata(path).map_err(failed)?;
        let offset = count(args, "offset")?.unwrap_or(1);
        let limit = count(args, "limit")?.unwrap_or(MAX_LINES).min(MAX_LINES);
        let text = if data.is_dir() {
            list(path, offset, limit).map_err(failed)?
        } else if data.is_file() {
            let mut file = File::open(path).map_err(failed)?;
            let mut start = Vec::new();
            (&mut file)
                .take(PROBE)
                .read_to_end(&mut start)
                .map_err(failed)?;
            if start.contains(&0) {
                return Err(ToolError(format!(
                    "This is no text file, it has {} bytes. Look at it with a command such as \
                     file or xxd.",
                    data.len()
                )));
            }
            file.rewind().map_err(failed)?;
            lines(BufReader::new(file), offset, limit, job)?
        } else {
            return Err(ToolError("This is neither a file nor a directory.".into()));
        };
        Ok(Output {
            text,
            is_stopped: job.cancel.is_cancelled(),
        })
    }
}

fn list(path: &Path, offset: usize, limit: usize) -> io::Result<String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            name.push('/');
        }
        names.push(name);
    }
    names.sort();
    if names.is_empty() {
        return Ok("[The directory is empty.]".into());
    }
    let mut out = String::new();
    let mut shown = 0;
    for name in names.iter().skip(offset - 1).take(limit) {
        if out.len() + name.len() > MAX_BYTES {
            break;
        }
        out.push_str(name);
        out.push('\n');
        shown += 1;
    }
    let next = offset + shown;
    if next <= names.len() {
        out.push_str(&format!(
            "[{} names in all. Go on with offset={next}.]",
            names.len()
        ));
    }
    Ok(out)
}

/// The next line with its end, at most this many bytes of it. And whether that is all.
fn next_line(reader: &mut impl BufRead, most: usize) -> io::Result<Option<(Vec<u8>, bool)>> {
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take(most as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() <= most {
        return Ok(Some((line, true)));
    }
    let is_end = line.last() == Some(&b'\n');
    line.truncate(most);
    if !is_end {
        reader.skip_until(b'\n')?;
    }
    Ok(Some((line, false)))
}

fn lines(
    mut reader: impl BufRead,
    offset: usize,
    limit: usize,
    job: &Job,
) -> Result<String, ToolError> {
    let failed = |err: io::Error| ToolError(format!("Cannot read it: {err}."));
    let mut out = Vec::new();
    let mut number = 1;
    let mut note = String::new();
    while !job.cancel.is_cancelled() {
        if number < offset {
            if reader.skip_until(b'\n').map_err(failed)? == 0 {
                return Err(match number - 1 {
                    0 => ToolError("The file is empty.".into()),
                    n => ToolError(format!("The file has only {n} lines.")),
                });
            }
            number += 1;
            continue;
        }
        let is_full = number - offset == limit;
        let room = if is_full { 0 } else { MAX_BYTES - out.len() };
        let Some((line, is_whole)) = next_line(&mut reader, room).map_err(failed)? else {
            break;
        };
        if is_full || (!is_whole && number > offset) {
            note = format!(
                "[Lines {offset} to {}. Go on with offset={number}.]",
                number - 1
            );
            break;
        }
        out.extend_from_slice(&line);
        if !is_whole {
            note = format!(
                "[Line {number} is longer than {MAX_BYTES} bytes, the rest of it is left out. \
                 Go on with offset={}.]",
                number + 1
            );
            break;
        }
        number += 1;
    }
    let mut text = match String::from_utf8(out) {
        Ok(text) => text,
        Err(err) => {
            let cut_inside = err.utf8_error().error_len().is_none() && !note.is_empty();
            if !cut_inside {
                note.push_str("[Some bytes are not UTF-8, \u{fffd} takes their place.]");
            }
            let mut text = String::from_utf8_lossy(err.as_bytes()).into_owned();
            if cut_inside {
                text.pop();
            }
            text
        }
    };
    if text.is_empty() && note.is_empty() {
        return Ok("[The file is empty.]".into());
    }
    if !note.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&note);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::{Project, run, tool};
    use std::os::unix::fs::symlink;

    fn read(project: &Project, args: Value) -> String {
        match run("read", args, &project.place) {
            Ok(output) => output.text,
            Err(ToolError(text)) => format!("error: {text}"),
        }
    }

    #[test]
    fn text_and_directories() {
        let p = Project::new();
        let dir = &p.place.cwd;
        assert_eq!(read(&p, json!({"path": "."})), "[The directory is empty.]");
        fs::create_dir(dir.join("src")).unwrap();
        fs::write(dir.join("a.txt"), "one\r\ntwo\n\nfour").unwrap();
        fs::write(dir.join("empty"), "").unwrap();
        assert_eq!(read(&p, json!({"path": "."})), "a.txt\nempty\nsrc/\n");
        assert_eq!(
            read(&p, json!({"path": ".", "limit": 2})),
            "a.txt\nempty\n[3 names in all. Go on with offset=3.]"
        );
        // Exactly as it is: an edit needs that.
        assert_eq!(read(&p, json!({"path": "a.txt"})), "one\r\ntwo\n\nfour");
        assert_eq!(
            read(&p, json!({"path": "a.txt", "offset": 2, "limit": 1})),
            "two\n[Lines 2 to 2. Go on with offset=3.]"
        );
        assert_eq!(
            read(&p, json!({"path": "a.txt", "offset": 4, "limit": 1})),
            "four"
        );
        assert_eq!(read(&p, json!({"path": "empty"})), "[The file is empty.]");
        for (args, part) in [
            (json!({"path": "a.txt", "offset": 6}), "only 4 lines"),
            (json!({"path": "empty", "offset": 2}), "is empty"),
            (json!({"path": "b.txt"}), "There is no b.txt"),
            (json!({"path": "a.txt", "offset": 0}), "offset must be 1"),
            (json!({"path": "a.txt", "limit": -1}), "limit must be 1"),
            (json!({"path": "/dev/zero"}), "neither a file"),
        ] {
            let text = read(&p, args);
            assert!(text.starts_with("error: ") && text.contains(part), "{text}");
        }
    }

    #[test]
    fn limits() {
        let p = Project::new();
        let file = p.place.cwd.join("long");
        let numbers = |range: std::ops::RangeInclusive<usize>| {
            range.map(|n| format!("{n}\n")).collect::<String>()
        };
        fs::write(&file, numbers(1..=5000)).unwrap();
        let text = read(&p, json!({"path": "long", "limit": 100_000}));
        assert_eq!(
            text,
            numbers(1..=2000) + "[Lines 1 to 2000. Go on with offset=2001.]"
        );
        // Exactly the limit is no reason to go on.
        fs::write(&file, numbers(1..=2000)).unwrap();
        assert_eq!(read(&p, json!({"path": "long"})), numbers(1..=2000));

        // By bytes, at the end of a line.
        fs::write(&file, format!("{}\n", "x".repeat(20_000)).repeat(5)).unwrap();
        let text = read(&p, json!({"path": "long"}));
        assert!(
            text.len() < MAX_BYTES + 100
                && text.ends_with("x\n[Lines 1 to 2. Go on with offset=3.]")
        );
        // One line that is too long, cut inside of a character.
        fs::write(&file, format!("a{}\nnext\n", "\u{e4}".repeat(60_000))).unwrap();
        let text = read(&p, json!({"path": "long"}));
        assert!(!text.contains('\u{fffd}') && text.len() < MAX_BYTES + 200);
        assert!(text.ends_with("left out. Go on with offset=2.]"));
        assert_eq!(read(&p, json!({"path": "long", "offset": 2})), "next\n");

        fs::write(&file, b"a\xffb\n").unwrap();
        assert!(read(&p, json!({"path": "long"})).contains("not UTF-8"));
        fs::write(&file, b"\x7fELF\0\0").unwrap();
        assert!(read(&p, json!({"path": "long"})).contains("no text file, it has 6 bytes"));
    }

    /// H4: links and `..` do not get around the question.
    #[test]
    fn what_is_outside() {
        let p = Project::new();
        let dir = &p.place.cwd;
        fs::write(p.base.join("secret"), "s").unwrap();
        // A name that only starts the same.
        fs::create_dir(p.base.join("project2")).unwrap();
        fs::write(p.base.join("project2/x"), "s").unwrap();
        fs::write(dir.join(".env"), "s").unwrap();
        fs::write(dir.join(".env.example"), "s").unwrap();
        fs::write(dir.join("x"), "s").unwrap();
        symlink(p.base.join("secret"), dir.join("link")).unwrap();
        symlink(".env", dir.join("plain")).unwrap();
        symlink(&p.base, dir.join("up")).unwrap();
        fs::create_dir(p.place.outputs.as_ref().unwrap()).unwrap();
        fs::write(p.base.join("outputs/o"), "s").unwrap();
        let absolute = dir.join("x").display().to_string();
        let output = p.base.join("outputs/o").display().to_string();
        for (path, is_free) in [
            ("x", true),
            (".", true),
            ("up/project/x", true),
            (&absolute, true),
            (&output, true),
            (".env.example", true),
            ("link", false),
            ("up/secret", false),
            ("..", false),
            ("../secret", false),
            ("../project2/x", false),
            ("/etc/hosts", false),
            (".env", false),
            ("plain", false),
        ] {
            let intent = tool("read").plan(&json!({"path": path}), &p.place).unwrap();
            assert_eq!(intent.need == Need::Nothing, is_free, "{path}: {intent:?}");
            assert!(intent.path.is_absolute());
        }
        // What was planned is read, not what a link says later.
        let intent = tool("read").plan(&json!({"path": "x"}), &p.place).unwrap();
        fs::remove_file(dir.join("x")).unwrap();
        symlink(p.base.join("secret"), dir.join("x")).unwrap();
        let cancel = crate::backend::harness::tools::Cancel::default();
        let job = Job {
            cancel: &cancel,
            place: &p.place,
            live: &|_| {},
        };
        assert!(
            tool("read")
                .run(&json!({"path": "x"}), &intent, &job)
                .is_err()
        );
    }
}
