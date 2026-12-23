//! Command line arguments.

use std::ffi::OsString;
use std::fmt;

/// What `yach --help` prints.
pub const HELP: &str = "\
yach, a terminal interface for coding agents

Usage: yach [OPTIONS]

Options:
  -h, --help     Print this help
  -V, --version  Print the version
";

/// What the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Start the interface.
    Run,
    /// Print [`HELP`].
    Help,
    /// Print the version.
    Version,
}

/// An argument that yach does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownArgument(OsString);

impl fmt::Display for UnknownArgument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug form: quoted, and control characters are escaped.
        write!(f, "unknown argument {:?}, see yach --help", self.0)
    }
}

impl std::error::Error for UnknownArgument {}

/// Parse the arguments (without the program name).
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Action, UnknownArgument> {
    let mut action = Action::Run;
    for arg in args {
        let asked = match arg.to_str() {
            Some("-h" | "--help") => Action::Help,
            Some("-V" | "--version") => Action::Version,
            _ => return Err(UnknownArgument(arg)),
        };
        // The first one wins.
        if action == Action::Run {
            action = asked;
        }
    }
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Action, UnknownArgument> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn actions() {
        assert_eq!(parse_strs(&[]), Ok(Action::Run));
        for help in ["-h", "--help"] {
            assert_eq!(parse_strs(&[help]), Ok(Action::Help));
        }
        for version in ["-V", "--version"] {
            assert_eq!(parse_strs(&[version]), Ok(Action::Version));
        }
        assert_eq!(parse_strs(&["--help", "--version"]), Ok(Action::Help));
    }

    #[test]
    fn unknown_arguments() {
        for arg in ["--nope", "nope", "", "-hV"] {
            assert_eq!(parse_strs(&[arg]), Err(UnknownArgument(arg.into())));
        }
        // Also after a known one.
        assert!(parse_strs(&["--help", "--nope"]).is_err());
        let shown = parse_strs(&["\x1b[2J"]).unwrap_err().to_string();
        assert!(!shown.contains('\x1b'), "{shown}");
    }

    #[cfg(unix)]
    #[test]
    fn argument_that_is_not_utf8() {
        use std::os::unix::ffi::OsStringExt;
        assert!(parse([OsString::from_vec(vec![b'-', 0xff])]).is_err());
    }
}
