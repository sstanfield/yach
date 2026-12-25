//! A copy of the project for a helper that writes, and the way back of its changes.
//!
//! With git it is a worktree that starts from the files as they are, else a plain copy. The
//! user's index, branch and stash are never touched, and nothing is committed: what changed
//! is brought back file by file, all or nothing. git runs outside of the sandbox here, so it
//! is told where its files are: what is in the copy could say something else.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::places;
use super::session;
use super::tools::{Cancel, Need, Place, ToolError, files, need_to_write};
use crate::process::Process;

/// The most that is copied: without git all of it, with git the files that it does not know,
/// since they stay in its store for some weeks.
const MOST_BYTES: u64 = 500 * 1024 * 1024;
const MOST_FILES: usize = 50_000;

/// Larger texts are not merged line by line.
const MOST_MERGED: usize = 5 * 1024 * 1024;

/// So long work that nobody took is kept.
pub const KEEP_WORK: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How often to look whether git has to stop.
const TICK: Duration = Duration::from_millis(50);

const LOCK: &str = "lock";
const ABOUT: &str = "about.json";

const MARK: &str = "<<<<<<< yours";
const MARK_END: &str = ">>>>>>> project";

/// How something is at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File {
        bytes: Vec<u8>,
        runs: bool,
    },
    Link(PathBuf),
    /// A directory in its place, or what is no file.
    Other,
}

fn entry(path: &Path) -> io::Result<Option<Entry>> {
    let data = match fs::symlink_metadata(path) {
        Ok(data) => data,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    Ok(Some(if data.is_symlink() {
        Entry::Link(fs::read_link(path)?)
    } else if data.is_file() {
        Entry::File {
            bytes: fs::read(path)?,
            runs: data.permissions().mode() & 0o100 != 0,
        }
    } else {
        Entry::Other
    }))
}

/// Whether a directory on the way to this path is a link: then it is not below the root.
fn is_through_link(root: &Path, path: &Path) -> bool {
    let mut dirs = path.ancestors().skip(1);
    dirs.any(|dir| !dir.as_os_str().is_empty() && root.join(dir).is_symlink())
}

/// As [`entry`], for a path below the root. As for git, nothing is there behind a link.
fn entry_in(root: &Path, path: &Path) -> io::Result<Option<Entry>> {
    match is_through_link(root, path) {
        true => Ok(None),
        false => entry(&root.join(path)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// From the root of the project.
    pub path: PathBuf,
    /// As it is in the project now.
    pub before: Option<Entry>,
    pub after: Option<Entry>,
}

#[derive(Debug)]
struct Conflict {
    path: PathBuf,
    theirs: Option<Entry>,
    /// Both texts in one, with marks where they do not fit.
    marked: Option<Vec<u8>>,
}

/// What would come into the project.
#[derive(Debug, Default)]
pub struct Merge {
    pub changes: Vec<Change>,
    conflicts: Vec<Conflict>,
    /// What yach does not bring back, and why.
    pub left_out: Vec<(PathBuf, String)>,
}

impl Merge {
    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
    }
}

#[derive(Debug)]
enum Base {
    /// The directory of the worktree in the repository, and the commit it started from.
    Git { admin: PathBuf, commit: String },
    /// Another copy, which nobody changes.
    Plain,
}

#[derive(Debug)]
pub struct Copy {
    /// All that belongs to it.
    dir: PathBuf,
    /// The root of the repository, or the directory of the session.
    from: PathBuf,
    /// The same in the copy.
    to: PathBuf,
    /// Where the session works, from the root. What is outside of it does not come back.
    sub: PathBuf,
    base: Base,
    /// With git: all files of the commit it started from, and whether each is a repository.
    known: OnceCell<BTreeMap<PathBuf, bool>>,
    /// Those of them that are on the disk as they were.
    fetched: RefCell<BTreeSet<PathBuf>>,
    /// What the user does not want to have on the disk.
    hidden: OnceCell<BTreeSet<PathBuf>>,
    /// What the copy has got from the project since it was made.
    newer: BTreeMap<PathBuf, Option<Entry>>,
    /// Held as long as somebody works with it.
    _lock: File,
    is_kept: bool,
}

/// Also what the user does not want to have on the disk (`git sparse-checkout`): git refuses to
/// add a new file there.
const WHOLE: [&str; 2] = ["-c", "core.sparseCheckout=false"];

struct Ran {
    code: i32,
    out: Vec<u8>,
    err: String,
}

/// Which files git works with, if not those that it finds itself.
#[derive(Default, Clone, Copy)]
struct Where<'a> {
    /// The directory of git, and that of the files.
    dirs: Option<(&'a Path, &'a Path)>,
    index: Option<&'a Path>,
}

fn text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("the name {} is no UTF-8", path.display()))
}

/// When git has to stop. It can take long: with much that is new, or a slow filter of the user.
#[derive(Default)]
enum Until {
    #[default]
    Done,
    Cancelled(Cancel),
    Time(Instant),
}

thread_local! {
    /// For all that git does on this thread.
    static UNTIL: RefCell<Until> = const { RefCell::new(Until::Done) };
}

const STOPPED: &str = "it was stopped, or took too long";

/// How long to look for work to keep after a stop. After it the whole copy is kept.
const SAVE: Duration = Duration::from_secs(2);

fn within<T>(until: Until, work: impl FnOnce() -> T) -> T {
    let before = UNTIL.replace(until);
    let result = work();
    UNTIL.set(before);
    result
}

/// git stops when this is cancelled, and what it was needed for fails.
pub fn until_cancelled<T>(cancel: &Cancel, work: impl FnOnce() -> T) -> T {
    within(Until::Cancelled(cancel.clone()), work)
}

/// The same with a short time for all of it.
pub fn not_long<T>(work: impl FnOnce() -> T) -> T {
    within(Until::Time(Instant::now() + SAVE), work)
}

fn has_to_stop() -> bool {
    UNTIL.with_borrow(|until| match until {
        Until::Done => false,
        Until::Cancelled(cancel) => cancel.is_cancelled(),
        Until::Time(end) => Instant::now() >= *end,
    })
}

fn run_git(cwd: &Path, at: Where, args: &[&str]) -> io::Result<Ran> {
    let stopped = || io::Error::other(STOPPED);
    if has_to_stop() {
        return Err(stopped());
    }
    let mut command: Vec<String> = [
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        // Otherwise a worktree changes the user's configuration, for good.
        "-c",
        "worktree.useRelativePaths=false",
    ]
    .map(String::from)
    .into();
    let invalid = |why| io::Error::new(io::ErrorKind::InvalidInput, why);
    if let Some((git, work)) = at.dirs {
        command.push(format!("--git-dir={}", text(git).map_err(invalid)?));
        command.push(format!("--work-tree={}", text(work).map_err(invalid)?));
    }
    command.extend(args.iter().map(|arg| arg.to_string()));
    let gone = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
    ];
    let mut env: Vec<(&str, Option<&str>)> = gone.map(|name| (name, None)).into();
    env.push(("GIT_TERMINAL_PROMPT", Some("0")));
    env.push(("LC_ALL", Some("C")));
    // The commit is only for us, and the user may have no name yet.
    for name in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] {
        env.push((name, Some("yach")));
    }
    for name in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] {
        env.push((name, Some("yach@localhost")));
    }
    if let Some(index) = at.index {
        env.push(("GIT_INDEX_FILE", Some(text(index).map_err(invalid)?)));
    }
    let (process, pipes) = Process::start(&command, cwd, &env)?;
    let (mut stdout, mut stderr) = (pipes.stdout, pipes.stderr);
    drop(pipes.stdin);
    let errors = thread::spawn(move || {
        let mut err = Vec::new();
        let _ = stderr.read_to_end(&mut err);
        String::from_utf8_lossy(&err).trim().to_string()
    });
    let (sender, output) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let result = stdout.read_to_end(&mut out).map(|_| out);
        let _ = sender.send(result);
    });
    let out = loop {
        match output.recv_timeout(TICK) {
            Ok(out) => break out?,
            Err(RecvTimeoutError::Timeout) if has_to_stop() => {
                // With what it has started.
                process.stop(Duration::ZERO, Duration::from_millis(200))?;
                return Err(stopped());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("no output")),
        }
    };
    let status = process.stop(Duration::from_secs(60), Duration::from_secs(1))?;
    Ok(Ran {
        code: status.code().unwrap_or(-1),
        out,
        err: errors.join().unwrap_or_default(),
    })
}

/// Its output. The error is for the user and the model.
fn git(cwd: &Path, at: Where, args: &[&str]) -> Result<Vec<u8>, String> {
    let ran = run_git(cwd, at, args).map_err(|err| format!("cannot run git: {err}"))?;
    if ran.code != 0 {
        let why = ran.err.lines().next_back().unwrap_or("no reason given");
        let what = if args.first() == Some(&WHOLE[0]) {
            args.get(2)
        } else {
            args.first()
        };
        let what = what.unwrap_or(&"");
        return Err(format!("git {what} failed: {why}"));
    }
    Ok(ran.out)
}

fn line(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Names that end with a zero.
fn names(bytes: &[u8]) -> Vec<PathBuf> {
    let names = bytes.split(|b| *b == 0).filter(|name| !name.is_empty());
    names
        .map(|name| PathBuf::from(OsStr::from_bytes(name)))
        .collect()
}

/// Directories that the index has as repositories of their own.
fn links(root: &Path, at: Where) -> Result<Vec<PathBuf>, String> {
    let all = git(root, at, &["ls-files", "-z", "--stage"])?;
    let is_link = |line: &&[u8]| line.starts_with(b"160000 ");
    let links = all.split(|b| *b == 0).filter(is_link);
    let path = |line: &[u8]| {
        let line = std::str::from_utf8(line).ok()?;
        Some(PathBuf::from(line.split_once('\t')?.1))
    };
    Ok(links.filter_map(path).collect())
}

/// Files that git has and that the user does not want to have on the disk.
fn hidden(root: &Path, at: Where) -> Result<Vec<PathBuf>, String> {
    // With it on, a newer git leaves out those that are on the disk nevertheless.
    let all = git(root, at, &[&WHOLE[..], &["ls-files", "-z", "-t"]].concat())?;
    let all = all.split(|b| *b == 0);
    let all = all.filter_map(|line| line.strip_prefix(b"S "));
    Ok(all
        .map(|name| PathBuf::from(OsStr::from_bytes(name)))
        .collect())
}

/// Put all files into the index. Returns the repositories without a commit: git cannot add
/// those, and would add nothing else either.
fn add_all(root: &Path, at: Where) -> Result<Vec<PathBuf>, String> {
    // For one that it knows, git would run git in there, with what that one configures.
    let mut known = links(root, at)?;
    known.retain(|path| root.join(path).join(".git").exists());
    for some in known.chunks(100) {
        let mut args = vec!["update-index", "--force-remove", "--"];
        for path in some {
            args.push(text(path)?);
        }
        git(root, at, &args)?;
    }
    let new = git(
        root,
        at,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?;
    // Only a repository is listed as a directory.
    let own = new.split(|b| *b == 0).filter_map(|name| {
        let name = std::str::from_utf8(name.strip_suffix(b"/")?).ok()?;
        Some(PathBuf::from(name))
    });
    let mut empty = Vec::new();
    for path in own {
        let args = ["rev-parse", "--quiet", "--verify", "HEAD"];
        let head = run_git(&root.join(&path), Where::default(), &args);
        if head.map_err(|err| format!("cannot run git: {err}"))?.code != 0 {
            empty.push(path);
        }
    }
    // git says nothing about changes of files that the user does not want to have on the disk.
    let mut known = hidden(root, at)?;
    known.retain(|path| root.join(path).symlink_metadata().is_ok() && path.to_str().is_some());
    for some in known.chunks(100) {
        let args = ["update-index", "--no-skip-worktree", "--"];
        let mut args = [&WHOLE[..], &args].concat();
        for path in some {
            args.push(text(path)?);
        }
        git(root, at, &args)?;
    }
    let args = [&WHOLE[..], &["add", "--all"]].concat();
    let mut args: Vec<String> = args.into_iter().map(String::from).collect();
    if !empty.is_empty() {
        args.extend(["--".into(), ".".into()]);
        for path in &empty {
            args.push(format!(":(exclude,literal){}", text(path)?));
        }
    }
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    git(root, at, &args)?;
    Ok(empty)
}

/// Whether git sees a repository here. A `.git` can be none, and git would take one that is above
/// it. If git does not want to work here, that is no reason to do it without: what it ignores
/// would come into the project.
fn is_root(root: &Path) -> Result<bool, String> {
    let ran = run_git(root, Where::default(), &["rev-parse", "--show-toplevel"]);
    let ran = ran.map_err(|err| format!("cannot run git: {err}"))?;
    if ran.code == 0 {
        let found = Path::new(&line(ran.out)).canonicalize().ok();
        return Ok(found.is_some() && found == root.canonicalize().ok());
    }
    // The second is a directory that has only worktrees beside its `.git`.
    let is_none = ["not a git repository (or any", "must be run in a work tree"];
    if is_none.iter().any(|why| ran.err.contains(why)) {
        return Ok(false);
    }
    Err(format!(
        "git does not work in {}: {}",
        root.display(),
        ran.err
    ))
}

/// A commit of all files as they are, that no branch has.
fn snapshot(root: &Path, dir: &Path) -> Result<String, String> {
    let index = dir.join("index");
    let own = git(
        root,
        Where::default(),
        &["rev-parse", "--git-path", "index"],
    )?;
    // With it git knows which files have not changed.
    let own = root.join(line(own));
    let _ = fs::copy(&own, &index);
    // And by the time of the index, which files could have changed after it without a trace.
    let time = fs::metadata(&own).and_then(|data| data.modified());
    if let (Ok(time), Ok(index)) = (time, File::options().append(true).open(&index)) {
        let _ = index.set_modified(time);
    }
    let at = Where {
        index: Some(&index),
        ..Where::default()
    };
    let new = git(
        root,
        at,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?;
    let size = |path: &PathBuf| fs::symlink_metadata(root.join(path)).map_or(0, |data| data.len());
    if names(&new).iter().map(size).sum::<u64>() > MOST_BYTES {
        return Err(format!(
            "files that git does not know have more than {} MB. Add what is no source to \
             .gitignore",
            MOST_BYTES / 1024 / 1024
        ));
    }
    add_all(root, at)?;
    let tree = line(git(root, at, &["write-tree"])?);
    let mut args = vec![
        "commit-tree",
        &tree,
        "-m",
        "yach: the files when a helper started",
    ];
    let head = run_git(
        root,
        at,
        &["rev-parse", "--quiet", "--verify", "HEAD^{commit}"],
    );
    let head = head.map_err(|err| err.to_string())?;
    let parent = line(head.out);
    if head.code == 0 {
        args.extend(["-p", &parent]);
    }
    Ok(line(git(root, at, &args)?))
}

/// All files and links below a directory, without what git keeps.
fn walk(root: &Path) -> io::Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let (path, kind) = (dir.join(entry.file_name()), entry.file_type()?);
            if entry.file_name() == ".git" {
                continue;
            }
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() || kind.is_symlink() {
                found.insert(path);
            }
        }
    }
    Ok(found)
}

/// Where the system can, the copies share their content on the disk.
fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    if from.is_symlink() {
        return symlink(fs::read_link(from)?, to);
    }
    fs::copy(from, to).map(drop)
}

fn copy_all(from: &Path, dirs: [&Path; 2]) -> Result<(), String> {
    let failed = |err: io::Error| format!("cannot copy {}: {err}", from.display());
    let files = walk(from).map_err(failed)?;
    let size = |path: &PathBuf| fs::symlink_metadata(from.join(path)).map_or(0, |data| data.len());
    if files.len() > MOST_FILES || files.iter().map(size).sum::<u64>() > MOST_BYTES {
        return Err(format!(
            "{} is too large to copy. In a git repository only what git does not ignore counts",
            from.display()
        ));
    }
    for dir in dirs {
        fs::create_dir_all(dir).map_err(failed)?;
        for file in &files {
            copy_file(&from.join(file), &dir.join(file)).map_err(failed)?;
        }
    }
    Ok(())
}

fn set_runs(path: &Path, runs: bool) -> io::Result<()> {
    let mode = fs::metadata(path)?.permissions().mode();
    let new = match runs {
        true => mode | ((mode & 0o444) >> 2),
        false => mode & !0o111,
    };
    if new == mode {
        return Ok(());
    }
    fs::set_permissions(path, Permissions::from_mode(new))
}

/// Make it so in a directory of ours. In the project `files::put` does it.
fn set(path: &Path, entry: Option<&Entry>) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|data| !data.is_dir()) {
        fs::remove_file(path)?;
    }
    if let (Some(_), Some(dir)) = (entry, path.parent()) {
        fs::create_dir_all(dir)?;
    }
    match entry {
        None | Some(Entry::Other) => Ok(()),
        Some(Entry::Link(to)) => symlink(to, path),
        Some(Entry::File { bytes, runs }) => {
            fs::write(path, bytes)?;
            set_runs(path, *runs)
        }
    }
}

/// Whether all lines end in the way of Windows.
fn is_crlf(bytes: &[u8]) -> bool {
    let mut ends = bytes.iter().enumerate().filter(|(_, b)| **b == b'\n');
    let is_one = |(at, _): (usize, &u8)| at > 0 && bytes[at - 1] == b'\r';
    bytes.contains(&b'\n') && ends.all(is_one)
}

fn to_crlf(entry: &mut Option<Entry>) {
    if let Some(Entry::File { bytes, .. }) = entry {
        let mut new = Vec::with_capacity(bytes.len());
        for byte in bytes.iter() {
            if *byte == b'\n' && new.last() != Some(&b'\r') {
                new.push(b'\r');
            }
            new.push(*byte);
        }
        *bytes = new;
    }
}

fn from_crlf(entry: &mut Option<Entry>) {
    if let Some(Entry::File { bytes, .. }) = entry {
        let mut new = Vec::with_capacity(bytes.len());
        for byte in bytes.iter() {
            if *byte == b'\n' && new.last() == Some(&b'\r') {
                new.pop();
            }
            new.push(*byte);
        }
        *bytes = new;
    }
}

/// git can have other ends of lines than the project, and the copy has those of git. Make the
/// old one and the new one of the copy as they would be in the project.
fn as_in(project: &Option<Entry>, [base, mine]: [&mut Option<Entry>; 2]) {
    if let (Some(Entry::File { bytes: now, .. }), Some(Entry::File { bytes: old, .. })) =
        (project, &*base)
        && is_crlf(now)
        && old.contains(&b'\n')
        && !old.contains(&b'\r')
    {
        to_crlf(base);
        to_crlf(mine);
    } else if let (Some(Entry::File { bytes: now, .. }), Some(Entry::File { bytes: old, .. })) =
        (project, &*base)
        && is_crlf(old)
        && !now.contains(&b'\r')
    {
        // git wants them, and somebody wrote the file without.
        from_crlf(base);
        from_crlf(mine);
    }
}

/// Whether it is worth to be kept although nobody asked for it: no fetched packages, and not
/// what a build has made.
fn is_small(path: &Path) -> bool {
    let (mut files, mut size) = (0, 0);
    let mut left = vec![path.to_path_buf()];
    while let Some(path) = left.pop() {
        let Ok(data) = fs::symlink_metadata(&path) else {
            continue;
        };
        if data.is_dir() {
            let all = fs::read_dir(&path).into_iter().flatten().flatten();
            left.extend(all.map(|one| one.path()));
        }
        files += 1;
        size += data.len();
        if files > 100 || size > 1024 * 1024 {
            return false;
        }
    }
    true
}

fn has_marks(bytes: &[u8]) -> bool {
    let mut lines = bytes.split(|b| *b == b'\n');
    lines.any(|line| {
        [MARK, MARK_END]
            .iter()
            .any(|mark| line.starts_with(mark.as_bytes()))
    })
}

impl Copy {
    /// Make one in the directory for them.
    pub fn make(copies: &Path, cwd: &Path) -> Result<Self, String> {
        let id = session::new_id().0;
        let dir = copies.join(id);
        let failed = |err: io::Error| format!("cannot make {}: {err}", dir.display());
        let mut builder = DirBuilder::new();
        builder
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(failed)?;
        let dir = dir.canonicalize().map_err(failed)?;
        // It gets its name when it is locked: another yach takes away what nobody has locked.
        let unnamed = dir.join("new");
        let lock = File::create(&unnamed).map_err(failed)?;
        let _ = lock.try_lock();
        fs::rename(&unnamed, dir.join(LOCK)).map_err(failed)?;
        let mut copy = Self {
            from: cwd.into(),
            to: dir.join("tree"),
            sub: PathBuf::new(),
            base: Base::Plain,
            known: OnceCell::new(),
            fetched: RefCell::default(),
            hidden: OnceCell::new(),
            newer: BTreeMap::new(),
            _lock: lock,
            is_kept: false,
            dir,
        };
        // If this fails, what is there goes with `copy`.
        copy.fill(cwd)?;
        let (admin, commit) = match &copy.base {
            Base::Git { admin, commit } => (admin.to_string_lossy(), commit.as_str()),
            Base::Plain => ("".into(), ""),
        };
        let about = json!({"from": copy.from.to_string_lossy(), "sub": copy.sub.to_string_lossy(),
                           "admin": admin, "commit": commit});
        let about = fs::write(copy.dir.join(ABOUT), about.to_string());
        about.map_err(|err| format!("cannot write into {}: {err}", copy.dir.display()))?;
        Ok(copy)
    }

    fn fill(&mut self, cwd: &Path) -> Result<(), String> {
        let version = run_git(cwd, Where::default(), &["--version"]);
        if has_to_stop() {
            // That is not to be without git.
            return Err(STOPPED.into());
        }
        let root = places::repository(cwd).filter(|_| version.is_ok_and(|ran| ran.code == 0));
        let is_ignored = |root: &PathBuf| {
            let args = ["check-ignore", "-q", "."];
            root != cwd && run_git(cwd, Where::default(), &args).is_ok_and(|ran| ran.code == 0)
        };
        let root = match root {
            Some(root) if is_root(&root)? => Some(root),
            _ => None,
        };
        let Some(root) = root.filter(|root| !is_ignored(root)) else {
            return copy_all(cwd, [&self.to, &self.dir.join("base")]);
        };
        let commit = snapshot(&root, &self.dir)?;
        let args = ["worktree", "add", "--quiet", "--force", "--detach"];
        let to = text(&self.to)?;
        git(
            &root,
            Where::default(),
            &[&args[..], &[to, &commit]].concat(),
        )?;
        let link = fs::read_to_string(self.to.join(".git")).unwrap_or_default();
        let admin = link.trim().strip_prefix("gitdir: ").map(Path::new);
        let admin = admin.and_then(|path| self.to.join(path).canonicalize().ok());
        self.base = Base::Git {
            admin: admin.ok_or("git made no worktree")?,
            commit,
        };
        self.sub = cwd.strip_prefix(&root).unwrap_or(Path::new("")).into();
        self.from = root;
        // Nothing in it may be known to git.
        let dir = self.to.join(&self.sub);
        fs::create_dir_all(&dir).map_err(|err| format!("cannot make {}: {err}", dir.display()))
    }

    /// Where the helper works.
    pub fn cwd(&self) -> PathBuf {
        inside(&self.to, &self.sub)
    }

    /// The files of the project as they were when it changed them too.
    pub fn theirs(&self) -> PathBuf {
        self.dir.join("theirs")
    }

    /// A text for the helper, with the paths of its copy in place of those of the project.
    pub fn for_helper(&self, text: &str) -> String {
        moved(text, &self.from, &self.to)
    }

    /// And back.
    pub fn for_others(&self, text: &str) -> String {
        moved(text, &self.to, &self.from)
    }

    /// How the session names a file.
    pub fn name(&self, path: &Path) -> String {
        match path.strip_prefix(&self.sub) {
            Ok(path) => path.display().to_string(),
            Err(_) => self.from.join(path).display().to_string(),
        }
    }

    fn at(&self) -> Where<'_> {
        Where {
            dirs: match &self.base {
                Base::Git { admin, .. } => Some((admin, &self.to)),
                Base::Plain => None,
            },
            index: None,
        }
    }

    /// Names that differ between two commits, or from one to the index.
    fn differ(&self, at: Where, args: &[&str]) -> Result<BTreeSet<PathBuf>, String> {
        let mut all = vec![
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--ignore-submodules=all",
            "--name-only",
            "-z",
        ];
        all.extend(args);
        let found = git(&self.to, at, &all)?;
        Ok(names(&found).into_iter().collect())
    }

    /// The files of the commit that the copy started from.
    fn known(&self, commit: &str) -> Result<&BTreeMap<PathBuf, bool>, String> {
        if let Some(known) = self.known.get() {
            return Ok(known);
        }
        let index = self.dir.join("before.index");
        let at = Where {
            index: Some(&index),
            ..self.at()
        };
        git(&self.to, at, &[&WHOLE[..], &["read-tree", commit]].concat())?;
        let all = git(&self.to, at, &["ls-files", "-z", "--stage"])?;
        let one = |line: &[u8]| {
            let at = line.iter().position(|b| *b == b'\t')?;
            let path = PathBuf::from(OsStr::from_bytes(line.get(at + 1..)?));
            Some((path, line.starts_with(b"160000 ")))
        };
        Ok(self
            .known
            .get_or_init(|| all.split(|b| *b == 0).filter_map(one).collect()))
    }

    /// Whether git keeps a file of the project from the disk (`git sparse-checkout`).
    fn is_hidden(&self, path: &Path) -> Result<bool, String> {
        if matches!(self.base, Base::Plain) {
            return Ok(false);
        }
        if self.hidden.get().is_none() {
            let all = hidden(&self.from, Where::default())?.into_iter();
            let _ = self.hidden.set(all.collect());
        }
        Ok(self.hidden.get().is_some_and(|all| all.contains(path)))
    }

    /// Write files as they were at the start, all at once: a git for each took minutes for
    /// many. They are as they would be on the disk, git may keep them in another form.
    fn fetch<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>) -> Result<(), String> {
        let Base::Git { commit, .. } = &self.base else {
            return Ok(());
        };
        let known = self.known(commit)?;
        let mut fetched = self.fetched.borrow_mut();
        let is_wanted = |path: &&PathBuf| {
            known.get(*path) == Some(&false) && !fetched.contains(*path) && path.to_str().is_some()
        };
        let wanted: Vec<_> = paths.into_iter().filter(is_wanted).collect();
        let index = self.dir.join("before.index");
        let at = Where {
            index: Some(&index),
            ..self.at()
        };
        let prefix = format!("--prefix={}/", text(&self.before())?);
        for some in wanted.chunks(200) {
            let mut args = [&WHOLE[..], &["checkout-index", "--force", &prefix, "--"]].concat();
            for path in some {
                args.push(text(path)?);
            }
            git(&self.to, at, &args)?;
        }
        fetched.extend(wanted.into_iter().cloned());
        Ok(())
    }

    /// Where the files are as they were at the start, with git only some.
    fn before(&self) -> PathBuf {
        self.dir.join("base")
    }

    fn base_of(&self, path: &PathBuf) -> Result<Option<Entry>, String> {
        if let Some(entry) = self.newer.get(path) {
            return Ok(entry.clone());
        }
        if let Base::Git { commit, .. } = &self.base {
            let known = self.known(commit)?;
            match known.get(path) {
                None => {
                    // What is in a directory comes right after it.
                    let next = known.range(path.clone()..).next();
                    let is_dir = next.is_some_and(|(next, _)| next.starts_with(path));
                    return Ok(is_dir.then_some(Entry::Other));
                }
                Some(true) => return Ok(Some(Entry::Other)),
                Some(false) => self.fetch([path])?,
            }
        }
        entry(&self.before().join(path)).map_err(|err| err.to_string())
    }

    /// What the helper has changed: the path, how it was and how it is.
    fn changed(&self) -> Result<Vec<Change>, String> {
        let mut own = Vec::new();
        let mut paths: BTreeSet<PathBuf> = match &self.base {
            Base::Git { commit, .. } => {
                own = add_all(&self.to, self.at())?;
                // The copy started with an empty directory for each. git says nothing about
                // files in there.
                let is_used = |path: &PathBuf| {
                    let files = fs::read_dir(self.to.join(path));
                    files.is_ok_and(|mut files| files.next().is_some())
                };
                own.extend(links(&self.to, self.at())?.into_iter().filter(is_used));
                self.differ(self.at(), &["--cached", commit])?
            }
            Base::Plain => {
                let both = walk(&self.to).and_then(|new| Ok((new, walk(&self.before())?)));
                let (mut new, old) = both.map_err(|err| err.to_string())?;
                // Where case does not matter this is one of the old ones with another name. As
                // with git, the old name stays.
                let is_file = |path: &Path| {
                    let data = fs::symlink_metadata(self.before().join(path));
                    data.is_ok_and(|data| !data.is_dir())
                };
                new.retain(|path| old.contains(path) || !is_file(path));
                new.extend(old);
                new
            }
        };
        paths.extend(self.newer.keys().cloned());
        self.fetch(&paths)?;
        let mut changed = Vec::new();
        for path in own {
            paths.remove(&path);
            changed.push(Change {
                path,
                before: None,
                after: Some(Entry::Other),
            });
        }
        for path in paths {
            let after = entry_in(&self.to, &path);
            let after = after.map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            if path.to_str().is_none() && matches!(self.base, Base::Git { .. }) {
                // We cannot ask git for the old one. One that is gone stays in the project.
                changed.extend(after.map(|_| Change {
                    path,
                    before: None,
                    after: Some(Entry::Other),
                }));
                continue;
            }
            let before = self.base_of(&path)?;
            if before != after {
                changed.push(Change {
                    path,
                    before,
                    after,
                });
            }
        }
        Ok(changed)
    }

    /// New files and directories of the helper that git ignores, and that are not in these
    /// changes. The index has to be as `changed` leaves it.
    fn ignored(&self, changed: &[Change]) -> Result<Vec<PathBuf>, String> {
        let Base::Git { commit, .. } = &self.base else {
            return Ok(Vec::new());
        };
        let args = [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ];
        let all = names(&git(&self.to, self.at(), &args)?);
        // Files that git knew and that the helper made it forget are not new.
        let known = self.differ(self.at(), &["--cached", commit])?;
        let is_whole = |path: &Path| {
            let mut whole = changed.iter().filter(|one| one.after == Some(Entry::Other));
            whole.any(|one| path.starts_with(&one.path))
        };
        let mut found = Vec::new();
        for path in all.into_iter().filter(|path| !is_whole(path)) {
            if known.iter().any(|known| known.starts_with(&path)) {
                let files = walk(&self.to.join(&path)).map_err(|err| err.to_string())?;
                let files = files.into_iter().map(|file| path.join(file));
                found.extend(files.filter(|file| !known.contains(file)));
            } else {
                found.push(path);
            }
        }
        Ok(found)
    }

    /// Both texts in one, and whether they fit. `None` if this cannot be done line by line.
    fn both(&self, [mine, base, theirs]: [&[u8]; 3]) -> Option<(Vec<u8>, bool)> {
        let all = [("mine", mine), ("base", base), ("theirs", theirs)];
        let is_text = |bytes: &[u8]| bytes.len() <= MOST_MERGED && !bytes.contains(&0);
        if !all.iter().all(|(_, bytes)| is_text(bytes)) {
            return None;
        }
        let dir = self.dir.join("merge");
        fs::create_dir_all(&dir).ok()?;
        for (name, bytes) in all {
            fs::write(dir.join(name), bytes).ok()?;
        }
        let args = ["merge-file", "-p", "-L", "yours", "-L", "before", "-L"];
        let args = [&args[..], &["project", "mine", "base", "theirs"]].concat();
        let ran = run_git(&dir, Where::default(), &args).ok()?;
        // The number of conflicts, or an error.
        (0..128)
            .contains(&ran.code)
            .then_some((ran.out, ran.code == 0))
    }

    /// What would come into the project as that is now. Changes nothing.
    pub fn merge(&self, project: &Place) -> Result<Merge, String> {
        let mut merge = Merge::default();
        for Change {
            path,
            before: mut base,
            after: mut mine,
        } in self.changed()?
        {
            let is_file = |entry: &Option<Entry>| matches!(entry, None | Some(Entry::File { .. }));
            let mut leave = |why: &str| merge.left_out.push((path.clone(), why.into()));
            if !is_file(&mine) || !is_file(&base) {
                leave("it is a link, or no file");
                continue;
            }
            if let Err(why) = may_change(&self.from.join(&path), &self.name(&path), project) {
                leave(&why);
                continue;
            }
            let data = fs::symlink_metadata(self.from.join(&path)).ok();
            if data.is_some_and(|data| data.is_file() && data.permissions().mode() & 0o222 == 0) {
                leave("it is read-only");
                continue;
            }
            let theirs = entry(&self.from.join(&path)).map_err(|err| err.to_string())?;
            as_in(&theirs, [&mut base, &mut mine]);
            if theirs == mine {
                continue;
            }
            if theirs.is_none() && base.is_some() && self.is_hidden(&path)? {
                // Not on the disk is not deleted.
                merge.changes.push(Change {
                    path,
                    before: None,
                    after: mine,
                });
                continue;
            }
            if let Some(Entry::File { bytes, .. }) = &mine
                && self.newer.contains_key(&path)
                && has_marks(bytes)
            {
                merge.conflicts.push(Conflict {
                    path,
                    theirs,
                    marked: None,
                });
                continue;
            }
            if theirs == base {
                merge.changes.push(Change {
                    path,
                    before: theirs,
                    after: mine,
                });
                continue;
            }
            let empty = Entry::File {
                bytes: Vec::new(),
                runs: false,
            };
            let merged = match (&mine, base.as_ref().unwrap_or(&empty), &theirs) {
                (
                    Some(Entry::File { bytes: a, runs }),
                    Entry::File {
                        bytes: b,
                        runs: old,
                    },
                    Some(Entry::File {
                        bytes: c,
                        runs: now,
                    }),
                ) => {
                    let runs = if runs == old { *now } else { *runs };
                    self.both([a, b, c]).map(|both| (both, runs))
                }
                _ => None,
            };
            match merged {
                Some(((bytes, true), runs)) => merge.changes.push(Change {
                    path,
                    before: theirs,
                    after: Some(Entry::File { bytes, runs }),
                }),
                other => merge.conflicts.push(Conflict {
                    path,
                    theirs,
                    marked: other.map(|((bytes, _), _)| bytes),
                }),
            }
        }
        // If a directory became a link or a file, the project would only lose what was in it.
        let out: BTreeSet<_> = merge
            .left_out
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        let is_below = |path: &Path| path.ancestors().skip(1).any(|dir| out.contains(dir));
        let changes = merge.changes.extract_if(.., |one| is_below(&one.path));
        let mut below: Vec<_> = changes.map(|one| one.path).collect();
        let conflicts = merge.conflicts.extract_if(.., |one| is_below(&one.path));
        below.extend(conflicts.map(|one| one.path));
        let why = "what is above it is not brought in";
        let below = below.into_iter().map(|path| (path, why.to_string()));
        merge.left_out.extend(below);
        Ok(merge)
    }

    /// Bring all of it into the project, or nothing.
    pub fn apply(&self, merge: &Merge) -> Result<(), String> {
        let root = &self.from;
        for change in &merge.changes {
            if entry(&root.join(&change.path)).ok().as_ref() != Some(&change.before) {
                return Err(format!("{} has just changed", self.name(&change.path)));
            }
        }
        let mut done: Vec<(&Change, Option<Permissions>)> = Vec::new();
        for change in &merge.changes {
            match put((root, &self.sub), change) {
                Ok(mode) => done.push((change, mode)),
                Err(mut why) => {
                    let mut left = Vec::new();
                    for (change, mode) in done.into_iter().rev() {
                        let back = Change {
                            path: change.path.clone(),
                            before: change.after.clone(),
                            after: change.before.clone(),
                        };
                        if put((root, &self.sub), &back).is_err() {
                            left.push(self.name(&change.path));
                        } else if let (None, Some(mode)) = (&change.after, mode) {
                            let _ = fs::set_permissions(root.join(&change.path), mode);
                        }
                    }
                    if !left.is_empty() {
                        why.push_str(&format!(", and {} did not go back", some(&left)));
                    }
                    return Err(why);
                }
            }
        }
        Ok(())
    }

    /// Give the copy what is new in the project, and both sides of each conflict. The text
    /// says what the helper has to do.
    pub fn renew(&mut self, merge: &Merge) -> Result<String, String> {
        let failed = |err: io::Error| format!("cannot renew the copy: {err}");
        let mut ours = BTreeSet::new();
        for mut change in self.changed()? {
            let theirs = entry_in(&self.from, &change.path).map_err(failed)?;
            let own = change.after.clone();
            as_in(&theirs, [&mut change.before, &mut change.after]);
            // Both have made the same change: what comes later is new.
            if theirs == change.after && theirs != Some(Entry::Other) {
                if theirs != own {
                    set(&self.to.join(&change.path), theirs.as_ref()).map_err(failed)?;
                }
                self.newer.insert(change.path.clone(), theirs);
            }
            ours.insert(change.path);
        }
        for change in &merge.changes {
            if self.base_of(&change.path)? != change.before {
                set(&self.to.join(&change.path), change.after.as_ref()).map_err(failed)?;
                self.newer
                    .insert(change.path.clone(), change.before.clone());
            }
        }
        let mut text = String::new();
        for conflict in &merge.conflicts {
            let (path, name) = (&conflict.path, self.name(&conflict.path));
            let theirs = self.theirs().join(path);
            text.push_str(&format!("- {name}: "));
            match (&conflict.theirs, &conflict.marked) {
                (None, _) => text.push_str("it is not in the project any more"),
                (Some(entry), marked) => {
                    set(&theirs, Some(entry)).map_err(failed)?;
                    if let Some(bytes) = marked {
                        let runs = matches!(entry, Entry::File { runs: true, .. });
                        let bytes = bytes.clone();
                        let both = Entry::File { bytes, runs };
                        set(&self.to.join(path), Some(&both)).map_err(failed)?;
                        text.push_str(&format!("it has both now, between {MARK} and {MARK_END}. "));
                    }
                    text.push_str(&format!("The one of the project is {}", theirs.display()));
                }
            }
            text.push('\n');
            self.newer.insert(path.clone(), conflict.theirs.clone());
            ours.insert(path.clone());
        }
        // What only others have changed.
        let mut others = match &self.base {
            Base::Git { commit, .. } => {
                let now = snapshot(&self.from, &self.dir)?;
                self.differ(self.at(), &[commit, &now])?
            }
            Base::Plain => {
                let mut all = walk(&self.from).map_err(failed)?;
                all.extend(walk(&self.before()).map_err(failed)?);
                all
            }
        };
        others.retain(|path| !ours.contains(path) && path.to_str().is_some());
        self.fetch(&others)?;
        for path in others {
            if is_through_link(&self.to, &path) {
                // The helper made that link, and it can lead out of the copy.
                continue;
            }
            let theirs = entry_in(&self.from, &path).map_err(failed)?;
            if theirs != self.base_of(&path)? {
                set(&self.to.join(&path), theirs.as_ref()).map_err(failed)?;
                self.newer.insert(path, theirs);
            }
        }
        Ok(text)
    }

    /// Keep what was changed, or only this of it, when it does not come into the project.
    /// Says where it is, `None` if there is nothing. New files that git ignores are kept too
    /// if they are small, and named if not.
    pub fn save(&mut self, outputs: Option<&Path>, only: Option<&[PathBuf]>) -> Option<String> {
        self.save_all(outputs, only, false)
    }

    /// After a crash nobody waits for what a build has made, so that alone is no news.
    fn save_all(
        &mut self,
        outputs: Option<&Path>,
        only: Option<&[PathBuf]>,
        is_after_crash: bool,
    ) -> Option<String> {
        // If one of the two is not known, all of it is kept.
        let both = self.changed();
        let both = both.and_then(|changed| Ok((self.ignored(&changed)?, changed)));
        let (ignored, mut changed) = match both {
            Ok((ignored, changed)) => (ignored, Ok(changed)),
            Err(why) => (Vec::new(), Err(why)),
        };
        let ignored = ignored.into_iter();
        if let (Ok(changed), Some(only)) = (&mut changed, only) {
            changed.retain(|change| only.contains(&change.path));
        }
        let (small, large): (Vec<_>, Vec<_>) =
            ignored.partition(|path| is_small(&self.to.join(path)));
        let names = |copy: &Self, paths: &[PathBuf]| {
            some(&paths.iter().map(|path| copy.name(path)).collect::<Vec<_>>())
        };
        let lost = (!large.is_empty()).then(|| {
            let large = names(self, &large);
            format!("git ignores these, and they were too large to keep: {large}.")
        });
        if changed.as_ref().is_ok_and(Vec::is_empty) && small.is_empty() {
            return lost.filter(|_| !is_after_crash);
        }
        let keep = |copy: &mut Self, why: &str| {
            copy.is_kept = true;
            Some(format!(
                "What it has changed is in {}{why}.",
                copy.to.display()
            ))
        };
        let (changed, outputs) = match (changed, outputs) {
            (Ok(changed), Some(outputs)) => (changed, outputs),
            (Err(why), _) => return keep(self, &format!(", since {why}")),
            (_, None) => return keep(self, ""),
        };
        let name = self.dir.file_name().unwrap_or_default();
        let dir = outputs.join(format!("{UNMERGED}{}", name.to_string_lossy()));
        let mut builder = DirBuilder::new();
        let mut written = builder.recursive(true).mode(0o700).create(&dir);
        let (mut files, mut gone) = (Vec::new(), Vec::new());
        for change in &changed {
            match &change.after {
                None => gone.push(self.name(&change.path)),
                Some(Entry::Other) => {
                    files.push(self.name(&change.path));
                    let to = dir.join(&change.path);
                    let parent = to.parent().map_or(Ok(()), fs::create_dir_all);
                    // All of it, with what git keeps in there.
                    let moved = parent.and_then(|()| fs::rename(self.to.join(&change.path), to));
                    written = written.and(moved);
                }
                after => {
                    files.push(self.name(&change.path));
                    written = written.and_then(|()| set(&dir.join(&change.path), after.as_ref()));
                }
            }
        }
        for path in &small {
            let to = dir.join(path);
            let parent = to.parent().map_or(Ok(()), fs::create_dir_all);
            let moved = parent.and_then(|()| fs::rename(self.to.join(path), to));
            written = written.and(moved);
        }
        if let Err(err) = written {
            let why = format!(
                " or in {}, since not all can be saved: {err}",
                dir.display()
            );
            return keep(self, &why);
        }
        let mut texts = Vec::new();
        if !files.is_empty() {
            let (dir, files) = (dir.display(), some(&files));
            texts.push(format!("The files as it left them are in {dir}: {files}."));
        }
        if !gone.is_empty() {
            texts.push(format!("It had deleted {}.", some(&gone)));
        }
        if !small.is_empty() {
            let (small, dir) = (names(self, &small), dir.display());
            texts.push(format!(
                "git ignores these new ones, so they did not come in: {small}. They are in {dir}."
            ));
        }
        texts.extend(lost);
        Some(texts.join(" "))
    }
}

/// How directories in the outputs begin that have work which nobody took.
pub const UNMERGED: &str = "unmerged-";

/// Not all of a long list.
pub fn some(names: &[String]) -> String {
    const MOST: usize = 50;
    let first: Vec<_> = names.iter().take(MOST).map(String::as_str).collect();
    let more = names.len().saturating_sub(MOST);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!("{}{more}", first.join(", "))
}

/// Whether the tool `write` could do it without more than a yes for changes.
fn may_change(path: &Path, name: &str, project: &Place) -> Result<(), String> {
    let why = |ToolError(why)| why;
    let (dir, file) = (path.parent(), path.file_name());
    let dir = dir.and_then(Path::to_str).ok_or("its name is no UTF-8")?;
    let dir = files::target(dir, project).map_err(why)?;
    let real = dir.join(file.unwrap_or_default());
    if real != path {
        return Err("a link is on the way to it".into());
    }
    match need_to_write(name, &real, project).map_err(why)? {
        Need::WriteOutside(why) => Err(why),
        _ => Ok(()),
    }
}

/// Change one file of the project, if it is still as it was. Returns the permissions that it
/// had.
fn put((root, sub): (&Path, &Path), change: &Change) -> Result<Option<Permissions>, String> {
    let path = root.join(&change.path);
    let failed = |err: io::Error| format!("cannot change {}: {err}", path.display());
    // In this order: `files::put` sees by it whether somebody writes from here on.
    let before = fs::symlink_metadata(&path).ok();
    if entry(&path).map_err(failed)? != change.before {
        return Err(format!("{} has just changed", path.display()));
    }
    let mode = before.as_ref().map(fs::Metadata::permissions);
    let Some(Entry::File { bytes, runs }) = &change.after else {
        fs::remove_file(&path).map_err(failed)?;
        // git has no empty directories either. But the session works in one.
        let is_free = |dir: &&Path| !root.join(sub).starts_with(dir);
        for dir in path.ancestors().skip(1).take_while(is_free) {
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
        return Ok(mode);
    };
    files::put(&path, bytes, before.as_ref()).map_err(|ToolError(why)| why)?;
    set_runs(&path, *runs).map_err(failed)?;
    Ok(mode)
}

/// A directory in this one. Without anything to add no slash is added either.
fn inside(dir: &Path, sub: &Path) -> PathBuf {
    match sub.as_os_str().is_empty() {
        true => dir.into(),
        false => dir.join(sub),
    }
}

/// Another directory in place of this one, but not in names that only begin like it.
fn moved(text: &str, from: &Path, to: &Path) -> String {
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(&*from) {
        let (before, found) = rest.split_at(at);
        let after = &found[from.len()..];
        let goes_on = |c: char| c.is_alphanumeric() || "-_".contains(c);
        let is_longer = after.starts_with(goes_on)
            || (after.starts_with('.') && after[1..].starts_with(goes_on))
            || before.ends_with(|c: char| goes_on(c) || c == '.');
        out.push_str(before);
        out.push_str(if is_longer { &from } else { &to });
        rest = after;
    }
    out + rest
}

/// Take away a directory with everything, also if a program made parts of it read-only.
fn remove_all(dir: &Path) -> io::Result<()> {
    if fs::remove_dir_all(dir).is_ok() || !dir.exists() {
        return Ok(());
    }
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(&dir)?.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push(entry.path());
            }
        }
    }
    fs::remove_dir_all(dir)
}

impl Drop for Copy {
    fn drop(&mut self) {
        // After a bug nobody has saved it: the next start does.
        if thread::panicking() {
            return;
        }
        if self.is_kept {
            // The next start leaves it alone.
            let _ = fs::remove_file(self.dir.join(LOCK));
            return;
        }
        // From here on nothing is worth to be saved, and yach may not have the time for all.
        let was_complete = fs::remove_file(self.dir.join(ABOUT)).is_ok();
        // Only what git made for this one. `git worktree prune` would also take those of
        // the user whose disk is not there now.
        let admin = match &self.base {
            Base::Git { admin, .. } => Some(admin.clone()),
            Base::Plain => fs::read_to_string(self.to.join(".git"))
                .ok()
                .and_then(|link| Some(PathBuf::from(link.trim().strip_prefix("gitdir: ")?)))
                // The copy was not complete, so nobody has worked in it.
                .filter(|_| !was_complete),
        };
        if let Some(admin) = admin {
            let is_in = admin.parent().is_some_and(|dir| dir.ends_with("worktrees"));
            let link = fs::read_to_string(admin.join("gitdir")).unwrap_or_default();
            if is_in && Path::new(link.trim()) == self.to.join(".git") {
                let _ = remove_all(&admin);
            }
        }
        let _ = remove_all(&self.dir);
    }
}

/// Copies whose yach is gone: save what is in them and take them away. What the user should
/// know.
pub fn clean_up(copies: &Path, outputs: Option<&Path>) -> Vec<String> {
    let mut news = Vec::new();
    for entry in fs::read_dir(copies).into_iter().flatten().flatten() {
        let Ok(dir) = entry.path().canonicalize() else {
            continue;
        };
        // Without a lock it is kept, or somebody is about to make it.
        let is_kept = !dir.join(LOCK).exists();
        let time = entry.metadata().and_then(|data| data.modified());
        let is_old = time.is_ok_and(|time| time < SystemTime::now() - KEEP_WORK);
        if is_kept && !is_old {
            continue;
        }
        let Ok(lock) = File::open(if is_kept { dir.clone() } else { dir.join(LOCK) }) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        let about = fs::read_to_string(dir.join(ABOUT)).unwrap_or_default();
        let about: Value = serde_json::from_str(&about).unwrap_or_default();
        let field = |name: &str| about.get(name).and_then(Value::as_str).unwrap_or_default();
        let is_git = !field("commit").is_empty();
        let mut copy = Copy {
            from: field("from").into(),
            to: dir.join("tree"),
            sub: field("sub").into(),
            base: match is_git {
                true => Base::Git {
                    admin: field("admin").into(),
                    commit: field("commit").into(),
                },
                false => Base::Plain,
            },
            known: OnceCell::new(),
            fetched: RefCell::default(),
            hidden: OnceCell::new(),
            newer: BTreeMap::new(),
            _lock: lock,
            is_kept: false,
            dir,
        };
        if !about.is_null()
            && !is_kept
            && let Some(text) = copy.save_all(outputs, None, true)
        {
            news.push(format!(
                "a helper was at work in {} when yach ended. Its changes are not in there, or not all. {text}",
                copy.from.display()
            ));
        }
    }
    news
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::Project;

    fn sh(dir: &Path, command: &str) -> String {
        let mut sh = std::process::Command::new("sh");
        let sh = sh.args(["-c", command]).current_dir(dir);
        let out = sh
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "a")
            .env("GIT_AUTHOR_EMAIL", "a@b")
            .env("GIT_COMMITTER_NAME", "a")
            .env("GIT_COMMITTER_EMAIL", "a@b")
            .output()
            .unwrap();
        assert!(out.status.success(), "{command}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// With files `a` to `d` of ten lines, and one that git ignores.
    fn project(has_git: bool) -> Project {
        let p = Project::new();
        let dir = &p.place.cwd;
        let ten: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        for name in ["a", "b", "c", "sub/d"] {
            fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
            fs::write(dir.join(name), &ten).unwrap();
        }
        fs::write(dir.join(".gitignore"), "ignored\n").unwrap();
        if has_git {
            sh(dir, "git init -q && git add . && git commit -qm one");
        }
        fs::write(dir.join("ignored"), "x").unwrap();
        p
    }

    fn make(p: &Project) -> Copy {
        Copy::make(&p.base.join("copies"), &p.place.cwd).unwrap()
    }

    fn replace(file: &Path, from: &str, to: &str) {
        let text = fs::read_to_string(file).unwrap();
        assert!(text.contains(from), "{text}");
        fs::write(file, text.replace(from, to)).unwrap();
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// Nothing is left of the copies, also not in the repository.
    fn is_clean(p: &Project) {
        let left = fs::read_dir(p.base.join("copies")).unwrap().count();
        assert_eq!(left, 0);
        if p.place.cwd.join(".git").exists() {
            let trees = sh(&p.place.cwd, "git worktree list");
            assert_eq!(trees.lines().count(), 1, "{trees}");
        }
    }

    /// It starts with what is not committed, its changes come back next to those of others,
    /// and the user's index, branch and stash stay as they are.
    #[test]
    fn there_and_back() {
        for has_git in [true, false] {
            let p = project(has_git);
            let dir = &p.place.cwd;
            replace(&dir.join("a"), "line 1\n", "changed before\n");
            fs::write(dir.join("new"), "not known to git\n").unwrap();
            let state = "git add a; git status --porcelain; git log --branches --tags --format=%H; git stash list; git branch; \
                         git write-tree";
            let before = has_git.then(|| sh(dir, state));
            let copy = make(&p);
            assert_eq!(before, has_git.then(|| sh(dir, state)));
            let to = copy.cwd();
            assert!(read(to.join("a")).starts_with("changed before\n"));
            assert_eq!(read(to.join("new")), "not known to git\n");
            assert_eq!(to.join("ignored").exists(), !has_git);
            assert!(copy.merge(&p.place).unwrap().changes.is_empty());

            replace(&to.join("a"), "line 9\n", "line nine\n");
            fs::remove_file(to.join("sub/d")).unwrap();
            fs::create_dir(to.join("more")).unwrap();
            fs::write(to.join("more/e"), "e").unwrap();
            set_runs(&to.join("b"), true).unwrap();
            // Meanwhile, in the project.
            replace(&dir.join("a"), "line 2\n", "line two\n");
            replace(&dir.join("c"), "line 2\n", "line two\n");
            let merge = copy.merge(&p.place).unwrap();
            assert!(!merge.has_conflicts() && merge.left_out.is_empty());
            let names: Vec<_> = merge.changes.iter().map(|c| copy.name(&c.path)).collect();
            assert_eq!(names, ["a", "b", "more/e", "sub/d"]);
            copy.apply(&merge).unwrap();
            let a = read(dir.join("a"));
            assert!(a.contains("changed before\nline two\n") && a.contains("line nine\n"));
            assert!(read(dir.join("c")).contains("line two"));
            assert_eq!(read(dir.join("more/e")), "e");
            assert!(!dir.join("sub").exists());
            let mode = fs::metadata(dir.join("b")).unwrap().permissions().mode();
            assert_eq!(mode & 0o100, 0o100);
            drop(copy);
            is_clean(&p);
        }
    }

    /// Both changed the same line: nothing comes into the project until it is solved.
    #[test]
    fn conflicts() {
        for has_git in [true, false] {
            let p = project(has_git);
            let dir = &p.place.cwd;
            let mut copy = make(&p);
            let to = copy.cwd();
            replace(&to.join("a"), "line 5\n", "mine\n");
            fs::write(to.join("mine"), "x").unwrap();
            fs::write(to.join(":m [a]*"), "x").unwrap();
            replace(&dir.join("a"), "line 5\n", "theirs\n");
            replace(&dir.join("b"), "line 1\n", "other\n");
            let merge = copy.merge(&p.place).unwrap();
            assert!(merge.has_conflicts());
            let list = copy.renew(&merge).unwrap();
            assert!(
                list.starts_with("- a: it has both now") && list.lines().count() == 1,
                "{list}"
            );
            let marked = read(to.join("a"));
            assert!(marked.contains("<<<<<<< yours\nmine\n"), "{marked}");
            assert!(marked.contains("theirs\n>>>>>>> project\n"), "{marked}");
            assert!(read(copy.theirs().join("a")).contains("theirs"));
            // The rest is as in the project now.
            assert!(read(to.join("b")).starts_with("other\n"));
            // As long as there are marks it is not solved.
            assert!(copy.merge(&p.place).unwrap().has_conflicts());
            fs::write(to.join("a"), "both\n").unwrap();
            let merge = copy.merge(&p.place).unwrap();
            assert!(!merge.has_conflicts());
            let names: Vec<_> = merge.changes.iter().map(|c| copy.name(&c.path)).collect();
            assert_eq!(names, [":m [a]*", "a", "mine"]);
            copy.apply(&merge).unwrap();
            assert_eq!(read(dir.join("a")), "both\n");
            drop(copy);
            is_clean(&p);
        }
    }

    /// One deleted what the other one changed, and both made a file of the same name.
    #[test]
    fn conflicts_of_whole_files() {
        let p = project(true);
        let dir = &p.place.cwd;
        let mut copy = make(&p);
        let to = copy.cwd();
        fs::remove_file(to.join("a")).unwrap();
        replace(&dir.join("a"), "line 5\n", "theirs\n");
        replace(&to.join("b"), "line 5\n", "mine\n");
        fs::remove_file(dir.join("b")).unwrap();
        fs::write(to.join("new"), "mine\0").unwrap();
        fs::write(dir.join("new"), "theirs\0").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        assert_eq!((merge.conflicts.len(), merge.changes.len()), (3, 0));
        let list = copy.renew(&merge).unwrap();
        assert!(
            list.contains("- b: it is not in the project any more"),
            "{list}"
        );
        assert!(list.contains("- new: The one of the project is "), "{list}");
        // What it leaves as it is counts now.
        let merge = copy.merge(&p.place).unwrap();
        assert!(!merge.has_conflicts());
        copy.apply(&merge).unwrap();
        assert!(!dir.join("a").exists());
        assert!(read(dir.join("b")).contains("mine"));
        assert_eq!(read(dir.join("new")), "mine\0");
    }

    /// Somebody writes between the look and the change: nothing of it happens.
    #[test]
    fn all_or_nothing() {
        let p = project(true);
        let copy = make(&p);
        fs::write(copy.cwd().join("a"), "mine").unwrap();
        fs::write(copy.cwd().join("b"), "mine").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        fs::write(p.place.cwd.join("b"), "theirs").unwrap();
        assert!(
            copy.apply(&merge)
                .unwrap_err()
                .contains("b has just changed")
        );
        assert!(read(p.place.cwd.join("a")).starts_with("line 1"));
        assert_eq!(read(p.place.cwd.join("b")), "theirs");
    }

    /// What runs later or leads somewhere else does not come back by itself. It is not lost.
    #[test]
    fn what_stays_out() {
        let p = project(true);
        let outputs = p.base.join("outputs");
        let mut copy = make(&p);
        let to = copy.cwd();
        fs::create_dir(to.join(".agents")).unwrap();
        fs::write(to.join(".agents/x"), "x").unwrap();
        fs::write(to.join(".env"), "x").unwrap();
        symlink("/etc", to.join("link")).unwrap();
        fs::write(to.join("ok"), "x").unwrap();
        sh(
            &to,
            "mkdir own && cd own && git init -q && echo x > f && git add f && git commit -qm x",
        );
        let merge = copy.merge(&p.place).unwrap();
        let mut out: Vec<_> = merge
            .left_out
            .iter()
            .map(|(path, _)| copy.name(path))
            .collect();
        out.sort();
        assert_eq!(out, [".agents/x", ".env", "link", "own"]);
        assert_eq!(merge.changes.len(), 1);
        // The second time git knows the repository in there.
        assert_eq!(copy.merge(&p.place).unwrap().left_out.len(), 4);
        copy.apply(&merge).unwrap();
        let paths: Vec<_> = merge.left_out.into_iter().map(|(path, _)| path).collect();
        let text = copy.save(Some(&outputs), Some(&paths)).unwrap();
        drop(copy);
        is_clean(&p);
        let saved = fs::read_dir(&outputs)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(text.contains(saved.to_str().unwrap()), "{text}");
        assert_eq!(read(saved.join(".agents/x")), "x");
        assert_eq!(read(saved.join("own/f")), "x\n");
        assert!(saved.join("own/.git").is_dir() && saved.join("link").is_symlink());
        assert!(!saved.join("ok").exists());
    }

    /// A link in the project that came later leads nowhere.
    #[test]
    fn a_link_on_the_way() {
        let p = project(true);
        let copy = make(&p);
        fs::write(copy.cwd().join("sub/d"), "mine").unwrap();
        let other = p.base.join("other");
        fs::rename(p.place.cwd.join("sub"), &other).unwrap();
        symlink(&other, p.place.cwd.join("sub")).unwrap();
        let merge = copy.merge(&p.place).unwrap();
        assert!(merge.changes.is_empty() && merge.left_out.len() == 1);
    }

    /// After a crash the next start saves the work and takes the copy away. Not one at work.
    #[test]
    fn after_a_crash() {
        for has_git in [true, false] {
            let p = project(has_git);
            let (copies, outputs) = (p.base.join("copies"), p.base.join("outputs"));
            let copy = make(&p);
            fs::write(copy.cwd().join("a"), "work").unwrap();
            assert!(clean_up(&copies, Some(&outputs)).is_empty());
            assert!(copy.cwd().join("a").exists());
            // Its directory stays, and nobody holds the lock.
            let dir = copy.dir.clone();
            let _ = thread::spawn(move || {
                let _copy = copy;
                std::panic::resume_unwind(Box::new(()));
            })
            .join();
            assert!(dir.exists());
            // A program that another test starts can have the lock for a moment.
            let mut news = Vec::new();
            for _ in 0..200 {
                news = clean_up(&copies, Some(&outputs));
                if !news.is_empty() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(news.len(), 1, "{news:?}");
            assert!(news[0].contains(p.place.cwd.to_str().unwrap()), "{news:?}");
            is_clean(&p);
            let saved = fs::read_dir(&outputs)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(read(saved.join("a")), "work");
            assert!(read(p.place.cwd.join("a")).starts_with("line 1"));
        }
    }

    /// Without a place to save it, it is not taken away.
    #[test]
    fn nothing_is_lost() {
        let p = project(true);
        let mut copy = make(&p);
        let to = copy.cwd();
        fs::write(to.join("a"), "work").unwrap();
        let text = copy.save(None, None).unwrap();
        assert!(text.contains(to.to_str().unwrap()), "{text}");
        drop(copy);
        assert_eq!(read(to.join("a")), "work");
        // The next start does not touch it either.
        assert!(clean_up(&p.base.join("copies"), None).is_empty());
        assert_eq!(read(to.join("a")), "work");
    }

    /// A directory below the root, a repository without a commit, one that is a worktree
    /// itself, and a directory that git ignores.
    #[test]
    fn other_places() {
        let p = project(true);
        let root = p.place.cwd.clone();
        let copy = Copy::make(&p.base.join("copies"), &root.join("sub")).unwrap();
        assert_eq!(copy.cwd(), copy.to.join("sub"));
        let mut place = p.place.apart();
        place.cwd = root.join("sub");
        fs::write(copy.cwd().join("d"), "mine").unwrap();
        fs::write(copy.to.join("a"), "mine").unwrap();
        let merge = copy.merge(&place).unwrap();
        assert_eq!(copy.name(&merge.changes[0].path), "d");
        assert_eq!((merge.changes.len(), merge.left_out.len()), (1, 1));
        drop(copy);

        sh(&root, "git worktree add -q ../tree");
        let tree = p.base.join("tree");
        let copy = Copy::make(&p.base.join("copies"), &tree).unwrap();
        fs::write(copy.cwd().join("a"), "mine").unwrap();
        place.cwd = tree.clone();
        copy.apply(&copy.merge(&place).unwrap()).unwrap();
        assert_eq!(read(tree.join("a")), "mine");
        drop(copy);
        assert_eq!(sh(&root, "git worktree list").lines().count(), 2);

        let new = p.base.join("empty");
        sh(
            &p.base,
            "git init -q empty && echo x > empty/f && mkdir empty/out && echo out > empty/.gitignore",
        );
        fs::write(new.join("out/g"), "x").unwrap();
        let copy = Copy::make(&p.base.join("copies"), &new).unwrap();
        assert_eq!(read(copy.cwd().join("f")), "x\n");
        let copy = Copy::make(&p.base.join("copies"), &new.join("out")).unwrap();
        assert_eq!(read(copy.cwd().join("g")), "x");
        assert!(matches!(copy.base, Base::Plain));
    }

    /// No hook, and no program that a repository in the copy names, runs for us.
    #[test]
    fn runs_nothing() {
        let p = project(true);
        let dir = &p.place.cwd;
        let ran = p.base.join("ran");
        let hook = format!("#!/bin/sh\ntouch {}\n", ran.display());
        fs::write(dir.join(".git/hooks/post-checkout"), &hook).unwrap();
        fs::write(p.base.join("hook"), &hook).unwrap();
        sh(
            dir,
            "chmod +x .git/hooks/post-checkout ../hook; git config core.fsmonitor ../hook",
        );
        let copy = make(&p);
        let to = copy.cwd();
        let set = format!(
            "git init -q own && cd own && echo x > f && git add f && git commit -qm x && \
             echo '* filter=x' > .gitattributes && git config filter.x.clean 'touch {}'",
            ran.display()
        );
        sh(&to, &set);
        for text in ["more", "again"] {
            fs::write(to.join("own/f"), text).unwrap();
            copy.merge(&p.place).unwrap();
        }
        assert!(!ran.exists());
    }

    /// The helper made a link of a directory: nothing is written or read behind it, and the
    /// project does not lose what was in there.
    #[test]
    fn a_link_in_the_copy() {
        for has_git in [true, false] {
            let p = project(has_git);
            let dir = &p.place.cwd;
            let mut copy = make(&p);
            let to = copy.cwd();
            let other = p.base.join("other");
            fs::create_dir(&other).unwrap();
            fs::write(other.join("d"), "secret").unwrap();
            fs::remove_dir_all(to.join("sub")).unwrap();
            symlink(&other, to.join("sub")).unwrap();
            replace(&to.join("a"), "line 5\n", "mine\n");
            replace(&dir.join("a"), "line 5\n", "theirs\n");
            fs::write(dir.join("sub/new"), "theirs").unwrap();
            let merge = copy.merge(&p.place).unwrap();
            assert!(merge.has_conflicts() && merge.changes.is_empty());
            let out: Vec<_> = merge.left_out.iter().map(|(p, _)| copy.name(p)).collect();
            assert_eq!(out, ["sub", "sub/d"]);
            copy.renew(&merge).unwrap();
            assert!(!other.join("new").exists());
            assert_eq!(read(other.join("d")), "secret");
        }
    }

    /// A file in place of a directory does not come in, so the directory stays.
    #[test]
    fn a_file_for_a_directory() {
        let p = project(true);
        let copy = make(&p);
        fs::remove_dir_all(copy.cwd().join("sub")).unwrap();
        fs::write(copy.cwd().join("sub"), "x").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        assert!(merge.changes.is_empty() && merge.left_out.len() == 2);
    }

    /// A repository without a commit, here and there, is in nobody's way. And files in the
    /// place of a submodule are not lost without a word.
    #[test]
    fn repositories_in_it() {
        let p = project(true);
        let dir = &p.place.cwd;
        sh(
            dir,
            "git init -q ../module && cd ../module && echo x > f && git add f && \
             git commit -qm x && cd - && \
             git -c protocol.file.allow=always submodule --quiet add ../module module && \
             git commit -qm module && git init -q 'empty [a]*' && echo x > 'empty [a]*/f'",
        );
        let mut copy = make(&p);
        let to = copy.cwd();
        assert!(copy.merge(&p.place).unwrap().left_out.is_empty());
        sh(
            &to,
            "git init -q own && echo x > own/f && echo x > module/new",
        );
        fs::write(to.join("a"), "mine").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        assert_eq!(merge.changes.len(), 1);
        let mut out: Vec<_> = merge.left_out.iter().map(|(p, _)| copy.name(p)).collect();
        out.sort();
        assert_eq!(out, ["module", "own"]);
        let outputs = p.base.join("outputs");
        copy.save(Some(&outputs), None).unwrap();
        let saved = fs::read_dir(&outputs).unwrap().next().unwrap().unwrap();
        assert_eq!(read(saved.path().join("module/new")), "x\n");
        assert_eq!(read(saved.path().join("own/f")), "x\n");
    }

    /// What the user writes while many files come in is not lost, and all goes back.
    #[test]
    fn somebody_writes_during_the_merge() {
        let p = project(false);
        let dir = p.place.cwd.clone();
        let name = |n: u32| format!("m/{n:03}");
        fs::create_dir(dir.join("m")).unwrap();
        for deletes in [false, true] {
            for n in 0..300 {
                fs::write(dir.join(name(n)), "old").unwrap();
            }
            fs::set_permissions(dir.join(name(1)), Permissions::from_mode(0o600)).unwrap();
            let copy = make(&p);
            for n in 0..300 {
                fs::write(copy.cwd().join(name(n)), "helper").unwrap();
            }
            fs::remove_file(copy.cwd().join(name(1))).unwrap();
            if deletes {
                fs::remove_file(copy.cwd().join(name(299))).unwrap();
            }
            let merge = copy.merge(&p.place).unwrap();
            let user = thread::spawn({
                let (first, last) = (dir.join(name(0)), dir.join(name(299)));
                move || {
                    while fs::read(&first).unwrap() != b"helper" {
                        thread::yield_now();
                    }
                    fs::write(last, "the user").unwrap();
                }
            });
            let why = copy.apply(&merge).unwrap_err();
            user.join().unwrap();
            assert!(why.ends_with("has just changed"), "{why}");
            assert_eq!(read(dir.join(name(299))), "the user");
            assert!((0..299).all(|n| read(dir.join(name(n))) == "old"));
            let mode = fs::metadata(dir.join(name(1))).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
    }

    /// git says nothing about them, so we have to.
    #[test]
    fn new_files_that_git_ignores() {
        let p = project(true);
        fs::write(p.place.cwd.join(".gitignore"), "ignored\nout\ntarget\n").unwrap();
        let outputs = p.base.join("outputs");
        let mut copy = make(&p);
        let to = copy.cwd();
        fs::write(to.join("ignored"), "work").unwrap();
        fs::create_dir(to.join("out")).unwrap();
        fs::write(to.join("out/report"), "text").unwrap();
        fs::create_dir(to.join("target")).unwrap();
        fs::write(to.join("target/x"), vec![0; 2 * 1024 * 1024]).unwrap();
        let said = copy.save(Some(&outputs), Some(&[])).unwrap();
        assert!(said.contains("did not come in: ignored, out."), "{said}");
        assert!(said.contains("too large to keep: target."), "{said}");
        let saved = fs::read_dir(&outputs).unwrap().next().unwrap().unwrap();
        assert_eq!(read(saved.path().join("ignored")), "work");
        assert_eq!(read(saved.path().join("out/report")), "text");
        // What a build has made is no news after a crash.
        let mut copy = make(&p);
        fs::create_dir(copy.cwd().join("target")).unwrap();
        fs::write(copy.cwd().join("target/x"), vec![0; 2 * 1024 * 1024]).unwrap();
        assert_eq!(copy.save_all(Some(&outputs), None, true), None);
        assert!(copy.save(Some(&outputs), None).unwrap().contains("target"));
    }

    /// Nothing is moved twice, and what git knew is not new.
    #[test]
    fn ignored_and_changed() {
        let p = project(true);
        fs::write(p.place.cwd.join("sub/e"), "e").unwrap();
        sh(&p.place.cwd, "git add sub/e");
        let mut copy = make(&p);
        sh(
            &copy.cwd(),
            "rm a && mkdir a && echo x > a/x && echo x > a/ignored && \
             echo sub >> .gitignore && git rm -rq --cached sub && echo mine > sub/d && \
             echo new > sub/new",
        );
        let outputs = p.base.join("outputs");
        let said = copy.save(Some(&outputs), None).unwrap();
        assert!(said.contains("did not come in: sub/new."), "{said}");
        assert!(!said.contains("can be saved") && !said.contains("sub/e"));
        let saved = fs::read_dir(&outputs).unwrap().next().unwrap().unwrap();
        for (name, text) in [("a/ignored", "x\n"), ("a/x", "x\n"), ("sub/d", "mine\n")] {
            assert_eq!(read(saved.path().join(name)), text);
        }
        assert_eq!(read(saved.path().join("sub/new")), "new\n");
    }

    /// With this git writes a worktree in another way, and changes the user's configuration.
    #[test]
    fn a_worktree_with_relative_paths() {
        let p = project(true);
        sh(&p.place.cwd, "git config worktree.useRelativePaths true");
        let before = read(p.place.cwd.join(".git/config"));
        let copy = make(&p);
        assert!(copy.merge(&p.place).unwrap().changes.is_empty());
        drop(copy);
        is_clean(&p);
        assert_eq!(read(p.place.cwd.join(".git/config")), before);
    }

    /// The second try starts from the change that both have.
    #[test]
    fn the_same_change_on_both_sides() {
        for has_git in [true, false] {
            let p = project(has_git);
            let dir = &p.place.cwd;
            let mut copy = make(&p);
            let to = copy.cwd();
            for dir in [dir, &to] {
                replace(&dir.join("b"), "line 5\n", "both\n");
            }
            replace(&to.join("a"), "line 5\n", "mine\n");
            replace(&dir.join("a"), "line 5\n", "theirs\n");
            let merge = copy.merge(&p.place).unwrap();
            assert!(merge.has_conflicts());
            copy.renew(&merge).unwrap();
            fs::write(to.join("a"), "solved").unwrap();
            replace(&to.join("b"), "both\n", "both and more\n");
            let merge = copy.merge(&p.place).unwrap();
            assert!(!merge.has_conflicts() && merge.changes.len() == 2);
        }
    }

    /// git keeps other ends of lines than the project has: that is no change of the user.
    #[test]
    fn ends_of_lines_of_windows() {
        let p = project(true);
        let dir = &p.place.cwd;
        fs::write(dir.join(".gitattributes"), "* text=auto\n").unwrap();
        fs::write(dir.join("w"), "1\r\n2\r\n3\r\n").unwrap();
        let copy = make(&p);
        replace(&copy.cwd().join("w"), "2", "two");
        let merge = copy.merge(&p.place).unwrap();
        assert!(!merge.has_conflicts());
        copy.apply(&merge).unwrap();
        assert_eq!(read(dir.join("w")), "1\r\ntwo\r\n3\r\n");

        // Both change it in the same way, and the helper goes on with it after a conflict.
        let mut copy = make(&p);
        let to = copy.cwd();
        fs::write(to.join("w"), "1\n2\n").unwrap();
        fs::write(dir.join("w"), "1\r\n2\r\n").unwrap();
        fs::write(to.join("a"), "mine").unwrap();
        fs::write(dir.join("a"), "theirs").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        copy.renew(&merge).unwrap();
        fs::write(to.join("a"), "solved").unwrap();
        replace(&to.join("w"), "2", "more");
        let merge = copy.merge(&p.place).unwrap();
        assert!(!merge.has_conflicts());
        copy.apply(&merge).unwrap();
        assert_eq!(read(dir.join("w")), "1\r\nmore\r\n");
    }

    /// macOS has no such names.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_no_utf8() {
        let p = project(true);
        let outputs = p.base.join("outputs");
        let mut copy = make(&p);
        let name = OsStr::from_bytes(b"x\xff");
        fs::write(copy.cwd().join(name), "work").unwrap();
        fs::write(copy.cwd().join("a"), "mine").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        assert_eq!((merge.changes.len(), merge.left_out.len()), (1, 1));
        copy.save(Some(&outputs), None).unwrap();
        let saved = fs::read_dir(&outputs).unwrap().next().unwrap().unwrap();
        assert_eq!(read(saved.path().join(name)), "work");
    }

    #[test]
    fn paths_in_texts() {
        let to = |text| moved(text, Path::new("/a/b"), Path::new("/x"));
        assert_eq!(to("in /a/b/c, /a/b. And /a/b"), "in /x/c, /x. And /x");
        assert_eq!(
            to("/a/bc /a/b-c /a/b.rs /z/a/b"),
            "/a/bc /a/b-c /a/b.rs /z/a/b"
        );
    }

    /// yach can end while a large copy is taken away. Its work is safe by then, so that is no news.
    #[test]
    fn half_taken_away() {
        for has_git in [true, false] {
            let p = project(has_git);
            let copy = make(&p);
            let dir = copy.dir.clone();
            // What `drop` does first, and then the time is over.
            fs::remove_file(dir.join(ABOUT)).unwrap();
            fs::remove_file(copy.to.join("a")).unwrap();
            std::mem::forget(copy);
            // Nobody holds the new one.
            fs::remove_file(dir.join(LOCK)).unwrap();
            File::create(dir.join(LOCK)).unwrap();
            let news = clean_up(&p.base.join("copies"), Some(&p.base.join("outputs")));
            assert_eq!(news, Vec::<String>::new());
            is_clean(&p);
        }
    }

    /// When the first thing is gone, the next start already knows that the work is safe.
    #[test]
    fn taken_away_in_the_right_order() {
        let p = project(true);
        let copy = make(&p);
        let Base::Git { admin, .. } = &copy.base else {
            panic!("no git");
        };
        let (admin, about) = (admin.clone(), copy.dir.join(ABOUT));
        assert!(admin.exists() && about.exists());
        // Enough that there is time to look.
        sh(
            &copy.to,
            "mkdir m; for i in $(seq 1 3000); do : > m/$i; done",
        );
        let ends = thread::spawn(move || drop(copy));
        while admin.exists() {
            thread::yield_now();
        }
        assert!(!about.exists());
        ends.join().unwrap();
        is_clean(&p);
    }

    /// Only a part of the files is on the user's disk.
    #[test]
    fn a_sparse_checkout() {
        let p = project(true);
        let dir = &p.place.cwd;
        sh(
            dir,
            "mkdir out && echo x > out/f && git add out && git commit -qm x && \
             git sparse-checkout set sub && mkdir out && echo mine > out/user",
        );
        let copy = make(&p);
        fs::write(copy.cwd().join("sub/d"), "mine").unwrap();
        fs::create_dir_all(copy.cwd().join("out")).unwrap();
        fs::write(copy.cwd().join("out/new"), "mine").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        let paths: Vec<_> = merge.changes.iter().map(|one| one.path.clone()).collect();
        assert_eq!(paths, [Path::new("out/new"), Path::new("sub/d")]);
        copy.apply(&merge).unwrap();
        assert_eq!(read(dir.join("out/user")), "mine\n");
        drop(copy);
        is_clean(&p);
    }

    /// The helper writes a file that the project has and the user's disk has not.
    #[test]
    fn a_file_that_is_not_on_the_disk() {
        let p = project(true);
        let dir = &p.place.cwd;
        sh(
            dir,
            "mkdir out && echo x > out/f && echo x > out/g && git add out && git commit -qm x && \
             git sparse-checkout set sub",
        );
        let mut copy = make(&p);
        assert!(!copy.cwd().join("out").exists());
        sh(
            &copy.cwd(),
            "mkdir out && echo mine > out/f && echo mine > a",
        );
        // The same after the copy has got the news of the project.
        for _ in 0..2 {
            let merge = copy.merge(&p.place).unwrap();
            let paths: Vec<_> = merge.changes.iter().map(|one| one.path.clone()).collect();
            assert_eq!(paths, [Path::new("a"), Path::new("out/f")], "{merge:?}");
            assert!(!merge.has_conflicts() && merge.left_out.is_empty());
            copy.renew(&merge).unwrap();
        }
        copy.apply(&copy.merge(&p.place).unwrap()).unwrap();
        assert_eq!(read(dir.join("out/f")), "mine\n");
        assert!(!dir.join("out/g").exists());
    }

    /// git can have a reason not to work in a repository, here a broken configuration. Then what
    /// it ignores must not come in as if there was no git.
    #[test]
    fn a_git_that_does_not_want_to() {
        let p = project(true);
        fs::write(p.place.cwd.join(".git/config"), "[core\n").unwrap();
        let why = Copy::make(&p.base.join("copies"), &p.place.cwd).unwrap_err();
        assert!(
            why.contains("git does not work") && why.contains("config"),
            "{why}"
        );
        assert_eq!(fs::read_dir(p.base.join("copies")).unwrap().count(), 0);
    }

    /// Whenever the time is over, new files are kept, also those that git ignores.
    #[test]
    fn stopped_while_it_is_saved() {
        let p = project(true);
        let outputs = p.base.join("outputs");
        let mut kept = 0;
        for ms in (0..200).step_by(8) {
            let mut copy = make(&p);
            fs::write(copy.cwd().join("a"), "mine").unwrap();
            fs::write(copy.cwd().join("ignored"), "work").unwrap();
            let end = Instant::now() + Duration::from_millis(ms);
            let text = within(Until::Time(end), || copy.save(Some(&outputs), None));
            let text = text.unwrap();
            assert!(copy.is_kept || text.contains("ignored"), "{ms}: {text}");
            kept += usize::from(copy.is_kept);
            copy.is_kept = false;
        }
        assert!(kept > 0);
    }

    /// Without git the whole project would be copied, and that cannot be stopped.
    #[test]
    fn stopped_before_it_starts() {
        let p = project(true);
        let cancel = Cancel::default();
        cancel.cancel();
        let copies = p.base.join("copies");
        let made = until_cancelled(&cancel, || Copy::make(&copies, &p.place.cwd));
        assert!(made.unwrap_err().contains("stopped"));
        assert_eq!(fs::read_dir(copies).unwrap().count(), 0);
    }

    /// The session is beside worktrees, and git has no files there.
    #[test]
    fn only_worktrees() {
        let p = project(false);
        let dir = &p.place.cwd;
        sh(dir, "git init -q --bare .git");
        let copy = make(&p);
        assert!(matches!(copy.base, Base::Plain) && copy.cwd().join("a").exists());
    }

    /// A name can be anything but a zero.
    #[test]
    fn strange_names() {
        let p = project(true);
        let dir = &p.place.cwd;
        let all =
            "for f in '-a' '-d/x' ':(x)/y' ':!z' 'n\nl' '*' 'q\"' ' s ' 'a[b]' '\\b'; do echo";
        sh(
            dir,
            &format!(
                "mkdir -- -d ':(x)' && {all} 1 > \"./$f\"; done; git add . && git commit -qm x"
            ),
        );
        let copy = make(&p);
        sh(&copy.cwd(), &format!("{all} 2 > \"./$f\"; done"));
        let merge = copy.merge(&p.place).unwrap();
        assert_eq!(merge.changes.len(), 10, "{merge:?}");
        let old = |one: &Change| matches!(&one.before, Some(Entry::File { bytes, .. }) if bytes == b"1\n");
        assert!(merge.changes.iter().all(old));
        copy.apply(&merge).unwrap();
        assert_eq!(read(dir.join("n\nl")), "2\n");
    }

    /// Where case does not matter this is one file with two names.
    #[test]
    fn another_case() {
        for has_git in [true, false] {
            let p = project(has_git);
            let copy = make(&p);
            sh(&copy.cwd(), "mv a A && echo mine >> A");
            let merge = copy.merge(&p.place).unwrap();
            copy.apply(&merge).unwrap();
            assert!(read(p.place.cwd.join("A")).ends_with("line 10\nmine\n"));
            let is_same = p.place.cwd.join("a").exists();
            assert_eq!(merge.changes.len(), if is_same { 1 } else { 2 });
        }
    }

    /// git wants \r\n in this file, and somebody wrote it without.
    #[test]
    fn ends_of_lines_the_other_way() {
        let p = project(true);
        let dir = &p.place.cwd;
        fs::write(dir.join(".gitattributes"), "*.bat text eol=crlf\n").unwrap();
        fs::write(dir.join("x.bat"), "1\n2\n3\n").unwrap();
        let copy = make(&p);
        assert_eq!(read(copy.cwd().join("x.bat")), "1\r\n2\r\n3\r\n");
        fs::write(copy.cwd().join("x.bat"), "1\r\ntwo\r\n3\r\n").unwrap();
        let merge = copy.merge(&p.place).unwrap();
        assert!(!merge.has_conflicts());
        copy.apply(&merge).unwrap();
        assert_eq!(read(dir.join("x.bat")), "1\ntwo\n3\n");
    }

    #[test]
    fn a_git_that_is_none() {
        let p = project(true);
        let cwd = p.place.cwd.join("sub");
        fs::create_dir(cwd.join(".git")).unwrap();
        let copy = Copy::make(&p.base.join("copies"), &cwd).unwrap();
        assert!(copy.cwd().join("d").exists() && !copy.cwd().join("a").exists());
    }

    /// Nobody may write it, and the rest comes in. The session keeps its directory.
    #[test]
    fn read_only_and_empty() {
        for has_git in [true, false] {
            let mut p = project(has_git);
            let dir = p.place.cwd.clone();
            fs::set_permissions(dir.join("b"), Permissions::from_mode(0o444)).unwrap();
            let copy = make(&p);
            sh(&copy.cwd(), "chmod u+w b; echo x > b; echo x > c");
            let merge = copy.merge(&p.place).unwrap();
            let [(path, why)] = merge.left_out.as_slice() else {
                panic!("{merge:?}");
            };
            assert_eq!(
                (path.as_path(), why.as_str()),
                (Path::new("b"), "it is read-only")
            );
            copy.apply(&merge).unwrap();
            assert_eq!(read(dir.join("c")), "x\n");
            drop(copy);

            p.place.cwd = dir.join("sub");
            let copy = make(&p);
            fs::remove_file(copy.cwd().join("d")).unwrap();
            copy.apply(&copy.merge(&p.place).unwrap()).unwrap();
            assert!(p.place.cwd.is_dir() && !p.place.cwd.join("d").exists());
        }
    }

    /// Two gits for each file took 40 s for so many.
    #[test]
    fn many_files() {
        let p = project(true);
        let dir = &p.place.cwd;
        let all = "for i in $(seq 1 1000); do echo";
        sh(
            dir,
            &format!("mkdir m; {all} $i > m/$i; done; git add .; git commit -qm m"),
        );
        let copy = make(&p);
        sh(&copy.cwd(), &format!("{all} x$i > m/$i; done"));
        let start = std::time::Instant::now();
        let merge = copy.merge(&p.place).unwrap();
        assert_eq!(merge.changes.len(), 1000);
        assert_eq!(
            merge.changes[0].before,
            Some(Entry::File {
                bytes: b"1\n".into(),
                runs: false
            })
        );
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
    }
}
