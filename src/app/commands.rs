//! The commands of yach itself. Everything else that starts with a slash goes to
//! the agent.

use crate::model::state::State;
use crate::ui::picker::Item;

/// A command of yach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Own {
    Help,
    Quit,
    /// Start an empty session.
    New,
    /// List the sessions: of this directory, or of all.
    Sessions {
        all: bool,
    },
    /// Change an option of this category, to a value if there is one.
    Option(&'static str, Option<String>),
    /// Choose from all options of the agent.
    Options,
    /// Ask something beside the work, or only open the place for it.
    Btw(String),
    /// Choose an agent to watch.
    Agents,
    /// End one of the agents, and not the turn.
    Stop,
    /// Choose a field of the status line.
    Status,
    /// Show thoughts or not, or the other way round.
    Thinking(Option<bool>),
    Copy {
        code: bool,
    },
    Save(Option<String>),
    /// Go through the places with this text.
    Find(String),
    Restart,
    Version,
}

const HELP: &[(&str, &str)] = &[
    ("/new", "start an empty session"),
    (
        "/sessions [all]",
        "go back to another session, of this directory or of all",
    ),
    ("/mode [NAME]", "change how the agent asks for permission"),
    (
        "/sandbox [on|offline|off|NAME]",
        "show or change what limits the commands of the agent",
    ),
    ("/model [NAME]", "change the model"),
    ("/effort [NAME]", "change how much the model thinks"),
    (
        "/thinking [on|off]",
        "show the thoughts of the model or not",
    ),
    ("/options", "change any setting the agent has"),
    (
        "/btw [QUESTION]",
        "ask something on the side while the agent works; Esc closes it",
    ),
    (
        "/agents",
        "watch one of the agents, or go back to the main one",
    ),
    ("/stop", "stop only the agent that you watch, or choose one"),
    ("/status", "show all of the status line, and use it"),
    (
        "/copy [code]",
        "copy the last answer, or the last code block",
    ),
    ("/find TEXT", "go to a text, also in folded blocks"),
    ("/save [FILE]", "write the transcript to a Markdown file"),
    (
        "/restart",
        "stop the agent, start it again and load the session",
    ),
    ("/version", "show which yach this is, and how it was built"),
    ("/quit", "leave yach"),
];

const KEYS: &[(&str, &str)] = &[
    (
        "Enter",
        "send; while the agent works it gets the prompt at its next step",
    ),
    (
        "Enter, Enter",
        "with nothing typed: stop the agent and send what waits",
    ),
    ("Esc, Esc", "stop the agent"),
    (
        "Esc",
        "back to the main agent; closes a question on the side",
    ),
    (
        "Ctrl-C",
        "stop the agent, clear the prompt, or quit when pressed twice",
    ),
    ("Ctrl-D", "quit"),
    ("Ctrl-J", "a new line"),
    ("Ctrl-G", "go on with the prompt in $VISUAL or $EDITOR"),
    ("Ctrl-R", "search in the old prompts"),
    (
        "Up, Down",
        "old prompts; one that still waits is taken back",
    ),
    ("Tab", "complete commands and file names"),
    ("Ctrl-O", "fold, copy and select with the keyboard"),
    (
        "PageUp, PageDown",
        "scroll, as Ctrl-Home, Ctrl-End and the wheel do",
    ),
    ("Ctrl-L", "draw again"),
    ("Click", "on the status line: show more or change a setting"),
];

/// Our command in this prompt. `None` if it is for the agent: also with a space in
/// front, for a command of the agent with the same name. The error is for the user.
pub fn parse(prompt: &str) -> Option<Result<Own, String>> {
    let line = prompt.strip_prefix('/')?.trim_end();
    // The only one with more than a line: it is a prompt.
    if let Some(text) = line.strip_prefix("btw")
        && (text.is_empty() || text.starts_with(char::is_whitespace))
    {
        return Some(Ok(Own::Btw(text.trim().into())));
    }
    if line.contains('\n') {
        return None;
    }
    let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
    let rest = rest.trim();
    let text = (!rest.is_empty()).then(|| rest.to_string());
    let alone = |command: Own| match &text {
        None => Ok(command),
        Some(_) => Err(format!("/{name} takes nothing after it")),
    };
    Some(match name {
        "help" => alone(Own::Help),
        "quit" => alone(Own::Quit),
        "new" => alone(Own::New),
        "options" => alone(Own::Options),
        "agents" => alone(Own::Agents),
        "stop" => alone(Own::Stop),
        "status" => alone(Own::Status),
        "restart" => alone(Own::Restart),
        "version" => alone(Own::Version),
        "mode" => Ok(Own::Option("mode", text)),
        "sandbox" => Ok(Own::Option("sandbox", text)),
        "model" => Ok(Own::Option("model", text)),
        "effort" => Ok(Own::Option("thought_level", text)),
        "thinking" => match rest {
            "" => Ok(Own::Thinking(None)),
            "on" => Ok(Own::Thinking(Some(true))),
            "off" => Ok(Own::Thinking(Some(false))),
            _ => Err("use /thinking on or /thinking off".into()),
        },
        "save" => Ok(Own::Save(text)),
        "find" => text.map(Own::Find).ok_or("use /find TEXT".into()),
        "sessions" => match rest {
            "" => Ok(Own::Sessions { all: false }),
            "all" => Ok(Own::Sessions { all: true }),
            _ => Err("use /sessions or /sessions all".into()),
        },
        "copy" => match rest {
            "" => Ok(Own::Copy { code: false }),
            "code" => Ok(Own::Copy { code: true }),
            _ => Err("use /copy or /copy code".into()),
        },
        _ => return None,
    })
}

/// The names of our commands, with the slash.
pub fn names() -> Vec<&'static str> {
    let names = HELP.iter().filter_map(|(name, _)| name.split(' ').next());
    names.chain(["/help"]).collect()
}

/// The list for `/help`, and what choosing an item types.
pub fn help(state: &State) -> Vec<(Item, Option<String>)> {
    let item = |name: &str, what: &str| Item {
        name: format!("{name:<18}"),
        // One line for each, some are long.
        detail: what.lines().next().unwrap_or_default().into(),
    };
    let ours = HELP.iter().map(|(name, what)| {
        // With a space if there can be more.
        let text = match name.split_once(' ') {
            Some((command, _)) => format!("{command} "),
            None => name.to_string(),
        };
        (item(name, what), Some(text))
    });
    // One that both have is ours: what is typed goes to us.
    let own = names();
    let theirs = state.commands.iter();
    let theirs = theirs.filter(|command| !own.contains(&format!("/{}", command.name).as_str()));
    let theirs = theirs.map(|command| {
        let hint = command.hint.as_deref().unwrap_or_default();
        let name = format!("/{} {hint}", command.name);
        let what = format!("(agent) {}", command.description);
        (item(&name, &what), Some(format!("/{} ", command.name)))
    });
    let run = "run it yourself, without a question or sandbox; the agent reads the output with \
               your next prompt";
    let run = (state.features.run).then(|| (item("!COMMAND", run), Some("!".to_string())));
    let keys = KEYS.iter().map(|(name, what)| (item(name, what), None));
    ours.chain(theirs).chain(run).chain(keys).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AgentCommand;

    #[test]
    fn ours_and_theirs() {
        assert_eq!(parse("/quit"), Some(Ok(Own::Quit)));
        assert_eq!(parse("/quit \n"), Some(Ok(Own::Quit)));
        assert_eq!(parse("/copy  code"), Some(Ok(Own::Copy { code: true })));
        let mode = Own::Option("mode", Some("smart approve".into()));
        assert_eq!(parse("/mode smart approve"), Some(Ok(mode)));
        let save = Own::Save(Some("a b.md".into()));
        assert_eq!(parse("/save a b.md"), Some(Ok(save)));
        let btw = |text: &str| Some(Ok(Own::Btw(text.into())));
        assert_eq!(parse("/btw a\nb "), btw("a\nb"));
        assert_eq!((parse("/btw"), parse("/btw\na")), (btw(""), btw("a")));
        assert_eq!(parse("/btwice"), None);
        let find = Own::Find("a  b".into());
        assert_eq!(parse("/find  a  b "), Some(Ok(find)));
        for wrong in [
            "/find",
            "/quit now",
            "/copy x",
            "/sessions x",
            "/thinking x",
        ] {
            assert!(matches!(parse(wrong), Some(Err(_))), "{wrong}");
        }
        for theirs in [
            "quit",
            " /quit",
            "/quit\nnow",
            "/unknown",
            "/",
            "/quitter",
            "/etc/hosts is odd",
        ] {
            assert_eq!(parse(theirs), None, "{theirs}");
        }
    }

    /// Such as /version, which our own agent has for editors.
    #[test]
    fn what_both_have_is_listed_once() {
        let mut state = State::new("/".into());
        state.commands = ["version", "skills"]
            .map(|name| AgentCommand {
                name: name.into(),
                description: String::new(),
                hint: None,
            })
            .into();
        let items = help(&state).into_iter().map(|(item, _)| item.name);
        let names: Vec<String> = items.map(|name| name.trim().into()).collect();
        let count = |name: &str| names.iter().filter(|n| *n == name).count();
        assert_eq!((count("/version"), count("/skills")), (1, 1));
    }

    #[test]
    fn every_command_in_the_help_works() {
        for (name, _) in HELP {
            // What is in brackets may be left out.
            let name = name.split(" [").next().unwrap();
            assert!(matches!(parse(name), Some(Ok(_))), "{name}");
        }
    }
}
