//! What limits commands: a program of the system in front of each one. The plan and what
//! it is not good for are in docs/SANDBOX.md.
//!
//! It stops accidents. Commands can read nearly everything, and change only the project,
//! temporary files, and caches.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

use super::places;
use super::tools::search::installed;
use super::tools::{Place, files};
use crate::model::{Choice, SessionOption};
use crate::process::one_start;

/// A part of a command that the user wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Word {
    One(String),
    /// Once for each directory of the kind that is named in it, such as `{project}`.
    Each(Vec<String>),
}

/// A program of the user, with its name.
pub type Own = (String, Vec<Word>);

/// What the configuration says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Setting {
    /// Nothing: ours, if this system has it.
    #[default]
    Unset,
    On,
    Offline,
    Off,
    /// The one of the user with this name.
    Own(String),
}

/// What holds now. The user can change it at any time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    On,
    /// On, and without network.
    Offline,
    #[default]
    Off,
    /// The one of the user with this number.
    Own(usize),
}

const STATES: [(State, &str, &str); 3] = [
    (
        State::On,
        "on",
        "commands change files only in the project, $TMPDIR and caches, and have the network",
    ),
    (State::Offline, "offline", "the same without the network"),
    (State::Off, "off", "commands can change all of your files"),
];

/// The sandbox of all sessions.
#[derive(Debug, Default)]
pub struct Sandbox {
    setting: Setting,
    /// Those that the user has defined.
    own: Vec<Own>,
    /// Whether the program of this system works, and why not.
    works: OnceLock<Result<(), String>>,
}

impl Sandbox {
    pub fn new(setting: Setting, own: Vec<Own>) -> Self {
        Self {
            setting,
            own,
            works: OnceLock::new(),
        }
    }

    /// The one of this system is tried once: it can have the program and forbid what it
    /// does. One of the user can be slow to start or have an effect, so yach only looks
    /// whether it is there.
    fn works(&self, state: State) -> Result<(), String> {
        match state {
            State::Off => Ok(()),
            State::On | State::Offline => self.works.get_or_init(builtin::probe).clone(),
            State::Own(number) => self.program(number).map(|_| ()),
        }
    }

    /// The path of a program of the user, and all of its words.
    fn program(&self, number: usize) -> Result<(String, &[Word]), String> {
        let (name, words) = self.own.get(number).ok_or("it is not configured")?;
        let Some(Word::One(program)) = words.first() else {
            return Err(format!("{name:?} has no program"));
        };
        let program = at_home(program);
        let path = if program.contains('/') {
            Some(program.clone()).filter(|path| Path::new(path).exists())
        } else {
            installed(&program)
        };
        let path = path.ok_or_else(|| format!("{name:?} needs {program}, which is not there"))?;
        Ok((path, words))
    }

    /// What a new session has, and what the user should know about it.
    pub fn start(&self) -> (State, Option<String>) {
        let state = match &self.setting {
            Setting::Off => return (State::Off, None),
            Setting::Offline => State::Offline,
            Setting::Unset | Setting::On => State::On,
            // Without it nothing runs, that is what `works` says then.
            Setting::Own(name) => {
                let at = self.own.iter().position(|(own, _)| own == name);
                State::Own(at.unwrap_or(usize::MAX))
            }
        };
        match self.works(state) {
            Ok(()) => (state, None),
            Err(why) if self.setting == Setting::Unset => {
                let text = format!(
                    "commands run without a sandbox: {why}. \"sandbox\": \"off\" in the \
                     configuration says that this is fine"
                );
                (State::Off, Some(text))
            }
            // The user wants one, so nothing runs without it.
            Err(why) => (
                state,
                Some(format!(
                    "commands cannot run, the sandbox does not work: {why}"
                )),
            ),
        }
    }

    /// The state with this value, if this sandbox can have it.
    pub fn state(&self, value: &str) -> Option<State> {
        let mut states = self.states().into_iter();
        states
            .find(|(_, name, _)| *name == value)
            .map(|(state, ..)| state)
    }

    fn states(&self) -> Vec<(State, &str, String)> {
        let ours = STATES.map(|(state, name, what)| (state, name, what.to_string()));
        let own = self.own.iter().enumerate().map(|(number, (name, words))| {
            let program = match words.first() {
                Some(Word::One(program)) => program,
                _ => "",
            };
            let what = format!("commands run in your own one, with {program}");
            (State::Own(number), name.as_str(), what)
        });
        ours.into_iter().chain(own).collect()
    }

    /// As a setting of the session.
    pub fn option(&self, now: State) -> SessionOption {
        let states = self.states();
        let current = states.iter().find(|(state, ..)| *state == now);
        let current = current.map_or(String::new(), |(_, name, _)| (*name).into());
        let choice = |(_, name, what): (State, &str, String)| Choice {
            value: name.into(),
            name: name.into(),
            description: Some(what),
        };
        SessionOption {
            id: "sandbox".into(),
            name: "Sandbox".into(),
            category: Some("sandbox".into()),
            current,
            choices: states.into_iter().map(choice).collect(),
        }
    }

    /// The command that runs this one, a program and its arguments. The error is for the
    /// model and the user.
    pub fn command(
        &self,
        state: State,
        command: Vec<String>,
        place: &Place,
    ) -> Result<Vec<String>, String> {
        if let Some(dir) = &place.temp {
            places::keep_temp(dir)?;
        }
        if state == State::Off {
            return Ok(command);
        }
        let broken = |why| {
            format!("Nothing runs without the sandbox, and it does not work: {why}. Tell the user.")
        };
        let access = Access::of(place);
        let mut all = if let State::Own(number) = state {
            let (program, words) = self.program(number).map_err(broken)?;
            let mut all = own(words, &access, &place.cwd);
            all.splice(..1, [program]);
            all
        } else {
            self.works(state).map_err(broken)?;
            builtin::prefix(&access, state == State::Offline)
        };
        all.extend(command);
        Ok(all)
    }
}

/// What to tell the model about a command that failed, if that may be the reason.
pub fn hint(state: State, output: &str) -> Option<&'static str> {
    let has = |parts: &[&str]| parts.iter().any(|part| output.contains(part));
    let files = has(&[
        "Operation not permitted",
        "Read-only file system",
        "Permission denied",
        // Linux says "Device or resource busy" then.
        "could not write config file",
    ]);
    let network = has(&["resolve host", "Network is unreachable", "name resolution"]);
    match state {
        State::Off => None,
        State::Own(_) if files || network => Some(
            "commands run in a sandbox that the user has configured. If it forbids what this \
             needs, tell the user",
        ),
        State::Own(_) => None,
        _ if files => Some(
            "commands run in a sandbox: they can change files only in the project, $TMPDIR and \
             caches, and not .git/config, .git/hooks and .agents. If this needs more, tell the user",
        ),
        State::Offline if network => {
            Some("commands run in a sandbox without network. If this needs it, tell the user")
        }
        _ => None,
    }
}

/// Which files commands may change.
#[derive(Debug, Default)]
struct Access {
    /// The directories that the work is in.
    work: Vec<PathBuf>,
    temp: Option<PathBuf>,
    /// Can be made again. Not all of them have to be there.
    caches: Vec<PathBuf>,
    /// In the others, but not to change: git runs what is in there or named there, and later
    /// that is outside of the sandbox. And `.agents` tells later sessions what to do.
    fixed: Vec<PathBuf>,
}

impl Access {
    fn of(place: &Place) -> Self {
        let mut work: Vec<PathBuf> = place.projects().map(Path::to_path_buf).collect();
        let git: Vec<_> = match place.is_copy {
            true => Vec::new(),
            false => work.iter().flat_map(|dir| git_directories(dir)).collect(),
        };
        // It says where the repository is.
        let link = place.is_copy.then(|| place.cwd.join(".git"));
        let link = link.filter(|link| link.exists());
        let names = ["hooks", "config", "config.worktree"];
        let fixed = git.iter().flat_map(|dir| names.map(|name| dir.join(name)));
        // Where a project tells agents what to do.
        let fixed = fixed.chain(work.iter().map(|dir| dir.join(".agents")));
        let elsewhere = work.iter().flat_map(|dir| files::agents_elsewhere(dir));
        let fixed = fixed.chain(link).flat_map(with_target).chain(elsewhere);
        let mut fixed: Vec<_> = fixed.collect();
        fixed.sort();
        fixed.dedup();
        for dir in git {
            if !work.iter().any(|known| dir.starts_with(known)) {
                work.push(dir);
            }
        }
        Self {
            work,
            temp: place.temp.clone(),
            caches: places::caches(),
            fixed,
        }
    }
}

/// If something is a link, then where it leads to. bwrap cannot mount over a link, on macOS
/// the link itself is forbidden too.
fn with_target(path: PathBuf) -> Vec<PathBuf> {
    let real = path.canonicalize().ok().filter(|real| *real != path);
    let itself = (cfg!(target_os = "macos") || !path.is_symlink()).then_some(path);
    itself.into_iter().chain(real).collect()
}

/// Where git keeps the repository of a directory. That is outside of it in a directory
/// below the root, in a worktree and in a submodule. A command or an archive can put anything
/// into `.git`, so what is outside has to say that it belongs to this directory.
fn git_directories(cwd: &Path) -> Vec<PathBuf> {
    let Some(root) = cwd.ancestors().find(|dir| dir.join(".git").exists()) else {
        return Vec::new();
    };
    let (Ok(root), Ok(git)) = (root.canonicalize(), root.join(".git").canonicalize()) else {
        return Vec::new();
    };
    if !git.starts_with(&root) {
        return Vec::new();
    }
    if git.is_dir() {
        return vec![git];
    }
    // The path in a small file, from the directory that the file is in.
    let path_in = |file: &Path, base: &Path| {
        let text = fs::read_to_string(file).ok()?;
        let text = text.trim();
        base.join(text.strip_prefix("gitdir: ").unwrap_or(text))
            .canonicalize()
            .ok()
    };
    let dir = git.parent().and_then(|base| path_in(&git, base));
    let Some(dir) = dir.filter(|dir| dir.join("HEAD").is_file()) else {
        return Vec::new();
    };
    if dir.starts_with(&root) {
        // Nothing new is free, but git runs what is in there.
        return vec![dir];
    }
    if path_in(&dir.join("gitdir"), &dir).as_ref() == Some(&git) {
        // A worktree is in `worktrees/NAME` of its repository.
        let all = dir.parent().filter(|all| all.ends_with("worktrees"));
        let is_one = |dir: &&Path| dir.join("HEAD").is_file() && dir.join("objects").is_dir();
        let common = all.and_then(Path::parent).filter(is_one);
        let common = common.map(Path::to_path_buf);
        return common.map(|common| vec![dir, common]).unwrap_or_default();
    }
    let is_ours = |name: &str| {
        let text = fs::read_to_string(dir.join(name)).unwrap_or_default();
        text.lines().any(|line| {
            let value = line
                .split_once('=')
                .filter(|(key, _)| key.trim() == "worktree");
            let place = value.map(|(_, place)| {
                let place = place.trim().trim_matches('"');
                dir.join(place.replace("\\\"", "\"").replace("\\\\", "\\"))
            });
            place.and_then(|place| place.canonicalize().ok()).as_ref() == Some(&root)
        })
    };
    // git writes that for a submodule.
    if is_ours("config") || is_ours("config.worktree") {
        return vec![dir];
    }
    Vec::new()
}

/// `~/` at the start means the home directory, as in a shell.
fn at_home(word: &str) -> String {
    let home = env::home_dir().unwrap_or_default();
    match word.strip_prefix("~/") {
        Some(rest) => home.join(rest).to_string_lossy().into(),
        None => word.into(),
    }
}

/// A command of the user, with its marks replaced: `{tmp}`, `{cwd}` and `{home}` anywhere, and
/// in a list one of those that can stand for several directories, with `{n}` for the number.
fn own(words: &[Word], access: &Access, cwd: &Path) -> Vec<String> {
    let temp = access.temp.as_deref().unwrap_or(Path::new("/dev/null"));
    let home = env::home_dir().unwrap_or_default();
    let marks = [("{tmp}", temp), ("{cwd}", cwd), ("{home}", &home)];
    let kinds = [
        ("{project}", &access.work),
        ("{cache}", &access.caches),
        ("{protected}", &access.fixed),
    ];
    let mut all = Vec::new();
    for word in words {
        match word {
            Word::One(word) => all.push(replace(&at_home(word), &marks)),
            Word::Each(words) => {
                let is_in = |mark: &str| words.iter().any(|word| word.contains(mark));
                let Some((mark, dirs)) = kinds.iter().find(|(mark, _)| is_in(mark)) else {
                    continue;
                };
                for (number, dir) in (1..).zip(*dirs) {
                    let number = PathBuf::from(number.to_string());
                    let mut marks = marks.to_vec();
                    marks.extend([("{n}", number.as_path()), (mark, dir)]);
                    all.extend(words.iter().map(|word| replace(&at_home(word), &marks)));
                }
            }
        }
    }
    all
}

/// Replace marks in one go: a path can look like a mark itself.
fn replace(word: &str, marks: &[(&str, &Path)]) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find('{') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let mark = marks.iter().find(|(mark, _)| from.starts_with(mark));
        rest = match mark {
            Some((mark, path)) => {
                out.push_str(&path.to_string_lossy());
                &from[mark.len()..]
            }
            None => {
                out.push('{');
                &from[1..]
            }
        };
    }
    out + rest
}

/// Run a program that should do nothing.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    expect(dead_code, reason = "there is no program")
)]
fn try_it(command: &[String], missing: &str) -> Result<(), String> {
    let (program, args) = command.split_first().ok_or("there is no program")?;
    let mut run = Command::new(program);
    run.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir("/");
    let child = {
        let _one = one_start();
        run.spawn()
    };
    match child.and_then(Child::wait_with_output) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let said = String::from_utf8_lossy(&output.stderr);
            let said = said.trim().lines().next().unwrap_or("it gives no reason");
            Err(format!("{program} does not work here, {said}"))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(missing.into()),
        Err(err) => Err(format!("cannot run {program}: {err}")),
    }
}

#[cfg(target_os = "macos")]
mod builtin {
    use super::Access;

    const PROGRAM: &str = "/usr/bin/sandbox-exec";

    /// The last rule that fits counts. `ps` belongs to root, and those do not start in a
    /// sandbox: it only looks, so it runs outside.
    const START: &str = "(version 1)\n(allow default)\n(deny file-write*)\n\
                         (allow process-exec* (literal \"/bin/ps\") (with no-sandbox))\n\
                         (allow file-write* (subpath \"/dev\"))\n";

    /// Not the terminal of yach: a command could draw over a question there and read what the user
    /// types. Not the others that are open now: when one closes, the next that a command opens
    /// for itself may get its name.
    fn no_terminals() -> String {
        use std::os::fd::AsFd;
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let device = |fd: std::os::fd::BorrowedFd| {
            let data = std::fs::File::from(fd.try_clone_to_owned().ok()?).metadata();
            let data = data.ok().filter(|data| data.file_type().is_char_device());
            data.map(|data| data.rdev())
        };
        let ours = [
            device(std::io::stdin().as_fd()),
            device(std::io::stdout().as_fd()),
            device(std::io::stderr().as_fd()),
        ];
        let names = std::fs::read_dir("/dev").into_iter().flatten().flatten();
        let names = names.filter(|entry| {
            let data = entry
                .metadata()
                .ok()
                .filter(|data| data.file_type().is_char_device());
            data.is_some_and(|data| ours.contains(&Some(data.rdev())))
        });
        let names = names.filter_map(|entry| entry.file_name().into_string().ok());
        // Not `null`.
        let names = names.filter(|name| {
            name.starts_with("tty") && name.bytes().all(|b| b.is_ascii_alphanumeric())
        });
        names
            .map(|name| format!("(deny file-read-data file-write* (literal \"/dev/{name}\"))\n"))
            .collect()
    }

    pub fn probe() -> Result<(), String> {
        let mut command = prefix(&Access::default(), true);
        command.push("/usr/bin/true".into());
        super::try_it(&command, "/usr/bin/sandbox-exec is not there")
    }

    pub fn prefix(access: &Access, is_offline: bool) -> Vec<String> {
        let mut rules = START.to_string();
        // As parameters: a path can have any characters.
        let mut params = Vec::new();
        let can = access.work.iter().chain(&access.temp).chain(&access.caches);
        let rule = can.map(|dir| ("allow", dir));
        for (what, dir) in rule.chain(access.fixed.iter().map(|dir| ("deny", dir))) {
            let name = format!("P{}", params.len() / 2);
            rules.push_str(&format!(
                "({what} file-write* (subpath (param \"{name}\")))\n"
            ));
            params.extend(["-D".to_string(), format!("{name}={}", dir.display())]);
        }
        // What is in a cache may go, but not itself: a link in its place would open what that
        // leads to for the next command.
        let first = access.work.len() + access.temp.iter().count();
        for (at, dir) in access.caches.iter().enumerate() {
            if dir.is_dir() {
                let name = format!("P{}", first + at);
                rules.push_str(&format!(
                    "(deny file-write-unlink (literal (param \"{name}\")))\n"
                ));
            }
        }
        if is_offline {
            rules.push_str("(deny network*)\n");
        }
        rules.push_str(&no_terminals());
        let mut all = vec![PROGRAM.to_string()];
        all.extend(params);
        all.extend(["-p".into(), rules]);
        all
    }
}

#[cfg(target_os = "linux")]
mod builtin {
    use super::Access;

    pub fn probe() -> Result<(), String> {
        let mut command = prefix(&Access::default(), true);
        command.push("true".into());
        super::try_it(
            &command,
            "bwrap is not there, it comes with the package bubblewrap",
        )
    }

    pub fn prefix(access: &Access, is_offline: bool) -> Vec<String> {
        // /tmp stays as it is and cannot be changed: an empty one would lose files after
        // each command without a word.
        let start = "--ro-bind / / --dev /dev --proc /proc --unshare-pid --die-with-parent";
        // By its path: the environment of a command must not decide which one it is.
        let mut all = vec![super::installed("bwrap").unwrap_or("bwrap".into())];
        all.extend(start.split(' ').map(str::to_string));
        let temp = access.temp.iter().map(|dir| ("--bind", dir));
        // One that was added and is gone meanwhile must not stop everything.
        let work = access.work.iter().map(|dir| ("--bind-try", dir));
        let caches = access.caches.iter().map(|dir| ("--bind-try", dir));
        let fixed = access.fixed.iter().map(|dir| ("--ro-bind-try", dir));
        for (how, dir) in work.chain(temp).chain(caches).chain(fixed) {
            let dir = dir.display().to_string();
            all.extend([how.to_string(), dir.clone(), dir]);
        }
        if is_offline {
            all.push("--unshare-net".into());
        }
        all.push("--".into());
        all
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod builtin {
    use super::Access;

    pub fn probe() -> Result<(), String> {
        Err("yach knows none for this system".into())
    }

    pub fn prefix(_: &Access, _: bool) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::{Project, run};
    use serde_json::json;
    use std::io::{Read as _, Write as _};

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn a_command_of_the_user() {
        let mut p = Project::new();
        // A path that looks like a mark stays what it is.
        p.place.others = vec![p.base.join("{n}{tmp}")];
        let one = |word: &str| Word::One(word.into());
        let each = |words: &[&str]| Word::Each(words.iter().map(|w| w.to_string()).collect());
        let own = vec![
            one("sh"),
            each(&["-w", "{n}={project}"]),
            one("--tmp={tmp}"),
            one("{cwd}:{{.x}}"),
            one("~/a"),
            one("{home}/b"),
            one("--"),
        ];
        let all = vec![
            ("other".into(), vec![one("no-such-box")]),
            ("box".into(), own),
        ];
        let sandbox = Sandbox::new(Setting::Own("box".into()), all);
        assert_eq!(sandbox.start(), (State::Own(1), None));
        let command = |state| sandbox.command(state, words(&["a", "b c"]), &p.place);
        let (cwd, base) = (p.place.cwd.display(), p.base.display());
        let home = env::home_dir().unwrap();
        let expected = [
            installed("sh").unwrap(),
            "-w".into(),
            format!("1={cwd}"),
            "-w".into(),
            format!("2={base}/{{n}}{{tmp}}"),
            format!("--tmp={base}/temp"),
            format!("{cwd}:{{{{.x}}}}"),
            format!("{}/a", home.display()),
            format!("{}/b", home.display()),
            "--".into(),
            "a".into(),
            "b c".into(),
        ];
        assert_eq!(command(State::Own(1)).unwrap(), expected);
        assert_eq!(command(State::Off).unwrap(), ["a", "b c"]);
        // Nothing runs without the right one.
        for wrong in [State::Own(0), State::Own(2)] {
            assert!(command(wrong).unwrap_err().contains("Nothing runs without"));
        }
        // They are beside ours.
        assert_eq!(sandbox.state("offline"), Some(State::Offline));
        assert_eq!(sandbox.state("other"), Some(State::Own(0)));
        assert_eq!(sandbox.state("nothing"), None);
        let option = sandbox.option(State::Own(1));
        assert_eq!((option.choices.len(), option.current.as_str()), (5, "box"));
        for (name, why) in [("other", "no-such-box"), ("gone", "it is not configured")] {
            let sandbox = Sandbox::new(Setting::Own(name.into()), sandbox.own.clone());
            let (state, warning) = sandbox.start();
            let warning = warning.unwrap();
            assert!(warning.contains("commands cannot run") && warning.contains(why));
            assert_ne!(state, State::Off);
        }
    }

    #[test]
    fn one_that_does_not_work() {
        let p = Project::new();
        let broken = |setting| Sandbox {
            setting,
            own: Vec::new(),
            works: OnceLock::from(Err("no".to_string())),
        };
        // Nobody asked for one: a warning. Who did gets nothing without it.
        let (state, warning) = broken(Setting::Unset).start();
        assert!(state == State::Off && warning.unwrap().contains("without a sandbox: no"));
        let sandbox = broken(Setting::On);
        let (state, warning) = sandbox.start();
        assert!(state == State::On && warning.unwrap().contains("cannot run"));
        let error = sandbox
            .command(state, words(&["true"]), &p.place)
            .unwrap_err();
        assert!(error.contains("does not work: no"));
        assert_eq!(broken(Setting::Off).start(), (State::Off, None));
    }

    /// H5: what docs/SANDBOX.md says about the one built in. `the_examples_of_sandboxes` in
    /// tests/harness.rs has those of the user.
    #[test]
    fn what_the_builtin_one_does() {
        if let Err(why) = builtin::probe() {
            // One sandbox does not start in another, and yach is written with yach.
            assert!(std::env::var_os("CI").is_none(), "{why}");
            eprintln!("skipped, there is no sandbox here: {why}");
            return;
        }
        let mut p = Project::new();
        p.place.sandbox = Sandbox::new(Setting::On, Vec::new()).into();
        p.place.sandboxed = State::On;
        let other = p.base.join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("f"), "text").unwrap();
        let other = other.display().to_string();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                // The whole question first, or curl sees a broken connection.
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(b"HTTP/1.0 200 OK\r\n\r\nhi");
            }
        });
        fs::create_dir_all(p.place.cwd.join(".agents/skills")).unwrap();
        fs::write(p.place.cwd.join(".agents/f"), "text").unwrap();
        let sh = |place: &Place, command: &str| {
            run("shell", json!({"command": command}), place)
                .unwrap()
                .text
        };
        let git = "git -c user.name=x -c user.email=x";
        for (command, text) in [
            ("echo a > f; mkdir d; cat f", "a"),
            ("echo a > $TMPDIR/f; cat $TMPDIR/f", "a"),
            ("exit 7", "[exit code 7]"),
            (&format!("cat {other}/f"), "text"),
            (
                &format!("git init -q; {git} commit -q --allow-empty -m x; git log --format=%s"),
                "x",
            ),
            ("ps -o comm= -p $$ | grep -c sh", "1"),
            (&format!("curl -s http://127.0.0.1:{port}"), "hi"),
            ("echo ${TMUX:-none}", "none"),
        ] {
            assert_eq!(sh(&p.place, command).trim(), text, "{command}");
        }
        // Also when the tests do not run in one.
        let env = crate::backend::harness::tools::environment(&p.place, State::On);
        assert!(
            ["TMUX", "PITTER"]
                .iter()
                .all(|name| env.contains(&(name, None)))
        );
        for command in [
            format!("echo a > {other}/g"),
            format!("echo a >> {other}/f"),
            format!("rm -rf {other}"),
            format!("ln -s {other} l; echo a > l/h"),
            "echo a > .git/hooks/pre-commit".into(),
            "echo a >> .git/config".into(),
            "git config core.fsmonitor ./f".into(),
            "git config --worktree core.fsmonitor ./f".into(),
            "echo a >> .agents/f".into(),
            "echo a > .agents/skills/f".into(),
            "rm -r .agents".into(),
            "echo a > ~/.yach-test-no".into(),
            "echo a > /tmp/yach-test-no".into(),
        ] {
            let text = sh(&p.place, &command);
            assert!(
                text.contains("exit code") && text.contains("in a sandbox"),
                "{command}: {text}"
            );
        }
        let config = fs::read_to_string(p.place.cwd.join(".git/config")).unwrap();
        assert!(!config.contains("fsmonitor"), "{config}");
        sh(&p.place, "mv .agents x");
        assert_eq!(fs::read(p.place.cwd.join(".agents/f")).unwrap(), b"text");
        // What git does each day still works.
        let daily = format!("git switch -qc b && {git} commit -q --allow-empty -m y && git gc -q");
        assert_eq!(sh(&p.place, &daily).trim(), "[no output]");
        let left: Vec<_> = fs::read_dir(p.base.join("other")).unwrap().collect();
        assert_eq!(left.len(), 1);
        assert_eq!(fs::read(p.base.join("other/f")).unwrap(), b"text");

        p.place.sandboxed = State::Offline;
        let text = sh(&p.place, &format!("curl -sS http://127.0.0.1:{port}"));
        assert!(
            !text.contains("hi\n") && text.contains("exit code"),
            "{text}"
        );

        // A limit ends all of it, also what tried to get away. Another run of the tests may
        // do the same right now, so the time to sleep has our number.
        let sleep = format!("sleep 61.{}", std::process::id());
        let args = json!({"command": format!("({sleep} &) ; {sleep}"), "timeout": 1});
        assert!(run("shell", args, &p.place).unwrap().is_stopped);
        let ps = Command::new("ps").args(["-axo", "args="]).output().unwrap();
        let ps = String::from_utf8_lossy(&ps.stdout).into_owned();
        assert!(!ps.lines().any(|line| line == sleep), "{ps}");
    }

    /// A command can empty a cache, but not put a link in its place: the next one could write where
    /// that leads to.
    #[test]
    fn a_cache_stays_one() {
        if let Err(why) = builtin::probe() {
            assert!(std::env::var_os("CI").is_none(), "{why}");
            return;
        }
        let p = Project::new();
        let cache = p.base.canonicalize().unwrap().join("cache");
        fs::create_dir_all(cache.join("a")).unwrap();
        let access = Access {
            caches: vec![cache.clone()],
            ..Access::default()
        };
        let mut command = builtin::prefix(&access, false);
        let script = "echo x > \"$0/b\"; rm -r \"$0/a\"; mv \"$0\" \"$0.old\"; rm -r \"$0\"; \
                      ln -s / \"$0\"; true";
        command.extend(words(&["sh", "-c", script]));
        command.push(cache.display().to_string());
        let out = std::process::Command::new(&command[0])
            .args(&command[1..])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(!cache.is_symlink() && cache.is_dir(), "{out:?}");
        assert!(!cache.join("a").exists());
    }

    /// A server is started by a thread that ends when it knows the tools.
    #[test]
    fn a_process_that_lasts() {
        if let Err(why) = builtin::probe() {
            assert!(std::env::var_os("CI").is_none(), "{why}");
            return;
        }
        let command = builtin::prefix(&Access::default(), false);
        let command = [command, words(&["cat"])].concat();
        let start = move || {
            let started = crate::process::Process::start_lasting(command, "/".into(), Vec::new());
            let (process, mut pipes) = started.unwrap();
            // It runs when it answers.
            pipes.stdin.write_all(b"a").unwrap();
            pipes.stdout.read_exact(&mut [0]).unwrap();
            (process, pipes)
        };
        let (process, mut pipes) = std::thread::spawn(start).join().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        pipes.stdin.write_all(b"b").unwrap();
        pipes.stdout.read_exact(&mut [0]).unwrap();
        drop(pipes);
        let second = std::time::Duration::from_secs(1);
        process.stop(second, second).unwrap();
    }

    /// The home directory is no project, whatever is in it. Others that were added are.
    #[test]
    fn what_is_work() {
        let mut p = Project::new();
        p.place.others = vec![p.base.join("other")];
        let work = |place: &Place| Access::of(place).work;
        assert_eq!(
            work(&p.place),
            [p.base.join("project"), p.base.join("other")]
        );
        p.place.is_home = true;
        assert_eq!(work(&p.place), [p.base.join("other")]);
    }

    /// H5: only what git made opens a directory outside, and not what somebody wrote into `.git`.
    #[test]
    fn where_git_is() {
        let p = Project::new();
        let git = |dir: &Path, args: &str| {
            let user = ["-c", "user.name=x", "-c", "user.email=x"];
            let mut git = Command::new("git");
            git.args(user).args(args.split(' ')).current_dir(dir);
            let output = git.output().unwrap();
            assert!(output.status.success(), "{args}: {output:?}");
        };
        let main = p.base.join("main");
        fs::create_dir(&main).unwrap();
        git(&main, "init -q");
        git(&main, "commit -q --allow-empty -m x");
        git(&main, "worktree add -q ../tree");
        let common = main.join(".git");
        assert_eq!(git_directories(&p.place.cwd), Vec::<PathBuf>::new());
        fs::create_dir_all(main.join("a/b")).unwrap();
        assert_eq!(git_directories(&main.join("a/b")), [common.as_path()]);
        let tree = p.base.join("tree");
        let of_tree = [common.join("worktrees/tree"), common.clone()];
        assert_eq!(git_directories(&tree), of_tree);
        fs::create_dir(main.join("sub")).unwrap();
        fs::write(main.join("sub/.git"), "gitdir: ../.git/modules/sub\n").unwrap();
        let module = common.join("modules/sub");
        fs::create_dir_all(&module).unwrap();
        fs::write(module.join("HEAD"), "").unwrap();
        fs::create_dir(main.join("a \"b")).unwrap();
        fs::write(main.join("a \"b/.git"), "gitdir: ../.git/modules/sub\n").unwrap();
        let config = "[core]\n\tworktree = \"../../../a \\\"b\"\n";
        fs::write(module.join("config"), config).unwrap();
        assert_eq!(git_directories(&main.join("a \"b")), [module.as_path()]);
        let config = "[core]\n\tbare = false\n\tworktree = ../../../sub\n";
        fs::write(module.join("config"), config).unwrap();
        assert_eq!(git_directories(&main.join("sub")), [module]);

        let cwd = &p.place.cwd;
        let none: [PathBuf; 0] = [];
        for theirs in [
            "../main/.git",
            "../main/.git/worktrees/tree",
            "../main/.git/modules/sub",
        ] {
            fs::write(cwd.join(".git"), format!("gitdir: {theirs}\n")).unwrap();
            assert_eq!(git_directories(cwd), none, "{theirs}");
        }
        fs::create_dir(cwd.join("f")).unwrap();
        fs::write(cwd.join("f/HEAD"), "").unwrap();
        fs::write(cwd.join("f/gitdir"), "../.git").unwrap();
        fs::write(cwd.join("f/commondir"), "../../main/.git").unwrap();
        fs::write(cwd.join(".git"), "gitdir: f\n").unwrap();
        assert_eq!(git_directories(cwd), [cwd.join("f")]);
        // It looks like the worktree of whatever is above it.
        let fake = p.base.join("worktrees/x");
        fs::create_dir_all(&fake).unwrap();
        for (name, text) in [(".git", "gitdir: ."), ("gitdir", ".git"), ("HEAD", "x")] {
            fs::write(fake.join(name), text).unwrap();
        }
        assert_eq!(git_directories(&fake), [fake.as_path()]);
        fs::remove_file(cwd.join(".git")).unwrap();
        std::os::unix::fs::symlink("../main/.git", cwd.join(".git")).unwrap();
        assert_eq!(git_directories(cwd), none);
    }

    /// A link in place of `.agents` or the hooks neither breaks the sandbox nor opens what it leads to.
    #[test]
    fn links_to_what_is_fixed() {
        if let Err(why) = builtin::probe() {
            assert!(std::env::var_os("CI").is_none(), "{why}");
            return;
        }
        let mut p = Project::new();
        p.place.sandbox = Sandbox::new(Setting::On, Vec::new()).into();
        p.place.sandboxed = State::On;
        fs::create_dir(p.place.cwd.join("real")).unwrap();
        std::os::unix::fs::symlink("real", p.place.cwd.join(".agents")).unwrap();
        let sh = |command: &str| {
            let args = json!({"command": command});
            run("shell", args, &p.place).unwrap().text
        };
        assert_eq!(sh("echo a > f; cat f").trim(), "a");
        assert!(sh("echo a > .agents/f").contains("exit code"));
        assert!(sh("echo a > real/f").contains("exit code"));
        // Only a part of it is a link.
        fs::remove_file(p.place.cwd.join(".agents")).unwrap();
        fs::create_dir_all(p.place.cwd.join(".agents/skills")).unwrap();
        std::os::unix::fs::symlink("../../real", p.place.cwd.join(".agents/skills/one")).unwrap();
        assert_eq!(sh("echo b > f; cat f").trim(), "b");
        assert!(sh("echo a > real/f").contains("exit code"));
        // The same for what git runs.
        fs::create_dir_all(p.place.cwd.join(".git")).unwrap();
        fs::create_dir(p.place.cwd.join("githooks")).unwrap();
        std::os::unix::fs::symlink("../githooks", p.place.cwd.join(".git/hooks")).unwrap();
        assert_eq!(sh("echo b > f; cat f").trim(), "b");
        assert!(sh("echo a > .git/hooks/pre-commit").contains("exit code"));
        assert!(sh("echo a > githooks/pre-commit").contains("exit code"));
    }
}
