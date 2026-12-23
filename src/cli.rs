//! Command line arguments.

use std::ffi::OsString;
use std::fmt;

/// What `yach --help` prints.
pub const HELP: &str = "\
yach, a terminal interface for coding agents

Usage: yach [OPTIONS] [-- AGENT [ARGUMENTS]]

AGENT is a program that speaks the Agent Client Protocol on stdin and stdout.
The default is: goose acp

Options:
  -p, --print PROMPT  Send one prompt, print the answer and exit. Everything the
                      agent asks permission for is refused, but it does not ask
                      for everything: that depends on its own configuration.
  -r, --resume ID     Go on with a session. /sessions lists them inside of yach.
  --log-protocol      Write every message to and from the agent to a new file in
                      the state directory. It contains everything that is said.
  -h, --help          Print this help
  -V, --version       Print the version

Files: the history of prompts and a log are in $XDG_STATE_HOME/yach, by default
~/.local/state/yach. Only you can read them.
";

/// What the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start the interface.
    Run {
        agent: Option<Vec<String>>,
        /// The id of the session to go on with.
        resume: Option<String>,
        log_protocol: bool,
    },
    /// Send one prompt and print the answer.
    Print {
        prompt: String,
        agent: Option<Vec<String>>,
        log_protocol: bool,
    },
    /// Print [`HELP`].
    Help,
    /// Print the version.
    Version,
}

/// Arguments that do not make sense, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(String);

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}, see yach --help", self.0)
    }
}

impl std::error::Error for UsageError {}

/// Parse the arguments (without the program name).
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Action, UsageError> {
    let mut args = args.into_iter();
    let mut prompt = None;
    let mut agent = None;
    let mut resume = None;
    let mut log_protocol = false;
    // The first of --help and --version wins.
    let mut info = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => info = info.or(Some(Action::Help)),
            Some("-V" | "--version") => info = info.or(Some(Action::Version)),
            Some("-p" | "--print") => {
                let text = args.next().map(utf8).transpose()?;
                let text = text.filter(|text| !text.trim().is_empty());
                prompt = Some(text.ok_or_else(|| UsageError("--print needs a prompt".into()))?);
            }
            Some("-r" | "--resume") => {
                let id = args.next().map(utf8).transpose()?;
                let id = id.filter(|id| !id.trim().is_empty());
                resume = Some(id.ok_or_else(|| UsageError("--resume needs a session id".into()))?);
            }
            Some("--log-protocol") => log_protocol = true,
            Some("--") => {
                let command = args.by_ref().map(utf8).collect::<Result<Vec<_>, _>>()?;
                if command.is_empty() {
                    return Err(UsageError("no agent after --".into()));
                }
                agent = Some(command);
            }
            // Debug form: quoted, and control characters are escaped.
            _ => return Err(UsageError(format!("unknown argument {arg:?}"))),
        }
    }
    Ok(match (info, prompt) {
        (Some(info), _) => info,
        (None, Some(_)) if resume.is_some() => {
            return Err(UsageError("--print cannot go on with a session".into()));
        }
        (None, Some(prompt)) => Action::Print {
            prompt,
            agent,
            log_protocol,
        },
        (None, None) => Action::Run {
            agent,
            resume,
            log_protocol,
        },
    })
}

fn utf8(arg: OsString) -> Result<String, UsageError> {
    arg.into_string()
        .map_err(|arg| UsageError(format!("the argument {arg:?} is not UTF-8")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Action, UsageError> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn actions() {
        let run = |agent, resume: Option<&str>, log_protocol| {
            Ok(Action::Run {
                agent,
                resume: resume.map(str::to_string),
                log_protocol,
            })
        };
        assert_eq!(parse_strs(&[]), run(None, None, false));
        assert_eq!(parse_strs(&["-r", "a b"]), run(None, Some("a b"), false));
        assert_eq!(
            parse_strs(&["--log-protocol", "--resume", "x", "--", "y"]),
            run(Some(vec!["y".into()]), Some("x"), true)
        );

        for help in ["-h", "--help"] {
            assert_eq!(parse_strs(&[help]), Ok(Action::Help));
        }
        for version in ["-V", "--version"] {
            assert_eq!(parse_strs(&[version]), Ok(Action::Version));
        }
        assert_eq!(parse_strs(&["--help", "--version"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["-p", "x", "--help"]), Ok(Action::Help));
    }

    #[test]
    fn prompt_and_agent() {
        // What follows is taken as it is.
        let print = |prompt: &str, agent: Option<&[&str]>| {
            Ok(Action::Print {
                prompt: prompt.into(),
                agent: agent.map(|a| a.iter().map(|s| s.to_string()).collect()),
                log_protocol: false,
            })
        };
        assert_eq!(parse_strs(&["--print", "--help"]), print("--help", None));
        assert_eq!(
            parse_strs(&["-p", "hi", "--", "my agent", "--help", "--"]),
            print("hi", Some(&["my agent", "--help", "--"]))
        );
        for bad in [
            &["-r"][..],
            &["-r", ""],
            &["-r", "x", "-p", "y"],
            &["-p"],
            &["-p", " \n"],
            &["--"],
            &["-p", "x", "y"],
        ] {
            assert!(parse_strs(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn unknown_arguments() {
        for arg in ["--nope", "nope", "", "-hV"] {
            let shown = parse_strs(&[arg]).unwrap_err().to_string();
            assert!(shown.contains(&format!("{arg:?}")), "{shown}");
        }
        // Also after a known one.
        assert!(parse_strs(&["--help", "--nope"]).is_err());
        let shown = parse_strs(&["\x1b[2J"]).unwrap_err().to_string();
        assert!(!shown.contains('\x1b'), "{shown}");
    }

    #[test]
    fn arguments_that_are_not_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let bad = || OsString::from_vec(vec![b'-', 0xff]);
        assert!(parse([bad()]).is_err());
        assert!(parse(["-p".into(), bad()]).is_err());
        assert!(parse(["--".into(), bad()]).is_err());
    }
}
