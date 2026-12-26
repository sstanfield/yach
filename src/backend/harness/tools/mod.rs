//! What the model can do. A tool says what it would do, and the loop decides whether it
//! may: a tool never asks.

pub mod agent;
pub mod ask;
pub mod background;
mod command;
mod edit;
pub mod files;
mod glob;
pub mod handover;
pub mod mcp;
pub mod plan;
pub mod read;
pub mod search;
pub mod shell;
pub mod work;
mod write;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

pub use self::background::Jobs;
pub use self::command::Entry;
pub use self::files::Seen;
pub use self::shell::environment;
pub use self::write::need as need_to_write;
use super::image::Image;
use super::repair;
use super::sandbox::{Sandbox, State};
use crate::model::{Diff, Location, ToolKind};

/// The most lines and bytes of a result.
pub const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;

/// The most of a result with its notes, whatever the tool does.
const MAX_RESULT: usize = MAX_BYTES + 1024;

/// How often something that waits looks whether it was cancelled.
pub const TICK: Duration = Duration::from_millis(50);

/// The user has stopped the turn.
#[derive(Debug, Clone, Default)]
pub struct Cancel {
    is_cancelled: Arc<AtomicBool>,
    /// Those of the turn and of larger parts of it, for a part that can also end alone.
    wholes: Vec<Arc<AtomicBool>>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        let mut both = self.wholes.iter().chain([&self.is_cancelled]);
        both.any(|one| one.load(Ordering::Relaxed))
    }

    /// For a part of the turn.
    pub fn part(&self) -> Self {
        let mut wholes = self.wholes.clone();
        wholes.push(Arc::clone(&self.is_cancelled));
        Self {
            is_cancelled: Arc::default(),
            wholes,
        }
    }
}

/// Where a session works.
#[derive(Debug)]
pub struct Place {
    /// The project, without links in its path.
    pub cwd: PathBuf,
    /// It is a copy for a helper. The files of git belong to the project, so commands may not
    /// change them.
    pub is_copy: bool,
    /// It is the home directory, or above it: then nothing in it is free.
    pub is_home: bool,
    /// Projects that the user added. As the first one, but commands do not start there.
    pub others: Vec<PathBuf>,
    /// Those of them that the configuration has. The instructions say so from the start.
    pub configured: Vec<PathBuf>,
    /// More that may be read.
    pub readable: Vec<PathBuf>,
    /// For output that is too long for the model. `None` keeps nothing.
    pub outputs: Option<PathBuf>,
    /// For copies of it, in which helpers write.
    pub copies: Option<PathBuf>,
    /// For temporary files of the model, without links in its path. Its own, so nothing in
    /// there needs a question. Commands have it as `TMPDIR`.
    pub temp: Option<PathBuf>,
    /// Variables with keys, commands do not get them.
    pub hidden: Vec<String>,
    /// The id of the model at work. Commands have it as `YACH_MODEL`, for commit messages.
    pub model: String,
    pub sandbox: Arc<Sandbox>,
    /// What the user has chosen of it, for the next command.
    pub sandboxed: State,
    pub seen: Seen,
    /// Commands in the background, and helpers.
    pub jobs: Jobs,
    /// How much base64 of images a request still has room for. `None` if the model does not
    /// see any.
    pub sees: Option<usize>,
    /// The most bytes of a result that the context has room for.
    pub room: usize,
    /// It is less than usual, because of other results of the same answer.
    pub is_shared: bool,
}

impl Place {
    /// For another thread: the start of a server, or a helper. What was read and what runs
    /// is not in it.
    pub fn apart(&self) -> Self {
        Self {
            cwd: self.cwd.clone(),
            is_copy: self.is_copy,
            is_home: self.is_home,
            others: self.others.clone(),
            configured: self.configured.clone(),
            readable: self.readable.clone(),
            outputs: self.outputs.clone(),
            copies: self.copies.clone(),
            temp: self.temp.clone(),
            hidden: self.hidden.clone(),
            model: self.model.clone(),
            sandbox: Arc::clone(&self.sandbox),
            sandboxed: self.sandboxed,
            seen: Seen::default(),
            jobs: Jobs::default(),
            sees: None,
            room: self.room,
            is_shared: false,
        }
    }

    /// The directories that the work is in.
    pub fn projects(&self) -> impl Iterator<Item = &Path> {
        let first = (!self.is_home).then_some(&self.cwd);
        first.into_iter().chain(&self.others).map(PathBuf::as_path)
    }
}

pub struct Spec {
    pub name: String,
    /// At most three sentences, it is in every request.
    pub description: String,
    /// JSON Schema, the fields as in MCP.
    pub input: Value,
    pub kind: ToolKind,
}

/// Why something has to be allowed.
/// There is no default on purpose: a tool that forgets it must not run unasked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    Nothing,
    Run,
    /// A tool that somebody else has made.
    Use,
    /// And what is wrong with the path.
    ReadOutside(String),
    /// To change a file of the project.
    Write,
    WriteOutside(String),
}

/// What a call would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intent {
    pub title: String,
    pub need: Need,
    /// What "exactly this" means.
    pub exact: String,
    pub locations: Vec<Location>,
    /// What the user is shown: names and values.
    pub input: Vec<(String, String)>,
    /// What will change in files.
    pub edits: Vec<Diff>,
    /// The file, without links: what was allowed is what is opened.
    pub path: PathBuf,
    /// The directory that the user can open instead of only this file.
    pub dir: Option<PathBuf>,
}

impl Intent {
    pub fn new(title: String, need: Need) -> Self {
        Self {
            title,
            need,
            exact: String::new(),
            locations: Vec::new(),
            input: Vec::new(),
            edits: Vec::new(),
            path: PathBuf::new(),
            dir: None,
        }
    }
}

/// A tool at work.
pub struct Job<'a> {
    pub cancel: &'a Cancel,
    pub place: &'a Place,
    /// Shows output to the user while it comes.
    pub live: &'a dyn Fn(String),
    /// The user has said something: what only waits should come back.
    pub is_called: &'a dyn Fn() -> bool,
}

/// What a call gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// For the model, within the limits.
    pub text: String,
    /// It was stopped, by a limit or by the user.
    pub is_stopped: bool,
    /// What the model gets to see besides the text.
    pub images: Vec<Image>,
}

impl Output {
    pub fn text(text: String) -> Self {
        Self {
            text,
            is_stopped: false,
            images: Vec::new(),
        }
    }
}

/// Text for the model: what is wrong, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError(pub String);

pub trait Tool: Send + Sync {
    fn spec(&self) -> &Spec;

    /// How to show a call without a look at the files: also one that is long gone. Nothing is
    /// known about its place then, so what it needs is the most that it could.
    fn view(&self, args: &Value, place: &Place) -> Intent;

    /// What it would do as things are now. Changes nothing.
    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError>;

    /// Do what was planned. Looks at `job.cancel` all the time.
    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError>;
}

/// The tools of a session, always in this order: the server keeps the start of a request.
#[derive(Clone)]
pub struct Tools {
    all: Vec<Arc<dyn Tool>>,
    /// How many of them are built in. They are the first.
    built_in: usize,
    /// How many of the others are of MCP servers. They are the last.
    remote: usize,
    /// Without it the model can only do what the other tools allow, and yach checks the
    /// paths of those.
    pub has_shell: bool,
}

/// What `/shell off` takes away. `job` stays, it is for helpers too.
const SHELL: &str = "shell";

impl Tools {
    /// The built-in ones, and commands from the configuration.
    pub fn new(has_shell: bool, helpers: &[agent::Entry], commands: &[Entry]) -> Self {
        let mut tools = Self {
            all: vec![
                Arc::new(read::Read::new()),
                Arc::new(write::Write::new()),
                Arc::new(edit::Edit::new()),
                Arc::new(search::Search::grep()),
                Arc::new(search::Search::find()),
                Arc::new(plan::Plan::new()),
                Arc::new(ask::Ask::new()),
                Arc::new(agent::Agent::new(helpers)),
                Arc::new(shell::Shell::new()),
                Arc::new(background::JobTool::new()),
            ],
            built_in: 0,
            remote: 0,
            has_shell,
        };
        tools.built_in = tools.all.len();
        for entry in commands {
            tools.all.push(Arc::new(command::Command::new(entry)));
        }
        tools
    }

    /// With the tool that gives a plan to the one who builds it.
    pub fn can_hand_over(&mut self) {
        let tool = Arc::new(handover::HandOver::new());
        self.all.insert(self.built_in, tool);
        self.built_in += 1;
    }

    /// Put one at the end. False if another one has its name: servers of models refuse that,
    /// and an answer to a question would count for both.
    pub fn add(&mut self, tool: mcp::Remote) -> bool {
        let name = &tool.spec().name;
        let is_new = self.all.iter().all(|other| other.spec().name != *name);
        if is_new {
            self.all.push(Arc::new(tool));
            self.remote += 1;
        }
        is_new
    }

    /// Only these, and none of the shell.
    pub fn only(&self, names: &[&str]) -> Self {
        let is_one = |tool: &&Arc<dyn Tool>| names.contains(&tool.spec().name.as_str());
        Self {
            all: self.all.iter().filter(is_one).cloned().collect(),
            built_in: self.built_in,
            remote: 0,
            has_shell: false,
        }
    }

    /// For a helper that writes: not what is between the model and the user, no helpers of its
    /// own, and no MCP servers, which know only the project itself.
    pub fn for_writer(&self) -> Self {
        let not = [agent::NAME, ask::NAME, handover::NAME, plan::NAME];
        let own = self.all.len() - self.remote;
        let is_one = |tool: &&Arc<dyn Tool>| !not.contains(&tool.spec().name.as_str());
        Self {
            all: self.all.iter().take(own).filter(is_one).cloned().collect(),
            remote: 0,
            ..*self
        }
    }

    /// The same with what is turned off.
    pub fn everything(&self) -> Self {
        Self {
            all: self.all.clone(),
            built_in: self.built_in,
            remote: self.remote,
            has_shell: true,
        }
    }

    /// Whether this is one of yach.
    pub fn is_built_in(&self, name: &str) -> bool {
        let own = self.all.iter().take(self.built_in);
        own.into_iter().any(|tool| tool.spec().name == name)
    }

    /// Whether there are commands of the configuration, or tools of MCP servers.
    pub fn has_others(&self) -> bool {
        self.all.len() > self.built_in
    }

    /// Those that the model can use now.
    fn offered(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        let is_offered = |tool: &&Arc<dyn Tool>| self.has_shell || tool.spec().name != SHELL;
        self.all.iter().filter(is_offered)
    }

    pub fn names(&self) -> Vec<&str> {
        self.offered()
            .map(|tool| tool.spec().name.as_str())
            .collect()
    }

    /// The tools as a request has them.
    pub fn declared(&self) -> Value {
        let tools = self.offered().map(|tool| {
            let spec = tool.spec();
            json!({"type": "function", "function": {
                "name": spec.name, "description": spec.description, "parameters": spec.input}})
        });
        tools.collect()
    }

    /// Find the tool that a call means, and repair the arguments.
    pub fn known(&self, name: &str, arguments: &str) -> Result<Known, ToolError> {
        let names = self.names();
        let tool = repair::tool_name(name, &names)
            .and_then(|name| self.offered().find(|tool| tool.spec().name == name));
        let tool = tool.ok_or_else(|| {
            let names = names.join(", ");
            ToolError(format!("There is no tool {name:?}, only: {names}."))
        })?;
        let args = repair::arguments(arguments, &tool.spec().input).map_err(ToolError)?;
        Ok((Arc::clone(tool), args))
    }
}

/// A call that is understood: the tool and its arguments.
pub type Known = (Arc<dyn Tool>, Value);

/// Cut a result that is too long, or larger than `room`. Tools do it better, with a way to
/// get the rest.
pub fn limit(text: &mut String, room: usize) {
    if text.len() > MAX_RESULT.min(room) {
        // The end of the output of a command says how it went.
        let half = MAX_BYTES.min(room) / 2;
        let start = text.floor_char_boundary(half);
        let end = text.ceil_char_boundary(text.len() - half);
        let note = "\n[The middle was cut out, it is too long. Ask for less at once.]\n";
        text.replace_range(start..end, note);
    }
}

/// Arguments as the user is shown them.
fn fields(args: &Value) -> Vec<(String, String)> {
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    };
    let fields = args.as_object().into_iter().flatten();
    fields
        .map(|(name, value)| (name.clone(), text(value)))
        .collect()
}

/// An argument that is a text. The schema was checked before.
fn text_of<'a>(args: &'a Value, name: &str) -> &'a str {
    args.get(name).and_then(Value::as_str).unwrap_or_default()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// A project directory that goes away.
    pub struct Project {
        pub base: PathBuf,
        pub place: Place,
    }

    impl Project {
        pub fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("yach-harness-{}-{number}", std::process::id());
            let base = std::env::temp_dir().join(name);
            std::fs::create_dir_all(base.join("project")).unwrap();
            std::fs::create_dir(base.join("temp")).unwrap();
            let base = base.canonicalize().unwrap();
            Self {
                place: Place {
                    cwd: base.join("project"),
                    is_copy: false,
                    is_home: false,
                    others: Vec::new(),
                    configured: Vec::new(),
                    readable: Vec::new(),
                    outputs: Some(base.join("outputs")),
                    copies: Some(base.join("copies")),
                    temp: Some(base.join("temp")),
                    hidden: vec!["YACH_TEST_KEY".into()],
                    model: "tiny".into(),
                    sandbox: Arc::default(),
                    sandboxed: State::Off,
                    seen: Seen::default(),
                    jobs: Jobs::default(),
                    sees: None,
                    room: usize::MAX,
                    is_shared: false,
                },
                base,
            }
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    pub fn tool(name: &str) -> Arc<dyn Tool> {
        let mut tools = Tools::new(true, &[], &[]).all.into_iter();
        tools.find(|tool| tool.spec().name == name).unwrap()
    }

    /// Plan and run, as if it was allowed.
    pub fn run(name: &str, args: Value, place: &Place) -> Result<Output, ToolError> {
        let tool = tool(name);
        let intent = tool.plan(&args, place)?;
        let job = Job {
            cancel: &Cancel::default(),
            place,
            live: &|_| {},
            is_called: &|| false,
        };
        tool.run(&args, &intent, &job)
    }

    /// docs/TOOLS.md has each tool with its arguments, no more and no less.
    #[test]
    fn the_documentation() {
        let docs = include_str!("../../../../docs/TOOLS.md");
        let helper = agent::Entry::new("h", "m", "d");
        let mut tools = Tools::new(true, &[helper], &[]);
        tools.can_hand_over();
        let tools = tools.all;
        let sections: Vec<_> = docs.split("\n### `").skip(1).collect();
        assert_eq!(sections.len(), tools.len());
        for tool in tools {
            let spec = tool.spec();
            let name = &spec.name;
            assert!(
                docs.contains(&format!("\n| [`{name}`](#{name}) |")),
                "{name}"
            );
            let start = format!("{name}`\n");
            let section = sections.iter().find(|text| text.starts_with(&start));
            let section = section.unwrap_or_else(|| panic!("no section for {name}"));
            let section = section.split("\n## ").next().unwrap();
            let rows = section.lines().filter_map(|line| line.strip_prefix("| `"));
            let mut described: Vec<_> = rows.filter_map(|row| row.split('`').next()).collect();
            described.sort_unstable();
            let mut known: Vec<_> = spec.input["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            known.sort_unstable();
            assert_eq!(described, known, "{name}");
        }
    }

    #[test]
    fn specs_are_complete() {
        for tool in Tools::new(true, &[], &[]).all {
            let spec = tool.spec();
            assert_eq!(spec.input["type"], "object", "{}", spec.name);
            assert_eq!(spec.input["additionalProperties"], false, "{}", spec.name);
            let known = spec.input["properties"].as_object().unwrap();
            for name in spec.input["required"].as_array().unwrap() {
                assert!(
                    known.contains_key(name.as_str().unwrap()),
                    "{}: {name}",
                    spec.name
                );
            }
            assert!(
                spec.description.matches(". ").count() < 3,
                "{}",
                spec.description
            );
        }
    }
}
