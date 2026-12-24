//! The steps of longer work. The tool does nothing: the plan is in its arguments, and the
//! loop shows it to the user.

use serde_json::{Value, json};

use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, text_of};
use crate::model::{PlanEntry, PlanState, ToolKind};

pub const NAME: &str = "plan";

const MAX_STEPS: usize = 50;

/// What it can be, as models know it from other programs.
const STATES: [(&str, PlanState); 3] = [
    ("pending", PlanState::Pending),
    ("in_progress", PlanState::Running),
    ("completed", PlanState::Completed),
];

pub struct Plan(Spec);

impl Plan {
    pub fn new() -> Self {
        Self(Spec {
            name: NAME.into(),
            description: "Write down the steps of work that has more than two or three, and \
                          again when one is done. Each call has the whole plan. The user sees it."
                .into(),
            input: json!({
                "type": "object",
                "properties": {
                    "steps": {"type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "step": {"type": "string"},
                            "status": {"type": "string", "enum": STATES.map(|(name, _)| name)}
                        },
                        "required": ["step", "status"],
                        "additionalProperties": false
                    }}
                },
                "required": ["steps"],
                "additionalProperties": false
            }),
            kind: ToolKind::Think,
        })
    }
}

/// The plan in the arguments of a call.
pub fn entries(args: &Value) -> Vec<PlanEntry> {
    let steps = args.get("steps").and_then(Value::as_array);
    let entry = |step: &Value| {
        let status = text_of(step, "status");
        let state = STATES.iter().find(|(name, _)| *name == status);
        PlanEntry {
            text: text_of(step, "step").trim().into(),
            state: state.map_or(PlanState::Pending, |(_, state)| *state),
        }
    };
    steps.into_iter().flatten().map(entry).collect()
}

/// What is left to do.
pub fn open(plan: &[PlanEntry]) -> usize {
    let is_open = |entry: &&PlanEntry| entry.state != PlanState::Completed;
    plan.iter().filter(is_open).count()
}

/// For the model, when it has forgotten the call.
pub fn text(plan: &[PlanEntry]) -> String {
    let name = |state| STATES.iter().find(|(_, known)| *known == state);
    let line = |entry: &PlanEntry| {
        let status = name(entry.state).map_or("", |(name, _)| name);
        format!("- {} ({status})\n", entry.text)
    };
    plan.iter().map(line).collect()
}

fn summary(plan: &[PlanEntry]) -> String {
    format!("{} of {} steps done", plan.len() - open(plan), plan.len())
}

impl Tool for Plan {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn view(&self, args: &Value, _: &Place) -> Intent {
        let title = format!("Plan: {}", summary(&entries(args)));
        Intent::new(title, Need::Nothing)
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let plan = entries(args);
        if plan.iter().any(|entry| entry.text.is_empty()) {
            return Err(ToolError("A step has no text.".into()));
        }
        if plan.len() > MAX_STEPS {
            let text = format!("At most {MAX_STEPS} steps. Put small ones together.");
            return Err(ToolError(text));
        }
        Ok(self.view(args, place))
    }

    fn run(&self, args: &Value, _: &Intent, _: &Job) -> Result<Output, ToolError> {
        Ok(Output::text(format!("Noted, {}.", summary(&entries(args)))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::{Project, run};

    #[test]
    fn plans() {
        let p = Project::new();
        let step = |step: &str, status: &str| json!({"step": step, "status": status});
        let args = json!({"steps": [
            step("a", "completed"), step(" b\n", "in_progress"), step("c", "pending")]});
        let output = run("plan", args.clone(), &p.place).unwrap();
        assert_eq!(output.text, "Noted, 1 of 3 steps done.");
        let plan = entries(&args);
        assert_eq!(open(&plan), 2);
        assert_eq!(
            text(&plan),
            "- a (completed)\n- b (in_progress)\n- c (pending)\n"
        );
        assert!(run("plan", json!({"steps": []}), &p.place).is_ok());
        let long = vec![step("a", "pending"); MAX_STEPS + 1];
        for steps in [json!([step(" ", "pending")]), long.into()] {
            assert!(run("plan", json!({"steps": steps}), &p.place).is_err());
        }
    }
}
