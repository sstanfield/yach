//! What may happen without a question.
//!
//! This is no protection from a command that wants to do harm: a sandbox is. It decides
//! when the user is asked.

use std::collections::BTreeSet;

use super::tools::{Intent, Need};
use crate::model::{Choice, PermissionKind, PermissionOption, SessionOption};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Ask,
    /// Never waits for the user.
    Auto,
}

/// The modes, their values, names and what they do.
const MODES: [(Mode, &str, &str, &str); 2] = [
    (
        Mode::Ask,
        "ask",
        "ask",
        "asks before every command, and before it reads outside of the project",
    ),
    (
        Mode::Auto,
        "auto",
        // yach cannot know whether it is in a container.
        "auto (yach set no sandbox)",
        "never asks: runs every command, and refuses to read outside of the project",
    ),
];

impl Mode {
    pub fn from_value(value: &str) -> Option<Self> {
        MODES
            .iter()
            .find(|(_, v, ..)| *v == value)
            .map(|(mode, ..)| *mode)
    }
}

/// The modes as a setting of the session.
pub fn option(now: Mode) -> SessionOption {
    let current = MODES.iter().find(|(mode, ..)| *mode == now);
    SessionOption {
        id: "mode".into(),
        name: "Mode".into(),
        category: Some("mode".into()),
        current: current.map_or("", |(_, value, ..)| value).into(),
        choices: MODES
            .iter()
            .map(|(_, value, name, description)| Choice {
                value: (*value).into(),
                name: (*name).into(),
                description: Some((*description).into()),
            })
            .collect(),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Run,
    Ask,
    /// And what to tell the model.
    Refuse(String),
}

/// Ids of the answers.
const ONCE: &str = "yes";
const SAME: &str = "same";
const TOOL: &str = "tool";
const NO: &str = "no";

/// What the user has allowed in this session.
#[derive(Debug, Default)]
pub struct Rules {
    tools: BTreeSet<&'static str>,
    /// A tool, and exactly what it does.
    same: BTreeSet<(&'static str, String)>,
}

impl Rules {
    pub fn decide(&self, mode: Mode, tool: &'static str, intent: &Intent) -> Decision {
        let allowed =
            || self.tools.contains(tool) || self.same.contains(&(tool, intent.exact.clone()));
        match (&intent.need, mode) {
            (Need::Nothing, _) | (Need::Run, Mode::Auto) => Decision::Run,
            _ if allowed() => Decision::Run,
            (_, Mode::Ask) => Decision::Ask,
            (Need::ReadOutside(why), Mode::Auto) => Decision::Refuse(format!(
                "Not allowed: {why}. Nobody is there to ask. Go on without it."
            )),
        }
    }

    /// Take an answer. Whether it may run.
    pub fn answer(&mut self, option: Option<&str>, tool: &'static str, intent: &Intent) -> bool {
        match option {
            Some(ONCE) => true,
            Some(SAME) => {
                self.same.insert((tool, intent.exact.clone()));
                true
            }
            Some(TOOL) => {
                self.tools.insert(tool);
                true
            }
            _ => false,
        }
    }
}

/// The answers to choose from.
pub fn options(tool: &str, intent: &Intent) -> Vec<PermissionOption> {
    let same = match intent.need {
        Need::Run => "Allow exactly this command until yach ends",
        _ => "Allow exactly this path until yach ends",
    };
    let all = match intent.need {
        Need::Run => "Allow every command until yach ends".to_string(),
        _ => format!("Allow {tool} everywhere until yach ends"),
    };
    [
        (ONCE, "Allow once".to_string(), PermissionKind::AllowOnce),
        (SAME, same.into(), PermissionKind::AllowAlways),
        (TOOL, all, PermissionKind::AllowAlways),
        (NO, "Reject".into(), PermissionKind::RejectOnce),
    ]
    .into_iter()
    .map(|(id, name, kind)| PermissionOption {
        id: id.into(),
        name,
        kind,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(need: Need, exact: &str) -> Intent {
        Intent {
            need,
            exact: exact.into(),
            ..Intent::default()
        }
    }

    #[test]
    fn who_is_asked() {
        let rules = Rules::default();
        let run = intent(Need::Run, "ls");
        let outside = intent(Need::ReadOutside("it is outside".into()), "/etc/x");
        let free = intent(Need::Nothing, "a");
        assert_eq!(rules.decide(Mode::Ask, "shell", &run), Decision::Ask);
        assert_eq!(rules.decide(Mode::Auto, "shell", &run), Decision::Run);
        assert_eq!(rules.decide(Mode::Ask, "read", &outside), Decision::Ask);
        assert!(matches!(
            rules.decide(Mode::Auto, "read", &outside),
            Decision::Refuse(_)
        ));
        for mode in [Mode::Ask, Mode::Auto] {
            assert_eq!(rules.decide(mode, "read", &free), Decision::Run);
        }
    }

    #[test]
    fn what_always_covers() {
        let mut rules = Rules::default();
        let ls = intent(Need::Run, "ls");
        for no in [None, Some("no"), Some("other")] {
            assert!(!rules.answer(no, "shell", &ls));
        }
        assert!(rules.answer(Some("yes"), "shell", &ls));
        assert_eq!(
            rules.decide(Mode::Ask, "shell", &ls),
            Decision::Ask,
            "only once"
        );
        assert!(rules.answer(Some("same"), "shell", &ls));
        assert_eq!(rules.decide(Mode::Ask, "shell", &ls), Decision::Run);
        // Not a longer one, and not another tool.
        for (tool, other) in [("shell", "ls; rm x"), ("shell", "ls "), ("read", "ls")] {
            let decision = rules.decide(Mode::Ask, tool, &intent(Need::Run, other));
            assert_eq!(decision, Decision::Ask, "{tool} {other}");
        }
        assert!(rules.answer(Some("tool"), "shell", &ls));
        assert_eq!(
            rules.decide(Mode::Ask, "shell", &intent(Need::Run, "rm x")),
            Decision::Run
        );
        // Every answer that can be chosen is known, and one of them is no.
        let ids: Vec<_> = options("shell", &ls).into_iter().map(|o| o.id).collect();
        assert_eq!(ids, ["yes", "same", "tool", "no"]);
    }
}
