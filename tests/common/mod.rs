//! Shared by the tests that use the fake agent.

use std::path::Path;

/// The command that starts examples/fake_agent.rs in a mode ("" is the normal one).
pub fn fake_agent(mode: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_BIN_EXE_yach")).with_file_name("examples/fake_agent");
    assert!(
        path.exists(),
        "{} is missing, build it with: cargo build --examples",
        path.display()
    );
    vec![path.to_str().unwrap().into(), mode.into()]
}

/// Whether a process is running.
#[allow(dead_code, reason = "not every test program uses it")]
pub fn is_running(pid: &str) -> bool {
    let mut ps = std::process::Command::new("ps");
    let out = ps.args(["-o", "stat=", "-p", pid]).output().unwrap();
    let state = String::from_utf8(out.stdout).unwrap();
    !state.trim().is_empty() && !state.starts_with('Z')
}
