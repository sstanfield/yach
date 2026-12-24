//! The binary's output and exit codes.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::process::{Command, Output};

fn yach(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_yach"))
        .args(args)
        .env("XDG_CONFIG_HOME", "/nowhere")
        .output()
        .unwrap()
}

fn commit() -> Option<String> {
    let dir = env!("CARGO_MANIFEST_DIR");
    let is_ours = std::path::Path::new(dir).join(".git").exists();
    let git = Command::new("git")
        .args(["-C", dir, "log", "-1", "--format=%h"])
        .output()
        .ok()?;
    let commit = String::from_utf8(git.stdout).ok()?;
    (is_ours && git.status.success()).then(|| commit.trim().to_string())
}

#[test]
fn version_and_help_go_to_stdout() {
    let version = yach(&["--version"]);
    assert!(version.status.success());
    let version = String::from_utf8(version.stdout).unwrap();
    let expected = concat!("yach ", env!("CARGO_PKG_VERSION"), " (");
    assert!(version.starts_with(expected), "{version}");
    assert!(version.contains(std::env::consts::OS) && version.contains("[rustc "));
    assert_eq!(version.lines().count(), 1);
    assert!(yach::cli::VERSION.starts_with(env!("CARGO_PKG_VERSION")));
    // Built from a checkout it names the commit, elsewhere it does not guess.
    if let Some(commit) = commit() {
        assert!(yach::cli::VERSION.contains(&commit) && version.contains(&commit));
    } else {
        assert_eq!(yach::cli::VERSION, env!("CARGO_PKG_VERSION"));
    }

    let help = yach(&["--help"]);
    assert!(help.status.success());
    assert_eq!(String::from_utf8(help.stdout).unwrap(), yach::cli::HELP);
}

#[test]
fn wrong_argument_is_a_usage_error() {
    let out = yach(&["--nope"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let message = String::from_utf8(out.stderr).unwrap();
    assert!(
        message.contains("--nope") && message.contains("--help"),
        "{message}"
    );
}
