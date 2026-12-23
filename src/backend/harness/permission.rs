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
        "asks before every command and change, and before it reads outside of the project",
    ),
    (
        Mode::Auto,
        "auto",
        // yach cannot know whether it is in a container.
        "auto (yach set no sandbox)",
        "never asks: runs every command, changes files of the project, and refuses others",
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
const ALL: &str = "all";
const NO: &str = "no";

/// What the user has allowed in this session.
#[derive(Debug, Default)]
pub struct Rules {
    all: BTreeSet<&'static str>,
    /// Exactly this command, or this file.
    same: BTreeSet<(&'static str, String)>,
}

/// What an "always" is about. `write` and `edit` do the same to a file. Everything outside
/// of the project is apart: who allows changes in it has not thought of that.
fn group(need: &Need) -> Option<&'static str> {
    Some(match need {
        Need::Nothing => return None,
        Need::Run => "run",
        Need::ReadOutside(_) => "read outside",
        Need::Write => "write",
        Need::WriteOutside(_) => "write outside",
    })
}

impl Rules {
    pub fn decide(&self, mode: Mode, intent: &Intent) -> Decision {
        let Some(group) = group(&intent.need) else {
            return Decision::Run;
        };
        let allowed =
            || self.all.contains(group) || self.same.contains(&(group, intent.exact.clone()));
        match (&intent.need, mode) {
            (Need::Nothing | Need::Run | Need::Write, Mode::Auto) => Decision::Run,
            _ if allowed() => Decision::Run,
            (_, Mode::Ask) => Decision::Ask,
            (Need::ReadOutside(why) | Need::WriteOutside(why), Mode::Auto) => Decision::Refuse(
                format!("Not allowed: {why}. Nobody is there to ask. Go on without it."),
            ),
        }
    }

    /// Take an answer, one of [`options`]. Whether it may run.
    pub fn answer(&mut self, option: Option<&str>, intent: &Intent) -> bool {
        let Some(group) = group(&intent.need) else {
            return true;
        };
        match option {
            Some(ONCE) => true,
            Some(SAME) => {
                self.same.insert((group, intent.exact.clone()));
                true
            }
            Some(ALL) => {
                self.all.insert(group);
                true
            }
            _ => false,
        }
    }
}

/// The answers to choose from.
pub fn options(intent: &Intent) -> Vec<PermissionOption> {
    let (same, all) = match intent.need {
        Need::Run => ("Allow exactly this command", Some("Allow every command")),
        Need::Write => (
            "Allow changes to this file",
            Some("Allow changes to all files of the project"),
        ),
        Need::WriteOutside(_) => ("Allow changes to this file", None),
        // There is no question.
        Need::Nothing => return Vec::new(),
        Need::ReadOutside(_) => (
            "Allow to read exactly this",
            Some("Allow to read everything"),
        ),
    };
    let always = PermissionKind::AllowAlways;
    let until = |text: &str| format!("{text} until yach ends");
    let mut options = vec![
        (ONCE, "Allow once".to_string(), PermissionKind::AllowOnce),
        (SAME, until(same), always),
    ];
    options.extend(all.map(|all| (ALL, until(all), always)));
    options.push((NO, "Reject".into(), PermissionKind::RejectOnce));
    let option = |(id, name, kind): (&str, String, _)| PermissionOption {
        id: id.into(),
        name,
        kind,
    };
    options.into_iter().map(option).collect()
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
        let why = || "it is outside".to_string();
        for (need, ask, auto) in [
            (Need::Nothing, "run", "run"),
            (Need::Run, "ask", "run"),
            (Need::Write, "ask", "run"),
            (Need::ReadOutside(why()), "ask", "refuse"),
            (Need::WriteOutside(why()), "ask", "refuse"),
        ] {
            for (mode, expected) in [(Mode::Ask, ask), (Mode::Auto, auto)] {
                let got = match rules.decide(mode, &intent(need.clone(), "x")) {
                    Decision::Run => "run",
                    Decision::Ask => "ask",
                    Decision::Refuse(_) => "refuse",
                };
                assert_eq!(got, expected, "{need:?} {mode:?}");
            }
        }
    }

    #[test]
    fn what_always_covers() {
        let mut rules = Rules::default();
        let ls = intent(Need::Run, "ls");
        for no in [None, Some("no"), Some("other")] {
            assert!(!rules.answer(no, &ls));
        }
        assert!(rules.answer(Some("yes"), &ls));
        assert_eq!(rules.decide(Mode::Ask, &ls), Decision::Ask, "only once");
        assert!(rules.answer(Some("same"), &ls));
        assert_eq!(rules.decide(Mode::Ask, &ls), Decision::Run);
        // Not a longer one, and nothing of another kind.
        for (need, other) in [
            (Need::Run, "ls; rm x"),
            (Need::Run, "ls "),
            (Need::Write, "ls"),
        ] {
            assert_eq!(
                rules.decide(Mode::Ask, &intent(need, other)),
                Decision::Ask,
                "{other}"
            );
        }
        assert!(rules.answer(Some("all"), &ls));
        assert_eq!(
            rules.decide(Mode::Ask, &intent(Need::Run, "rm x")),
            Decision::Run
        );

        // All files of the project, and none outside.
        assert!(rules.answer(Some("all"), &intent(Need::Write, "a")));
        assert_eq!(
            rules.decide(Mode::Ask, &intent(Need::Write, "b")),
            Decision::Run
        );
        let outside = |path| intent(Need::WriteOutside(String::new()), path);
        assert_eq!(rules.decide(Mode::Ask, &outside("/a")), Decision::Ask);
        assert!(rules.answer(Some("same"), &outside("/a")));
        assert_eq!(rules.decide(Mode::Ask, &outside("/a")), Decision::Run);
        assert_eq!(rules.decide(Mode::Ask, &outside("/b")), Decision::Ask);

        let ids = |intent| {
            options(intent)
                .into_iter()
                .map(|o| o.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&ls), ["yes", "same", "all", "no"]);
        assert_eq!(ids(&outside("/a")), ["yes", "same", "no"]);
    }
}
