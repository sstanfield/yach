//! What limits commands: a program of the system in front of each one. The plan and what
//! it is not good for are in docs/SANDBOX.md.
//!
//! It stops accidents. Commands can read nearly everything, and change only the project,
//! temporary files, and caches.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

use super::places;
use super::tools::Place;
use crate::model::{Choice, SessionOption};
use crate::process::one_start;

/// A part of a command that the user wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Word {
    One(String),
    /// Once for each directory that commands may change.
    Each(Vec<String>),
}

/// What the configuration says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Setting {
    /// Nothing: ours, if this system has it.
    #[default]
    Unset,
    On,
    Offline,
    Off,
    Own(Vec<Word>),
}

/// What holds now. The user can change it at any time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    On,
    /// On, and without network.
    Offline,
    #[default]
    Off,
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
    /// Whether the program of this system works, and why not.
    works: OnceLock<Result<(), String>>,
}

impl Sandbox {
    pub fn new(setting: Setting) -> Self {
        Self {
            setting,
            works: OnceLock::new(),
        }
    }

    /// Tried once, a system can have the program and forbid what it does.
    fn works(&self) -> Result<(), String> {
        if matches!(self.setting, Setting::Own(_)) {
            return Ok(());
        }
        self.works.get_or_init(builtin::probe).clone()
    }

    /// What a new session has, and what the user should know about it.
    pub fn start(&self) -> (State, Option<String>) {
        let state = match self.setting {
            Setting::Off => return (State::Off, None),
            Setting::Offline => State::Offline,
            Setting::Unset | Setting::On | Setting::Own(_) => State::On,
        };
        match self.works() {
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
        self.states()
            .find(|(_, name, _)| *name == value)
            .map(|(state, ..)| state)
    }

    fn states(&self) -> impl Iterator<Item = (State, &'static str, &'static str)> {
        // The network is a matter of the user's own command.
        let is_own = matches!(self.setting, Setting::Own(_));
        let all = STATES.into_iter();
        all.filter(move |(state, ..)| !(is_own && *state == State::Offline))
            .map(move |(state, name, what)| match state {
                State::On if is_own => (state, name, "commands run in the one you configured"),
                _ => (state, name, what),
            })
    }

    /// As a setting of the session.
    pub fn option(&self, now: State) -> SessionOption {
        let current = STATES.iter().find(|(state, ..)| *state == now);
        let choice = |(_, name, what): (State, &str, &str)| Choice {
            value: name.into(),
            name: name.into(),
            description: Some(what.into()),
        };
        SessionOption {
            id: "sandbox".into(),
            name: "Sandbox".into(),
            category: Some("sandbox".into()),
            current: current.map_or("", |(_, name, _)| name).into(),
            choices: self.states().map(choice).collect(),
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
        if state == State::Off {
            return Ok(command);
        }
        self.works().map_err(|why| {
            format!("Nothing runs without the sandbox, and it does not work: {why}. Tell the user.")
        })?;
        let access = Access::of(place);
        let mut all = match &self.setting {
            Setting::Own(words) => own(words, &access),
            _ => builtin::prefix(&access, state == State::Offline),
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
        _ if files => Some(
            "commands run in a sandbox: they can change files only in the project, $TMPDIR and \
             caches, and not .git/config and .git/hooks. If this needs more, tell the user",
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
    /// that is outside of the sandbox.
    fixed: Vec<PathBuf>,
}

impl Access {
    fn of(place: &Place) -> Self {
        let mut work: Vec<PathBuf> = place.projects().map(Path::to_path_buf).collect();
        let git: Vec<_> = work.iter().flat_map(|dir| git_directories(dir)).collect();
        let names = ["hooks", "config", "config.worktree"];
        let fixed = git.iter().flat_map(|dir| names.map(|name| dir.join(name)));
        let fixed = fixed.collect();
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

/// Where git keeps the repository of a directory. That is outside of it in a directory
/// below the root, and in a worktree.
fn git_directories(cwd: &Path) -> Vec<PathBuf> {
    let Some(git) = cwd
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|git| git.exists())
    else {
        return Vec::new();
    };
    let Ok(git) = git.canonicalize() else {
        return Vec::new();
    };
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
    // Only what git made: the file comes with the project.
    let Some(dir) = dir.filter(|dir| dir.join("HEAD").is_file()) else {
        return Vec::new();
    };
    let common = path_in(&dir.join("commondir"), &dir).filter(|dir| dir.join("objects").is_dir());
    [Some(dir), common].into_iter().flatten().collect()
}

/// A command of the user, with its marks replaced.
fn own(words: &[Word], access: &Access) -> Vec<String> {
    let temp = access.temp.as_deref().unwrap_or(Path::new("/dev/null"));
    let fill = |word: &str| word.replace("{tmp}", &temp.to_string_lossy());
    let mut all = Vec::new();
    for word in words {
        match word {
            Word::One(word) => all.push(fill(word)),
            Word::Each(words) => {
                for (number, dir) in (1..).zip(&access.work) {
                    let fill = |word: &String| {
                        let word = fill(word).replace("{n}", &number.to_string());
                        word.replace("{project}", &dir.to_string_lossy())
                    };
                    all.extend(words.iter().map(fill));
                }
            }
        }
    }
    all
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
        if is_offline {
            rules.push_str("(deny network*)\n");
        }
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
        let start = "bwrap --ro-bind / / --dev /dev --proc /proc --unshare-pid --die-with-parent";
        let mut all: Vec<String> = start.split(' ').map(str::to_string).collect();
        let work = access.work.iter().chain(&access.temp);
        let work = work.map(|dir| ("--bind", dir));
        let caches = access.caches.iter().map(|dir| ("--bind-try", dir));
        let fixed = access.fixed.iter().map(|dir| ("--ro-bind-try", dir));
        for (how, dir) in work.chain(caches).chain(fixed) {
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
        let p = Project::new();
        let one = |word: &str| Word::One(word.into());
        let each = Word::Each(vec!["-w".into(), "{n}={project}".into()]);
        let own = vec![one("box"), each, one("--tmp={tmp}"), one("--")];
        let sandbox = Sandbox::new(Setting::Own(own));
        assert_eq!(sandbox.start(), (State::On, None));
        let command = sandbox
            .command(State::On, words(&["sh", "-c", "a 'b'"]), &p.place)
            .unwrap();
        let work = format!("1={}", p.place.cwd.display());
        let temp = format!("--tmp={}", p.base.join("temp").display());
        assert_eq!(
            command,
            ["box", "-w", &work, &temp, "--", "sh", "-c", "a 'b'"]
        );
        let command = sandbox
            .command(State::Off, words(&["a", "b"]), &p.place)
            .unwrap();
        assert_eq!(command, ["a", "b"]);
        // The network is its own business.
        assert_eq!(sandbox.state("offline"), None);
        assert_eq!(sandbox.option(State::On).choices.len(), 2);
    }

    #[test]
    fn one_that_does_not_work() {
        let p = Project::new();
        let broken = |setting| Sandbox {
            setting,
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

    /// H5: every example in docs/SANDBOX.md does what it says. This is the one built in.
    #[test]
    fn what_the_builtin_one_does() {
        if let Err(why) = builtin::probe() {
            // One sandbox does not start in another, and yach is written with yach.
            assert!(std::env::var_os("CI").is_none(), "{why}");
            eprintln!("skipped, there is no sandbox here: {why}");
            return;
        }
        let mut p = Project::new();
        p.place.sandbox = Sandbox::new(Setting::On).into();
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
        for command in [
            format!("echo a > {other}/g"),
            format!("echo a >> {other}/f"),
            format!("rm -rf {other}"),
            format!("ln -s {other} l; echo a > l/h"),
            "echo a > .git/hooks/pre-commit".into(),
            "echo a >> .git/config".into(),
            "git config core.fsmonitor ./f".into(),
            "git config --worktree core.fsmonitor ./f".into(),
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

    #[test]
    fn where_git_is() {
        let p = Project::new();
        let git = |dir: &Path, args: &[&str]| {
            let mut git = Command::new("git");
            git.current_dir(dir)
                .args(["-c", "user.name=x", "-c", "user.email=x"]);
            let out = git.args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        let root = p.base.join("repo");
        fs::create_dir_all(root.join("a/b")).unwrap();
        assert_eq!(git_directories(&p.place.cwd), Vec::<PathBuf>::new());
        git(&root, &["init", "-q"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "x"]);
        assert_eq!(git_directories(&root.join("a/b")), [root.join(".git")]);
        git(&root, &["worktree", "add", "-q", "../tree"]);
        assert_eq!(
            git_directories(&p.base.join("tree")),
            [root.join(".git/worktrees/tree"), root.join(".git")]
        );
        // A file that leads somewhere else.
        fs::write(p.place.cwd.join(".git"), "gitdir: ../repo/a\n").unwrap();
        assert_eq!(git_directories(&p.place.cwd), Vec::<PathBuf>::new());
    }
}
