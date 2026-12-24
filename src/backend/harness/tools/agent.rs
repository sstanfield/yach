//! A task for a helper. The session does the work, see `harness/agent.rs`: a tool has no
//! model.

use serde_json::{Value, json};

use super::{Intent, Job, Known, Need, Output, Place, Spec, Tool, ToolError, text_of};
use crate::model::ToolKind;

pub const NAME: &str = "agent";

/// A helper with a model of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// The names of its models. Without any it has that of the session.
    pub models: Vec<String>,
    pub pick: Pick,
    /// Used if the model has it.
    pub effort: Option<String>,
    /// What it is good for, so that the model can choose.
    pub description: String,
    /// It gets the tasks that name nobody.
    pub is_default: bool,
    /// It changes files, in a copy of the project.
    pub writes: bool,
}

/// How a helper takes one of its models.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pick {
    /// The one that has the least to do, and each in its turn if that is the same.
    #[default]
    Free,
    /// Each in its turn, also if another one is free.
    Turns,
    /// The first one with a free place.
    Order,
}

impl Entry {
    pub fn new(name: &str, model: &str, description: &str) -> Self {
        Self {
            name: name.into(),
            models: vec![model.into()],
            pick: Pick::default(),
            effort: None,
            description: description.into(),
            is_default: false,
            writes: false,
        }
    }
}

const LOOKS: &str = "Let a helper search the project and answer a question. Only its answer comes \
                     back: for broad searches whose details you do not need. It knows only the \
                     task, and can write only to $TMPDIR.";

const WRITES: &str = "One with (writes) can also change files and run commands, in a copy of the \
                      project: its changes come into the project when it is done, not committed. \
                      Several can work at once on different files.";

pub struct Agent {
    spec: Spec,
    /// The helper for a task that names nobody.
    default: Option<String>,
}

impl Agent {
    pub fn new(helpers: &[Entry]) -> Self {
        let default = helpers.iter().find(|one| one.is_default);
        let default = default.map(|one| one.name.clone());
        let about = "Go on meanwhile, its answer comes by itself";
        let mut fields = json!({"task": {"type": "string"},
                                "background": {"type": "boolean", "description": about}});
        if !helpers.is_empty() {
            let names: Vec<_> = helpers.iter().map(|one| one.name.as_str()).collect();
            let about = helpers.iter().map(|one| {
                let writes = if one.writes { " (writes)" } else { "" };
                format!("{}{writes}: {}", one.name, one.description)
            });
            let about = about.collect::<Vec<_>>().join("; ");
            let other = default.as_deref().unwrap_or("one like you");
            let about = format!("Who does it. {about}. Without it {other}");
            fields["helper"] = json!({"type": "string", "enum": names, "description": about});
        }
        let spec = Spec {
            name: NAME.into(),
            description: match helpers.iter().any(|one| one.writes) {
                false => LOOKS.into(),
                true => format!("{LOOKS} {WRITES}"),
            },
            input: json!({
                "type": "object",
                "properties": fields,
                "required": ["task"],
                "additionalProperties": false
            }),
            kind: ToolKind::Agent,
        };
        Self { spec, default }
    }
}

/// How the result of a call begins that did not wait.
pub const STARTED: &str = "The helper has started";
const COMES: &str = "Its answer comes by itself, however long it takes. Go on with other work, and \
                     do not do the same. If nothing is left use job with wait, or end your answer.";

pub fn started(id: usize) -> String {
    format!("{STARTED} as job {id}. {COMES}")
}

/// The model wanted to wait for it, but something else for it came first.
pub fn goes_on(id: usize) -> String {
    format!(
        "{STARTED} as job {id}, and now goes on in the background: something else came first. {COMES}"
    )
}

/// The number in such a result, or in that of a command.
pub fn number_in(result: &str) -> Option<usize> {
    let rest = result.lines().next()?.split_once(" as job ")?.1;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest.get(..end)?.parse().ok()
}

/// Why another helper does not start. `is_sure`: it is word by word the same task.
pub fn is_done_already(id: usize, is_sure: bool) -> String {
    let (what, more) = match is_sure {
        true => ("works on the same task already", ""),
        false => (
            "seems to work on the same already",
            " If this is something else, call it again as it is.",
        ),
    };
    format!(
        "Not started: helper job {id} {what}. Its answer is not lost, it comes when it is done. Use \
         job to wait for it or to see what it does.{more}"
    )
}

pub const GONE: &str = "It has no answer: yach was started again before it was done.";

/// What the user sees of a task. The model only if it is one of several.
pub fn title(helper: Option<&str>, model: Option<&str>, task: &str) -> String {
    let name = helper.map(|name| format!(" {name}")).unwrap_or_default();
    let model = model.map(|name| format!(" ({name})")).unwrap_or_default();
    let line = task.lines().next().unwrap_or_default();
    format!("Helper{name}{model}: {line}")
}

/// What a helper has to do.
#[derive(Debug, Clone)]
pub struct Task {
    pub text: String,
    /// `None` if the call does not say it.
    pub helper: Option<String>,
    pub is_background: bool,
}

/// The task, if a call has one that a helper can start with.
pub fn of(known: &Result<Known, ToolError>) -> Option<Task> {
    let (tool, args) = known.as_ref().ok()?;
    (tool.spec().name == NAME && !task(args).is_empty()).then(|| Task {
        text: task(args).into(),
        helper: helper(args).map(str::to_string),
        is_background: args.get("background") == Some(&Value::Bool(true)),
    })
}

/// The task in the arguments that a session has kept.
pub fn task_in(arguments: &str) -> String {
    let args = serde_json::from_str(arguments).unwrap_or_default();
    short(task(&args))
}

/// As much of a task as tells it from others.
pub fn short(task: &str) -> String {
    let line = task.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(200) {
        Some((at, _)) => format!("{}...", &line[..at]),
        None => line,
    }
}

fn helper(args: &Value) -> Option<&str> {
    args.get("helper").and_then(Value::as_str)
}

pub fn task(args: &Value) -> &str {
    text_of(args, "task").trim()
}

impl Tool for Agent {
    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn view(&self, args: &Value, _: &Place) -> Intent {
        let task = task(args);
        let mut input = vec![("task".into(), task.into())];
        let name = helper(args).or(self.default.as_deref());
        if let Some(name) = name {
            input.push(("helper".into(), name.into()));
        }
        Intent {
            input,
            // It only does what needs no question.
            ..Intent::new(title(name, None, task), Need::Nothing)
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
