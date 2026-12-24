//! A task for a helper. The session does the work, see `harness/agent.rs`: a tool has no
//! model.

use serde_json::{Value, json};

use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, text_of};
use crate::model::ToolKind;

pub const NAME: &str = "agent";

pub struct Agent(Spec);

impl Agent {
    pub fn new() -> Self {
        Self(Spec {
            name: NAME.into(),
            description: "Let a helper search the project and answer a question. Only its answer \
                          comes back, so use it for broad searches whose details you do not need. \
                          It can read and search, and knows only the task: say all that matters."
                .into(),
            input: json!({
                "type": "object",
                "properties": {"task": {"type": "string"}},
                "required": ["task"],
                "additionalProperties": false
            }),
            kind: ToolKind::Search,
        })
    }
}

pub fn task(args: &Value) -> &str {
    text_of(args, "task").trim()
}

impl Tool for Agent {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn view(&self, args: &Value, _: &Place) -> Intent {
        let task = task(args);
        let line = task.lines().next().unwrap_or_default();
        Intent {
            input: vec![("task".into(), task.into())],
            // It only does what needs no question.
            ..Intent::new(format!("Helper: {line}"), Need::Nothing)
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        if task(args).is_empty() {
            return Err(ToolError("The task is empty.".into()));
        }
        Ok(self.view(args, place))
    }

    fn run(&self, _: &Value, _: &Intent, _: &Job) -> Result<Output, ToolError> {
        // The session does not come here.
        Err(ToolError("There is no helper here.".into()))
    }
}
