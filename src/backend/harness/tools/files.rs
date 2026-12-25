//! What the tools for files share: where a path really is, whether a file changed since the
//! model read it, and how a file is replaced.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use super::{Place, ToolError};
use crate::backend::harness::places;

/// The largest text that is shown as a whole, to see a change with its line numbers.
pub const MAX_SHOWN: usize = 1024 * 1024;

/// What we look at to see whether it is text.
pub const PROBE: usize = 8 * 1024;

pub fn error(path: &Path, err: &io::Error) -> ToolError {
    ToolError(match err.kind() {
        io::ErrorKind::NotFound => format!("There is no {}.", path.display()),
        _ => format!("Cannot use {}: {err}.", path.display()),
    })
}

fn joined(given: &str, place: &Place) -> Result<PathBuf, ToolError> {
    // Only a shell knows it, here it would be a strange name.
    if given == "~" || given.starts_with("~/") {
        let text = "~ is not known here, use an absolute path.";
        return Err(ToolError(text.into()));
    }
    let temp = ["$TMPDIR", "${TMPDIR}"].iter().find_map(|name| {
        let rest = given.strip_prefix(name)?;
        (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_start_matches('/'))
    });
    match (temp, &place.temp) {
        // The model does not know where it is: that is another place after each start, and
        // what it was told at first must stay the same.
        (Some(rest), Some(dir)) => Ok(dir.join(rest)),
        (Some(_), None) => Err(ToolError(
            "There is no directory for temporary files now.".into(),
        )),
        (None, _) => Ok(place.cwd.join(given)),
    }
}

/// Where something is, without links and `..`.
pub fn existing(given: &str, place: &Place) -> Result<PathBuf, ToolError> {
    let path = joined(given, place)?.canonicalize();
    path.map_err(|err| error(Path::new(given), &err))
}

/// As [`existing`], for a file that may not be there, nor its directories.
pub fn target(given: &str, place: &Place) -> Result<PathBuf, ToolError> {
    let path = joined(given, place)?;
    let mut rest = Vec::new();
    let mut at = path.as_path();
    loop {
        match at.canonicalize() {
            Ok(found) => return Ok(rest.iter().rev().fold(found, |path, name| path.join(name))),
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(error(Path::new(given), &err));
            }
            Err(_) => {}
        }
        if at.is_symlink() {
            let text = format!("{} is a link to something that is not there.", at.display());
            return Err(ToolError(text));
        }
        match (at.components().next_back(), at.parent()) {
            (Some(Component::Normal(name)), Some(parent)) => {
                rest.push(name);
                at = parent;
            }
            _ => return Err(ToolError(format!("Cannot tell where {given} is."))),
        }
    }
}

/// A file that usually has passwords, by its name. Examples of them do not.
pub fn is_secret(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // Some file systems take .ENV for the same.
    let name = name.to_ascii_lowercase();
    let example = [".example", ".sample", ".template"];
    (name == ".env" || name.starts_with(".env.")) && !example.iter().any(|e| name.ends_with(e))
}

/// Why nobody should touch it unasked.
pub fn why_secret(given: &str, path: &Path) -> Option<String> {
    (is_secret(path) || is_secret(Path::new(given))).then(|| format!("{given} may have passwords"))
}

/// Why a file that is really at this path is not free to read.
pub fn why_not_read(given: &str, path: &Path, place: &Place) -> Option<String> {
    let outputs = place
        .outputs
        .as_ref()
        .and_then(|dir| dir.canonicalize().ok());
    if let Some(why) = why_secret(given, path) {
        Some(why)
    } else if place
        .readable
        .iter()
        .chain(&outputs)
        .any(|dir| path.starts_with(dir))
    {
        None
    } else {
        why_not_inside(path, place)
    }
}

/// Where a link leads to, also if nothing is there yet.
fn led_to(link: &Path) -> Option<PathBuf> {
    if let Ok(real) = link.canonicalize() {
        return Some(real);
    }
    let mut real = link.parent()?.canonicalize().ok()?;
    for part in fs::read_link(link).ok()?.components() {
        match part {
            Component::ParentDir => drop(real.pop()),
            Component::CurDir => {}
            part => real.push(part),
        }
        // A link on the way.
        real = real.canonicalize().unwrap_or(real);
    }
    Some(real)
}

/// Where links lead to that a project has for agents: `.agents` itself, what is right in it, and
/// single skills. Without places that the project is in, or nothing would be free.
pub fn agents_elsewhere(project: &Path) -> Vec<PathBuf> {
    let agents = project.join(".agents");
    let skills = agents.join("skills");
    let inside = [&agents, &skills].map(|dir| fs::read_dir(dir).into_iter().flatten());
    let inside = inside.into_iter().flatten().flatten();
    let links = inside.map(|entry| entry.path()).chain([agents.clone()]);
    links
        .filter(|path| path.is_symlink())
        .filter_map(|path| led_to(&path))
        .filter(|real| !project.starts_with(real))
        .collect()
}

/// Why a file that is really at this path is not free to change, even in a project.
pub fn why_not_change(given: &str, path: &Path, place: &Place) -> Option<String> {
    let mut rest = place
        .projects()
        .filter_map(|dir| path.strip_prefix(dir).ok());
    let is_agents = |part: Component| is_same_name(part, ".agents");
    let is_for_agents = rest.any(|rest| rest.components().any(is_agents))
        || Path::new(given).components().any(is_agents)
        || place
            .projects()
            .flat_map(agents_elsewhere)
            .any(|real| path.starts_with(real));
    if let Some(why) = why_secret(given, path) {
        Some(why)
    } else if is_for_agents {
        Some(format!("{given} tells later sessions what to do"))
    } else {
        why_not_inside(path, place)
    }
}

/// In the directory for temporary files of the model.
pub fn is_temp(path: &Path, place: &Place) -> bool {
    place.temp.as_ref().is_some_and(|dir| path.starts_with(dir))
}

pub fn why_not_inside(path: &Path, place: &Place) -> Option<String> {
    let is_inside = place.projects().any(|dir| path.starts_with(dir)) || is_temp(path, place);
    (!is_inside).then(|| format!("{} is outside of the project", path.display()))
}

/// git's own files: a hook in them would run at the next commit.
pub fn is_in_git(path: &Path) -> bool {
    path.components().any(|part| is_same_name(part, ".git"))
}

/// Whether a file system could take this for the name. Some do not care about case, and have
/// an `s` more or leave out characters that cannot be seen.
fn is_same_name(part: Component, name: &str) -> bool {
    let part = part.as_os_str().to_string_lossy();
    let is_seen = |c: &char| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    let seen = part.chars().filter(is_seen);
    let seen = seen.map(|c| {
        if c == '\u{17f}' {
            's'
        } else {
            c.to_ascii_lowercase()
        }
    });
    seen.eq(name.chars())
}

/// How the user and the model see a path.
pub fn shown(path: &Path, place: &Place) -> String {
    match path.strip_prefix(&place.cwd) {
        Ok(rest) if rest.as_os_str().is_empty() => ".".into(),
        Ok(rest) => rest.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// The same for a path as the model gave it, without a look at what is there.
pub fn as_given(given: &str, place: &Place) -> String {
    shown(Path::new(given), place)
}

/// What the user can open instead of this file, if it asks because of its place.
pub fn dir_to_open(path: &Path, place: &Place) -> Option<PathBuf> {
    why_not_inside(path, place)?;
    places::around(path)
}

/// Tells two states of a file apart without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    file: (u64, u64),
    size: u64,
    time: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(data: &Metadata) -> Self {
        Self {
            file: (data.dev(), data.ino()),
            size: data.size(),
            time: (data.mtime(), data.mtime_nsec()),
        }
    }
}

/// What the model has seen of a file, and how the file was then.
#[derive(Debug, Clone, Copy)]
struct Known {
    stamp: Stamp,
    /// The first line that it has not seen. `None` if it has seen all.
    next: Option<usize>,
    /// Because that one is too long to show.
    is_long: bool,
}

/// The files that the model has seen.
#[derive(Debug, Default)]
pub struct Seen(Mutex<HashMap<PathBuf, Known>>);

impl Seen {
    /// It has read lines, from this one to the one before `next`, or to the end. And whether
    /// `next` is too long to be read.
    pub fn read(&self, path: &Path, stamp: Stamp, from: usize, next: Option<usize>, is_long: bool) {
        let mut files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let before = files.get(path).filter(|known| known.stamp == stamp);
        let was_long = before.is_some_and(|known| known.is_long);
        let before = before.map_or(Some(1), |known| known.next);
        let seen = before;
        // Large files are read in parts. Only those without a gap count.
        let next = match (before, next) {
            (None, _) => None,
            (Some(before), _) if from > before => Some(before),
            (Some(_), None) => None,
            (Some(before), Some(next)) => Some(next.max(before)),
        };
        let is_long =
            next.is_some() && ((next == seen && was_long) || (next == Some(from) && is_long));
        let known = Known {
            stamp,
            next,
            is_long,
        };
        files.insert(path.into(), known);
    }

    /// It has written all of it.
    pub fn wrote(&self, path: &Path, stamp: Stamp) {
        let mut files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        files.insert(
            path.into(),
            Known {
                stamp,
                next: None,
                is_long: false,
            },
        );
    }

    /// It has changed a part: it knows the rest only if it did before.
    pub fn edited(&self, path: &Path, stamp: Stamp) {
        let mut files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let knows_all = files.get(path).is_some_and(|known| known.next.is_none());
        let next = (!knows_all).then_some(1);
        let known = Known {
            stamp,
            next,
            is_long: false,
        };
        files.insert(path.into(), known);
    }

    /// The first line that it has not seen, if there is one. And whether it is too long for that.
    pub fn unseen(&self, path: &Path) -> Option<(usize, bool)> {
        let files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        files.get(path).map_or(Some((1, false)), |known| {
            known.next.map(|line| (line, known.is_long))
        })
    }

    /// The model does not have the texts any more.
    pub fn forget(&self) {
        let mut files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        files.clear();
    }

    /// Whether it is as the model has seen it. `None` if it never has.
    pub fn is_same(&self, path: &Path, stamp: Stamp) -> Option<bool> {
        let files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        files.get(path).map(|known| known.stamp == stamp)
    }
}

pub fn changed(shown: &str) -> ToolError {
    ToolError(format!(
        "{shown} has changed since you read it. Nothing was written. Read it again first."
    ))
}

/// Whether a place is still where it was allowed. A link that came since would lead elsewhere.
pub fn has_not_moved(path: &Path) -> Result<(), ToolError> {
    match path.canonicalize().map_err(|err| error(path, &err))? == path {
        true => Ok(()),
        false => Err(ToolError(format!("{} has moved.", path.display()))),
    }
}

/// Put a file in place of another one, or make it with its directories. It is there as a
/// whole or not at all, also when we are killed. `before` is what is there now.
pub fn put(path: &Path, bytes: &[u8], before: Option<&Metadata>) -> Result<Stamp, ToolError> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let failed = |err: io::Error| {
        ToolError(format!(
            "Cannot write {}: {err}. It is as it was.",
            path.display()
        ))
    };
    let dir = path.parent().unwrap_or(Path::new("/"));
    if before.is_some_and(|before| before.permissions().mode() & 0o222 == 0) {
        // Replacing it would work, but somebody did not want that.
        return Err(ToolError(format!(
            "{} is read-only. Nothing was written. Ask the user before you change that.",
            path.display()
        )));
    }
    if before.is_none() {
        DirBuilder::new()
            .recursive(true)
            .create(dir)
            .map_err(failed)?;
    }
    // A link that came since we were allowed to write here would lead to another place.
    if dir.canonicalize().map_err(failed)? != dir {
        return Err(ToolError(format!(
            "{} has moved. Nothing was written.",
            dir.display()
        )));
    }
    // The mode of a new file is up to the user's umask.
    let mode = if before.is_some() { 0o600 } else { 0o666 };
    let (new, mut file) = loop {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let new = dir.join(format!(".yach-{}-{number}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        match options.write(true).create_new(true).mode(mode).open(&new) {
            Ok(file) => break (new, file),
            // Of one that was killed and had the same number, as in a container.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(failed(err)),
        }
    };
    let mut write = || -> io::Result<Option<Stamp>> {
        file.write_all(bytes)?;
        if let Some(before) = before {
            // A server may read it by its group. Not every user can do that.
            let _ = fchown(&file, None, Some(before.gid()));
            file.set_permissions(before.permissions())?;
        }
        let stamp = Stamp::from(&file.metadata()?);
        // As late as possible: somebody may have written it in the meantime.
        let now = match fs::symlink_metadata(path) {
            Ok(data) => Some(Stamp::from(&data)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        if now != before.map(Stamp::from) {
            return Ok(None);
        }
        fs::rename(&new, path)?;
        Ok(Some(stamp))
    };
    let written = write();
    if !matches!(written, Ok(Some(_))) {
        let _ = fs::remove_file(&new);
    }
    match written {
        Ok(Some(stamp)) => Ok(stamp),
        Ok(None) => Err(changed(&path.display().to_string())),
        Err(err) => Err(failed(err)),
    }
}
