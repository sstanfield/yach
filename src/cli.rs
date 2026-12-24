//! Command line arguments.

use std::ffi::OsString;
use std::fmt;

/// The version and the commit, as `build.rs` found them.
pub const VERSION: &str = env!("YACH_VERSION");

/// What `yach --version` prints: also how, when and with what it was built.
pub const VERSION_LONG: &str = env!("YACH_VERSION_LONG");

/// What `yach --help` prints.
pub const HELP: &str = "\
yach, a coding agent for the terminal

Usage: yach [OPTIONS] [-- AGENT [ARGUMENTS]]

Options:
  -p, --print PROMPT  Send one prompt, print the answer and exit. Everything the
                      agent asks permission for is refused, but it does not ask
                      for everything: that depends on its own configuration.
  -a, --agent NAME    Run this agent from the configuration file.
  -r, --resume ID     Go on with a session. /sessions lists them inside of yach.
  --acp               Be the agent of another program, such as the editor Zed, over
                      the Agent Client Protocol on stdin and stdout.
  --log-protocol      Write every message to and from the agent to a new file in
                      the state directory. It contains everything that is said.
  -h, --help          Print this help
  -V, --version       Print the version, with the commit it was built from

The configuration file is $XDG_CONFIG_HOME/yach/config.yaml, by default
~/.config/yach/config.yaml, or config.json there. Without \"models\" in it yach
looks for a model server on this machine. All of it can be left out:

  model: local                  # the one to start with
  mode: ask                     # or plan, edit, auto
  models:
    local:
      url: http://localhost:8000/v1
      model: NAME               # without it, /model shows what the server has
      key: KEY                  # or key_env: VARIABLE, if it needs one

Its commands run in a sandbox of the system if there is one: they can read your
files, but change only the project, temporary files and caches. /sandbox changes
that, and \"sandboxes\" in the file can have programs of your own. All keys, with
examples: https://github.com/sstanfield/yach/blob/main/docs/CONFIG.md

AGENT is another agent to use instead, a program that speaks the Agent Client
Protocol on stdin and stdout, for example: yach -- opencode acp. With \"agent\" and
\"agents\" in the file it is the one to start without this. goose is known there.

Files: the history of prompts, a log, and the sessions and long output of the
agent \"yach\" are in $XDG_STATE_HOME/yach, by default ~/.local/state/yach. Only
you can read them.
";

/// Which agent to run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Agent {
    /// The one that is configured.
    #[default]
    Default,
    /// Another one that is configured.
    Named(String),
    Command(Vec<String>),
}

/// What the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start the interface.
    Run {
        agent: Agent,
        /// The id of the session to go on with.
        resume: Option<String>,
        log_protocol: bool,
    },
    /// Send one prompt and print the answer.
    Print {
        prompt: String,
        agent: Agent,
        log_protocol: bool,
    },
    /// Be the agent of another program.
    Serve { log_protocol: bool },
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
    let mut agent = Agent::Default;
    let mut agents = 0;
    let mut resume = None;
    let mut log_protocol = false;
    let mut serves = false;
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
            Some("-a" | "--agent") => {
                let name = args.next().map(utf8).transpose()?;
                let name = name.ok_or_else(|| UsageError("--agent needs a name".into()))?;
                agent = Agent::Named(name);
                agents += 1;
            }
            Some("--acp") => serves = true,
            Some("--log-protocol") => log_protocol = true,
            Some("--") => {
                let command = args.by_ref().map(utf8).collect::<Result<Vec<_>, _>>()?;
                if command.is_empty() {
                    return Err(UsageError("no agent after --".into()));
                }
                agent = Agent::Command(command);
                agents += 1;
            }
            // Debug form: quoted, and control characters are escaped.
            _ => return Err(UsageError(format!("unknown argument {arg:?}"))),
        }
    }
    let has_other = agents > 0 || resume.is_some() || prompt.is_some();
    Ok(match (info, prompt) {
        (Some(info), _) => info,
        _ if agents > 1 => return Err(UsageError("there can be only one agent".into())),
        _ if serves && has_other => {
            let why = "--acp is for yach's own agent, and the other program says what to do";
            return Err(UsageError(why.into()));
        }
        _ if serves => Action::Serve { log_protocol },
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
        assert_eq!(parse_strs(&[]), run(Agent::Default, None, false));
        assert_eq!(
            parse_strs(&["-r", "a b"]),
            run(Agent::Default, Some("a b"), false)
        );
        assert_eq!(
            parse_strs(&["--log-protocol", "--resume", "x", "--", "y"]),
            run(Agent::Command(vec!["y".into()]), Some("x"), true)
        );

        let named = Agent::Named("x".into());
        assert_eq!(parse_strs(&["-a", "x"]), run(named, None, false));

        for help in ["-h", "--help"] {
            assert_eq!(parse_strs(&[help]), Ok(Action::Help));
        }
        for version in ["-V", "--version"] {
            assert_eq!(parse_strs(&[version]), Ok(Action::Version));
        }
        for log_protocol in [false, true] {
            let args = ["--acp", "--log-protocol"];
            let args = &args[..1 + usize::from(log_protocol)];
            assert_eq!(parse_strs(args), Ok(Action::Serve { log_protocol }));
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
                agent: agent.map_or(Agent::Default, |a| {
                    Agent::Command(a.iter().map(|s| s.to_string()).collect())
                }),
                log_protocol: false,
            })
        };
        assert_eq!(parse_strs(&["--print", "--help"]), print("--help", None));
        assert_eq!(
            parse_strs(&["-p", "hi", "--", "my agent", "--help", "--"]),
            print("hi", Some(&["my agent", "--help", "--"]))
        );
        for bad in [
            &["-a"][..],
            &["-a", "x", "--", "y"],
            &["-a", "x", "-a", "y"],
            &["-r"],
            &["-r", ""],
            &["-r", "x", "-p", "y"],
            &["-p"],
            &["-p", " \n"],
            &["--"],
            &["--acp", "-p", "x"],
            &["--acp", "-r", "x"],
            &["-a", "x", "--acp"],
            &["--acp", "--", "x"],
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
