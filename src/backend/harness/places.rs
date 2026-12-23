//! Which directories are the user's work, and which others may be read. docs/SANDBOX.md
//! says why these.

use std::env;
use std::path::{Path, PathBuf};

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
    let real = |path: PathBuf| path.canonicalize().unwrap_or(path);
    all.into_iter().map(real).collect()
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
