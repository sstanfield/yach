//! Shared by the tests that run a program.
#![allow(dead_code, reason = "not every test program uses all of it")]
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

/// Return from a test that needs tmux if the user does not want those.
#[allow(unused_macros, reason = "as above")]
macro_rules! skip_without_tmux {
    () => {
        if std::env::var_os("YACH_NO_TMUX").is_some() {
            eprintln!("skipped, YACH_NO_TMUX is set: {}", module_path!());
            return;
        }
    };
}

pub mod agent;
pub mod model_server;
pub mod tmux;

/// The path of an example, built from the source as it is now. `cargo test --test x`
/// does not do that, and would test an old one.
pub fn example(name: &str) -> String {
    // Only once: on macOS every build replaces the program with a new copy, and one
    // that is started in that moment hangs before it runs any code.
    static DIR: LazyLock<PathBuf> = LazyLock::new(build_examples);
    DIR.join(name).to_str().unwrap().into()
}

fn build_examples() -> PathBuf {
    // target/debug, next to the binary that belongs to this test.
    let dir = Path::new(env!("CARGO_BIN_EXE_yach")).parent().unwrap();
    let mut cargo = Command::new(env!("CARGO"));
    cargo.args(["build", "--quiet", "--examples", "--target-dir"]);
    cargo.arg(dir.parent().unwrap());
    if dir.ends_with("release") {
        cargo.arg("--release");
    }
    let built = cargo.current_dir(env!("CARGO_MANIFEST_DIR")).status();
    assert!(built.unwrap().success(), "cannot build the examples");
    dir.join("examples")
}

/// The command that starts examples/fake_agent.rs in a mode ("" is the normal one).
pub fn fake_agent(mode: &str) -> Vec<String> {
    vec![example("fake_agent"), mode.into()]
}

/// The command that starts yach as an agent with this model server. All its files are in dir.
pub fn served(dir: &Path, url: &str) -> Vec<String> {
    let config = dir.join("config/yach");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let yaml = format!("sandbox: off\nmodels:\n  m:\n    url: {url}\n    model: model-id\n");
    std::fs::write(config.join("config.yaml"), yaml).unwrap();
    let variable = |name: &str, path: &str| format!("{name}={}", dir.join(path).display());
    vec![
        "/usr/bin/env".into(),
        variable("HOME", "home"),
        variable("XDG_CONFIG_HOME", "config"),
        variable("XDG_STATE_HOME", "state"),
        env!("CARGO_BIN_EXE_yach").into(),
        "--acp".into(),
    ]
}

/// Whether a process is running.
pub fn is_running(pid: &str) -> bool {
    let mut ps = Command::new("ps");
    ps.args(["-o", "stat=", "-p", pid]).stdout(Stdio::piped());
    // As every start in yach: on macOS it could get the pipes of an agent that another test
    // starts right now.
    let started = {
        let _one = yach::process::one_start();
        ps.spawn()
    };
    let out = started.unwrap().wait_with_output().unwrap();
    let state = String::from_utf8(out.stdout).unwrap();
    !state.trim().is_empty() && !state.starts_with('Z')
}
