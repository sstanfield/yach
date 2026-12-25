//! Read a file or list a directory.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read as _, Seek};
use std::path::Path;

use serde_json::{Value, json};

use super::files::{self, PROBE, Stamp};
use super::{
    Intent, Job, MAX_BYTES, MAX_LINES, Need, Output, Place, Spec, Tool, ToolError, text_of,
};
use crate::backend::harness::image::{self, Image};
use crate::model::{Location, ToolKind};

pub struct Read(Spec);

impl Read {
    pub fn new() -> Self {
        Self(Spec {
            name: "read".into(),
            description: "Read a text file or an image, or list a directory. Each line starts with its number \
                          and a tab, which are not in the file. A long file is cut after 2000 \
                          lines or 50 KiB, go on with offset."
                .into(),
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

    fn view(&self, args: &Value, place: &Place) -> Intent {
        let path = text_of(args, "path");
        let shown = files::as_given(path, place);
        let lines = |name| count(args, name).ok().flatten();
        let mut input = vec![("path".to_string(), path.to_string())];
        for name in ["offset", "limit"] {
            input.extend(lines(name).map(|value| (name.to_string(), value.to_string())));
        }
        Intent {
            locations: vec![Location {
                path: shown.clone(),
                line: lines("offset").map(|line| line as u64),
            }],
            input,
            ..Intent::new(
                shown,
                Need::ReadOutside("nobody has looked where it is".into()),
            )
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let given = text_of(args, "path");
        for name in ["offset", "limit"] {
            count(args, name)?;
        }
        let path = files::existing(given, place)?;
        let need =
            files::why_not_read(given, &path, place).map_or(Need::Nothing, Need::ReadOutside);
        let shown = files::shown(&path, place);
        let mut intent = self.view(args, place);
        // Where it really is.
        for (_, value) in intent.input.iter_mut().filter(|(name, _)| name == "path") {
            *value = path.display().to_string();
        }
        for location in &mut intent.locations {
            location.path.clone_from(&shown);
        }
        Ok(Intent {
            title: shown,
            need,
            exact: path.display().to_string(),
            dir: files::dir_to_open(&path, place),
            path,
            ..intent
        })
    }

    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError> {
        let path = intent.path.as_path();
        let failed = |err| files::error(path, &err);
        files::has_not_moved(path)?;
        // A pipe or a device could block for ever, it is not opened.
        let data = fs::symlink_metadata(path).map_err(failed)?;
        let offset = count(args, "offset")?.unwrap_or(1);
        let limit = count(args, "limit")?.unwrap_or(MAX_LINES).min(MAX_LINES);
        let text = if data.is_dir() {
            list(path, offset, limit, job).map_err(failed)?
        } else if data.is_file() {
            let mut file = File::open(path).map_err(failed)?;
            // As it is before we read it: a later change is one that the model did not see.
            let stamp = Stamp::from(&file.metadata().map_err(failed)?);
            let mut start = Vec::new();
            (&mut file)
                .take(PROBE as u64)
                .read_to_end(&mut start)
                .map_err(failed)?;
            if image::kind(&start).is_some() {
                file.rewind().map_err(failed)?;
                return picture(file, intent, job).map_err(failed)?;
            }
            if start.contains(&0) {
                return Err(ToolError(format!(
                    "This is no text file, it has {} bytes. Look at it with a command such as \
                     file or xxd.",
                    data.len()
                )));
            }
            file.rewind().map_err(failed)?;
            let (text, next, is_cut) = lines(BufReader::new(file), offset, limit, job)?;
            // One that a call of its own shows is not too long.
            let is_long = is_cut && next == Some(offset) && !job.place.is_shared;
            job.place.seen.read(path, stamp, offset, next, is_long);
            text
        } else {
            return Err(ToolError("This is neither a file nor a directory.".into()));
        };
        Ok(Output {
            text,
            is_stopped: job.cancel.is_cancelled(),
            images: Vec::new(),
        })
    }
}

fn picture(file: File, intent: &Intent, job: &Job) -> io::Result<Result<Output, ToolError>> {
    let mut bytes = Vec::new();
    // One more, to see that it is too large.
    file.take(image::MAX_FILE as u64 + 1)
        .read_to_end(&mut bytes)?;
    let image = match Image::new(intent.title.clone(), &bytes, job.place.sees) {
        Ok(image) => image,
        Err(why) => {
            let text = format!("This is an image, and you cannot see it: {}.", why.text());
            return Ok(Err(ToolError(text)));
        }
    };
    Ok(Ok(Output {
        images: vec![image.clone()],
        ..Output::text(image.about())
    }))
}

/// The most that a result can need.
pub const MOST: usize = MAX_BYTES + NOTE;

/// For the note at the end.
const NOTE: usize = 200;

/// The most bytes of text. What does not fit into the context must not count as seen.
fn most(job: &Job) -> usize {
    MAX_BYTES.min(job.place.room.saturating_sub(NOTE))
}

fn list(path: &Path, offset: usize, limit: usize, job: &Job) -> io::Result<String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        if job.cancel.is_cancelled() {
            return Ok("[Not complete: the user stopped it.]".into());
        }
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
    if offset > names.len() {
        return Ok(format!("[It has only {} names.]", names.len()));
    }
    let most = most(job);
    let mut out = String::new();
    let mut shown = 0;
    for name in names.iter().skip(offset - 1).take(limit) {
        if out.len() + name.len() > most {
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

/// Also the first line that is not in the text, if there is more.
fn lines(
    mut reader: impl BufRead,
    offset: usize,
    limit: usize,
    job: &Job,
) -> Result<(String, Option<usize>, bool), ToolError> {
    let failed = |err: io::Error| ToolError(format!("Cannot read it: {err}."));
    let mut out = Vec::new();
    let mut number = 1;
    let mut note = String::new();
    let (mut is_all, mut is_cut) = (false, false);
    let most = most(job);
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
        let label = format!("{number}\t");
        let room = if is_full {
            0
        } else {
            most.saturating_sub(out.len() + label.len())
        };
        let Some((line, is_whole)) = next_line(&mut reader, room).map_err(failed)? else {
            is_all = true;
            break;
        };
        if is_full || (!is_whole && number > offset) {
            note = format!(
                "[Lines {offset} to {}. Go on with offset={number}.]",
                number - 1
            );
            break;
        }
        // Models cannot count: without these they name wrong lines.
        out.extend_from_slice(label.as_bytes());
        out.extend_from_slice(&line);
        is_cut = !is_whole;
        if !is_whole && job.place.is_shared {
            note = format!(
                "[There was no room for the rest of line {number} after the other results. Read it \
                 again in an answer of its own, with offset={number}.]"
            );
            break;
        }
        if !is_whole {
            note = format!(
                "[Line {number} is longer than {most} bytes, the rest of it is left out. \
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
        if offset > 1 {
            return Err(ToolError(format!(
                "The file has only {} lines.",
                offset - 1
            )));
        }
        return Ok(("[The file is empty.]".into(), None, false));
    }
    if !note.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&note);
    }
    if text.len() > most.saturating_add(note.len() + 1) {
        // Bytes that are not UTF-8 got longer, and the middle will be cut out.
        return Ok((text, Some(offset), false));
    }
    Ok((text, (!is_all).then_some(number), is_cut))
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
        let past = read(&p, json!({"path": ".", "offset": 4}));
        assert_eq!(past, "[It has only 3 names.]");
        // Exactly as it is after the numbers: an edit needs that.
        assert_eq!(
            read(&p, json!({"path": "a.txt"})),
            "1\tone\r\n2\ttwo\n3\t\n4\tfour"
        );
        assert_eq!(
            read(&p, json!({"path": "a.txt", "offset": 2, "limit": 1})),
            "2\ttwo\n[Lines 2 to 2. Go on with offset=3.]"
        );
        assert_eq!(
            read(&p, json!({"path": "a.txt", "offset": 4, "limit": 1})),
            "4\tfour"
        );
        assert_eq!(read(&p, json!({"path": "empty"})), "[The file is empty.]");
        for (args, part) in [
            (json!({"path": "a.txt", "offset": 6}), "only 4 lines"),
            (json!({"path": "a.txt", "offset": 5}), "only 4 lines"),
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
        let labeled = |range: std::ops::RangeInclusive<usize>| {
            range.map(|n| format!("{n}\t{n}\n")).collect::<String>()
        };
        fs::write(&file, numbers(1..=5000)).unwrap();
        let text = read(&p, json!({"path": "long", "limit": 100_000}));
        assert_eq!(
            text,
            labeled(1..=2000) + "[Lines 1 to 2000. Go on with offset=2001.]"
        );
        // Exactly the limit is no reason to go on.
        fs::write(&file, numbers(1..=2000)).unwrap();
        assert_eq!(read(&p, json!({"path": "long"})), labeled(1..=2000));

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
        assert_eq!(read(&p, json!({"path": "long", "offset": 2})), "2\tnext\n");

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
            is_called: &|| false,
        };
        assert!(
            tool("read")
                .run(&json!({"path": "x"}), &intent, &job)
                .is_err()
        );
    }

    /// What was allowed is what is opened, also when a directory on the way became a link.
    #[test]
    fn a_place_that_moved() {
        // Some file systems take these for the same.
        assert!(files::is_secret(Path::new("a/.ENV")) && !files::is_secret(Path::new(".envrc")));
        let p = Project::new();
        let dir = p.place.cwd.join("sub");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("x"), "mine").unwrap();
        std::fs::create_dir_all(p.base.join("other")).unwrap();
        std::fs::write(p.base.join("other/x"), "secret").unwrap();
        let calls = [
            ("read", json!({"path": "sub/x"})),
            ("grep", json!({"path": "sub", "pattern": "secret"})),
            ("find", json!({"path": "sub", "pattern": "*"})),
        ];
        let plan = |(name, args): &(&str, Value)| tool(name).plan(args, &p.place).unwrap();
        let plans: Vec<_> = calls.iter().map(plan).collect();
        std::fs::rename(&dir, p.place.cwd.join("old")).unwrap();
        std::os::unix::fs::symlink(p.base.join("other"), &dir).unwrap();
        for ((name, args), intent) in calls.iter().zip(&plans) {
            let job = Job {
                cancel: &Default::default(),
                place: &p.place,
                live: &|_| {},
                is_called: &|| false,
            };
            let ToolError(why) = tool(name).run(args, intent, &job).unwrap_err();
            assert!(why.contains("has moved"), "{name}: {why}");
        }
    }
}
