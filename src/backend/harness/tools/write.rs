//! Make a file, or replace all of it.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use super::files::{self, MAX_SHOWN, Stamp};
use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, text_of};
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
        Some(true) => Ok(Some(data)),
        Some(false) => Err(files::changed(shown)),
        None => Err(ToolError(format!(
            "There is a file {shown} already. Read it before you replace it, or use edit."
        ))),
    }
}

/// What files that yach writes need.
pub fn need(given: &str, path: &Path, place: &Place) -> Result<Need, ToolError> {
    if files::is_in_git(path) {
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
        let old = before(&path, &shown, place)?
            .filter(|data| data.len() <= MAX_SHOWN as u64)
            .and_then(|_| fs::read(&path).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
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
        job.place.seen.add(&intent.path, stamp);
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
        };
        assert!(tool("write").run(&args, &intent, &job).is_err());
        assert_eq!(fs::read_dir(p.base.join("other")).unwrap().count(), 0);
    }
}
