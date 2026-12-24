//! A copy of the project for a helper that writes, and the way back of its changes.
//!
//! With git it is a worktree that starts from the files as they are, else a plain copy. The
//! user's index, branch and stash are never touched, and nothing is committed: what changed
//! is brought back file by file, all or nothing. git runs outside of the sandbox here, so it
//! is told where its files are: what is in the copy could say something else.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::places;
use super::session;
use super::tools::{Need, Place, ToolError, files, need_to_write};
use crate::process::Process;

/// The most that is copied: without git all of it, with git the files that it does not know,
/// since they stay in its store for some weeks.
const MOST_BYTES: u64 = 500 * 1024 * 1024;
const MOST_FILES: usize = 50_000;

/// Larger texts are not merged line by line.
const MOST_MERGED: usize = 5 * 1024 * 1024;

/// So long work that nobody took is kept.
pub const KEEP_WORK: Duration = Duration::from_secs(30 * 24 * 60 * 60);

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
    /// What the copy has got from the project since it was made.
    newer: BTreeMap<PathBuf, Option<Entry>>,
    /// Held as long as somebody works with it.
    _lock: File,
    is_kept: bool,
}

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

fn run_git(cwd: &Path, at: Where, args: &[&str]) -> io::Result<Ran> {
    let mut command: Vec<String> = [
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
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
    let mut out = Vec::new();
    stdout.read_to_end(&mut out)?;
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
        let what = args.first().unwrap_or(&"");
        return Err(format!("git {what} failed: {why}"));
    }
    Ok(ran.out)
}

fn line(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Names that end with a zero. Those that are no UTF-8 are not there.
fn names(bytes: &[u8]) -> Vec<PathBuf> {
    let names = bytes.split(|b| *b == 0).filter(|name| !name.is_empty());
    names
        .filter_map(|name| std::str::from_utf8(name).ok())
        .map(PathBuf::from)
        .collect()
}

/// Directories that are a repository of their own, as the index has them.
fn repositories(root: &Path, at: Where) -> Result<Vec<PathBuf>, String> {
    let all = git(root, at, &["ls-files", "-z", "--stage"])?;
    let is_link = |line: &&[u8]| line.starts_with(b"160000 ");
    let links = all.split(|b| *b == 0).filter(is_link);
    let path = |line: &[u8]| {
        let line = std::str::from_utf8(line).ok()?;
        Some(PathBuf::from(line.split_once('\t')?.1))
    };
    let links = links.filter_map(path);
    Ok(links
        .filter(|path| root.join(path).join(".git").exists())
        .collect())
}

/// Put all files into the index.
fn add_all(root: &Path, at: Where) -> Result<(), String> {
    // For one that it knows, git would run git in there, with what that one configures.
    let known = repositories(root, at)?;
    for some in known.chunks(100) {
        let mut args = vec!["update-index", "--force-remove", "--"];
        for path in some {
            args.push(text(path)?);
        }
        git(root, at, &args)?;
    }
    git(root, at, &["add", "--all"]).map(drop)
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
    let _ = fs::copy(root.join(line(own)), &index);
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
        let root = places::repository(cwd).filter(|_| version.is_ok_and(|ran| ran.code == 0));
        let is_ignored = |root: &PathBuf| {
            let args = ["check-ignore", "-q", "."];
            root != cwd && run_git(cwd, Where::default(), &args).is_ok_and(|ran| ran.code == 0)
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
        let admin = admin.and_then(|path| path.canonicalize().ok());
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

    fn base_of(&self, path: &Path) -> Result<Option<Entry>, String> {
        if let Some(entry) = self.newer.get(path) {
            return Ok(entry.clone());
        }
        let Base::Git { commit, .. } = &self.base else {
            let path = self.dir.join("base").join(path);
            return entry(&path).map_err(|err| err.to_string());
        };
        let name = text(path)?;
        let literal = format!(":(literal){name}");
        let args = ["ls-tree", "-z", "--full-tree", commit, "--", &literal];
        let found = line(git(&self.to, self.at(), &args)?);
        let Some((about, _)) = found.split_once('\t') else {
            return Ok(None);
        };
        let what = format!("{commit}:{name}");
        Ok(Some(match about.split(' ').next() {
            Some("120000") => {
                let to = git(&self.to, self.at(), &["cat-file", "blob", &what])?;
                Entry::Link(String::from_utf8_lossy(&to).into_owned().into())
            }
            // As it would be on the disk: git may keep it in another form.
            Some(mode @ ("100644" | "100755")) => Entry::File {
                bytes: git(&self.to, self.at(), &["cat-file", "--filters", &what])?,
                runs: mode == "100755",
            },
            _ => Entry::Other,
        }))
    }

    /// What the helper has changed: the path, how it was and how it is.
    fn changed(&self) -> Result<Vec<Change>, String> {
        let mut paths: BTreeSet<PathBuf> = match &self.base {
            Base::Git { commit, .. } => {
                add_all(&self.to, self.at())?;
                self.differ(self.at(), &["--cached", commit])?
            }
            Base::Plain => {
                let both = walk(&self.to).and_then(|new| Ok((new, walk(&self.dir.join("base"))?)));
                let (mut new, old) = both.map_err(|err| err.to_string())?;
                new.extend(old);
                new
            }
        };
        paths.extend(self.newer.keys().cloned());
        let mut changed = Vec::new();
        if let Base::Git { .. } = &self.base {
            // The copy started without any.
            for path in repositories(&self.to, self.at())? {
                paths.remove(&path);
                changed.push(Change {
                    path,
                    before: None,
                    after: Some(Entry::Other),
                });
            }
        }
        for path in paths {
            let after = entry(&self.to.join(&path));
            let after = after.map_err(|err| format!("cannot read {}: {err}", path.display()))?;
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
            before: base,
            after: mine,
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
            let theirs = entry(&self.from.join(&path)).map_err(|err| err.to_string())?;
            if theirs == mine {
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
        for (at, change) in merge.changes.iter().enumerate() {
            if let Err(why) = put(root, &change.path, change.after.as_ref()) {
                let done = merge.changes.iter().take(at);
                for change in done {
                    let _ = put(root, &change.path, change.before.as_ref());
                }
                return Err(why);
            }
        }
        Ok(())
    }

    /// Give the copy what is new in the project, and both sides of each conflict. The text
    /// says what the helper has to do.
    pub fn renew(&mut self, merge: &Merge) -> Result<String, String> {
        let failed = |err: io::Error| format!("cannot renew the copy: {err}");
        let mut ours: BTreeSet<_> = self.changed()?.into_iter().map(|one| one.path).collect();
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
                        fs::write(self.to.join(path), bytes).map_err(failed)?;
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
                all.extend(walk(&self.dir.join("base")).map_err(failed)?);
                all
            }
        };
        others.retain(|path| !ours.contains(path));
        for path in others {
            let theirs = entry(&self.from.join(&path)).map_err(failed)?;
            if theirs != self.base_of(&path)? {
                set(&self.to.join(&path), theirs.as_ref()).map_err(failed)?;
                self.newer.insert(path, theirs);
            }
        }
        Ok(text)
    }

    /// Keep what was changed, or only this of it, when it does not come into the project.
    /// Says where it is, `None` if there is nothing.
    pub fn save(&mut self, outputs: Option<&Path>, only: Option<&[PathBuf]>) -> Option<String> {
        let mut changed = self.changed();
        if let (Ok(changed), Some(only)) = (&mut changed, only) {
            changed.retain(|change| only.contains(&change.path));
        }
        if changed.as_ref().is_ok_and(Vec::is_empty) {
            return None;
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
        if let Err(err) = written {
            return keep(self, &format!(", since they cannot be saved: {err}"));
        }
        let mut texts = Vec::new();
        if !files.is_empty() {
            let (dir, files) = (dir.display(), some(&files));
            texts.push(format!("The files as it left them are in {dir}: {files}."));
        }
        if !gone.is_empty() {
            texts.push(format!("It had deleted {}.", some(&gone)));
        }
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

/// One file of the project.
fn put(root: &Path, path: &Path, after: Option<&Entry>) -> Result<(), String> {
    let path = root.join(path);
    let failed = |err: io::Error| format!("cannot change {}: {err}", path.display());
    let before = fs::symlink_metadata(&path).ok();
    let Some(Entry::File { bytes, runs }) = after else {
        fs::remove_file(&path).map_err(failed)?;
        // git has no empty directories either.
        for dir in path.ancestors().skip(1).take_while(|dir| *dir != root) {
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
        return Ok(());
    };
    files::put(&path, bytes, before.as_ref()).map_err(|ToolError(why)| why)?;
    set_runs(&path, *runs).map_err(failed)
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
        // Only what git made for this one. `git worktree prune` would also take those of
        // the user whose disk is not there now.
        let admin = match &self.base {
            Base::Git { admin, .. } => Some(admin.clone()),
            Base::Plain => fs::read_to_string(self.to.join(".git"))
                .ok()
                .and_then(|link| Some(PathBuf::from(link.trim().strip_prefix("gitdir: ")?)))
                // The copy was not complete, so nobody has worked in it.
                .filter(|_| !self.dir.join(ABOUT).exists()),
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
            newer: BTreeMap::new(),
            _lock: lock,
            is_kept: false,
            dir,
        };
        if !about.is_null()
            && !is_kept
            && let Some(text) = copy.save(outputs, None)
        {
            news.push(format!(
                "a helper was at work in {} when yach ended, and its changes are not in there. {text}",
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

    #[test]
    fn paths_in_texts() {
        let to = |text| moved(text, Path::new("/a/b"), Path::new("/x"));
        assert_eq!(to("in /a/b/c, /a/b. And /a/b"), "in /x/c, /x. And /x");
        assert_eq!(
            to("/a/bc /a/b-c /a/b.rs /z/a/b"),
            "/a/bc /a/b-c /a/b.rs /z/a/b"
        );
    }
}
