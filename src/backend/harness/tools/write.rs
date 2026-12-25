//! Make a file, or replace all of it.

use std::fs;
use std::io::{self, Read as _};
use std::path::Path;

use serde_json::{Value, json};

use super::files::{self, MAX_SHOWN, PROBE, Stamp};
use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, text_of};
use crate::backend::harness::image;
use crate::model::{Diff, Location, ToolKind};

pub struct Write(Spec);

impl Write {
    pub fn new() -> Self {
        Self(Spec {
            name: "write".into(),
            description: "Create a file with its directories, or replace all of it. Use edit to \
                          change a part."
                .into(),
            input: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            kind: ToolKind::Edit,
        })
    }
}

/// What is there now, if it may be replaced.
fn before(path: &Path, shown: &str, place: &Place) -> Result<Option<fs::Metadata>, ToolError> {
    let data = match fs::symlink_metadata(path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(files::error(path, &err)),
    };
    if !data.is_file() {
        return Err(ToolError(format!(
            "{shown} is there already, and is not a file."
        )));
    }
    match place.seen.is_same(path, Stamp::from(&data)) {
        Some(true) => match place.seen.unseen(path) {
            None => Ok(Some(data)),
            Some((line, true)) => Err(ToolError(format!(
                "Line {line} of {shown} is too long to read, and this would replace all of it. Use \
                 a command to replace it, or edit to change a part."
            ))),
            Some((line, false)) => Err(ToolError(format!(
                "You have not read all of {shown}, and this would replace all of it. Read it from \
                 line {line} on first, or use edit to change a part."
            ))),
        },
        Some(false) => Err(files::changed(shown)),
        None if !is_text(path) => Err(ToolError(format!(
            "There is a file {shown} already, and it is no text. Use a command to replace it."
        ))),
        None => Err(ToolError(format!(
            "There is a file {shown} already. Read it before you replace it, or use edit."
        ))),
    }
}

const LONGEST: u64 = MAX_SHOWN as u64;

/// Whether `read` and `edit` would take it.
fn is_text(path: &Path) -> bool {
    let mut start = Vec::new();
    let file = fs::File::open(path);
    let read = file.and_then(|file| file.take(PROBE as u64).read_to_end(&mut start));
    read.is_err() || (!start.contains(&0) && image::kind(&start).is_none())
}

/// What files that yach writes need.
pub fn need(given: &str, path: &Path, place: &Place) -> Result<Need, ToolError> {
    // A link in there can lead out of it.
    if files::is_in_git(path) || files::is_in_git(Path::new(given)) {
        let text = "Files of git are not written here. Use git for that.";
        return Err(ToolError(text.into()));
    }
    Ok(match files::why_not_change(given, path, place) {
        Some(why) => Need::WriteOutside(why),
        None if files::is_temp(path, place) => Need::Nothing,
        None => Need::Write,
    })
}

impl Tool for Write {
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
            edits: vec![Diff {
                path: path.clone(),
                old: None,
                new: text_of(args, "content").into(),
                is_part: false,
            }],
            ..Intent::new(
                path,
                Need::WriteOutside("nobody has looked where it is".into()),
            )
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let given = text_of(args, "path");
        let path = files::target(given, place)?;
        let need = need(given, &path, place)?;
        let shown = files::shown(&path, place);
        let old = before(&path, &shown, place)?.and_then(|data| match data.len() {
            0..=LONGEST => Some(String::from_utf8_lossy(&fs::read(&path).ok()?).into_owned()),
            // Without this it looks like a new file.
            len => Some(format!("(too long to show, {len} bytes)\n")),
        });
        Ok(Intent {
            title: shown.clone(),
            need,
            exact: path.display().to_string(),
            locations: vec![Location {
                path: shown.clone(),
                line: None,
            }],
            edits: vec![Diff {
                path: shown,
                old,
                new: text_of(args, "content").into(),
                is_part: false,
            }],
            input: Vec::new(),
            dir: files::dir_to_open(&path, place),
            path,
        })
    }

    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError> {
        let content = text_of(args, "content");
        let before = before(&intent.path, &intent.title, job.place)?;
        let stamp = files::put(&intent.path, content.as_bytes(), before.as_ref())?;
        job.place.seen.wrote(&intent.path, stamp);
        let did = if before.is_some() {
            "Replaced"
        } else {
            "Created"
        };
        let lines = content.lines().count();
        let lines = format!("{lines} line{}", if lines == 1 { "" } else { "s" });
        Ok(Output::text(format!("{did} {} ({lines}).", intent.title)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::Cancel;
    use crate::backend::harness::tools::tests::{Project, run, tool};
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn write(p: &Project, path: &str, content: &str) -> String {
        match run("write", json!({"path": path, "content": content}), &p.place) {
            Ok(output) => output.text,
            Err(ToolError(text)) => format!("error: {text}"),
        }
    }

    fn read(p: &Project, path: &str) {
        run("read", json!({"path": path}), &p.place).unwrap();
    }

    /// What is there tells later sessions what to do, whatever way leads to it.
    #[test]
    fn what_is_for_agents() {
        let p = Project::new();
        let cwd = &p.place.cwd;
        fs::create_dir_all(cwd.join("real")).unwrap();
        fs::create_dir_all(cwd.join(".git")).unwrap();
        fs::write(cwd.join("real/yach.yaml"), "").unwrap();
        let need = |path: &str| {
            let args = json!({"path": path, "content": "x"});
            tool("write")
                .plan(&args, &p.place)
                .map(|intent| intent.need)
        };
        for same in [".AGENTS", ".agent\u{17f}", ".age\u{200d}nts"] {
            let need = need(&format!("{same}/yach.yaml"));
            assert!(matches!(need, Ok(Need::WriteOutside(_))), "{same}");
        }
        assert_eq!(need("real/new").unwrap(), Need::Write);
        symlink("real", cwd.join(".agents")).unwrap();
        for path in [".agents/new", ".agents/a/b", "real/new"] {
            assert!(matches!(need(path), Ok(Need::WriteOutside(_))), "{path}");
        }
        fs::remove_file(cwd.join(".agents")).unwrap();
        fs::create_dir_all(cwd.join(".agents/skills")).unwrap();
        fs::create_dir_all(cwd.join("one")).unwrap();
        run("read", json!({"path": "real/yach.yaml"}), &p.place).unwrap();
        symlink("../real/yach.yaml", cwd.join(".agents/yach.yaml")).unwrap();
        symlink("../../one", cwd.join(".agents/skills/one")).unwrap();
        // It would be about everything.
        symlink("..", cwd.join(".agents/all")).unwrap();
        // There is nothing yet.
        symlink("../gen/later", cwd.join(".agents/later")).unwrap();
        for path in [
            ".agents/yach.yaml",
            "real/yach.yaml",
            "one/SKILL.md",
            "gen/later/x",
            ".agents/all/x",
        ] {
            assert!(
                matches!(need(path), Ok(Need::WriteOutside(_))),
                "{path}: {:?}",
                need(path)
            );
        }
        assert_eq!(need("real/new").unwrap(), Need::Write);
        symlink("../real", cwd.join(".git/hooks")).unwrap();
        assert!(need(".git/hooks/pre-commit").is_err());
        // By a name that says nothing.
        symlink(".git", cwd.join("other")).unwrap();
        assert!(need("other/config").is_err());
    }

    /// What it has not seen would be gone without a word.
    #[test]
    fn only_what_was_read_is_replaced() {
        let p = Project::new();
        let file = p.place.cwd.join("a");
        let lines: String = (1..=50).map(|n| format!("{n}\n")).collect();
        let read = |args| run("read", args, &p.place).unwrap();
        fs::write(&file, &lines).unwrap();
        read(json!({"path": "a", "limit": 20}));
        let error = write(&p, "a", "x");
        assert!(error.contains("from line 21 on"), "{error}");
        // With a gap it is still not all.
        read(json!({"path": "a", "offset": 40}));
        assert!(write(&p, "a", "x").contains("from line 21 on"));
        read(json!({"path": "a", "offset": 21, "limit": 10}));
        read(json!({"path": "a", "offset": 31}));
        // A change by the model does not make it forget the rest, nor know it.
        let edit = |new: &str, old: &str| {
            let args = json!({"path": "a", "edits": [{"old": old, "new": new}]});
            run("edit", args, &p.place).unwrap()
        };
        edit("fifty", "50");
        assert_eq!(write(&p, "a", "x\ny\n"), "Replaced a (2 lines).");
        fs::write(&file, &lines).unwrap();
        read(json!({"path": "a", "limit": 1}));
        edit("fifty", "50");
        assert!(write(&p, "a", "x").contains("from line 1 on"));
        // One that no `read` shows as a whole, nor in a small context.
        for (text, room) in [("x".repeat(60_000), usize::MAX), ("y".repeat(9000), 8000)] {
            fs::write(&file, format!("{text}\nend\n")).unwrap();
            let mut place = p.place.apart();
            place.room = room;
            let read = |args| run("read", args, &place).unwrap().text;
            assert!(read(json!({"path": "a"})).len() <= room.min(60_000));
            read(json!({"path": "a", "offset": 2}));
            let args = json!({"path": "a", "content": "x"});
            let ToolError(error) = run("write", args, &place).unwrap_err();
            assert!(error.contains("Line 1 of a is too long"), "{error}");
        }
        // Each byte becomes three, and the middle is cut out.
        fs::write(&file, b"\xe9\n".repeat(1100)).unwrap();
        let mut place = p.place.apart();
        place.room = 8000;
        run("read", json!({"path": "a"}), &place).unwrap();
        assert!(run("write", json!({"path": "a", "content": "x"}), &place).is_err());
        // The advice for others cannot be to read them.
        fs::write(p.place.cwd.join("b"), b"\0\x01").unwrap();
        assert!(write(&p, "b", "x").contains("Use a command"));
    }

    #[test]
    fn new_files() {
        let p = Project::new();
        assert_eq!(
            write(&p, "a/b/c.txt", "1\n2"),
            "Created a/b/c.txt (2 lines)."
        );
        let file = p.place.cwd.join("a/b/c.txt");
        assert_eq!(fs::read(&file).unwrap(), b"1\n2");
        // As any other program makes it, and nothing else is left.
        fs::write(p.place.cwd.join("other"), "").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(&file), mode(&p.place.cwd.join("other")));
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
        // The model knows what it wrote.
        assert_eq!(
            write(&p, "a/b/c.txt", "3\n"),
            "Replaced a/b/c.txt (1 line)."
        );
        for (path, part) in [
            ("a", "is not a file"),
            ("a/b/c.txt/d", "Not a directory"),
            ("no/../../x", "Cannot tell where"),
            ("~/x", "use an absolute path"),
            (".git/hooks/pre-commit", "Use git"),
            ("a/.GIT/config", "Use git"),
        ] {
            let text = write(&p, path, "x");
            assert!(
                text.starts_with("error: ") && text.contains(part),
                "{path}: {text}"
            );
        }
    }

    /// H7
    #[test]
    fn files_of_others_are_not_overwritten() {
        let p = Project::new();
        let file = p.place.cwd.join("a");
        fs::write(&file, "user").unwrap();
        assert!(write(&p, "a", "x").contains("Read it before"));
        read(&p, "a");
        fs::write(&file, "resu").unwrap();
        assert!(write(&p, "a", "x").contains("has changed"));
        assert_eq!(fs::read(&file).unwrap(), b"resu");
        read(&p, "a");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(write(&p, "a", "x").starts_with("Replaced"));
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o750
        );

        // Changed or made after the question was asked.
        let job = Job {
            cancel: &Cancel::default(),
            place: &p.place,
            live: &|_| {},
            is_called: &|| false,
        };
        for path in ["a", "new"] {
            let args = json!({"path": path, "content": "mine"});
            let intent = tool("write").plan(&args, &p.place).unwrap();
            fs::write(p.place.cwd.join(path), "theirs").unwrap();
            assert!(tool("write").run(&args, &intent, &job).is_err());
            assert_eq!(fs::read(p.place.cwd.join(path)).unwrap(), b"theirs");
        }
        // The last moment: between the look and the change.
        let old = fs::metadata(&file).unwrap();
        fs::write(&file, "longer than before").unwrap();
        assert!(files::put(&file, b"mine", Some(&old)).is_err());
        assert!(files::put(&file, b"mine", None).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"longer than before");
        let names = fs::read_dir(&p.place.cwd).unwrap().count();
        assert_eq!(names, 2, "nothing else is left");
    }

    /// H4: links lead to where they lead.
    #[test]
    fn where_it_goes() {
        let p = Project::new();
        let dir = &p.place.cwd;
        fs::create_dir(p.base.join("other")).unwrap();
        fs::write(dir.join("real"), "").unwrap();
        symlink("real", dir.join("link")).unwrap();
        symlink(p.base.join("other"), dir.join("out")).unwrap();
        symlink("/no/such/file", dir.join("broken")).unwrap();
        let plan = |path: &str| {
            let args = json!({"path": path, "content": "x"});
            tool("write").plan(&args, &p.place)
        };
        assert_eq!(plan("new/file").unwrap().need, Need::Write);
        // The directory for temporary files, but not what is next to it.
        let temp = |name: &str| p.base.join(name).display().to_string();
        assert_eq!(plan(&temp("temp/new/a")).unwrap().need, Need::Nothing);
        for name in ["$TMPDIR/new/a", "${TMPDIR}//new/a"] {
            let intent = plan(name).unwrap();
            assert_eq!(intent.need, Need::Nothing);
            assert_eq!(intent.path, p.base.join("temp/new/a"));
        }
        assert_eq!(plan("$TMPDIR2/a").unwrap().need, Need::Write);
        let out = plan("$TMPDIR/../a").unwrap().need;
        assert!(matches!(out, Need::WriteOutside(_)), "{out:?}");
        symlink(p.base.join("other"), p.base.join("temp/out")).unwrap();
        fs::write(dir.join(".env"), "").unwrap();
        symlink(".env", dir.join("plain")).unwrap();
        read(&p, ".env");
        for path in [
            &temp("temp2"),
            &temp("temp/out/a"),
            &temp("temp/.env"),
            ".env",
            "plain",
        ] {
            let need = plan(path).unwrap().need;
            assert!(matches!(need, Need::WriteOutside(_)), "{path}: {need:?}");
        }
        for path in [
            "out/a",
            "out/new/a",
            "../a",
            "../project2/a",
            "/tmp/yach-no",
        ] {
            let need = plan(path).unwrap().need;
            assert!(matches!(need, Need::WriteOutside(_)), "{path}: {need:?}");
        }
        assert!(plan("broken").unwrap_err().0.contains("is a link to"));
        // The link stays one.
        read(&p, "link");
        assert_eq!(write(&p, "link", "x"), "Replaced real (1 line).");
        assert!(dir.join("link").is_symlink());
        assert_eq!(fs::read(dir.join("real")).unwrap(), b"x");
        // A directory that became a link after the question.
        fs::create_dir(dir.join("sub")).unwrap();
        let args = json!({"path": "sub/a", "content": "x"});
        let intent = tool("write").plan(&args, &p.place).unwrap();
        fs::remove_dir(dir.join("sub")).unwrap();
        symlink(p.base.join("other"), dir.join("sub")).unwrap();
        let job = Job {
            cancel: &Cancel::default(),
            place: &p.place,
            live: &|_| {},
            is_called: &|| false,
        };
        assert!(tool("write").run(&args, &intent, &job).is_err());
        assert_eq!(fs::read_dir(p.base.join("other")).unwrap().count(), 0);
    }
}
