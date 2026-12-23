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

#[test]
fn version_and_help_go_to_stdout() {
    let version = yach(&["--version"]);
    assert!(version.status.success());
    let expected = format!("yach {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(version.stdout).unwrap(), expected);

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
