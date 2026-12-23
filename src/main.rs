//! The yach binary.

use std::io::{self, Write};
use std::process::ExitCode;

use yach::cli::{self, Action};

/// Exit code for wrong arguments, as most programs use.
const USAGE_ERROR: u8 = 2;

fn main() -> ExitCode {
    let (result, code) = match cli::parse(std::env::args_os().skip(1)) {
        Ok(Action::Help) => (print(cli::HELP), ExitCode::SUCCESS),
        Ok(Action::Version) => (
            print(concat!("yach ", env!("CARGO_PKG_VERSION"), "\n")),
            ExitCode::SUCCESS,
        ),
        Ok(Action::Run) => (
            complain("nothing to run yet, this version has no agent support"),
            ExitCode::FAILURE,
        ),
        Err(err) => (complain(&err.to_string()), ExitCode::from(USAGE_ERROR)),
    };
    match result {
        Ok(()) => code,
        // A closed pipe (yach --help | head -1) is fine, anything else is not.
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => code,
        Err(_) => ExitCode::FAILURE,
    }
}

fn print(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

fn complain(message: &str) -> io::Result<()> {
    writeln!(io::stderr().lock(), "yach: {message}")
}
