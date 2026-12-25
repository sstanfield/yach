//! Which directories are the user's work, and which others may be read. docs/SANDBOX.md
//! says why these.

use std::env;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::process;

pub const CLANG_CACHE: &str = "CLANG_MODULE_CACHE_PATH";

/// A path from the user, or from the environment.
fn from(home: &Path, name: &str, or: &str) -> PathBuf {
    match env::var_os(name) {
        Some(dir) if Path::new(&dir).is_absolute() => dir.into(),
        _ => home.join(or),
    }
}

/// The home directory, or one that it is in. That is never a project: it has everything.
pub fn has_home(dir: &Path) -> bool {
    let home = env::home_dir().unwrap_or_default();
    let real = home.canonicalize();
    home.starts_with(dir) || real.is_ok_and(|home| home.starts_with(dir))
}

/// The root of the repository that this is in, unless that is the home directory.
pub fn repository(path: &Path) -> Option<PathBuf> {
    let root = path.ancestors().find(|dir| dir.join(".git").exists())?;
    (!has_home(root)).then(|| root.into())
}

/// The directory to open when the user wants more than this file.
pub fn around(path: &Path) -> Option<PathBuf> {
    let dir = if path.is_dir() {
        Some(path)
    } else {
        // It may not be there yet.
        path.ancestors().skip(1).find(|dir| dir.is_dir())
    };
    let dir = repository(path).or(dir.map(Path::to_path_buf))?;
    (!has_home(&dir)).then_some(dir)
}

/// What everybody may read: files for agents, and the source of what others published.
/// Not the directories above them, those can have tokens.
pub fn readable() -> Vec<PathBuf> {
    let home = env::home_dir().unwrap_or_default();
    let cargo = from(&home, "CARGO_HOME", ".cargo");
    let mut all = vec![
        home.join(".agents"),
        home.join(".claude/skills"),
        cargo.join("registry/src"),
        cargo.join("git/checkouts"),
        from(&home, "RUSTUP_HOME", ".rustup").join("toolchains"),
        from(&home, "GOMODCACHE", "go/pkg/mod"),
    ];
    for brew in ["/opt/homebrew", "/usr/local", "/home/linuxbrew/.linuxbrew"] {
        all.extend(["Cellar", "include"].map(|dir| Path::new(brew).join(dir)));
    }
    let system = [
        "/nix/store",
        "/usr/include",
        "/usr/share",
        "/Library/Developer/CommandLineTools/SDKs",
    ];
    all.extend(system.map(PathBuf::from));
    // Without links, as the paths that are compared with them.
    let real = all.iter().filter_map(|dir| dir.canonicalize().ok());
    real.filter(|dir| !has_home(dir)).collect()
}

/// Where tools keep what they have downloaded or built, and nothing that runs by itself.
/// Commands may change it. Not all of them have to be there.
pub fn caches() -> Vec<PathBuf> {
    let home = env::home_dir().unwrap_or_default();
    let cargo = from(&home, "CARGO_HOME", ".cargo");
    let names = [
        "registry",
        "git",
        ".package-cache",
        ".package-cache-mutate",
        ".global-cache",
        ".global-cache-journal",
    ];
    let mut all: Vec<PathBuf> = names.iter().map(|name| cargo.join(name)).collect();
    all.extend([
        from(&home, "XDG_CACHE_HOME", ".cache"),
        from(&home, "GOMODCACHE", "go/pkg"),
        home.join(".npm"),
        home.join("Library/Caches"),
    ]);
    // A command could put a link in the place of one, for all that come after it. One of the user
    // counts, but a file is never one, and no cache is the home directory.
    let real = |path: PathBuf| match (path.is_dir(), path.parent(), path.file_name()) {
        (false, Some(dir), Some(name)) => dir
            .canonicalize()
            .map_or(path.clone(), |dir| dir.join(name)),
        _ => path.canonicalize().unwrap_or(path),
    };
    let all = all.into_iter().map(real);
    all.filter(|dir| !has_home(dir)).collect()
}

/// Where clang and Swift put modules that they have compiled, within the caches. `None` if the
/// user has a place for them, or the system is another one.
pub fn clang_cache() -> Option<&'static str> {
    static DIR: OnceLock<Option<String>> = OnceLock::new();
    let find = || {
        let is_needed = cfg!(target_os = "macos") && env::var_os(CLANG_CACHE).is_none();
        let dir = env::home_dir()?.join("Library/Caches/clang/ModuleCache");
        dir.to_str().filter(|_| is_needed).map(String::from)
    };
    DIR.get_or_init(find).as_deref()
}

/// The directory for temporary files, again if it is gone: a command can delete it, and so can
/// a system that cleans up. The error is for the model and the user.
pub fn keep_temp(dir: &Path) -> Result<(), String> {
    let failed = |why: &str| {
        let dir = dir.display();
        format!("the directory for temporary files, {dir}, cannot be used: {why}")
    };
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(err) if err.kind() != io::ErrorKind::AlreadyExists => {
            return Err(failed(&err.to_string()));
        }
        _ => {}
    }
    // Others can write next to it.
    let data = dir.symlink_metadata();
    let data = data.map_err(|err| failed(&err.to_string()))?;
    match data.is_dir() && data.uid() == process::user() {
        true => Ok(()),
        false => Err(failed("it belongs to somebody else now")),
    }
}

/// A directory from the user: absolute, with `~`, or from this one. Without links.
pub fn given(text: &str, cwd: &Path) -> Result<PathBuf, String> {
    let home = env::home_dir().unwrap_or_default();
    let path = match text.strip_prefix('~') {
        Some("") => home,
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => cwd.join(text),
    };
    let real = path.canonicalize();
    let real = real.map_err(|err| format!("cannot use {}: {err}", path.display()))?;
    if !real.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::Project;
    use std::fs;

    #[test]
    fn what_a_file_opens() {
        let p = Project::new();
        fs::create_dir_all(p.base.join("repo/.git")).unwrap();
        fs::create_dir_all(p.base.join("repo/a/b")).unwrap();
        fs::write(p.base.join("alone"), "").unwrap();
        let repo = p.base.join("repo");
        assert_eq!(around(&repo.join("a/b/c")), Some(repo.clone()));
        assert_eq!(around(&repo.join("new/x/c")), Some(repo));
        assert_eq!(around(&p.base.join("alone")), Some(p.base.clone()));
        let home = env::home_dir().unwrap();
        for all in [Path::new("/"), &home, &home.join("no-such-file")] {
            assert_eq!(around(all), None, "{all:?}");
        }
        assert!(readable().iter().all(|dir| !has_home(dir)));
        assert!(given("~", &p.base).is_ok() && given("alone", &p.base).is_err());
        assert_eq!(given("repo/a/..", &p.base), Ok(p.base.join("repo")));
    }
}
