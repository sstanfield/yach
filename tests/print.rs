//! `yach --print` as the user runs it.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

mod common;

use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn yach(mode: &str, prompt: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_yach"));
    // Never the configuration of the person who runs the tests.
    command.env("XDG_CONFIG_HOME", "/nowhere");
    command.args(["--print", prompt, "--"]);
    command.args(common::fake_agent(mode));
    command
}

fn run(mode: &str, prompt: &str) -> (Option<i32>, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = yach(mode, prompt).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (status.code(), text(stdout), text(stderr))
}

#[test]
fn prints_the_answer() {
    let expected = (Some(0), "hello there\n".into(), String::new());
    assert_eq!(run("", "hello"), expected);
    assert_eq!(run("", "tool"), (Some(0), String::new(), String::new()));
}

#[test]
fn refuses_permission() {
    let (code, out, err) = run("", "ask");
    assert_eq!((code, out.as_str()), (Some(0), "answer: no\n"));
    assert_eq!(err, "yach: not allowed: rm -rf /tmp/x\n");
}

/// Requirement S1.
#[test]
fn control_sequences_do_not_get_out() {
    let (code, out, _) = run("", r#"say "a\u001b]52;c;eA==\u0007b\u009b2Jc""#);
    assert_eq!(code, Some(0));
    assert_eq!(out, "a\u{fffd}]52;c;eA==\u{fffd}b\u{fffd}2Jc\n");
}

#[test]
fn errors() {
    for (mode, prompt, expected) in [
        ("", "error", "Internal error: no model"),
        ("", "exit 3", "the agent stopped"),
        ("signed-out", "hello", "not signed in. Run `fake login`"),
        ("v2", "hello", "speaks version 2 of ACP"),
    ] {
        let (code, _, err) = run(mode, prompt);
        assert_eq!(code, Some(1), "{prompt}");
        assert!(err.contains(expected), "{err}");
    }
    let mut missing = Command::new(env!("CARGO_BIN_EXE_yach"));
    missing.env("XDG_CONFIG_HOME", "/nowhere");
    missing.args(["-p", "x", "--", "/no/such/agent"]);
    let out = missing.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("/no/such/agent"), "{err}");
}

/// Also one that ignores that its stdin closes, with what it started.
#[test]
fn nothing_stays_after_the_answer() {
    let (code, pid, _) = run("stubborn", "spawn");
    assert_eq!(code, Some(0));
    assert!(pid.trim().parse::<u32>().is_ok(), "{pid}");
    assert!(!common::is_running(pid.trim()));
}

/// A signal stops the agent too, also when nobody reads the output.
fn stops_on(signal: &str, number: i32) {
    let mut child = yach("", "slow").stdout(Stdio::piped()).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    out.read_exact(&mut [0; 5]).unwrap();
    let pid = child.id().to_string();
    let children = Command::new("pgrep").args(["-P", &pid]).output().unwrap();
    let agent = String::from_utf8(children.stdout).unwrap();
    assert!(common::is_running(agent.trim()), "{agent}");
    let kill = Command::new("kill").args(["-s", signal, &pid]).status();
    assert!(kill.unwrap().success());
    let start = Instant::now();
    let code = child.wait().unwrap().code();
    assert!(start.elapsed() < Duration::from_secs(6));
    assert_eq!(code, Some(128 + number));
    assert!(!common::is_running(agent.trim()));
}

#[test]
fn sigint_stops_everything() {
    stops_on("INT", 2);
}

#[test]
fn sigterm_stops_everything() {
    stops_on("TERM", 15);
}

#[test]
fn sighup_stops_everything() {
    stops_on("HUP", 1);
}

/// Requirement A7: the main thread waits for stdout, the signal still works.
#[test]
fn a_signal_works_when_nobody_reads() {
    let mut child = yach("", "flood 1000000")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // It has started, and then writes more than the pipe holds.
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut [0]).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let pid = child.id().to_string();
    let kill = Command::new("kill").args(["-s", "TERM", &pid]).status();
    assert!(kill.unwrap().success());
    let start = Instant::now();
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert!(start.elapsed() < Duration::from_secs(6));
}
