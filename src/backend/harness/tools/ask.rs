//! A question to the user. The session asks it, as it does for a permission: a tool cannot.

use serde_json::{Value, json};

use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, text_of};
use crate::model::{PermissionAnswer, PermissionKind, PermissionOption, ToolKind};

pub const NAME: &str = "ask";

/// Each one has a digit, and the user's own words need one too.
const MAX_CHOICES: usize = 6;

pub const NOBODY: &str = "Nobody answered, the user is away. Decide yourself what is best, or go on \
                          with something else. Say at the end what you assumed.";
const NO_ANSWER: &str = "The user gave no answer. Decide yourself what is best, and say what you \
                         assumed.";

pub struct Ask(Spec);

impl Ask {
    pub fn new() -> Self {
        Self(Spec {
            name: NAME.into(),
            description: "Ask the user something that only they can decide and that changes what \
                          you do next. Not for what you can find out, and not for permission."
                .into(),
            input: json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string"},
                    "choices": {"type": "array", "items": {"type": "string"},
                                "description": "Up to 6 short answers, the best one first. The \
                                                user can also write another one"}
                },
                "required": ["question"],
                "additionalProperties": false
            }),
            kind: ToolKind::Other,
        })
    }
}

pub fn question(args: &Value) -> String {
    text_of(args, "question").trim().into()
}

fn choices(args: &Value) -> Vec<&str> {
    let choices = args.get("choices").and_then(Value::as_array);
    let texts = choices.into_iter().flatten().filter_map(Value::as_str);
    texts.map(str::trim).collect()
}

/// The choices, their ids are their numbers.
pub fn options(args: &Value) -> Vec<PermissionOption> {
    let option = |(number, name): (usize, &str)| PermissionOption {
        id: number.to_string(),
        name: name.into(),
        // It allows nothing.
        kind: PermissionKind::Unknown,
    };
    choices(args).into_iter().enumerate().map(option).collect()
}

/// The answer, for the model.
pub fn result(args: &Value, answer: PermissionAnswer) -> String {
    let answer = match answer {
        PermissionAnswer::Text(text) => Some(text),
        PermissionAnswer::Option(id) => {
            let at = id.parse::<usize>().ok();
            at.and_then(|at| choices(args).get(at).map(|text| text.to_string()))
        }
        PermissionAnswer::Cancelled => None,
    };
    answer.map_or(NO_ANSWER.into(), |text| format!("The user answers: {text}"))
}

impl Tool for Ask {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn view(&self, args: &Value, _: &Place) -> Intent {
        let choices = choices(args);
        let mut input = vec![("question".to_string(), question(args))];
        if !choices.is_empty() {
            input.push(("choices".into(), choices.join(" / ")));
        }
        let question = question(args);
        let line = question.lines().next().unwrap_or_default();
        Intent {
            input,
            ..Intent::new(format!("Question: {line}"), Need::Nothing)
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let choices = choices(args);
        if question(args).is_empty() || choices.iter().any(|choice| choice.is_empty()) {
            return Err(ToolError("The question or a choice is empty.".into()));
        }
        if choices.len() > MAX_CHOICES {
            let text = format!("At most {MAX_CHOICES} choices. The user can write another answer.");
            return Err(ToolError(text));
        }
        Ok(self.view(args, place))
    }

    fn run(&self, _: &Value, _: &Intent, _: &Job) -> Result<Output, ToolError> {
        // The session does not come here. If it did nobody was asked.
        Err(ToolError(NO_ANSWER.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::{Project, tool};

    #[test]
    fn questions_and_answers() {
        let p = Project::new();
        let args = json!({"question": " Which one?\nThey differ.", "choices": ["a ", "b"]});
        let intent = tool("ask").plan(&args, &p.place).unwrap();
        assert_eq!(intent.title, "Question: Which one?");
        let ids: Vec<_> = options(&args).into_iter().map(|o| (o.id, o.name)).collect();
        assert_eq!(
            ids,
            [("0", "a"), ("1", "b")].map(|(a, b)| (a.into(), b.into()))
        );
        let answer = |answer| result(&args, answer);
        assert_eq!(
            answer(PermissionAnswer::Option("1".into())),
            "The user answers: b"
        );
        assert_eq!(
            answer(PermissionAnswer::Text("c".into())),
            "The user answers: c"
        );
        assert_eq!(answer(PermissionAnswer::Cancelled), NO_ANSWER);
        assert_eq!(answer(PermissionAnswer::Option("7".into())), NO_ANSWER);
        for args in [
            json!({"question": " "}),
            json!({"question": "a", "choices": [""]}),
            json!({"question": "a", "choices": vec!["b"; 7]}),
        ] {
            assert!(tool("ask").plan(&args, &p.place).is_err());
        }
    }
}
