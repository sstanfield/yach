//! Search in files, and for files by name. Another program does the work: `rg`, or `git`,
//! or what every system has. The model gives patterns, never a part of a command line.
//!
//! What a pattern for names means, what is left out, and the limits are up to us, so they are
//! the same with each program.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ChildStdout;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::glob::Glob;
use super::shell::{TERM, environment};
use super::{
    Intent, Job, MAX_BYTES, Need, Output, Place, Spec, TICK, Tool, ToolError, files, text_of,
};
use crate::model::ToolKind;
use crate::process::Process;

/// The most lines that `grep` gives, and names that `find` gives.
const MAX_MATCHES: usize = 200;
const MAX_NAMES: usize = 500;

/// The most names that are kept to sort them.
const MAX_KEPT: usize = 100_000;

/// What is shown of a line, in bytes.
const MAX_LINE: usize = 400;

/// The longest path that we take from a program.
const MAX_PATH: usize = 16 * 1024;

/// The most of what a program says is wrong.
const MAX_ERROR: u64 = 1000;

const TIMEOUT: Duration = Duration::from_secs(60);

/// How long a program that has said everything may take to end.
const LAST: Duration = Duration::from_millis(500);

/// A program that can search, with its path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Program {
    /// And whether it should look where `.gitignore` says not to.
    Rg(String, bool),
    /// Only in a repository, and not in a directory that it ignores.
    Git(String),
    /// `grep` and `find`.
    Plain,
}

impl Program {
    /// The best one for a directory or a file.
    fn choose(path: &Path, job: &Job) -> Result<Self, ToolError> {
        if let Some(rg) = installed("rg") {
            let is_ignored = match installed("git").filter(|_| path.is_dir()) {
                Some(git) => is_ignored_dir(&git, path, job)?,
                None => None,
            };
            return Ok(Self::Rg(rg, is_ignored == Some(true)));
        }
        Self::without_rg(path, job)
    }

    fn without_rg(path: &Path, job: &Job) -> Result<Self, ToolError> {
        let Some(git) = installed("git").filter(|_| path.is_dir()) else {
            return Ok(Self::Plain);
        };
        Ok(match is_ignored_dir(&git, path, job)? {
            Some(false) => Self::Git(git),
            _ => Self::Plain,
        })
    }
}

/// Whether git ignores all that is in this directory. `None` if it cannot tell, outside of a
/// repository for example.
fn is_ignored_dir(git: &str, dir: &Path, job: &Job) -> Result<Option<bool>, ToolError> {
    // It says yes at the top of a repository when `*` is in there, whatever comes after it.
    if dir.join(".git").exists() {
        return Ok(Some(false));
    }
    if !dir.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(None);
    }
    let command = [git, "-c", "core.fsmonitor=false", "check-ignore", "-q", "."];
    let command = command.map(str::to_string).into();
    let end = run(command, dir, job, |_| Ok(None), |_| true)?;
    // 128: git does not want to work here.
    Ok(match end.code {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    })
}

/// Whether git ignores this file, as it does with what others have written and a build has
/// fetched. Not if that cannot be told.
pub fn is_ignored(file: &Path, job: &Job) -> bool {
    let (Some(dir), Some(name), Some(git)) = (file.parent(), file.file_name(), installed("git"))
    else {
        return false;
    };
    if !dir.ancestors().any(|dir| dir.join(".git").exists()) {
        return false;
    }
    let name = format!("./{}", name.to_string_lossy());
    let command = [
        &git,
        "-c",
        "core.fsmonitor=false",
        "check-ignore",
        "-q",
        "--",
        &name,
    ];
    let command = command.map(str::to_string).into();
    run(command, dir, job, |_| Ok(None), |_| true).is_ok_and(|end| end.code == Some(0))
}

/// The path of a program. Not one from a directory such as `.`: the project could bring it.
pub fn installed(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    let mut files = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name));
    let is_program = |path: &PathBuf| {
        let data = path.metadata();
        data.is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
    };
    files.find(is_program)?.to_str().map(str::to_string)
}

enum What {
    /// Lines in files.
    Lines,
    Names,
}

pub struct Search {
    spec: Spec,
    what: What,
}

impl Search {
    pub fn grep() -> Self {
        Self {
            what: What::Lines,
            spec: Spec {
                name: "grep".into(),
                description: "Search for a regular expression in the lines of files. Files that \
                              .gitignore names are left out unless path is in there, and .env \
                              files always."
                    .into(),
                input: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "path": {"type": "string", "description": "Directory or file, the project if not given"},
                        "glob": {"type": "string", "description": "Only files with such a name, for example *.rs or src/**/*.{c,h}"},
                        "ignore_case": {"type": "boolean"},
                        "literal": {"type": "boolean", "description": "The pattern is plain text"}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
                kind: ToolKind::Search,
            },
        }
    }

    pub fn find() -> Self {
        Self {
            what: What::Names,
            spec: Spec {
                name: "find".into(),
                description: "Find files by name, for example *.rs or src/**/test_*. Files that \
                              .gitignore names are left out unless path is in there."
                    .into(),
                input: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "With a slash it is about the path below path, without one about the name"},
                        "path": {"type": "string", "description": "Directory, the project if not given"}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
                kind: ToolKind::Search,
            },
        }
    }
}

fn path_of(args: &Value) -> &str {
    match text_of(args, "path") {
        "" => ".",
        path => path,
    }
}

fn is_set(args: &Value, name: &str) -> bool {
    args.get(name).and_then(Value::as_bool).unwrap_or_default()
}

fn title(args: &Value, path: &str) -> String {
    let pattern = text_of(args, "pattern");
    let glob = text_of(args, "glob");
    match (path, glob) {
        (".", "") => pattern.into(),
        (".", glob) => format!("{pattern} in {glob}"),
        (path, "") => format!("{pattern} in {path}"),
        (path, glob) => format!("{pattern} in {path}, {glob}"),
    }
}

impl Tool for Search {
    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn view(&self, args: &Value, place: &Place) -> Intent {
        let path = path_of(args);
        let shown = files::as_given(path, place);
        let mut input = Vec::new();
        for name in ["pattern", "path", "glob", "ignore_case", "literal"] {
            let value = match args.get(name) {
                Some(Value::String(text)) => text.clone(),
                Some(value) => value.to_string(),
                None => continue,
            };
            input.push((name.to_string(), value));
        }
        Intent {
            input,
            ..Intent::new(
                title(args, &shown),
                Need::ReadOutside("nobody has looked where it is".into()),
            )
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let pattern = text_of(args, "pattern");
        if pattern.is_empty() {
            return Err(ToolError("The pattern is empty.".into()));
        }
        if pattern.contains(['\0', '\n']) {
            let text = "The pattern has a line end or a zero byte. Lines are searched one by one.";
            return Err(ToolError(text.into()));
        }
        let glob = match self.what {
            What::Lines => text_of(args, "glob"),
            What::Names => pattern,
        };
        if !glob.is_empty() {
            Glob::new(glob).map_err(ToolError)?;
        }
        // The same as for `read`.
        let given = path_of(args);
        let path = files::existing(given, place)?;
        // Nothing else: a pipe could block for ever.
        let is_right = match self.what {
            What::Lines => path.is_dir() || path.is_file(),
            What::Names => path.is_dir(),
        };
        if !is_right {
            return Err(ToolError(format!("{given} is no directory.")));
        }
        let need =
            files::why_not_read(given, &path, place).map_or(Need::Nothing, Need::ReadOutside);
        let shown = files::shown(&path, place);
        let mut intent = self.view(args, place);
        // Where it really is.
        for (_, value) in intent.input.iter_mut().filter(|(name, _)| name == "path") {
            *value = path.display().to_string();
        }
        Ok(Intent {
            title: title(args, &shown),
            need,
            // Who allows one search has not allowed to read all that is there.
            exact: json!([self.spec.name, pattern, glob, path.display().to_string()]).to_string(),
            dir: files::dir_to_open(&path, place),
            path,
            ..intent
        })
    }

    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError> {
        files::has_not_moved(&intent.path)?;
        let program = Program::choose(&intent.path, job)?;
        match self.what {
            What::Lines => grep(&program, args, &intent.path, job),
            What::Names => find(&program, args, &intent.path, job),
        }
    }
}

/// The program with what it must not do, whatever the user has configured for it: some
/// settings start other programs.
fn base(program: &Program, plain: &str) -> Vec<String> {
    let words: &[&str] = match program {
        Program::Rg(rg, _) => &[
            rg,
            "--no-config",
            "--color=never",
            "--hidden",
            "--glob=!.git",
            // Without it the order is another one each time.
            "--sort=path",
        ],
        Program::Git(git) => &[
            git,
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            // It does not go together with --untracked.
            "-c",
            "submodule.recurse=false",
        ],
        Program::Plain => &[plain],
    };
    let all = matches!(program, Program::Rg(_, true)).then_some("--no-ignore");
    let words = words.iter().copied().chain(all);
    words.map(str::to_string).collect()
}

fn grep_command(program: &Program, args: &Value, target: &str) -> Vec<String> {
    let is_literal = is_set(args, "literal");
    let mut command = base(program, "grep");
    let options: &[&str] = match program {
        Program::Rg(..) => &["--no-heading", "--with-filename", "--null", "-n"],
        Program::Git(_) => &[
            "grep",
            "--untracked",
            "--no-color",
            "--no-column",
            "--no-full-name",
            "-nzI",
            // The others do not know all of \b, \w and \s everywhere, and say nothing.
            if is_literal { "-F" } else { "-P" },
        ],
        Program::Plain => &[
            // Links are not followed, and pipes not opened.
            "-rnIH",
            "-Dskip",
            "--null",
            "--exclude-dir=.git",
            if is_literal { "-F" } else { "-E" },
        ],
    };
    command.extend(options.iter().map(|word| word.to_string()));
    if is_literal && matches!(program, Program::Rg(..)) {
        command.push("-F".into());
    }
    if is_set(args, "ignore_case") {
        command.push("-i".into());
    }
    let mut pattern = text_of(args, "pattern").to_string();
    match program {
        _ if is_literal => {}
        Program::Rg(..) => {}
        // They are letters there, and nothing would be found.
        Program::Git(_) => {
            pattern = with_escapes(&pattern, &[('<', r"\b(?=\w)"), ('>', r"\b(?<=\w)")]);
        }
        Program::Plain => pattern = with_escapes(&pattern, &[('t', "\t")]),
    }
    command.extend(["-e", &pattern, "--", target].map(str::to_string));
    command
}

/// A pattern with something else for some of its escapes. For a place in the text that is only
/// outside of `[]`.
fn with_escapes(pattern: &str, others: &[(char, &str)]) -> String {
    let (mut is_class, mut is_start) = (false, false);
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        let was_start = std::mem::take(&mut is_start);
        match (c, chars.as_str().chars().next()) {
            ('\\', Some(next)) => match others.iter().find(|(escape, _)| *escape == next) {
                Some((_, other)) if !is_class || other.len() == 1 => out.push_str(other),
                _ => out.extend([c, next]),
            },
            _ => {
                match c {
                    '[' if !is_class => (is_class, is_start) = (true, true),
                    // As the first one it is a letter.
                    '^' => is_start = was_start && out.ends_with('['),
                    ']' if !was_start => is_class = false,
                    _ => {}
                }
                out.push(c);
                continue;
            }
        }
        chars.next();
    }
    out
}

fn find_command(program: &Program) -> Vec<String> {
    let mut command = base(program, "find");
    let options: &[&str] = match program {
        Program::Rg(..) => &["--files", "--null", "--", "."],
        Program::Git(_) => &["ls-files", "-zco", "--exclude-standard", "--", "."],
        Program::Plain => &[
            ".", "-name", ".git", "-prune", "-o", "-type", "f", "-print0",
        ],
    };
    command.extend(options.iter().map(|word| word.to_string()));
    command
}

fn grep(program: &Program, args: &Value, path: &Path, job: &Job) -> Result<Output, ToolError> {
    let is_literal = is_set(args, "literal");
    if *program == Program::Plain && !is_literal && text_of(args, "pattern").contains(r"\d") {
        // They would look for the letter, and find nothing without a word about it.
        let text = r"\d is not known here, write [0-9]. This system has no rg.";
        return Err(ToolError(text.into()));
    }
    let glob = match text_of(args, "glob") {
        "" => None,
        glob => Some(Glob::new(glob).map_err(ToolError)?),
    };
    // Names of files are below the directory where it runs, none looks like an option.
    let is_file = path.is_file();
    let (dir, target) = match (is_file, path.parent(), path.file_name()) {
        (true, Some(dir), Some(name)) => {
            let name = name.to_str();
            let name = name.ok_or_else(|| ToolError("Its name is not UTF-8.".into()))?;
            (dir, format!("./{name}"))
        }
        _ => (path, ".".into()),
    };
    let command = grep_command(program, args, &target);
    let (mut text, mut last) = (String::new(), PathBuf::new());
    let (mut count, mut is_more) = (0, false);
    let end = run(command, dir, job, next_match, |found| {
        let below = below(&found.path);
        // Not a word about these: it would tell whether the pattern fits.
        let is_left_out = files::is_secret(below) || files::is_in_git(below);
        let fits = || {
            let name = below.to_string_lossy();
            glob.as_ref().is_none_or(|glob| glob.fits(&name))
        };
        if !is_file && (is_left_out || !fits()) {
            return true;
        }
        let head = if below == last {
            String::new()
        } else {
            let gap = if text.is_empty() { "" } else { "\n" };
            format!("{gap}{}\n", named(&dir.join(below), job.place))
        };
        let line = format!("{}\t{}\n", found.number, found.line);
        if count == MAX_MATCHES || text.len() + head.len() + line.len() > MAX_BYTES {
            is_more = true;
            return false;
        }
        count += 1;
        text.push_str(&head);
        text.push_str(&line);
        below.clone_into(&mut last);
        true
    })?;
    if matches!(program, Program::Git(_)) && end.errors.contains("Perl-compatible") {
        // It was built without them.
        return grep(&Program::Plain, args, path, job);
    }
    if is_more {
        text.push_str(&format!(
            "[These are the first {count} lines, there are more. Use a narrower pattern, path \
             or glob.]"
        ));
    }
    finish(text, "[Nothing found.]", &end, is_more)
}

fn find(program: &Program, args: &Value, path: &Path, job: &Job) -> Result<Output, ToolError> {
    let glob = Glob::new(text_of(args, "pattern")).map_err(ToolError)?;
    let mut names = BTreeSet::new();
    let mut is_more = false;
    let mut end = run(find_command(program), path, job, next_name, |found| {
        let below = below(&found.path);
        // git also names links, and files that are gone.
        let is_file = || {
            let data = path.join(below).symlink_metadata();
            data.is_ok_and(|data| data.is_file())
        };
        if !files::is_in_git(below) && glob.fits(&below.to_string_lossy()) && is_file() {
            is_more = names.len() == MAX_KEPT;
            if !is_more {
                names.insert(below.to_path_buf());
            }
        }
        !is_more
    })?;
    if *program == Program::Plain && end.code == Some(1) {
        // For the others it is "nothing found", here a directory that it cannot read.
        end.code = Some(2);
    }
    let mut text = String::new();
    let mut shown = 0;
    for name in &names {
        let line = named(&path.join(name), job.place);
        if shown == MAX_NAMES || text.len() + line.len() > MAX_BYTES {
            break;
        }
        text.push_str(&line);
        text.push('\n');
        shown += 1;
    }
    if is_more || shown < names.len() {
        let all = if is_more { "more than " } else { "" };
        text.push_str(&format!(
            "[These are {shown} of {all}{} files. Use a narrower pattern or path.]",
            names.len()
        ));
    }
    let nothing = "[No file has such a name. Directories are not found, read lists them.]";
    finish(text, nothing, &end, is_more)
}

/// A path without the `./` that some programs put before it.
fn below(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path.strip_prefix(b"./").unwrap_or(path)))
}

/// A path for the model, on one line whatever is in it.
fn named(path: &Path, place: &Place) -> String {
    files::shown(path, place).replace(char::is_control, "\u{fffd}")
}

/// The text with what went wrong. `is_enough` if we stopped it ourselves.
fn finish(
    mut text: String,
    nothing: &str,
    end: &End,
    is_enough: bool,
) -> Result<Output, ToolError> {
    // 1 is "nothing found".
    let has_failed = !is_enough && end.why.is_none() && !matches!(end.code, Some(0 | 1));
    let errors = end.errors.trim();
    if has_failed && text.is_empty() {
        let errors = if errors.is_empty() {
            "no reason was given"
        } else {
            errors
        };
        return Err(ToolError(format!("The search failed: {errors}")));
    }
    if text.is_empty() && end.why.is_none() {
        text.push_str(nothing);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if let Some(why) = end.why {
        text.push_str(&format!("[Not complete: {why}.]"));
    } else if has_failed {
        text.push_str(&format!("[Not everything was searched: {errors}]"));
    }
    Ok(Output {
        text: text.trim_end_matches('\n').into(),
        is_stopped: end.why.is_some(),
        images: Vec::new(),
    })
}

/// Something that a program found. Only `grep` has a line.
struct Found {
    path: Vec<u8>,
    number: String,
    line: String,
}

/// Bytes up to this one, which is not in the result. `None` at the end. What is over the
/// limit is left out.
fn until(reader: &mut impl BufRead, end: u8, most: usize) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let limit = most as u64 + 1;
    if reader.by_ref().take(limit).read_until(end, &mut bytes)? == 0 {
        return Ok(None);
    }
    if bytes.last() == Some(&end) {
        bytes.pop();
    } else if bytes.len() > most {
        reader.skip_until(end)?;
    }
    Ok(Some(bytes))
}

fn next_name(reader: &mut BufReader<ChildStdout>) -> io::Result<Option<Found>> {
    let path = until(reader, 0, MAX_PATH)?;
    Ok(path.map(|path| Found {
        path,
        number: String::new(),
        line: String::new(),
    }))
}

/// A path, a zero byte, the number, `:` or another zero byte, and the line.
fn next_match(reader: &mut BufReader<ChildStdout>) -> io::Result<Option<Found>> {
    let Some(path) = until(reader, 0, MAX_PATH)? else {
        return Ok(None);
    };
    let mut number = String::new();
    for byte in reader.by_ref().bytes() {
        match byte? {
            digit @ b'0'..=b'9' if number.len() < 20 => number.push(digit.into()),
            _ => break,
        }
    }
    if number.is_empty() {
        // The last message of rg about a binary file.
        return Ok(None);
    }
    let line = until(reader, b'\n', MAX_LINE)?.unwrap_or_default();
    let is_cut = line.len() > MAX_LINE;
    let mut line = String::from_utf8_lossy(&line).trim_end().to_string();
    if is_cut {
        line.push_str(" [cut]");
    }
    Ok(Some(Found {
        path: without_message(path),
        number,
        line,
    }))
}

/// `rg` says between the results that it did not read all of a binary file. That ends up
/// before the next path.
fn without_message(path: Vec<u8>) -> Vec<u8> {
    let text = String::from_utf8_lossy(&path);
    let is_one = [
        "binary file matches (found ",
        "stopped searching binary file",
    ];
    let end = b")\n./";
    let at = path.windows(end.len()).rposition(|part| part == end);
    match at.and_then(|at| path.get(at + 2..)) {
        Some(rest) if is_one.iter().any(|part| text.contains(part)) => rest.to_vec(),
        _ => path,
    }
}

/// How a program ended.
struct End {
    /// `None` if a signal ended it.
    code: Option<i32>,
    errors: String,
    /// Why we stopped it, except for `each`.
    why: Option<&'static str>,
}

enum Seen {
    Found(Found),
    Failed(io::Error),
}

/// Run a program and hand on what it finds, until `each` has enough.
fn run(
    command: Vec<String>,
    dir: &Path,
    job: &Job,
    next: fn(&mut BufReader<ChildStdout>) -> io::Result<Option<Found>>,
    mut each: impl FnMut(Found) -> bool,
) -> Result<End, ToolError> {
    let place = job.place;
    let command = place.sandbox.command(place.sandboxed, command, place);
    let command = command.map_err(ToolError)?;
    let started = Process::start(&command, dir, &environment(place, place.sandboxed));
    let (process, pipes) =
        started.map_err(|err| ToolError(format!("Cannot start the search: {err}.")))?;
    drop(pipes.stdin);
    // It has a limit: a program that is faster than we are has to wait.
    let (sender, seen) = mpsc::sync_channel(64);
    let mut reader = BufReader::new(pipes.stdout);
    thread::spawn(move || {
        loop {
            let message = match next(&mut reader) {
                Ok(Some(found)) => Seen::Found(found),
                Ok(None) => return,
                Err(err) => Seen::Failed(err),
            };
            let is_last = matches!(message, Seen::Failed(_));
            if sender.send(message).is_err() || is_last {
                return;
            }
        }
    });
    let (sender, errors) = mpsc::channel();
    let mut reader = pipes.stderr;
    thread::spawn(move || {
        let mut text = Vec::new();
        let _ = reader.by_ref().take(MAX_ERROR).read_to_end(&mut text);
        let _ = sender.send(String::from_utf8_lossy(&text).into_owned());
        // Or it would wait for us.
        let _ = io::copy(&mut reader, &mut io::sink());
    });

    let deadline = Instant::now() + TIMEOUT;
    let mut why = None;
    let mut failed = None;
    let mut exit = LAST;
    loop {
        match seen.recv_timeout(TICK) {
            Ok(Seen::Found(found)) => {
                if !each(found) {
                    exit = Duration::ZERO;
                    break;
                }
            }
            Ok(Seen::Failed(err)) => {
                failed = Some(err);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if job.cancel.is_cancelled() {
            why = Some("the user stopped it");
        } else if Instant::now() >= deadline {
            why = Some("it took too long, search in a smaller directory");
        }
        if why.is_some() {
            exit = Duration::ZERO;
            break;
        }
    }
    let status = process.stop(exit, TERM);
    if let Some(err) = failed {
        return Err(ToolError(format!("Cannot read what was found: {err}.")));
    }
    Ok(End {
        code: status.ok().and_then(|status| status.code()),
        errors: errors.recv_timeout(LAST).unwrap_or_default(),
        why,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::Cancel;
    use crate::backend::harness::tools::tests::{Project, run as tests_run, tool};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    /// Every program that is there. CI has all of them.
    fn programs() -> Vec<Program> {
        let found = [
            installed("rg").map(|rg| Program::Rg(rg, false)),
            installed("git").map(Program::Git),
            Some(Program::Plain),
        ];
        found.into_iter().flatten().collect()
    }

    fn try_with(
        program: &Program,
        name: &str,
        args: &Value,
        place: &Place,
    ) -> Result<Output, ToolError> {
        let intent = tool(name).plan(args, place)?;
        let job = Job {
            cancel: &Cancel::default(),
            place,
            live: &|_| {},
            is_called: &|| false,
        };
        match name {
            "grep" => grep(program, args, &intent.path, &job),
            _ => find(program, args, &intent.path, &job),
        }
    }

    fn text_with(program: &Program, name: &str, args: &Value, place: &Place) -> String {
        match try_with(program, name, args, place) {
            Ok(output) => output.text,
            Err(ToolError(text)) => format!("error: {text}"),
        }
    }

    fn put(project: &Project, name: &str, text: impl AsRef<[u8]>) {
        let path = project.place.cwd.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A repository with everything that could go wrong.
    fn project() -> Project {
        let p = Project::new();
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&p.place.cwd)
            .status();
        assert!(git.unwrap().success());
        put(&p, "src/a.rs", "one needle\ntwo\n  three needle  \r\n");
        put(&p, "src/deep/b.c", "needle(x) 12\n");
        put(&p, ".github/w.yml", "needle\n");
        put(&p, "a b/c:1:2.txt", "needle\n");
        put(&p, "--pre=x", "needle --files\n");
        put(&p, ".env", "needle=secret\n");
        put(&p, "src/.env.local", "needle=secret\n");
        put(&p, ".env.example", "needle=\n");
        put(&p, "binary", b"needle\0needle\n");
        put(&p, ".git/needle.txt", "needle\n");
        fs::create_dir(p.base.join("out")).unwrap();
        fs::write(p.base.join("out/secret.txt"), "needle outside\n").unwrap();
        symlink("../out", p.place.cwd.join("link")).unwrap();
        symlink("../../out/secret.txt", p.place.cwd.join("src/link.txt")).unwrap();
        p
    }

    #[test]
    fn the_same_with_each_program() {
        let p = project();
        for program in programs() {
            let grep = |args| text_with(&program, "grep", &args, &p.place);
            let all = "--pre=x\n1\tneedle --files\n\n\
                       .env.example\n1\tneedle=\n\n\
                       .github/w.yml\n1\tneedle\n\n\
                       a b/c:1:2.txt\n1\tneedle\n\n\
                       src/a.rs\n1\tone needle\n3\t  three needle\n\n\
                       src/deep/b.c\n1\tneedle(x) 12";
            let sorted = |text: &str| {
                let mut parts: Vec<&str> = text.split("\n\n").collect();
                parts.sort_unstable();
                parts.join("\n\n")
            };
            let text = grep(json!({"pattern": "needle"}));
            assert_eq!(sorted(&text), all, "{program:?}");
            for (args, expected) in [
                (json!({"pattern": "nothing"}), "[Nothing found.]"),
                (
                    json!({"pattern": "needle", "glob": "*.c"}),
                    "src/deep/b.c\n1\tneedle(x) 12",
                ),
                (
                    json!({"pattern": "TWO", "ignore_case": true}),
                    "src/a.rs\n2\ttwo",
                ),
                (
                    json!({"pattern": "needle(x", "literal": true}),
                    "src/deep/b.c\n1\tneedle(x) 12",
                ),
                (
                    json!({"pattern": "[a-z]+[(]x[)] [0-9]{2}$", "path": "src"}),
                    "src/deep/b.c\n1\tneedle(x) 12",
                ),
                (
                    json!({"pattern": "two", "path": "src/a.rs"}),
                    "src/a.rs\n2\ttwo",
                ),
                // These could be options.
                (json!({"pattern": "--files"}), "--pre=x\n1\tneedle --files"),
                (
                    json!({"pattern": "needle", "path": "--pre=x"}),
                    "--pre=x\n1\tneedle --files",
                ),
                (json!({"pattern": "--pre=touch bad"}), "[Nothing found.]"),
                // The user was asked for this one.
                (
                    json!({"pattern": "secret", "path": ".env"}),
                    ".env\n1\tneedle=secret",
                ),
            ] {
                assert_eq!(grep(args.clone()), expected, "{program:?} {args}");
            }
            for args in [json!({"pattern": "needle("}), json!({"pattern": "["})] {
                let text = grep(args);
                assert!(text.starts_with("error: The search failed: "), "{text}");
            }

            let find = |args| text_with(&program, "find", &args, &p.place);
            for (args, expected) in [
                (json!({"pattern": "*.rs"}), "src/a.rs"),
                (
                    json!({"pattern": "src/**"}),
                    "src/.env.local\nsrc/a.rs\nsrc/deep/b.c",
                ),
                (json!({"pattern": "deep/*", "path": "src"}), "src/deep/b.c"),
                (json!({"pattern": "--*"}), "--pre=x"),
                (
                    json!({"pattern": "*needle*"}),
                    "[No file has such a name. Directories are not found, read lists them.]",
                ),
                (json!({"pattern": "*.txt"}), "a b/c:1:2.txt"),
            ] {
                assert_eq!(find(args.clone()), expected, "{program:?} {args}");
            }
            assert!(!p.place.cwd.join("bad").exists());
        }
    }

    #[test]
    fn what_git_ignores() {
        let p = project();
        put(&p, ".gitignore", "target\n");
        put(&p, "target/x/t.txt", "needle in target\n");
        let job = Job {
            cancel: &Cancel::default(),
            place: &p.place,
            live: &|_| {},
            is_called: &|| false,
        };
        let cwd = &p.place.cwd;
        let args = json!({"pattern": "in target"});
        for program in programs().iter().filter(|p| **p != Program::Plain) {
            let text = text_with(program, "grep", &args, &p.place);
            assert_eq!(text, "[Nothing found.]");
            let text = text_with(program, "find", &json!({"pattern": "t.txt"}), &p.place);
            assert!(text.starts_with("[No file"), "{text}");
        }
        // Who asks for it gets it, git is not used for that.
        let git = |path: &Path| matches!(Program::without_rg(path, &job), Ok(Program::Git(_)));
        assert!(git(cwd) && git(&cwd.join("src")));
        assert!(!git(&cwd.join("target/x")) && !git(&cwd.join("src/a.rs")) && !git(&p.base));
        let args = json!({"pattern": "in target", "path": "target/x"});
        for program in [Program::choose(cwd, &job).unwrap(), Program::Plain] {
            let text = text_with(&program, "grep", &args, &p.place);
            assert_eq!(text, "target/x/t.txt\n1\tneedle in target");
        }
        // Only what is named there counts, but not from the top.
        let rules = fs::read(cwd.join(".gitignore")).unwrap();
        put(&p, ".gitignore", "*\n!.gitignore\n!src/\n!src/**\n");
        let program = Program::choose(cwd, &job).unwrap();
        let args = json!({"pattern": "in target"});
        assert_eq!(
            text_with(&program, "grep", &args, &p.place),
            "[Nothing found.]"
        );
        fs::write(cwd.join(".gitignore"), rules).unwrap();
        // The way that tools for Python write it.
        put(&p, ".venv/.gitignore", "*\n");
        put(&p, ".venv/lib/a.py", "needle in venv\n");
        for path in [".venv", ".venv/lib"] {
            let args = json!({"pattern": "in venv", "path": path});
            let text = tests_run("grep", args, &p.place).unwrap().text;
            assert_eq!(text, ".venv/lib/a.py\n1\tneedle in venv");
            let args = json!({"pattern": "*.py", "path": path});
            let text = tests_run("find", args, &p.place).unwrap().text;
            assert_eq!(text, ".venv/lib/a.py");
        }
    }

    /// What is written in a pattern means the same with each program, or is an error.
    #[test]
    fn escapes_in_classes() {
        let words = [('<', "START"), ('t', "\t")];
        for (pattern, expected) in [
            (r"\<a\t", "STARTa\t"),
            (r"[\<(]\<[^]\<]\<", r"[\<(]START[^]\<]START"),
            (r"[^^]\<", "[^^]START"),
            (r"[]\<\t]\\<\[\<", "[]\\<\t]\\\\<\\[START"),
        ] {
            assert_eq!(with_escapes(pattern, &words), expected, "{pattern}");
        }
    }

    #[test]
    fn classes_in_patterns() {
        let p = project();
        put(&p, "classes", "a needle\nteedle\n\ttab\n");
        for program in programs() {
            for (pattern, line) in [
                (r"\bneedle", "1\ta needle"),
                (r"\w+\s+needle", "1\ta needle"),
                (r"\ttab", "3\t\ttab"),
                (r"\teedle", "[Nothing found.]"),
                (r"\<needle\>", "1\ta needle"),
            ] {
                let args = json!({"pattern": pattern, "glob": "classes"});
                let text = text_with(&program, "grep", &args, &p.place);
                assert!(text.ends_with(line), "{program:?} {pattern}: {text}");
            }
        }
    }

    #[test]
    fn places_and_questions() {
        let p = project();
        let need = |name: &str, args: Value| tool(name).plan(&args, &p.place).map(|i| i.need);
        for name in ["grep", "find"] {
            let plan = |path: &str| need(name, json!({"pattern": "x", "path": path}));
            assert_eq!(need(name, json!({"pattern": "x"})), Ok(Need::Nothing));
            assert_eq!(plan("src"), Ok(Need::Nothing));
            // A link that leads out, and `..`.
            for path in ["link", "..", "../out", "/"] {
                assert!(matches!(plan(path), Ok(Need::ReadOutside(_))), "{path}");
            }
            for path in ["none", "~", "/dev/null"] {
                assert!(plan(path).is_err(), "{path}");
            }
            for pattern in ["", "a\nb", "a\0b"] {
                assert!(need(name, json!({"pattern": pattern})).is_err());
            }
        }
        let secret = json!({"pattern": "x", "path": ".env"});
        assert!(matches!(need("grep", secret), Ok(Need::ReadOutside(_))));
        assert!(need("find", json!({"pattern": "x", "path": "src/a.rs"})).is_err());
        assert!(need("grep", json!({"pattern": "x", "glob": "{a,b}".repeat(9)})).is_err());
    }

    #[test]
    fn much_and_long() {
        let p = project();
        put(&p, "many", "many\n".repeat(5000));
        put(&p, "long", format!("long {}\n", "é".repeat(100_000)));
        put(
            &p,
            "wide",
            format!("wide {}\n", "x".repeat(350)).repeat(300),
        );
        // More than a program looks at to see that it is binary.
        let mut bytes = "late\n".repeat(50).into_bytes();
        bytes.extend("filler\n".repeat(100_000).bytes());
        bytes.extend(b"\0\n");
        put(&p, "late1", &bytes);
        put(&p, "late2", "late\n");
        for n in 0..MAX_NAMES + 5 {
            put(&p, &format!("names/{n}.x"), "");
        }
        put(&p, "names/new\nline.y", "newline\n");
        for program in programs() {
            let grep =
                |text: &str| text_with(&program, "grep", &json!({"pattern": text}), &p.place);
            let text = grep("many");
            assert_eq!(text.lines().count(), MAX_MATCHES + 2);
            assert!(
                text.contains("the first 200 lines, there are more"),
                "{text}"
            );
            let text = grep("long");
            assert!(text.ends_with(" [cut]") && text.len() < 500, "{text}");
            assert!(grep("wide").len() < MAX_BYTES + 200);
            let text = grep("late");
            let text = format!("\n\n{text}");
            assert!(text.contains("\n\nlate2\n1\tlate"), "{program:?} {text}");
            assert_eq!(grep("newline"), "names/new\u{fffd}line.y\n1\tnewline");
            let text = text_with(&program, "find", &json!({"pattern": "*.x"}), &p.place);
            assert!(
                text.ends_with("[These are 500 of 505 files. Use a narrower pattern or path.]")
            );
        }
        if let Some(rg) = installed("rg") {
            let args = json!({"pattern": r"needle\(x\) \d+"});
            let text = text_with(&Program::Rg(rg, false), "grep", &args, &p.place);
            assert_eq!(text, "src/deep/b.c\n1\tneedle(x) 12");
            let text = text_with(&Program::Plain, "grep", &args, &p.place);
            assert!(text.contains("write [0-9]"), "{text}");
        }
    }

    /// What the user or a project has configured for these programs starts nothing.
    #[test]
    fn no_other_program_starts() {
        let p = project();
        let bad = p.base.join("started");
        let hook = p.base.join("hook");
        fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", bad.display())).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let config = Command::new("git")
            .args(["config", "core.fsmonitor"])
            .arg(&hook)
            .current_dir(&p.place.cwd)
            .status();
        assert!(config.unwrap().success());
        let job = Job {
            cancel: &Cancel::default(),
            place: &p.place,
            live: &|_| {},
            is_called: &|| false,
        };
        assert!(Program::without_rg(&p.place.cwd, &job).is_ok());
        for program in programs() {
            for name in ["grep", "find"] {
                text_with(&program, name, &json!({"pattern": "needle"}), &p.place);
            }
        }
        assert!(!bad.exists());
    }

    #[test]
    fn stopped_by_the_user() {
        let p = project();
        let cancel = Cancel::default();
        cancel.cancel();
        let job = Job {
            cancel: &cancel,
            place: &p.place,
            live: &|_| {},
            is_called: &|| false,
        };
        let start = Instant::now();
        // A pipe that nobody writes to.
        let command = ["sh", "-c", "sleep 60 & sleep 60"].map(str::to_string);
        let end = run(command.into(), &p.place.cwd, &job, next_name, |_| true).unwrap();
        assert_eq!(end.why, Some("the user stopped it"));
        assert!(start.elapsed() < Duration::from_secs(1));
        let output = finish(String::new(), "", &end, false).unwrap();
        assert!(output.is_stopped && output.text.contains("Not complete"));
    }

    /// A yes to a list of the names in a directory is none to read all that is below it.
    #[test]
    fn exactly_this_is_one_search() {
        let p = Project::new();
        let exact = |name: &str, args: Value| tool(name).plan(&args, &p.place).unwrap().exact;
        let all = [
            exact("read", json!({"path": "/"})),
            exact("grep", json!({"path": "/", "pattern": "a"})),
            exact("grep", json!({"path": "/", "pattern": "b"})),
            exact("grep", json!({"path": "/", "pattern": "a", "glob": "a"})),
            exact("find", json!({"path": "/", "pattern": "a"})),
        ];
        let different: std::collections::BTreeSet<_> = all.iter().collect();
        assert_eq!(different.len(), all.len());
    }
}
