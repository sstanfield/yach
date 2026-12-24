//! What may happen without a question.
//!
//! This is no protection from a command that wants to do harm: a sandbox is. It decides
//! when the user is asked.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::tools::{Intent, Need, files};
use crate::model::{Choice, PermissionKind, PermissionOption, SessionOption};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Look and think. No file is changed, whatever was allowed before.
    Plan,
    #[default]
    Ask,
    /// As `Ask`, but files of the project are changed without a question.
    Edit,
    /// Works without the user, and asks only about what is outside of its place.
    Auto,
}

/// The modes, their values, names and what they do.
const MODES: [(Mode, &str, &str, &str); 4] = [
    (
        Mode::Plan,
        "plan",
        "plan",
        "reads and makes a plan, changes no files, and asks before every command",
    ),
    (
        Mode::Ask,
        "ask",
        "ask",
        "asks before every command and change, and before it reads outside of the project",
    ),
    (
        Mode::Edit,
        "edit",
        "edit",
        "changes files of the project, asks before every command and about other files",
    ),
    (
        Mode::Auto,
        "auto",
        "auto",
        "runs every command and changes files of the project, asks only about other files",
    ),
];

impl Mode {
    /// As in the configuration.
    pub fn name(self) -> &'static str {
        let own = MODES.iter().find(|(mode, ..)| *mode == self);
        own.map_or("", |(_, value, ..)| value)
    }

    pub fn from_value(value: &str) -> Option<Self> {
        MODES
            .iter()
            .find(|(_, v, ..)| *v == value)
            .map(|(mode, ..)| *mode)
    }
}

/// The modes as a setting of the session.
pub fn option(now: Mode) -> SessionOption {
    SessionOption {
        id: "mode".into(),
        name: "Mode".into(),
        category: Some("mode".into()),
        current: now.name().into(),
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
    Refuse(&'static str),
}

/// Ids of the answers.
const ONCE: &str = "yes";
const SAME: &str = "same";
const ALL: &str = "all";
/// To read all of a directory.
pub const DIR: &str = "dir";
/// To work in a directory as in the project.
pub const PROJECT: &str = "project";
const NO: &str = "no";

/// What the user has allowed in this session. Its helpers have the same one: an "always" that
/// one of them got holds for all.
#[derive(Debug, Clone, Default)]
pub struct Rules(Arc<Mutex<Allowed>>);

#[derive(Debug, Default)]
struct Allowed {
    all: BTreeSet<&'static str>,
    /// Exactly this command, or this file.
    same: BTreeSet<(&'static str, String)>,
    /// To read all of them.
    dirs: Vec<PathBuf>,
}

/// What an "always" is about. `write` and `edit` do the same to a file. Everything outside
/// of the project is apart: who allows changes in it has not thought of that.
fn group(need: &Need) -> Option<&'static str> {
    Some(match need {
        Need::Nothing => return None,
        Need::Run => "run",
        Need::Use => "use",
        Need::ReadOutside(_) => "read outside",
        Need::Write => "write",
        Need::WriteOutside(_) => "write outside",
    })
}

impl Rules {
    fn lock(&self) -> MutexGuard<'_, Allowed> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn decide(&self, mode: Mode, intent: &Intent) -> Decision {
        let Some(group) = group(&intent.need) else {
            return Decision::Run;
        };
        let allowed = || {
            let known = self.lock();
            let is_open = matches!(intent.need, Need::ReadOutside(_))
                && files::why_secret(&intent.title, &intent.path).is_none()
                && known.dirs.iter().any(|dir| intent.path.starts_with(dir));
            is_open
                || known.all.contains(group)
                || known.same.contains(&(group, intent.exact.clone()))
        };
        match (&intent.need, mode) {
            (Need::Write | Need::WriteOutside(_), Mode::Plan) => Decision::Refuse(
                "Not allowed: the user wants a plan first, so no file is changed. Say what you \
                 would change. The user switches the mode when it is good.",
            ),
            (Need::Nothing | Need::Run | Need::Use | Need::Write, Mode::Auto) => Decision::Run,
            (Need::Write, Mode::Edit) => Decision::Run,
            _ if allowed() => Decision::Run,
            _ => Decision::Ask,
        }
    }

    /// Take an answer, one of [`options`]. Whether it may run. What it opens is up to the
    /// session.
    pub fn answer(&self, option: Option<&str>, intent: &Intent) -> bool {
        let Some(group) = group(&intent.need) else {
            return true;
        };
        match option {
            Some(DIR) => {
                self.lock().dirs.extend(intent.dir.clone());
                true
            }
            Some(ONCE | PROJECT) => true,
            Some(SAME) => {
                self.lock().same.insert((group, intent.exact.clone()));
                true
            }
            Some(ALL) => {
                self.lock().all.insert(group);
                true
            }
            _ => false,
        }
    }
}

/// The answers to choose from.
pub fn options(intent: &Intent) -> Vec<PermissionOption> {
    let dir = intent.dir.as_ref().map(|dir| dir.display());
    // A secret stays one in a directory that is open.
    let is_secret = files::why_secret("", &intent.path).is_some();
    let dir = dir.filter(|_| !is_secret);
    let (same, all) = match intent.need {
        Need::Run => ("Allow exactly this command", Some("Allow every command")),
        // Not all of them: each can do something else.
        Need::Use => ("Allow every use of this tool", None),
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
    let until = |text: &str| format!("{text} in this session");
    let mut options = vec![(ONCE, "Allow once".to_string(), PermissionKind::AllowOnce)];
    match (&intent.need, dir) {
        (Need::ReadOutside(_), Some(dir)) => {
            options.push((DIR, until(&format!("Allow to read all of {dir}")), always));
        }
        (Need::WriteOutside(_), Some(dir)) => options.extend([
            (SAME, until(same), always),
            (PROJECT, format!("Add {dir} as a project"), always),
        ]),
        _ => options.push((SAME, until(same), always)),
    }
    options.extend(all.map(|all| (ALL, until(all), always)));
    options.push((NO, "Reject".into(), PermissionKind::RejectOnce));
    made(options)
}

/// The same when a helper brings all its changes at once.
pub fn options_for_changes() -> Vec<PermissionOption> {
    let all = "Allow changes to all files of the project in this session";
    made(vec![
        (ONCE, "Allow once".into(), PermissionKind::AllowOnce),
        (ALL, all.into(), PermissionKind::AllowAlways),
        (NO, "Reject".into(), PermissionKind::RejectOnce),
    ])
}

fn made(options: Vec<(&str, String, PermissionKind)>) -> Vec<PermissionOption> {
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
            exact: exact.into(),
            ..Intent::new(String::new(), need)
        }
    }

    #[test]
    fn who_is_asked() {
        let rules = Rules::default();
        let why = || "it is outside".to_string();
        let modes = ["plan", "ask", "edit", "auto"].map(|mode| Mode::from_value(mode).unwrap());
        for (need, all) in [
            (Need::Nothing, ["run", "run", "run", "run"]),
            (Need::Run, ["ask", "ask", "ask", "run"]),
            (Need::Use, ["ask", "ask", "ask", "run"]),
            (Need::Write, ["refuse", "ask", "run", "run"]),
            (Need::ReadOutside(why()), ["ask", "ask", "ask", "ask"]),
            (Need::WriteOutside(why()), ["refuse", "ask", "ask", "ask"]),
        ] {
            for (mode, expected) in modes.into_iter().zip(all) {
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
        let rules = Rules::default();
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
        let plan = rules.decide(Mode::Plan, &intent(Need::Write, "a"));
        assert!(matches!(plan, Decision::Refuse(_)));
        assert_eq!(
            rules.decide(Mode::Ask, &intent(Need::Write, "b")),
            Decision::Run
        );
        let outside = |path| intent(Need::WriteOutside(String::new()), path);
        assert_eq!(rules.decide(Mode::Ask, &outside("/a")), Decision::Ask);
        assert!(rules.answer(Some("same"), &outside("/a")));
        assert_eq!(rules.decide(Mode::Ask, &outside("/a")), Decision::Run);
        assert_eq!(rules.decide(Mode::Ask, &outside("/b")), Decision::Ask);

        let ids = |intent: &Intent| -> Vec<String> {
            options(intent)
                .into_iter()
                .map(|o| o.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&ls), ["yes", "same", "all", "no"]);
        assert_eq!(ids(&outside("/a")), ["yes", "same", "no"]);
        // With a directory, unless it is a file with passwords.
        let with_dir = |need, path: &str| Intent {
            dir: Some("/d".into()),
            path: path.into(),
            ..intent(need, path)
        };
        let read = with_dir(Need::ReadOutside(String::new()), "/d/a");
        assert_eq!(ids(&read), ["yes", "dir", "all", "no"]);
        let write = with_dir(Need::WriteOutside(String::new()), "/d/a");
        assert_eq!(ids(&write), ["yes", "same", "project", "no"]);
        let secret = with_dir(Need::ReadOutside(String::new()), "/d/.env");
        assert_eq!(ids(&secret), ["yes", "same", "all", "no"]);
    }
}
