//! The yach binary.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use yach::app;
use yach::backend::Backend;
use yach::backend::acp::AcpBackend;
use yach::cli::{self, Action};
use yach::config::DEFAULT_AGENT;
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
        Action::Run { agent } => run_interface(agent),
        Action::Print { prompt, agent } => print_answer(&prompt, agent),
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

fn run_interface(agent: Option<Vec<String>>) -> Result<(), String> {
    let (agent, cwd) = setup(agent)?;
    let start = |sink| match AcpBackend::start(&agent, &cwd, sink) {
        Ok(backend) => Ok(Box::new(backend) as Box<dyn Backend>),
        Err(err) => Err(app::cannot_start(&agent, &err)),
    };
    app::run(start, &cwd)
}

fn print_answer(prompt: &str, agent: Option<Vec<String>>) -> Result<(), String> {
    let (agent, cwd) = setup(agent)?;
    app::print::run(prompt, &agent, &cwd)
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
