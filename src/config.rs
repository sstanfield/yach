//! What can be configured, only the defaults so far, and where yach keeps files.

use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// The agent that runs when the user names none.
pub const DEFAULT_AGENT: &[&str] = &["goose", "acp"];

/// The directory for the history, logs and rescued transcripts. `None` without a
/// home directory.
pub fn state_dir() -> Option<PathBuf> {
    state_dir_for(
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
        std::env::home_dir(),
    )
}

fn state_dir_for(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    // The specification says to ignore relative ones.
    let base = xdg.filter(|dir| dir.is_absolute());
    let base = base.or_else(|| Some(home.filter(|h| h.is_absolute())?.join(".local/state")));
    Some(base?.join("yach"))
}

/// Make a directory that only the user can read, if it is not there.
pub fn make_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_state_goes() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            let dir = state_dir_for(xdg.map(PathBuf::from), home.map(PathBuf::from));
            dir.map(|dir| dir.display().to_string())
        };
        assert_eq!(dir(Some("/x"), Some("/h")).as_deref(), Some("/x/yach"));
        let home = Some("/h/.local/state/yach".to_string());
        assert_eq!(dir(Some("x"), Some("/h")), home);
        assert_eq!(dir(None, Some("/h")), home);
        assert_eq!(dir(Some(""), None), None);
    }
}
