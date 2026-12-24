//! Commands from the configuration as tools. The user wrote what runs, the model gives
//! arguments: each one stays a single word, whatever is in it.

use std::path::Path;

use serde_json::{Map, Value, json};

use super::shell::execute;
use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, fields, files};
use crate::backend::harness::sandbox::State;
use crate::model::ToolKind;

/// What the configuration says about a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub description: String,
    /// JSON Schema of an object.
    pub input: Value,
    /// A program and its arguments. `{name}` stands for the argument of that name.
    pub command: Vec<String>,
    pub kind: ToolKind,
    /// Whether it needs a yes, as `shell` does.
    pub asks: bool,
    /// Whether it runs in the sandbox, if there is one.
    pub in_sandbox: bool,
    /// In seconds.
    pub timeout: u64,
    /// The arguments that are paths.
    pub paths: Vec<String>,
}

pub struct Command {
    spec: Spec,
    entry: Entry,
}

impl Command {
    pub fn new(entry: &Entry) -> Self {
        Self {
            spec: Spec {
                name: entry.name.clone(),
                description: entry.description.clone(),
                input: entry.input.clone(),
                kind: entry.kind,
            },
            entry: entry.clone(),
        }
    }

    /// The program and its arguments. One with a mark that the model gave no value for is
    /// left out, so `--limit={limit}` is there or not.
    fn words(&self, args: &Value) -> Result<Vec<String>, ToolError> {
        let mut words = Vec::new();
        let mut after_options = false;
        for word in &self.entry.command {
            let Some(filled) = fill(word, args)? else {
                continue;
            };
            let is_from_model = word.starts_with('{') && *word != filled;
            if is_from_model && filled.starts_with('-') && !after_options {
                return Err(ToolError(format!(
                    "{filled:?} would be an option for the command, a value may not start with -."
                )));
            }
            after_options |= word == "--";
            words.push(filled);
        }
        Ok(words)
    }

    /// The arguments with their paths as they really are, if the command may have them.
    fn checked(&self, args: &Value, place: &Place) -> Result<Value, ToolError> {
        let mut args = args.clone();
        for name in &self.entry.paths {
            let Some(value) = args.get_mut(name) else {
                continue;
            };
            let given = value.as_str().unwrap_or_default();
            let path = files::target(given, place)?;
            if let Some(why) = self.why_not(given, &path, place) {
                // No question: a yes to a path would also be one to the command.
                return Err(ToolError(format!(
                    "Not possible: {why}. {} takes only files of the project.",
                    self.entry.name
                )));
            }
            let path = path.into_os_string().into_string();
            *value = path
                .map_err(|_| ToolError(format!("The path {given} is not UTF-8.")))?
                .into();
        }
        Ok(args)
    }

    fn why_not(&self, given: &str, path: &Path, place: &Place) -> Option<String> {
        if matches!(self.entry.kind, ToolKind::Read | ToolKind::Search) {
            return files::why_not_read(given, path, place);
        }
        if files::is_in_git(path) {
            return Some(format!("{given} belongs to git"));
        }
        files::why_not_change(given, path, place)
    }
}

/// The word with its marks replaced. `None` if a value is not there.
fn fill(word: &str, args: &Value) -> Result<Option<String>, ToolError> {
    let mut out = String::new();
    let mut rest = word;
    while let Some((before, name, after)) = next_mark(rest) {
        out.push_str(before);
        let text = match args.get(name) {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
        };
        if text.contains('\0') {
            return Err(ToolError(format!("{name} has a zero byte.")));
        }
        out.push_str(&text);
        rest = after;
    }
    out.push_str(rest);
    Ok(Some(out))
}

/// The next `{name}`: what is before it, the name, and what is after it.
fn next_mark(text: &str) -> Option<(&str, &str, &str)> {
    let mut from = 0;
    loop {
        let start = from + text.get(from..)?.find('{')?;
        let inner = text.get(start + 1..)?;
        let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        let end = inner.find(|c| !is_part(c)).unwrap_or(inner.len());
        if let (1.., Some(after)) = (end, inner.get(end..)?.strip_prefix('}')) {
            return Some((text.get(..start)?, inner.get(..end)?, after));
        }
        from = start + 1;
    }
}

impl Tool for Command {
    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn view(&self, args: &Value, _: &Place) -> Intent {
        let words = self.words(args).unwrap_or_default();
        let title = if words.is_empty() {
            self.entry.name.clone()
        } else {
            words.join(" ")
        };
        Intent {
            input: fields(args),
            ..Intent::new(title, Need::Run)
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let args = self.checked(args, place)?;
        let words = self.words(&args)?;
        let need = if self.entry.asks {
            Need::Run
        } else {
            Need::Nothing
        };
        Ok(Intent {
            need,
            // The arguments too: the command can read them all.
            exact: json!([self.entry.name, words, args]).to_string(),
            ..self.view(&args, place)
        })
    }

    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError> {
        let checked = self.checked(args, job.place)?;
        // A link can lead to another place by now.
        if self.plan(args, job.place)?.exact != intent.exact {
            return Err(ToolError(
                "Not run: a path leads to another place than when it was allowed.".into(),
            ));
        }
        let args = checked;
        let state = if self.entry.in_sandbox {
            job.place.sandboxed
        } else {
            State::Off
        };
        let input = args.to_string().into_bytes();
        execute(
            self.words(&args)?,
            state,
            self.entry.timeout,
            Some(input),
            job,
        )
    }
}

/// An entry that takes nothing, for a start.
impl Entry {
    pub fn new(name: &str, command: Vec<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            input: json!({"type": "object", "properties": Map::new()}),
            command,
            kind: ToolKind::Execute,
            asks: true,
            in_sandbox: true,
            timeout: super::shell::TIMEOUT,
            paths: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::sandbox::{Sandbox, Setting, Word};
    use crate::backend::harness::tools::Cancel;
    use crate::backend::harness::tools::tests::Project;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn entry(command: &[&str]) -> Entry {
        let command = command.iter().map(|word| word.to_string()).collect();
        Entry::new("x", command)
    }

    fn run(entry: &Entry, args: Value, place: &Place) -> String {
        let tool = Command::new(entry);
        let job = Job {
            cancel: &Cancel::default(),
            place,
            live: &|_| {},
            is_called: &|| false,
        };
        let output = tool
            .plan(&args, place)
            .and_then(|intent| tool.run(&args, &intent, &job));
        match output {
            Ok(output) => output.text,
            Err(ToolError(text)) => format!("error: {text}"),
        }
    }

    #[test]
    fn values_stay_one_word() {
        let p = Project::new();
        let show = |command: &[&str], args| {
            let mut all = vec!["sh", "-c", "for w; do echo \"<$w>\"; done", "sh"];
            all.extend(command);
            run(&entry(&all), args, &p.place)
        };
        let evil = "a b; $(touch bad) `touch bad` 'x'";
        for (command, args, expected) in [
            (&["{a}"][..], json!({"a": evil}), format!("<{evil}>\n")),
            (
                &["--n={n}", "{b}-{n}"],
                json!({"n": 12, "b": true}),
                "<--n=12>\n<true-12>\n".into(),
            ),
            // Not there, so the whole word is not.
            (&["--n={n}", "x"], json!({}), "<x>\n".into()),
            // A value is not looked at again, and this is no mark.
            (
                &["{a}", "{ a }", "{}", "{a", "{{a}}"],
                json!({"a": "{a}"}),
                "<{a}>\n<{ a }>\n<{}>\n<{a>\n<{{a}}>\n".into(),
            ),
            (&["--", "{a}"], json!({"a": "-x"}), "<-->\n<-x>\n".into()),
            (&["--a={a}"], json!({"a": "-x"}), "<--a=-x>\n".into()),
            (&["{a}"], json!({"a": ""}), "<>\n".into()),
        ] {
            assert_eq!(show(command, args), expected, "{command:?}");
        }
        assert!(show(&["{a}"], json!({"a": "-x"})).contains("would be an option"));
        assert!(show(&["{a}{b}"], json!({"a": "", "b": "-x"})).contains("would be an option"));
        assert!(show(&["{a}"], json!({"a": "x\0"})).contains("zero byte"));
        assert!(!p.place.cwd.join("bad").exists());
    }

    #[test]
    fn input_output_and_the_end() {
        let p = Project::new();
        let args = json!({"list": [1, 2]});
        assert_eq!(
            run(&entry(&["cat"]), args.clone(), &p.place),
            r#"{"list":[1,2]}"#
        );
        // One that does not want it, with more than fits in a pipe.
        let long = json!({"a": "x".repeat(1_000_000)});
        assert_eq!(run(&entry(&["true"]), long, &p.place), "[no output]");
        let text = run(&entry(&["sh", "-c", "echo a; exit 3"]), json!({}), &p.place);
        assert_eq!(text, "a\n[exit code 3]");
        let text = run(&entry(&["no-such-program"]), json!({}), &p.place);
        assert!(text.starts_with("error: Cannot run"), "{text}");
        let mut slow = entry(&["sleep", "20"]);
        slow.timeout = 1;
        assert!(run(&slow, json!({}), &p.place).contains("stopped after 1 s"));
    }

    #[test]
    fn paths_are_checked() {
        let mut p = Project::new();
        let dir = p.place.cwd.clone();
        fs::write(dir.join("f"), "").unwrap();
        fs::create_dir(p.base.join("other")).unwrap();
        fs::create_dir(p.base.join("open")).unwrap();
        symlink("../other", dir.join("link")).unwrap();
        p.place.readable.push(p.base.join("open"));
        let mut entry = entry(&["echo", "{path}"]);
        entry.paths = vec!["path".into()];
        let with = |entry: &Entry, path: &str| run(entry, json!({"path": path}), &p.place);
        assert_eq!(with(&entry, "f"), format!("{}/f\n", dir.display()));
        // It could be an option, but is a path from the root now.
        assert_eq!(with(&entry, "-f"), format!("{}/-f\n", dir.display()));
        assert!(with(&entry, "$TMPDIR/x").contains("/temp/x"));
        for path in [
            "../other/x",
            "link/x",
            "/etc/passwd",
            ".env",
            ".git/config",
            "../open/x",
        ] {
            assert!(with(&entry, path).contains("Not possible"), "{path}");
        }
        entry.kind = ToolKind::Read;
        assert!(with(&entry, "../open/x").ends_with("/open/x\n"));
        for path in ["../other/x", "link/x", ".env"] {
            assert!(with(&entry, path).contains("Not possible"), "{path}");
        }
        // The yes was for another place.
        let args = json!({"path": "here/x"});
        for name in ["a", "b"] {
            fs::create_dir(dir.join(name)).unwrap();
        }
        symlink("a", dir.join("here")).unwrap();
        let tool = Command::new(&entry);
        let intent = tool.plan(&args, &p.place).unwrap();
        fs::remove_file(dir.join("here")).unwrap();
        symlink("b", dir.join("here")).unwrap();
        let job = Job {
            cancel: &Cancel::default(),
            place: &p.place,
            live: &|_| {},
            is_called: &|| false,
        };
        assert!(tool.run(&args, &intent, &job).is_err());
        // What it reads from its input is the same.
        entry.command = vec!["cat".into()];
        assert!(with(&entry, "f").contains(&format!("{}/f", dir.display())));
    }

    #[test]
    fn questions_and_the_sandbox() {
        let mut p = Project::new();
        let mut entry = entry(&["echo", "{a}"]);
        let plan = |entry: &Entry, a: &str| {
            let intent = Command::new(entry).plan(&json!({"a": a}), &p.place);
            intent.unwrap()
        };
        assert_eq!(plan(&entry, "1").need, Need::Run);
        assert_eq!(plan(&entry, "1").title, "echo 1");
        assert_ne!(plan(&entry, "1").exact, plan(&entry, "2").exact);
        entry.asks = false;
        assert_eq!(plan(&entry, "1").need, Need::Nothing);

        let words = ["sh", "-c", "echo box; exec \"$@\"", "box"];
        let own = words.map(|word| Word::One(word.into()));
        p.place.sandbox = Sandbox::new(Setting::Unset, vec![("box".into(), own.into())]).into();
        p.place.sandboxed = State::Own(0);
        assert_eq!(run(&entry, json!({"a": 1}), &p.place), "box\n1\n");
        entry.in_sandbox = false;
        assert_eq!(run(&entry, json!({"a": 1}), &p.place), "1\n");
    }
}
