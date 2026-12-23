//! The yach binary.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use yach::app;
use yach::backend::Backend;
use yach::backend::acp::{AcpBackend, Tap, Way};
use yach::cli::{self, Action};
use yach::config::{self, DEFAULT_AGENT};
use yach::log::ProtocolLog;
use yach::model::SessionId;
use yach::ui::sanitize::SafeText;

/// Exit code for wrong arguments, as most programs use.
const USAGE_ERROR: u8 = 2;

fn main() -> ExitCode {
    let action = match cli::parse(std::env::args_os().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            complain(&err.to_string());
            return ExitCode::from(USAGE_ERROR);
        }
    };
    let result = match action {
        Action::Help => print(cli::HELP),
        Action::Version => print(concat!("yach ", env!("CARGO_PKG_VERSION"), "\n")),
        Action::Run {
            agent,
            resume,
            log_protocol,
        } => run_interface(agent, resume, log_protocol),
        Action::Print {
            prompt,
            agent,
            log_protocol,
        } => print_answer(&prompt, agent, log_protocol),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            complain(&message);
            ExitCode::FAILURE
        }
    }
}

/// The command of the agent, and the directory to work in.
fn setup(agent: Option<Vec<String>>) -> Result<(Vec<String>, PathBuf), String> {
    let cwd = std::env::current_dir().map_err(|err| format!("no current directory: {err}"))?;
    let agent = agent.unwrap_or_else(|| DEFAULT_AGENT.iter().map(|s| s.to_string()).collect());
    Ok((agent, cwd))
}

/// The protocol log, if the user wants it. Its path goes to stderr at the end.
fn protocol_log(wanted: bool) -> Result<Option<(PathBuf, Tap)>, String> {
    if !wanted {
        return Ok(None);
    }
    let dir = config::state_dir().ok_or("no home directory for the protocol log")?;
    let log = config::make_private_dir(&dir).and_then(|()| ProtocolLog::create(&dir));
    let log = log.map_err(|err| format!("no protocol log in {}: {err}", dir.display()))?;
    let path = log.path.clone();
    let tap = move |way, line: &[u8]| log.message(way == Way::ToAgent, line);
    Ok(Some((path, Arc::new(tap))))
}

fn say_where(log: Option<(PathBuf, Tap)>) {
    if let Some((path, _)) = log {
        complain(&format!("the protocol log is {}", path.display()));
    }
}

fn run_interface(
    agent: Option<Vec<String>>,
    resume: Option<String>,
    log_protocol: bool,
) -> Result<(), String> {
    let log = protocol_log(log_protocol)?;
    let tap = log.as_ref().map(|(_, tap)| Arc::clone(tap));
    let named = agent.clone().unwrap_or_default();
    let (agent, cwd) = setup(agent)?;
    let options = app::Options {
        cwd: cwd.clone(),
        resume: resume.map(SessionId),
        state_dir: config::state_dir(),
        agent: named,
    };
    let start = move |sink| match AcpBackend::start_with_tap(&agent, &cwd, sink, tap.clone()) {
        Ok(backend) => Ok(Box::new(backend) as Box<dyn Backend>),
        Err(err) => Err(app::cannot_start(&agent, &err)),
    };
    let result = app::run(Box::new(start), options);
    say_where(log);
    result
}

fn print_answer(
    prompt: &str,
    agent: Option<Vec<String>>,
    log_protocol: bool,
) -> Result<(), String> {
    let log = protocol_log(log_protocol)?;
    let tap = log.as_ref().map(|(_, tap)| Arc::clone(tap));
    let (agent, cwd) = setup(agent)?;
    let result = app::print::run(prompt, &agent, &cwd, tap);
    say_where(log);
    result
}

fn print(text: &str) -> Result<(), String> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        // yach --help | head -1 is fine.
        Err(err) if err.kind() != io::ErrorKind::BrokenPipe => {
            Err(format!("cannot write to stdout: {err}"))
        }
        _ => Ok(()),
    }
}

fn complain(message: &str) {
    // Nothing to do when stderr is gone. The message can have text from an agent.
    let _ = writeln!(io::stderr().lock(), "yach: {}", SafeText::new(message));
}
