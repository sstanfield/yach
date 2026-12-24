//! The plan is ready, and another mode builds it. The session does the work: it asks the
//! user, and changes the mode and the model. Only there if the configuration wants it.

use serde_json::{Value, json};

use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, text_of};
use crate::model::{PermissionAnswer, PermissionKind, PermissionOption, ToolKind};

pub const NAME: &str = "hand_over";

/// The ids of the answers.
const ALL: &str = "all";
const ONLY_PLAN: &str = "plan";
const NO: &str = "no";

/// The start of the result if it is built.
pub const AGREED: &str = "The user agrees with the plan.";
const NOT_YET: &str = "Not yet: the user wants to go on with planning. End your answer with a \
                       question about what should be different.";
const NOBODY: &str = "Nobody has agreed, so it is not built now. End your answer.";

pub struct HandOver(Spec);

impl HandOver {
    pub fn new() -> Self {
        Self(Spec {
            name: NAME.into(),
            description: "In the plan mode only: give the finished plan to the user, and to the \
                          one who builds it. Not while a question is open"
                .into(),
            input: json!({
                "type": "object",
                "properties": {
                    "plan": {"type": "string",
                             "description": "All of it as Markdown: goal, decisions with the \
                                             reasons, steps with paths of files, how to test. \
                                             The builder may see nothing else"}
                },
                "required": ["plan"],
                "additionalProperties": false
            }),
            kind: ToolKind::Other,
        })
    }
}

pub fn plan(args: &Value) -> &str {
    text_of(args, "plan").trim()
}

/// The plan in a call that a session has kept.
pub fn plan_in(name: &str, arguments: &str) -> Option<String> {
    let args = serde_json::from_str(arguments).unwrap_or_default();
    (name == NAME && !plan(&args).is_empty()).then(|| plan(&args).into())
}

/// What the user can say. If the conversation does not fit there is only the plan.
pub fn options(fits: bool) -> Vec<PermissionOption> {
    let option = |id: &str, name: &str, kind| PermissionOption {
        id: id.into(),
        name: name.into(),
        kind,
    };
    let all = option(ALL, "Yes", PermissionKind::AllowOnce);
    let only = match fits {
        true => "Yes, with only the plan and my prompts",
        false => "Yes, with only the plan and my prompts: the rest does not fit",
    };
    let only = option(ONLY_PLAN, only, PermissionKind::AllowOnce);
    // Not as a no: `--print` would give it for a user who is not there.
    let no = option(NO, "No, go on with planning", PermissionKind::Unknown);
    match fits {
        true => vec![all, only, no],
        false => vec![only, no],
    }
}

/// Whether to build it with only the plan, or what the model gets to hear.
pub fn answer(answer: PermissionAnswer) -> Result<bool, String> {
    match answer {
        PermissionAnswer::Option(id) if id == ALL => Ok(false),
        PermissionAnswer::Option(id) if id == ONLY_PLAN => Ok(true),
        PermissionAnswer::Option(_) => Err(NOT_YET.into()),
        PermissionAnswer::Text(text) => Err(format!("Not yet. The user says: {text}")),
        PermissionAnswer::Cancelled => Err(NOBODY.into()),
    }
}

impl Tool for HandOver {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn view(&self, _: &Value, _: &Place) -> Intent {
        // The plan itself is in the transcript, where it can be read well.
        Intent::new("The plan is ready".into(), Need::Nothing)
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        if plan(args).is_empty() {
            return Err(ToolError("The plan is empty.".into()));
        }
        Ok(self.view(args, place))
    }

    fn run(&self, _: &Value, _: &Intent, _: &Job) -> Result<Output, ToolError> {
        // The session does not come here.
        Err(ToolError(NOBODY.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a clear yes builds something.
    #[test]
    fn who_agrees() {
        let option = |id: &str| answer(PermissionAnswer::Option(id.into()));
        assert_eq!((option(ALL), option(ONLY_PLAN)), (Ok(false), Ok(true)));
        assert!(option(NO).is_err() && option("x").is_err());
        assert!(answer(PermissionAnswer::Cancelled).is_err());
        let said = answer(PermissionAnswer::Text("yes, but".into()));
        assert!(said.unwrap_err().ends_with("The user says: yes, but"));
        let ids = |fits| -> Vec<String> { options(fits).into_iter().map(|o| o.id).collect() };
        assert_eq!(ids(true), [ALL, ONLY_PLAN, NO]);
        assert_eq!(ids(false), [ONLY_PLAN, NO]);
    }
}
