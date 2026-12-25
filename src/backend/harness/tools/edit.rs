//! Replace parts of a file.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path;

use serde_json::{Value, json};

use super::files::{self, MAX_SHOWN, PROBE, Stamp};
use super::write::need;
use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, text_of};
use crate::model::{Diff, Location, ToolKind};

const MAX_SIZE: u64 = 16 * 1024 * 1024;

const BOM: &[u8] = "\u{feff}".as_bytes();

pub struct Edit(Spec);

impl Edit {
    pub fn new() -> Self {
        Self(Spec {
            name: "edit".into(),
            description: "Replace text in a file. Each old must be in the file exactly once, with \
                          the same spaces and line ends, so give enough lines around it. All \
                          edits are done, or none."
                .into(),
            input: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "edits": {"type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "old": {"type": "string"},
                            "new": {"type": "string"}
                        },
                        "required": ["old", "new"],
                        "additionalProperties": false
                    }}
                },
                "required": ["path", "edits"],
                "additionalProperties": false
            }),
            kind: ToolKind::Edit,
        })
    }
}

/// Old and new texts.
fn pairs(args: &Value) -> Vec<(&str, &str)> {
    let edits = args.get("edits").and_then(Value::as_array);
    let pair = |edit| (text_of(edit, "old"), text_of(edit, "new"));
    edits.into_iter().flatten().map(pair).collect()
}

fn parts(path: &str, args: &Value) -> Vec<Diff> {
    let part = |(old, new): (&str, &str)| Diff {
        path: path.into(),
        old: Some(old.into()),
        new: new.into(),
        is_part: true,
    };
    pairs(args).into_iter().map(part).collect()
}

struct Change {
    data: fs::Metadata,
    old: Vec<u8>,
    new: Vec<u8>,
    /// Where the new texts are.
    lines: Vec<usize>,
}

/// What the edits make of the file as it is now.
fn change(path: &Path, shown: &str, args: &Value, place: &Place) -> Result<Change, ToolError> {
    let failed = |err| files::error(Path::new(shown), &err);
    // Not opened if it is something else: a pipe would block.
    let data = fs::symlink_metadata(path).map_err(failed)?;
    if !data.is_file() {
        return Err(ToolError(format!("{shown} is not a file.")));
    }
    if data.len() > MAX_SIZE {
        let text = format!("{shown} is too large for this tool, use a command such as sed.");
        return Err(ToolError(text));
    }
    let mut file = File::open(path).map_err(failed)?;
    let data = file.metadata().map_err(failed)?;
    if place.seen.is_same(path, Stamp::from(&data)) == Some(false) {
        return Err(files::changed(shown));
    }
    let mut old = Vec::new();
    file.read_to_end(&mut old).map_err(failed)?;
    if old.iter().take(PROBE).any(|b| *b == 0) {
        return Err(ToolError(format!("{shown} is no text file.")));
    }
    let (new, lines) = apply(&old, &pairs(args))
        .map_err(|why| ToolError(format!("{why} Nothing in {shown} was changed.")))?;
    Ok(Change {
        data,
        old,
        new,
        lines,
    })
}

impl Tool for Edit {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn view(&self, args: &Value, place: &Place) -> Intent {
        let path = files::as_given(text_of(args, "path"), place);
        Intent {
            locations: vec![Location {
                path: path.clone(),
                line: None,
            }],
            edits: parts(&path, args),
            ..Intent::new(
                path,
                Need::WriteOutside("nobody has looked where it is".into()),
            )
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let given = text_of(args, "path");
        let path = files::existing(given, place)?;
        let need = need(given, &path, place)?;
        let shown = files::shown(&path, place);
        let edits = match change(&path, &shown, args, place) {
            Ok(change) if change.old.len().max(change.new.len()) <= MAX_SHOWN => {
                // With the whole file the user sees the numbers of the lines.
                let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
                vec![Diff {
                    path: shown.clone(),
                    old: Some(text(&change.old)),
                    new: text(&change.new),
                    is_part: false,
                }]
            }
            // What is wrong tells something about the text of the file. So the model gets
            // it only when it may use this file.
            Err(why) if !matches!(need, Need::WriteOutside(_)) => return Err(why),
            _ => parts(&shown, args),
        };
        Ok(Intent {
            title: shown.clone(),
            need,
            exact: path.display().to_string(),
            locations: vec![Location {
                path: shown,
                line: None,
            }],
            edits,
            input: Vec::new(),
            dir: files::dir_to_open(&path, place),
            path,
        })
    }

    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError> {
        let shown = &intent.title;
        let change = change(&intent.path, shown, args, job.place)?;
        let stamp = files::put(&intent.path, &change.new, Some(&change.data))?;
        job.place.seen.edited(&intent.path, stamp);
        let lines: Vec<_> = change.lines.iter().map(usize::to_string).collect();
        let text = match lines.as_slice() {
            [line] => format!("Changed {shown} at line {line}."),
            lines => format!("Changed {shown} at lines {}.", lines.join(", ")),
        };
        Ok(Output::text(text))
    }
}

fn line_of(text: &[u8], at: usize) -> usize {
    1 + text.iter().take(at).filter(|b| **b == b'\n').count()
}

/// A text with \n for every line end, and where there was \r\n.
struct Plain {
    text: Vec<u8>,
    /// Places in `text`, in order.
    crlf: Vec<usize>,
}

impl Plain {
    fn new(file: &[u8]) -> Self {
        let mut text = Vec::with_capacity(file.len());
        let mut crlf = Vec::new();
        for (at, byte) in file.iter().enumerate() {
            if *byte == b'\r' && file.get(at + 1) == Some(&b'\n') {
                crlf.push(text.len());
            } else {
                text.push(*byte);
            }
        }
        Self { text, crlf }
    }

    /// The place in the file.
    fn in_file(&self, at: usize) -> usize {
        at + self.crlf.partition_point(|crlf| *crlf < at)
    }

    /// Whether lines end with \r\n here: as the next line end, or the last one.
    fn is_crlf(&self, at: usize) -> bool {
        let next = self.text.iter().skip(at).position(|b| *b == b'\n');
        let last = || self.text.iter().rposition(|b| *b == b'\n');
        let end = next.map(|next| at + next).or_else(last);
        end.is_some_and(|end| self.crlf.binary_search(&end).is_ok())
    }

    /// Every place of a text, also those that overlap: then nobody knows which is meant.
    /// No more than a few, for the message.
    fn places(&self, part: &[u8]) -> Vec<usize> {
        self.places_if(part, |_| true)
    }

    fn places_if(&self, part: &[u8], is_right: impl Fn(usize) -> bool) -> Vec<usize> {
        let windows = self.text.windows(part.len().max(1)).enumerate();
        let found = windows.filter(|(at, window)| *window == part && is_right(*at));
        found.map(|(at, _)| at).take(10).collect()
    }

    fn line(&self, at: usize) -> usize {
        line_of(&self.text, at)
    }
}

/// A text without the numbers of lines, if each line has the next one.
fn without_numbers(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut last = None;
    for line in text.split_inclusive('\n') {
        let (number, line) = line.split_once('\t')?;
        let number: usize = number.trim_start().parse().ok()?;
        if last.is_some_and(|last| number != last + 1) {
            return None;
        }
        last = Some(number);
        out.push_str(line);
    }
    last.is_some().then_some(out)
}

fn first_number(text: &str) -> Option<usize> {
    text.split_once('\t')?.0.trim_start().parse().ok()
}

fn has_number(line: &str) -> bool {
    let number = line.split_once('\t').map(|(number, _)| number.trim_start());
    number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn with_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Do all edits on the text as it was. The new text, and the lines where the new parts
/// start. The error is for the model.
///
/// Models write \n, whatever the file has. So line ends count as the same when a text is
/// looked for, and a new one becomes what the file has in that place.
fn apply(file: &[u8], edits: &[(&str, &str)]) -> Result<(Vec<u8>, Vec<usize>), String> {
    if edits.is_empty() {
        return Err("There are no edits.".into());
    }
    let (bom, text) = match file.strip_prefix(BOM) {
        Some(text) => (BOM, text),
        None => (&[][..], file),
    };
    let plain = Plain::new(text);
    let mut changes = Vec::new();
    for (number, (old, new)) in (1..).zip(edits) {
        // The model may see it, and leaves it out.
        let [old, new] = [old, new].map(|text| text.trim_start_matches('\u{feff}'));
        let which = if edits.len() == 1 {
            String::new()
        } else {
            format!("Edit {number}: ")
        };
        if old.is_empty() {
            return Err(format!("{which}old is empty. Give the text to replace."));
        }
        if old == new {
            return Err(format!("{which}old and new are the same."));
        }
        let mut old = old.replace("\r\n", "\n");
        let mut new = new.to_string();
        let mut places = plain.places(old.as_bytes());
        if let [at] = places.as_slice()
            && !old.lines().any(has_number)
            && without_numbers(&new).is_some()
            && first_number(&new) == Some(plain.line(*at))
        {
            return Err(format!(
                "{which}new has the line numbers that read puts in front. Give it without them."
            ));
        }
        if places.is_empty()
            && let Some(text) = without_numbers(&old)
        {
            // Copied with the numbers that `read` puts in front of whole lines.
            places = plain.places_if(text.as_bytes(), |at| {
                at == 0 || plain.text.get(at - 1) == Some(&b'\n')
            });
            old = text;
            new = match without_numbers(&new) {
                Some(text) => text,
                // With a line more or less they do not follow each other.
                None if new.lines().any(has_number) => {
                    return Err(format!(
                        "{which}old and new have the line numbers that read puts in front. Give \
                         both without them."
                    ));
                }
                None => new,
            };
        }
        match places.as_slice() {
            [at] => {
                let place = plain.in_file(*at)..plain.in_file(at + old.len());
                let new = if plain.is_crlf(*at) {
                    with_crlf(&new)
                } else if plain.text.contains(&b'\n') {
                    new.replace("\r\n", "\n")
                } else {
                    new
                };
                changes.push((place.start, place.end, new, number));
            }
            [] => return Err(format!("{which}{}", not_found(&plain, &old, &new))),
            many => {
                let lines: Vec<_> = many.iter().map(|at| plain.line(*at).to_string()).collect();
                return Err(format!(
                    "{which}The old text is there more than once, at lines {}. Add lines around \
                     it.",
                    lines.join(", ")
                ));
            }
        }
    }
    changes.sort_unstable();
    let mut out = bom.to_vec();
    let mut lines = Vec::new();
    let mut end = 0;
    for (start, next, new, number) in changes {
        let Some(between) = text.get(end..start) else {
            return Err(format!(
                "Edit {number} changes the same text as another one. Make one edit of them."
            ));
        };
        out.extend_from_slice(between);
        lines.push(line_of(&out, out.len()));
        out.extend_from_slice(new.as_bytes());
        end = next;
    }
    out.extend_from_slice(text.get(end..).unwrap_or_default());
    if out == file {
        // Only line ends or a mark at the start are different, and those stay.
        return Err(
            "Nothing would change: line ends stay as they are in the file. To convert \
                    them, use a command."
                .into(),
        );
    }
    Ok((out, lines))
}

/// Say what could be wrong.
fn not_found(plain: &Plain, old: &str, new: &str) -> String {
    let text = String::from_utf8_lossy(&plain.text);
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let old: Vec<&str> = old.trim().lines().map(str::trim).collect();
    if let Some(at) = lines.windows(old.len().max(1)).position(|part| part == old) {
        return format!(
            "The old text is not there. At line {} it is the same with other spaces: read it \
             again and copy it exactly.",
            at + 1
        );
    }
    // A short one could be there for any reason.
    if new.len() >= 8
        && let [at] = plain.places(new.as_bytes())[..]
    {
        let line = plain.line(at);
        return format!("The old text is not there, but the new one is, at line {line}.");
    }
    "The old text is not there. Read the file again and copy it exactly.".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::Need;
    use crate::backend::harness::tools::tests::{Project, run, tool};
    use std::os::unix::fs::PermissionsExt;

    fn edited(file: &str, edits: &[(&str, &str)]) -> Result<String, String> {
        apply(file.as_bytes(), edits).map(|(new, _)| String::from_utf8(new).unwrap())
    }

    #[test]
    fn what_it_does() {
        for (file, edits, expected) in [
            ("a b c", vec![("b", "x")], "a x c"),
            // Each is compared with the file as it was, in any order.
            ("a b c", vec![("c", "a"), ("a", "b"), ("b", "c")], "b c a"),
            ("a\nb\n", vec![("b\n", "")], "a\n"),
            ("a\nb", vec![("b", "b\n")], "a\nb\n"),
            // Line ends stay, whatever the model writes.
            ("a\r\nb\r\n", vec![("a\nb", "c\nd\ne")], "c\r\nd\r\ne\r\n"),
            ("a\r\nb\r\n", vec![("a\r\nb", "c")], "c\r\n"),
            ("a\r\nb\r\n", vec![("a", "a\nx")], "a\r\nx\r\nb\r\n"),
            // Both kinds in a file: as in that place, and never half of a line end.
            ("a\nb\r\nc\r\n", vec![("a\nb", "x\ny")], "x\ny\r\nc\r\n"),
            ("a\nb\r\nc\r\n", vec![("b\nc", "x\ny")], "a\nx\r\ny\r\n"),
            ("a\nb\r\nc", vec![("\nc", "")], "a\nb"),
            ("a\r\nb\nc\r\n", vec![("a\nb\nc", "x")], "x\r\n"),
            // With the numbers of `read`, unless they are in the file.
            (
                "a\n\tb\nc\n",
                vec![("1\ta\n2\t\tb", "1\tx\n2\t\ty")],
                "x\n\ty\nc\n",
            ),
            ("a\n\tb\nc\n", vec![("2\t\tb\n", "\ty\n")], "a\n\ty\nc\n"),
            ("1\ta\n", vec![("1\ta", "2\tb")], "2\tb\n"),
            ("\u{feff}a b", vec![("a", "x")], "\u{feff}x b"),
            ("\u{feff}a b", vec![("\u{feff}a", "x")], "\u{feff}x b"),
        ] {
            assert_eq!(
                edited(file, &edits).as_deref(),
                Ok(expected),
                "{file:?} {edits:?}"
            );
        }
        let (_, lines) = apply(b"a\nb\nc\n", &[("c", "x"), ("a", "1\n2")]).unwrap();
        assert_eq!(lines, [1, 4], "in the new file");
    }

    #[test]
    fn what_it_refuses() {
        for (file, edits, part) in [
            ("a", vec![], "no edits"),
            ("a", vec![("", "x")], "old is empty"),
            ("a", vec![("a", "a")], "are the same"),
            ("a\nb\n", vec![("1\ta\n3\tb", "x")], "is not there"),
            (
                "a\nb\na\n",
                vec![("a", "x")],
                "more than once, at lines 1, 3",
            ),
            // Two places that overlap are two places.
            ("aaa", vec![("aa", "x")], "more than once"),
            (
                "a\nb\na\r\nb",
                vec![("a\nb", "x")],
                "more than once, at lines 1, 3",
            ),
            (
                "abc",
                vec![("ab", "x"), ("bc", "y")],
                "Edit 2 changes the same text",
            ),
            (
                "a b",
                vec![("b", "x"), ("c", "y")],
                "Edit 2: The old text is not there.",
            ),
            (
                "x\n  a\n\tb\n",
                vec![("a\n  b", "x")],
                "At line 2 it is the same with other spaces",
            ),
            (
                "a\nnew text\n",
                vec![("old", "new text")],
                "but the new one is, at line 2",
            ),
        ] {
            let error = edited(file, &edits).unwrap_err();
            assert!(error.contains(part), "{file:?} {edits:?}: {error}");
        }
    }

    /// H6: against a simple reference, on files with all kinds of line ends and bytes.
    #[test]
    fn nothing_else_changes() {
        let mut seed = 1_u64;
        let mut below = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % n
        };
        let mut done = 0;
        for _ in 0..20_000 {
            let ends: &[&[u8]] = match below(3) {
                0 => &[b"\n"],
                1 => &[b"\r\n"],
                _ => &[b"\n", b"\r\n"],
            };
            let words: [&[u8]; 6] = [b"a", b"b ", b"\t", "\u{e4}".as_bytes(), b"", b"\xff"];
            let mut parts: Vec<Vec<u8>> = Vec::new();
            for _ in 0..below(12) {
                parts.push(words[below(words.len())].to_vec());
                if below(3) == 0 {
                    parts.push(ends[below(ends.len())].to_vec());
                }
            }
            let has_bom = below(4) == 0;
            // Replace a run of parts by a text of the same kind.
            let from = below(parts.len() + 1);
            let to = from + below(parts.len() + 1 - from);
            let old = parts[from..to].concat();
            let new = ["x", "y\nz", "", "\n", "y\r\nz"][below(5)];
            let bom = if has_bom { BOM } else { &[] };
            let file = [bom, &parts.concat()].concat();
            let Ok(old) = String::from_utf8(old) else {
                continue;
            };
            // As a model gives it.
            let given = if below(2) == 0 {
                old.replace("\r\n", "\n")
            } else {
                old.clone()
            };
            let Ok((result, _)) = apply(&file, &[(&given, new)]) else {
                continue;
            };
            done += 1;
            // Only one place, so what is before and after it is known.
            let before = [bom, &parts[..from].concat()].concat();
            let after = parts[to..].concat();
            assert!(
                result.starts_with(&before) && result.ends_with(&after),
                "{file:?}"
            );
            let middle = &result[before.len()..result.len() - after.len()];
            let lf = String::from_utf8(middle.to_vec())
                .unwrap()
                .replace("\r\n", "\n");
            assert_eq!(lf, new.replace("\r\n", "\n"), "{file:?} {given:?}");
            if ends == [b"\r\n"] && file.contains(&b'\n') {
                assert_eq!(middle, with_crlf(new).as_bytes());
            } else if ends == [b"\n"] && file.contains(&b'\n') {
                assert_eq!(middle, new.replace("\r\n", "\n").as_bytes());
            }
        }
        assert!(done > 3000, "{done}");
    }

    /// The numbers of `read` never get into a file.
    #[test]
    fn line_numbers() {
        let file = "a\nb\nc\n";
        let error = apply(file.as_bytes(), &[("b\n", "2\tb\n3\tnew\n")]).unwrap_err();
        assert!(error.contains("new has the line numbers"), "{error}");
        // The number is a part of the text here, of a line that is not there.
        for (file, old) in [("1\t100\n2\t200\n", "3\t200"), ("xfoo();\n", "9\tfoo();")] {
            assert!(apply(file.as_bytes(), &[(old, "new")]).is_err(), "{old}");
        }
        // These are no numbers of lines.
        assert!(apply(file.as_bytes(), &[("b\n", "7\tb\n")]).is_ok());
        for (old, new) in [
            ("1\ta\n2\tb\n3\tc\n", "1\ta\n3\tc\n"),
            ("1\ta\n2\tb\n", "1\ta\nnew\n2\tb\n"),
            ("1\ta\n2\tb\n", "1\ta\n2\tnew\n2\tb\n"),
        ] {
            let error = edited(file, &[(old, new)]).unwrap_err();
            assert!(error.contains("without them"), "{new:?}: {error}");
        }
    }

    #[test]
    fn files() {
        let p = Project::new();
        let file = p.place.cwd.join("a");
        let edit = |old: &str, new: &str| {
            let args = json!({"path": "a", "edits": [{"old": old, "new": new}]});
            match run("edit", args, &p.place) {
                Ok(output) => output.text,
                Err(ToolError(text)) => format!("error: {text}"),
            }
        };
        assert!(edit("a", "b").contains("There is no a."));
        fs::write(&file, "1\n2\n3\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        // The text shows that the model knows the file, from a command maybe.
        assert_eq!(edit("2", "two"), "Changed a at line 2.");
        assert_eq!(edit("two", "zwei"), "Changed a at line 2.");
        assert_eq!(fs::read(&file).unwrap(), b"1\nzwei\n3\n");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(edit("two", "x").ends_with("Nothing in a was changed."));
        // H7
        fs::write(&file, "1\nuser\n3\n").unwrap();
        assert!(edit("3", "x").contains("has changed"));
        run("read", json!({"path": "a"}), &p.place).unwrap();
        assert_eq!(edit("3", "x"), "Changed a at line 3.");
        fs::write(p.place.cwd.join("a"), b"\0\x01").unwrap();
        run("read", json!({"path": "a"}), &p.place).unwrap_err();
        assert!(edit("a", "b").contains("has changed"));

        // The question shows the change in the whole file.
        fs::write(p.place.cwd.join("b"), "1\n2\n").unwrap();
        let args = json!({"path": "b", "edits": [{"old": "2", "new": "3"}]});
        let intent = tool("edit").plan(&args, &p.place).unwrap();
        assert_eq!(intent.need, Need::Write);
        assert_eq!(intent.edits[0].old.as_deref(), Some("1\n2\n"));
        assert_eq!(intent.edits[0].new, "1\n3\n");
        assert_eq!(
            fs::read(p.place.cwd.join("b")).unwrap(),
            b"1\n2\n",
            "only a plan"
        );
    }

    /// What replaces a file is what it was, only with other text.
    #[test]
    fn who_may_read_it() {
        use std::os::unix::fs::MetadataExt;
        let p = Project::new();
        let file = p.place.cwd.join("a");
        let edit = |old: &str, new: &str| {
            run("read", json!({"path": "a"}), &p.place).unwrap();
            let edits = json!({"path": "a", "edits": [{"old": old, "new": new}]});
            run("edit", edits, &p.place)
        };
        fs::write(&file, "one\r\ntwo\r\n").unwrap();
        // Another group of ours, if there is one.
        let groups = std::process::Command::new("id").arg("-G").output().unwrap();
        let groups = String::from_utf8(groups.stdout).unwrap();
        let own = fs::metadata(&file).unwrap().gid();
        let groups = groups.split_whitespace().map(|id| id.parse().unwrap());
        let is_other =
            |id: &u32| *id != own && std::os::unix::fs::chown(&file, None, Some(*id)).is_ok();
        let group = groups.into_iter().find(is_other).unwrap_or(own);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        edit("one", "three").unwrap();
        let after = fs::metadata(&file).unwrap();
        assert_eq!((after.gid(), after.mode() & 0o777), (group, 0o640));

        let ToolError(why) = edit("three\r\ntwo\r\n", "three\ntwo\n").unwrap_err();
        assert!(why.contains("Nothing would change"), "{why}");

        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let ToolError(why) = edit("two", "four").unwrap_err();
        assert!(why.contains("is read-only"), "{why}");
        assert_eq!(fs::read(&file).unwrap(), b"three\r\ntwo\r\n");
    }
}
