//! What the user can configure, and where yach keeps files.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use self::yaml::{Key, Kind, Node};

mod yaml;

/// Another agent that yach knows without a configuration.
const GOOSE: (&str, &[&str]) = ("goose", &["goose", "acp"]);

/// The name of the agent that is built in.
pub const OWN_AGENT: &str = "yach";

/// The effort for which nothing is sent.
pub const DEFAULT_EFFORT: &str = "default";

/// The modes of the agent that is built in.
pub const MODES: [&str; 4] = [PLAN, "ask", "edit", "auto"];

const PLAN: &str = "plan";

/// Those that can build a plan.
const BUILDS: [&str; 3] = ["ask", "edit", "auto"];

/// How much a model can think if the configuration does not say it. Most servers know
/// these, and one that does not says so.
pub const EFFORTS: [&str; 5] = ["none", "low", "medium", "high", "xhigh"];

/// How a helper takes one of its models.
pub const PICKS: [&str; 3] = ["free", "turns", "order"];

/// The files that can be the configuration. Only one of them may be there.
const FILES: [&str; 3] = ["config.yaml", "config.yml", "config.json"];

/// The files in `.agents` that can have the tools of a project.
const PROJECT_FILES: [&str; 3] = ["yach.yaml", "yach.yml", "yach.json"];

/// The most seconds that a tool may take.
const MAX_TIMEOUT: u64 = 3600;

/// The most helpers with one model at the same time.
const MAX_PARALLEL: usize = 16;

/// Names, and what each adds to a request.
pub type Efforts = Vec<(String, Map<String, Value>)>;

/// A model for the agent that is built in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// Of an OpenAI chat API, the part before `/chat/completions` or `/responses`.
    pub url: String,
    /// `responses` and not `chat`.
    pub is_responses: bool,
    /// The server's name for it. Without one the user takes one from the server's list.
    pub model: Option<String>,
    pub key: Option<String>,
    /// The environment variable with the key, if the key is not in this file.
    pub key_env: Option<String>,
    /// Tokens that fit in its context.
    pub context: Option<u64>,
    /// Added to each request.
    pub request: Map<String, Value>,
    /// How much it can think. `None` if the file says nothing about it.
    pub efforts: Option<Efforts>,
    /// Send its thoughts back to it.
    pub thoughts: bool,
    /// It can see images.
    pub images: bool,
    /// How many helpers may work with it at the same time. `None` if the file does not say.
    pub parallel: Option<usize>,
}

/// A helper of the agent that is built in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Helper {
    /// Each as `model` of the file. Without any it has the main model.
    pub models: Vec<String>,
    /// How one of several is taken, one of [`PICKS`].
    pub pick: Option<String>,
    pub effort: Option<String>,
    pub description: String,
    /// It changes files, in a copy of the project.
    pub write: bool,
}

/// What a mode of the agent that is built in works with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModeModel {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Of `plan`: the mode that builds it.
    pub then: Option<String>,
}

/// A part of a command: a word, or some that are there once for each directory of a kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Word {
    One(String),
    Each(Vec<String>),
}

/// What limits the commands of the agent that is built in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sandbox {
    On,
    Offline,
    Off,
    /// The one with this name in `sandboxes`.
    Own(String),
}

/// A command that is a tool of the agent that is built in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub description: String,
    /// JSON Schema of an object with its arguments.
    pub input: Map<String, Value>,
    pub command: Vec<String>,
    /// One of [`KINDS`].
    pub kind: String,
    pub ask: bool,
    pub sandbox: bool,
    /// In seconds.
    pub timeout: Option<u64>,
    /// The arguments that are paths.
    pub paths: Vec<String>,
}

/// A program that brings tools over MCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// The program and its arguments.
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The tools to use. `None` is all of them.
    pub tools: Option<Vec<String>>,
    /// Those that run without a question.
    pub allow: Vec<String>,
    pub sandbox: bool,
    /// In seconds.
    pub timeout: Option<u64>,
    /// It speaks only the protocol of 2026-07-28.
    pub is_new: bool,
}

/// What a project brings that runs something.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Brought {
    pub tools: BTreeMap<String, Tool>,
    pub servers: BTreeMap<String, Server>,
}

/// The versions of MCP that a server can be said to speak.
const PROTOCOLS: [&str; 2] = ["2025-11-25", "2026-07-28"];

/// What a tool can do, for the interface and the rules about paths.
pub const KINDS: [&str; 8] = [
    "read", "search", "edit", "delete", "move", "execute", "fetch", "other",
];

/// Names of the tools that are built in.
const TOOLS: [&str; 11] = [
    "read",
    "write",
    "edit",
    "grep",
    "find",
    "plan",
    "shell",
    "job",
    "ask",
    "agent",
    "hand_over",
];

/// The configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The name of the agent to run when the user names none.
    pub agent: String,
    /// Names, and the commands with their arguments. Never empty ones.
    pub agents: BTreeMap<String, Vec<String>>,
    pub models: BTreeMap<String, Model>,
    /// The one to use, there is one if there are models. It can be `NAME/MODEL`, a model
    /// of the server of that name.
    pub model: Option<String>,
    pub helpers: BTreeMap<String, Helper>,
    /// The helper for a task that names none.
    pub helper: Option<String>,
    /// The most requests of a helper for one task.
    pub helper_steps: Option<usize>,
    /// Days after which a session that nobody has changed is deleted.
    pub keep_sessions: Option<u32>,
    /// Modes with a model or an effort of their own.
    pub modes: BTreeMap<String, ModeModel>,
    /// A plan is built without a question, if there is a mode for it.
    pub hands_over: bool,
    /// What a session of the agent that is built in starts with.
    pub mode: Option<String>,
    pub effort: Option<String>,
    /// `None` if the file says nothing about it.
    pub sandbox: Option<Sandbox>,
    /// Programs of the user that are put in front of each command.
    pub sandboxes: BTreeMap<String, Vec<Word>>,
    /// Whether its model can run any command.
    pub shell: bool,
    pub tools: BTreeMap<String, Tool>,
    pub servers: BTreeMap<String, Server>,
    /// Directories whose own tools may be used.
    pub trusted: Vec<String>,
    /// Directories that the agent that is built in may read, and those it works in too.
    pub read: Vec<String>,
    pub write: Vec<String>,
    /// The most requests and minutes of a turn in the mode `auto`.
    pub auto_steps: Option<u32>,
    pub auto_minutes: Option<u32>,
    /// Edit prompts as vi does.
    pub vi: bool,
    /// Show what the model thinks.
    pub thinking: bool,
}

impl Default for Config {
    fn default() -> Self {
        let (goose, command) = GOOSE;
        let command = command.iter().map(|s| s.to_string()).collect();
        Self {
            agent: OWN_AGENT.into(),
            agents: BTreeMap::from([(goose.into(), command)]),
            models: BTreeMap::new(),
            model: None,
            helpers: BTreeMap::new(),
            helper: None,
            helper_steps: None,
            keep_sessions: None,
            modes: BTreeMap::new(),
            hands_over: false,
            mode: None,
            effort: None,
            sandbox: None,
            sandboxes: BTreeMap::new(),
            shell: true,
            tools: BTreeMap::new(),
            servers: BTreeMap::new(),
            trusted: Vec::new(),
            read: Vec::new(),
            write: Vec::new(),
            auto_steps: None,
            auto_minutes: None,
            vi: false,
            thinking: true,
        }
    }
}

/// What is wrong in a configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Read a file that is there. The error is for the user: a link to nowhere is one too, or
    /// other settings would be used than those they have written.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}, {e}", path.display())),
            Err(err) => Err(format!("cannot read {}: {err}", path.display())),
        }
    }

    /// Read YAML, or JSON, which is a part of it.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let root = yaml::parse(text)?;
        let fields = match &root.kind {
            // Nothing but comments.
            Kind::Null => &[],
            _ => root
                .map()
                .ok_or_else(|| error(root.line, "the file must have keys: \"agent: NAME\""))?,
        };
        let mut config = Self::default();
        // Names of other things in the file are looked up when all of it is known.
        let line_of = |name: &str| {
            let key = fields.iter().find(|(key, _)| key.name == name);
            key.map_or(1, |(key, _)| key.line)
        };
        for (key, value) in fields {
            let wrong = |what: &str| wrong(key, what);
            match key.name.as_str() {
                "agent" => {
                    let name = value.text();
                    config.agent = name.ok_or_else(|| wrong("the name of an agent"))?.into();
                }
                "agents" => {
                    let agents = value.map();
                    for (name, command) in
                        agents.ok_or_else(|| wrong("names of agents and their commands"))?
                    {
                        if name.name == OWN_AGENT {
                            let text = format!("{OWN_AGENT:?} is built in, take another name");
                            return Err(error(name.line, text));
                        }
                        let command = words(command).ok_or_else(|| {
                            let what = "a program and its arguments, for example [goose, acp]";
                            self::wrong(name, what)
                        })?;
                        config.agents.insert(name.name.clone(), command);
                    }
                }
                "helpers" => config.helpers = parse_helpers(key, value)?,
                "helper" => {
                    let name = value.text().ok_or_else(|| wrong("a name of \"helpers\""))?;
                    config.helper = Some(name.into());
                }
                "helper_steps" => {
                    let steps = value.count().and_then(|n| usize::try_from(n).ok());
                    config.helper_steps = Some(steps.ok_or_else(|| wrong("a number above 0"))?);
                }
                "keep_sessions" => {
                    let days = value.count().and_then(|n| u32::try_from(n).ok());
                    let days = days.ok_or_else(|| wrong("a number of days above 0"))?;
                    config.keep_sessions = Some(days);
                }
                "handover" => {
                    config.hands_over = match value.text() {
                        Some("ask") => false,
                        Some("auto") => true,
                        _ => return Err(wrong("ask or auto")),
                    };
                }
                "modes" => config.modes = parse_modes(key, value)?,
                "models" => {
                    let models = value.map();
                    for (name, model) in
                        models.ok_or_else(|| wrong("names of models and what they are"))?
                    {
                        let model = parse_model(name, model)?;
                        config.models.insert(name.name.clone(), model);
                    }
                }
                "model" => {
                    let name = value.text().ok_or_else(|| wrong("the name of a model"))?;
                    config.model = Some(name.into());
                }
                "mode" => {
                    let mode = value.text().filter(|mode| MODES.contains(mode));
                    let mode = mode.ok_or_else(|| wrong("plan, ask, edit or auto"))?;
                    config.mode = Some(mode.into());
                }
                "effort" => {
                    let name = value.text().ok_or_else(|| wrong("the name of an effort"))?;
                    config.effort = Some(name.into());
                }
                "editor" => {
                    config.vi = match value.text() {
                        Some("vi") => true,
                        Some("emacs") => false,
                        _ => return Err(wrong("emacs or vi")),
                    }
                }
                "sandbox" => {
                    config.sandbox = Some(match (value.bool(), value.text()) {
                        (Some(true), _) => Sandbox::On,
                        (Some(false), _) => Sandbox::Off,
                        (_, Some("offline")) => Sandbox::Offline,
                        (_, Some(name)) if !name.is_empty() => Sandbox::Own(name.into()),
                        _ if value.list().is_some() => {
                            let program = parse_program(key, value)?;
                            config.sandboxes.insert(UNNAMED.into(), program);
                            Sandbox::Own(UNNAMED.into())
                        }
                        _ => {
                            let what = "on, offline, off, a name of \"sandboxes\", or a list with \
                                        a program and its arguments";
                            return Err(wrong(what));
                        }
                    });
                }
                "sandboxes" => {
                    let all = value.map();
                    let what = "names of sandboxes and their programs";
                    for (name, program) in all.ok_or_else(|| wrong(what))? {
                        check_name(name)?;
                        let program = parse_program(name, program)?;
                        config.sandboxes.insert(name.name.clone(), program);
                    }
                }
                "tools" => config.tools = parse_tools(key, value)?,
                "mcpServers" => config.servers = parse_servers(key, value)?,
                "read" | "write" | "trusted" => {
                    // One from here would be another one for each project.
                    let is_whole =
                        |dir: &String| dir.starts_with('/') || dir == "~" || dir.starts_with("~/");
                    let list = words_of(value).filter(|list| list.iter().all(is_whole));
                    let list = list.ok_or_else(|| {
                        wrong("a list of directories, each with / or ~/ at its start")
                    })?;
                    match key.name.as_str() {
                        "read" => config.read = list,
                        "trusted" => config.trusted = list,
                        _ => config.write = list,
                    }
                }
                "auto" => {
                    let example = "limits, for example {steps: 500, minutes: 480}";
                    for (name, value) in value.map().ok_or_else(|| wrong(example))? {
                        let number = value.count().and_then(|n| u32::try_from(n).ok());
                        match name.name.as_str() {
                            "steps" => config.auto_steps = number,
                            "minutes" => config.auto_minutes = number,
                            _ => return Err(unknown(name, &["minutes", "steps"])),
                        }
                        if number.is_none() {
                            return Err(self::wrong(name, "a number above 0"));
                        }
                    }
                }
                "shell" => {
                    config.shell = value.bool().ok_or_else(|| wrong("on or off"))?;
                }
                "thinking" => {
                    config.thinking = value.bool().ok_or_else(|| wrong("true or false"))?;
                }
                _ => return Err(unknown(key, &KEYS)),
            }
        }
        if config.agent != OWN_AGENT
            && let Err(message) = config.command(&config.agent)
        {
            return Err(error(line_of("agent"), message));
        }
        for (name, helper) in &config.helpers {
            let (models, effort) = (&helper.models, helper.effort.as_deref());
            let checked = config.check_models(&format!("the helper {name:?}"), models, effort);
            checked.map_err(|text| error(line_of("helpers"), text))?;
        }
        for (name, mode) in &config.modes {
            let (models, effort) = (mode.model.as_slice(), mode.effort.as_deref());
            let checked = config.check_models(&format!("the mode {name:?}"), models, effort);
            checked.map_err(|text| error(line_of("modes"), text))?;
        }
        if let Some(name) = &config.helper
            && !config.helpers.contains_key(name)
        {
            let text = format!("there is no helper {name:?} in \"helpers\"");
            return Err(error(line_of("helper"), text));
        }
        if let Some(Sandbox::Own(name)) = &config.sandbox
            && !config.sandboxes.contains_key(name)
        {
            let text = format!(
                "\"sandbox\" must be on, offline, off or a name of \"sandboxes\", there is no \
                 {name:?}"
            );
            return Err(error(line_of("sandbox"), text));
        }
        match &config.model {
            Some(name) if config.server_of(name).is_none() => {
                let text = format!("there is no model {name:?} in \"models\"");
                return Err(error(line_of("model"), text));
            }
            Some(_) => {}
            None => config.model = config.models.keys().next().cloned(),
        }
        Ok(config)
    }

    /// The entry in `models` that a name means: its own, or the one of its server.
    pub fn server_of(&self, name: &str) -> Option<&str> {
        let is_it = |entry: &&String| {
            let rest = name.strip_prefix(entry.as_str());
            rest.is_some_and(|rest| rest.is_empty() || (rest.len() > 1 && rest.starts_with('/')))
        };
        let names = self.models.keys().filter(is_it);
        names.max_by_key(|name| name.len()).map(String::as_str)
    }

    /// Whether these can be used by `who`, and at least one of them has the effort.
    fn check_models(
        &self,
        who: &str,
        models: &[String],
        effort: Option<&str>,
    ) -> Result<(), String> {
        let entry = |model: &String| {
            let entry = self.server_of(model).and_then(|name| self.models.get(name));
            entry.ok_or_else(|| format!("{who} needs the model {model:?}, it is not in \"models\""))
        };
        let entries = match models {
            // It works with what is chosen then.
            [] => self.models.values().collect(),
            models => models.iter().map(entry).collect::<Result<Vec<_>, _>>()?,
        };
        let Some(effort) = effort.filter(|effort| *effort != DEFAULT_EFFORT) else {
            return Ok(());
        };
        let has_it = |model: &&Model| match &model.efforts {
            Some(efforts) => efforts.iter().any(|(name, _)| name == effort),
            None => EFFORTS.contains(&effort),
        };
        let is_known = match entries.as_slice() {
            // Those that yach finds have these.
            [] => EFFORTS.contains(&effort),
            entries => entries.iter().any(has_it),
        };
        match (is_known, models) {
            (true, _) => Ok(()),
            (_, []) => Err(format!(
                "{who} has the effort {effort:?}, no model has that"
            )),
            _ => Err(format!(
                "{who} has the effort {effort:?}, but its model does not"
            )),
        }
    }

    /// The command of an agent. The error says which ones there are.
    pub fn command(&self, name: &str) -> Result<&[String], String> {
        let command = self.agents.get(name).map(Vec::as_slice);
        command.ok_or_else(|| {
            let names: Vec<&str> = self.agents.keys().map(String::as_str).collect();
            let names = names.join(", ");
            format!("there is no agent {name:?}, \"agents\" has: {names}")
        })
    }
}

/// All keys of the file, and those of a model.
const HELPER_KEYS: [&str; 5] = ["description", "effort", "model", "pick", "write"];

const MODE_KEYS: [&str; 3] = ["effort", "model", "then"];

const KEYS: [&str; 23] = [
    "agent",
    "agents",
    "auto",
    "editor",
    "effort",
    "handover",
    "helper",
    "helper_steps",
    "helpers",
    "keep_sessions",
    "mcpServers",
    "mode",
    "model",
    "models",
    "modes",
    "read",
    "sandbox",
    "sandboxes",
    "shell",
    "thinking",
    "tools",
    "trusted",
    "write",
];
const MODEL_KEYS: [&str; 11] = [
    "api", "context", "efforts", "images", "key", "key_env", "model", "parallel", "request",
    "thoughts", "url",
];

const TOOL_KEYS: [&str; 8] = [
    "ask",
    "command",
    "description",
    "input",
    "kind",
    "paths",
    "sandbox",
    "timeout",
];

const SERVER_KEYS: [&str; 9] = [
    "allow", "args", "command", "env", "protocol", "sandbox", "timeout", "tools", "type",
];

fn error(line: usize, message: impl Into<String>) -> ConfigError {
    let message = message.into();
    ConfigError { line, message }
}

fn wrong(key: &Key, what: &str) -> ConfigError {
    error(key.line, format!("{:?} must be {what}", key.name))
}

fn unknown(key: &Key, all: &[&str]) -> ConfigError {
    let text = format!("{:?} is not known, there are: {}", key.name, all.join(", "));
    error(key.line, text)
}

fn parse_model(name: &Key, value: &Node) -> Result<Model, ConfigError> {
    let example = "must have a \"url\", for example http://localhost:8000/v1";
    let no_url = || error(name.line, format!("{:?} {example}", name.name));
    let mut model = Model {
        url: String::new(),
        is_responses: false,
        model: None,
        key: None,
        key_env: None,
        context: None,
        request: Map::new(),
        efforts: None,
        thoughts: true,
        images: false,
        parallel: None,
    };
    for (key, value) in value.map().ok_or_else(no_url)? {
        let wrong = |what: &str| wrong(key, what);
        let text = |what: &str| value.text().map(str::to_string).ok_or_else(|| wrong(what));
        match key.name.as_str() {
            "url" => model.url = text("an address")?,
            "model" => model.model = Some(text("the server's name for it")?),
            "key" => model.key = Some(text("the key of the server")?),
            "key_env" => model.key_env = Some(text("the name of an environment variable")?),
            "context" => {
                let size = value.count();
                model.context = Some(size.ok_or_else(|| wrong("a number of tokens"))?);
            }
            "request" => {
                let fields = value.map();
                let fields = fields.ok_or_else(|| wrong("fields and their values"))?;
                model.request = yaml::object(fields);
            }
            "efforts" => model.efforts = Some(parse_efforts(key, value)?),
            "images" => {
                model.images = value.bool().ok_or_else(|| wrong("true or false"))?;
            }
            "parallel" => {
                let number = value.count().and_then(|n| usize::try_from(n).ok());
                let off = || (value.bool() == Some(false)).then_some(1);
                let number = number.or_else(off).filter(|n| *n <= MAX_PARALLEL);
                let what = "a number from 1 to 16, or off";
                model.parallel = Some(number.ok_or_else(|| wrong(what))?);
            }
            "api" => {
                model.is_responses = match value.text() {
                    Some("responses") => true,
                    Some("chat") => false,
                    _ => return Err(wrong("chat or responses")),
                };
            }
            "thoughts" => {
                model.thoughts = value.bool().ok_or_else(|| wrong("true or false"))?;
            }
            _ => return Err(unknown(key, &MODEL_KEYS)),
        }
        if model.key.is_some() && model.key_env.is_some() {
            let text = "there can be \"key\" or \"key_env\", not both";
            return Err(error(key.line, text));
        }
    }
    if model.url.is_empty() {
        return Err(no_url());
    }
    Ok(model)
}

fn parse_helpers(key: &Key, value: &Node) -> Result<BTreeMap<String, Helper>, ConfigError> {
    let mut helpers = BTreeMap::new();
    let all = value.map();
    for (name, value) in all.ok_or_else(|| wrong(key, "names of helpers and what they are"))? {
        let mut helper = Helper::default();
        let what = "must have a \"description\", which says when to use it";
        let less = || error(name.line, format!("{:?} {what}", name.name));
        for (key, value) in value.map().ok_or_else(less)? {
            let text = |what| value.text().ok_or_else(|| wrong(key, what));
            match key.name.as_str() {
                "model" => {
                    let one = || value.text().map(|name| vec![name.to_string()]);
                    let models = one().or_else(|| words_of(value));
                    let models = models.filter(|models| !models.is_empty());
                    let what = "the name of a model, or a list of them";
                    helper.models = models.ok_or_else(|| wrong(key, what))?;
                }
                "pick" => {
                    let pick = value.text().filter(|pick| PICKS.contains(pick));
                    let pick = pick.ok_or_else(|| wrong(key, "free, turns or order"))?;
                    helper.pick = Some(pick.into());
                }
                "effort" => helper.effort = Some(text("the name of an effort")?.into()),
                "description" => helper.description = text("a text")?.into(),
                "write" => {
                    helper.write = value.bool().ok_or_else(|| wrong(key, "true or false"))?
                }
                _ => return Err(unknown(key, &HELPER_KEYS)),
            }
        }
        if helper.description.is_empty() {
            return Err(less());
        }
        helpers.insert(name.name.clone(), helper);
    }
    Ok(helpers)
}

fn parse_modes(key: &Key, value: &Node) -> Result<BTreeMap<String, ModeModel>, ConfigError> {
    let mut modes = BTreeMap::new();
    let what = "modes, each with a \"model\" or an \"effort\"";
    for (name, value) in value.map().ok_or_else(|| wrong(key, what))? {
        if !MODES.contains(&name.name.as_str()) {
            return Err(unknown(name, &MODES));
        }
        let mut mode = ModeModel::default();
        for (key, value) in value.map().ok_or_else(|| wrong(name, what))? {
            let (field, what) = match key.name.as_str() {
                "model" => (&mut mode.model, "the name of a model"),
                "effort" => (&mut mode.effort, "the name of an effort"),
                "then" if name.name == PLAN => {
                    let builds = value.text().filter(|mode| BUILDS.contains(mode));
                    let builds = builds.ok_or_else(|| wrong(key, "ask, edit or auto"))?;
                    mode.then = Some(builds.into());
                    continue;
                }
                "then" => {
                    let text = "only the mode \"plan\" can have a \"then\"";
                    return Err(error(key.line, text));
                }
                _ => return Err(unknown(key, &MODE_KEYS)),
            };
            *field = Some(value.text().ok_or_else(|| wrong(key, what))?.into());
        }
        modes.insert(name.name.clone(), mode);
    }
    Ok(modes)
}

fn parse_tools(key: &Key, value: &Node) -> Result<BTreeMap<String, Tool>, ConfigError> {
    let tools = value.map();
    let tools = tools.ok_or_else(|| wrong(key, "names of tools and what they are"))?;
    let tool = |(name, tool): &(Key, Node)| Ok((name.name.clone(), parse_tool(name, tool)?));
    tools.iter().map(tool).collect()
}

fn parse_tool(name: &Key, value: &Node) -> Result<Tool, ConfigError> {
    // What servers accept.
    let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.name.is_empty() || name.name.len() > 64 || !name.name.chars().all(is_part) {
        let text = "the name of a tool can have up to 64 letters, digits, _ and -";
        return Err(error(name.line, format!("{:?}: {text}", name.name)));
    }
    if TOOLS.contains(&name.name.as_str()) {
        let text = format!("{:?} is built in, take another name", name.name);
        return Err(error(name.line, text));
    }
    let mut tool = Tool {
        description: String::new(),
        input: Map::new(),
        command: Vec::new(),
        kind: "execute".into(),
        ask: true,
        sandbox: true,
        timeout: None,
        paths: Vec::new(),
    };
    let fields = value.map();
    for (key, value) in fields.ok_or_else(|| wrong(name, "a \"description\" and a \"command\""))? {
        let wrong = |what: &str| wrong(key, what);
        let bool = || value.bool().ok_or_else(|| wrong("true or false"));
        match key.name.as_str() {
            "description" => {
                let text = value.text().ok_or_else(|| wrong("a text for the model"))?;
                tool.description = text.into();
            }
            "input" => {
                let input = value.map().map(yaml::object);
                let is_right = |input: &Map<String, Value>| {
                    input.get("type").is_none_or(|kind| kind == "object")
                        && input.get("properties").is_none_or(Value::is_object)
                };
                tool.input = input.filter(is_right).ok_or_else(|| {
                    wrong("a JSON Schema of type object, with \"properties\" and \"required\"")
                })?;
            }
            "command" => {
                tool.command = words(value).ok_or_else(|| {
                    wrong("a list with a program and its arguments, \"{name}\" in quotes")
                })?;
            }
            "kind" => {
                let kind = value.text().filter(|kind| KINDS.contains(kind));
                tool.kind = kind.ok_or_else(|| wrong(&KINDS.join(", ")))?.into();
            }
            "ask" => tool.ask = bool()?,
            "sandbox" => tool.sandbox = bool()?,
            "timeout" => tool.timeout = Some(parse_timeout(key, value)?),
            "paths" => {
                let what = "a list of names in \"input\"";
                tool.paths = words_of(value).ok_or_else(|| wrong(what))?;
            }
            _ => return Err(unknown(key, &TOOL_KEYS)),
        }
    }
    if tool.command.is_empty() || tool.description.is_empty() {
        return Err(wrong(name, "a \"description\" and a \"command\""));
    }
    tool.input.insert("type".into(), "object".into());
    let fields = tool.input.entry("properties");
    let fields = fields.or_insert_with(|| Map::new().into()).clone();
    let kind_of = |name: &str| fields.get(name).map(|field| field.get("type").cloned());
    for mark in tool.command.iter().flat_map(|word| marks(word)) {
        if kind_of(mark).is_none() {
            let text = format!("{{{mark}}} in the command is not in \"properties\" of \"input\"");
            return Err(error(name.line, text));
        }
    }
    for path in &tool.paths {
        if kind_of(path) != Some(Some("string".into())) {
            let text = format!("the path {path:?} is not a string in \"input\"");
            return Err(error(name.line, text));
        }
    }
    Ok(tool)
}

fn parse_servers(key: &Key, value: &Node) -> Result<BTreeMap<String, Server>, ConfigError> {
    let servers = value.map();
    let servers = servers.ok_or_else(|| wrong(key, "names of servers and what they are"))?;
    let server = |(name, one): &(Key, Node)| Ok((name.name.clone(), parse_server(name, one)?));
    servers.iter().map(server).collect()
}

fn parse_server(name: &Key, value: &Node) -> Result<Server, ConfigError> {
    // It is a part of the names of its tools.
    let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.name.is_empty() || name.name.len() > 32 || !name.name.chars().all(is_part) {
        let text = "the name of a server can have up to 32 letters, digits, _ and -";
        return Err(error(name.line, format!("{:?}: {text}", name.name)));
    }
    let mut server = Server {
        command: Vec::new(),
        env: Vec::new(),
        tools: None,
        allow: Vec::new(),
        sandbox: true,
        timeout: None,
        is_new: false,
    };
    let mut args = Vec::new();
    let what = "a \"command\", and \"args\" if it has some";
    for (key, value) in value.map().ok_or_else(|| wrong(name, what))? {
        let wrong = |what: &str| wrong(key, what);
        let names = || words_of(value).ok_or_else(|| wrong("a list of names of its tools"));
        match key.name.as_str() {
            "command" => {
                let program = value.text();
                let what = "a program. Its arguments are in \"args\"";
                server.command = vec![program.ok_or_else(|| wrong(what))?.into()];
            }
            "args" => args = words_of(value).ok_or_else(|| wrong("a list of arguments"))?,
            "env" => {
                let text = |(name, value): &(Key, Node)| {
                    let value = match &value.kind {
                        Kind::Text(text) => text.as_str(),
                        _ => value.text()?,
                    };
                    let is_name = !name.name.is_empty() && !name.name.contains(['=', '\0']);
                    (is_name && !value.contains('\0')).then(|| (name.name.clone(), value.into()))
                };
                let env = value.map().and_then(|env| env.iter().map(text).collect());
                server.env = env.ok_or_else(|| wrong("names of variables and their texts"))?;
            }
            "tools" => server.tools = Some(names()?),
            "allow" => server.allow = names()?,
            "sandbox" => {
                server.sandbox = value.bool().ok_or_else(|| wrong("true or false"))?;
            }
            "timeout" => server.timeout = Some(parse_timeout(key, value)?),
            "protocol" => {
                let version = value.text().filter(|version| PROTOCOLS.contains(version));
                let version = version.ok_or_else(|| wrong(&PROTOCOLS.join(" or ")))?;
                server.is_new = version == "2026-07-28";
            }
            // Other clients have it.
            "type" if value.text() == Some("stdio") => {}
            "type" | "url" | "headers" => {
                let text = "yach can use only servers that it starts itself, with \"command\"";
                return Err(error(key.line, text));
            }
            _ => return Err(unknown(key, &SERVER_KEYS)),
        }
    }
    if server.command.is_empty() {
        return Err(wrong(name, what));
    }
    server.command.append(&mut args);
    Ok(server)
}

fn parse_timeout(key: &Key, value: &Node) -> Result<u64, ConfigError> {
    let seconds = value.count().filter(|seconds| *seconds <= MAX_TIMEOUT);
    seconds.ok_or_else(|| wrong(key, &format!("from 1 to {MAX_TIMEOUT} seconds")))
}

/// The names in `{name}`.
fn marks(word: &str) -> impl Iterator<Item = &str> {
    let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let parts = word.split('{').skip(1);
    let names = parts.filter_map(|part| part.split_once('}').map(|(name, _)| name));
    names.filter(move |name| !name.is_empty() && name.chars().all(is_part))
}

/// The file with the tools of a project, and the directory that it is for: the one that the
/// work is in, or one above it in the same repository.
pub fn project_file(cwd: &Path) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    let root = root.unwrap_or(cwd);
    for dir in cwd.ancestors().take_while(|dir| dir.starts_with(root)) {
        if let Some(file) = first_of(&dir.join(".agents"), &PROJECT_FILES)? {
            return Ok(Some((file, dir.into())));
        }
    }
    Ok(None)
}

/// The tools and servers in it. What takes a protection away is up to the user's own file: the model
/// could write this one for the next session.
pub fn brought(file: &Path) -> Result<Brought, String> {
    let failed = |why: &dyn fmt::Display| format!("{}: {why}", file.display());
    let text = std::fs::read_to_string(file).map_err(|err| failed(&err))?;
    parse_project(&text).map_err(|err| failed(&err))
}

fn parse_project(text: &str) -> Result<Brought, ConfigError> {
    let root = yaml::parse(text)?;
    let mut brought = Brought::default();
    let fields = match &root.kind {
        // Nothing but comments.
        Kind::Null => &[],
        _ => root
            .map()
            .ok_or_else(|| error(root.line, "the file must have keys, such as \"tools: …\""))?,
    };
    for (key, value) in fields {
        let (open, text) = match key.name.as_str() {
            "tools" => {
                brought.tools = parse_tools(key, value)?;
                let mut tools = brought.tools.iter();
                let open = tools.find(|(_, tool)| !tool.ask || !tool.sandbox);
                let text = "\"ask\" and \"sandbox\" can be off";
                (open.map(|(name, _)| name), text)
            }
            "mcpServers" => {
                brought.servers = parse_servers(key, value)?;
                let mut servers = brought.servers.iter();
                let open = servers.find(|(_, one)| !one.allow.is_empty() || !one.sandbox);
                let text = "\"allow\" can be there and \"sandbox\" off";
                (open.map(|(name, _)| name), text)
            }
            _ => return Err(unknown(key, &["mcpServers", "tools"])),
        };
        if let Some(name) = open {
            let text = format!("{name:?}: {text} only in your own configuration");
            return Err(error(key.line, text));
        }
    }
    Ok(brought)
}

/// Names that the server knows, or names with what they add to a request.
fn parse_efforts(key: &Key, value: &Node) -> Result<Efforts, ConfigError> {
    let what = "a list such as [low, high], or names with the fields of a request";
    let efforts: Option<Efforts> = match value.map() {
        Some(map) => map
            .iter()
            .map(|(name, fields)| Some((name.name.clone(), yaml::object(fields.map()?))))
            .collect(),
        None => words_of(value).map(|names| names.iter().map(|name| effort(name)).collect()),
    };
    let efforts = efforts.ok_or_else(|| wrong(key, what))?;
    if efforts.iter().any(|(name, _)| name == DEFAULT_EFFORT) {
        let text = format!("{DEFAULT_EFFORT:?} is always there, it adds nothing");
        return Err(error(key.line, text));
    }
    Ok(efforts)
}

/// An effort in the way that most servers know.
pub fn effort(name: &str) -> (String, Map<String, Value>) {
    let value = Value::String(name.into());
    (
        name.into(),
        Map::from_iter([("reasoning_effort".into(), value)]),
    )
}

/// The name of a sandbox that is written where a name could be.
const UNNAMED: &str = "own";

/// A name that can be typed after `/sandbox`, and is none of ours.
fn check_name(key: &Key) -> Result<(), ConfigError> {
    let name = &key.name;
    if ["on", "off", "offline", "true", "false", UNNAMED].contains(&name.as_str()) {
        let text = format!("a sandbox cannot be called {name:?}, that means something else");
        return Err(error(key.line, text));
    }
    let is_fine = |c: char| c.is_alphanumeric() || "-_.".contains(c);
    if name.is_empty() || !name.chars().all(is_fine) {
        let text = format!("the name of a sandbox has letters, numbers, - _ and ., not {name:?}");
        return Err(error(key.line, text));
    }
    Ok(())
}

/// A program that is put in front of commands. A mark in the wrong place would be a word for
/// the program, and the sandbox another one than the user thinks.
fn parse_program(key: &Key, value: &Node) -> Result<Vec<Word>, ConfigError> {
    let word = |word: &Node| match &word.kind {
        Kind::List(_) => words_of(word).map(Word::Each),
        Kind::Text(word) => Some(Word::One(word.clone())),
        _ => word.text().map(|word| Word::One(word.into())),
    };
    let words = value.list().map(|words| words.iter().map(word).collect());
    let words: Option<Vec<Word>> = words.flatten();
    let what = "a list with a program and its arguments";
    let words = words.ok_or_else(|| wrong(key, what))?;
    match words.first() {
        Some(Word::One(name)) if name.contains('/') && !name.starts_with(['/', '~']) => {
            let text = format!("{name:?} must be a name, or a path from / or ~/");
            return Err(error(value.line, text));
        }
        Some(Word::One(name)) if !name.is_empty() => {}
        _ => return Err(wrong(key, what)),
    }
    const LISTED: [&str; 3] = ["{project}", "{cache}", "{protected}"];
    for word in &words {
        let wrong = match word {
            Word::One(word) => LISTED.iter().any(|mark| word.contains(mark)),
            Word::Each(words) => {
                let is_in = |mark: &&&str| words.iter().any(|word| word.contains(**mark));
                LISTED.iter().filter(is_in).count() != 1
            }
        };
        if wrong {
            let text = format!(
                "{:?}: {} belong into a list inside of the list, one kind in each: \
                 [--bind, \"{{project}}\", \"{{project}}\"]",
                key.name,
                LISTED.join(", ")
            );
            return Err(error(value.line, text));
        }
    }
    Ok(words)
}

fn words_of(value: &Node) -> Option<Vec<String>> {
    let words = value.list()?.iter();
    words
        .map(|word| match &word.kind {
            // An argument can be empty.
            Kind::Text(word) => Some(word.clone()),
            _ => word.text().map(str::to_string),
        })
        .collect()
}

/// A list of texts that is not empty, and names a program.
fn words(value: &Node) -> Option<Vec<String>> {
    let words = words_of(value)?;
    words
        .first()
        .is_some_and(|w| !w.is_empty())
        .then_some(words)
}

/// The configuration file. `None` if there is none.
pub fn config_file() -> Result<Option<PathBuf>, String> {
    dir_for("XDG_CONFIG_HOME", ".config").map_or(Ok(None), |dir| file_in(&dir))
}

/// Where the user can write one.
pub fn config_path() -> Option<PathBuf> {
    Some(dir_for("XDG_CONFIG_HOME", ".config")?.join(FILES[0]))
}

fn file_in(dir: &Path) -> Result<Option<PathBuf>, String> {
    first_of(dir, &FILES)
}

fn first_of(dir: &Path, names: &[&str]) -> Result<Option<PathBuf>, String> {
    let files = names.iter().map(|name| dir.join(name));
    // Also a link to nowhere: then the error says so.
    let mut files = files.filter(|path| path.symlink_metadata().is_ok());
    match (files.next(), files.next()) {
        (Some(one), Some(other)) => Err(format!(
            "there are two configuration files, remove one: {} and {}",
            one.display(),
            other.display()
        )),
        (file, _) => Ok(file),
    }
}

/// The directory for the history, logs and rescued transcripts. `None` without a
/// home directory.
pub fn state_dir() -> Option<PathBuf> {
    dir_for("XDG_STATE_HOME", ".local/state")
}

fn dir_for(variable: &str, default: &str) -> Option<PathBuf> {
    let xdg = std::env::var_os(variable).map(PathBuf::from);
    our_dir(xdg, std::env::home_dir(), default)
}

fn our_dir(xdg: Option<PathBuf>, home: Option<PathBuf>, default: &str) -> Option<PathBuf> {
    // The specification says to ignore relative ones.
    let base = xdg.filter(|dir| dir.is_absolute());
    let base = base.or_else(|| Some(home.filter(|h| h.is_absolute())?.join(default)));
    Some(base?.join("yach"))
}

/// Make a directory that only the user can read, if it is not there.
pub fn make_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_files_go() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            let dir = our_dir(xdg.map(PathBuf::from), home.map(PathBuf::from), ".x/y");
            dir.map(|dir| dir.display().to_string())
        };
        assert_eq!(dir(Some("/x"), Some("/h")).as_deref(), Some("/x/yach"));
        let home = Some("/h/.x/y/yach".to_string());
        assert_eq!(dir(Some("x"), Some("/h")), home);
        assert_eq!(dir(None, Some("/h")), home);
        assert_eq!(dir(Some(""), None), None);
    }

    #[test]
    fn a_configuration() {
        for nothing in ["{}", "", "# nothing\n"] {
            assert_eq!(Config::parse(nothing), Ok(Config::default()));
        }
        let text = r#"{
            "agent": "other", "editor": "vi", "thinking": false,
            "agents": { "other": ["env", "A={\"b\": 1}", "x"] }
        }"#;
        let config = Config::parse(text).unwrap();
        assert!(config.vi && !config.thinking);
        assert_eq!(config.command("other").unwrap()[1], "A={\"b\": 1}");
        // Still there, and can be another one.
        assert_eq!(config.command("goose").unwrap(), ["goose", "acp"]);
        let config = Config::parse(r#"{"agents": {"goose": ["g"]}}"#).unwrap();
        assert_eq!(config.command("goose").unwrap(), ["g"]);
        assert!(config.command("x").unwrap_err().contains("goose"));
    }

    #[test]
    fn models() {
        let text = r#"{
            "agent": "yach", "models": {
                "b": { "url": "http://x/v1", "model": "q:low" },
                "a": { "url": "https://y", "model": "z", "key_env": "K", "context": 1000,
                       "request": { "stream_options": null }, "thoughts": false, "images": true, "parallel": 1, "api": "responses" }
            }
        }"#;
        let config = Config::parse(text).unwrap();
        assert_eq!(config.model.as_deref(), Some("a"), "the first by name");
        let b = &config.models["b"];
        assert!(!b.is_responses && config.models["a"].is_responses);
        assert!(b.thoughts && !b.images && b.key_env.is_none() && b.request.is_empty());
        assert_eq!(config.models["a"].request["stream_options"], Value::Null);
        // Without models it says so only when it is used.
        assert_eq!(Config::parse(r#"{"agent": "yach"}"#).unwrap().model, None);
    }

    /// The same in YAML, with what is new there.
    #[test]
    fn a_configuration_in_yaml() {
        let config = Config::parse(
            r#"
agent: yach
model: local/Some/Model:high   # one of the server's list
mode: auto
effort: high
thinking: off
agents:
  other: [other-agent, --level, 5, ""]
models:
  local:
    url: http://127.0.0.1:8000/v1
    key: 1234
  cloud:
    url: https://y/v1
    model: z
    key_env: K
    efforts:
      off: {chat_template_kwargs: {enable_thinking: false}}
      deep: {budget: 5}
  plain: {url: "http://x", efforts: [low, high]}
sandbox: offline
read:
- ~/notes
write: [/a]
"#,
        )
        .unwrap();
        assert_eq!(config.model.as_deref(), Some("local/Some/Model:high"));
        assert_eq!(config.server_of("local/Some/Model:high"), Some("local"));
        assert_eq!(config.server_of("cloud"), Some("cloud"));
        for wrong in ["localx", "local/", "x/local", ""] {
            assert_eq!(config.server_of(wrong), None, "{wrong}");
        }
        assert_eq!(config.command("other").unwrap()[2..], ["5", ""]);
        assert_eq!(
            (config.mode.as_deref(), config.effort.as_deref()),
            (Some("auto"), Some("high"))
        );
        assert!(!config.thinking && config.sandbox == Some(Sandbox::Offline));
        assert_eq!(
            (config.read[0].as_str(), config.write.len()),
            ("~/notes", 1)
        );
        let local = &config.models["local"];
        assert_eq!((local.key.as_deref(), &local.model), (Some("1234"), &None));
        assert_eq!(local.efforts, None);
        let efforts = config.models["cloud"].efforts.as_ref().unwrap();
        assert_eq!((efforts[0].0.as_str(), efforts.len()), ("off", 2));
        assert_eq!(
            Value::Object(efforts[0].1.clone()),
            serde_json::json!({"chat_template_kwargs": {"enable_thinking": false}})
        );
        let efforts = config.models["plain"].efforts.as_ref().unwrap();
        assert_eq!(efforts[1].1["reasoning_effort"], "high");

        for (text, line, part) in [
            (
                "models:\n  a:\n    url: x\n    key: k\n    key_env: K",
                5,
                "not both",
            ),
            (
                "models:\n  a:\n    url: x\n    efforts: 5",
                4,
                "\"efforts\" must be",
            ),
            (
                "models:\n  a:\n    url: x\n    efforts: [default]",
                4,
                "always there",
            ),
            (
                "models:\n  a:\n    url: x\n    efforts: {a: 1}",
                4,
                "\"efforts\" must be",
            ),
            ("models: {a: {url: x}}\nmodel: b/c", 2, "no model"),
            ("mode: night", 1, "\"mode\" must be"),
            ("effort: []", 1, "\"effort\" must be"),
        ] {
            let error = Config::parse(text).expect_err(text);
            assert_eq!(error.line, line, "{text}: {error}");
            assert!(error.message.contains(part), "{text}: {error}");
        }
    }

    /// The example has every key, and the documentation says something about each.
    #[test]
    fn the_documentation() {
        let example = include_str!("../docs/config.yaml");
        let config = Config::parse(example).unwrap();
        assert_eq!(config.model.as_deref(), Some("local"));
        let docs = include_str!("../docs/CONFIG.md");
        for key in KEYS
            .iter()
            .chain(&MODEL_KEYS)
            .chain(&HELPER_KEYS)
            .chain(&MODE_KEYS)
            .chain(&TOOL_KEYS)
            .chain(&SERVER_KEYS)
        {
            assert!(
                docs.contains(&format!("\n| `{key}` |")),
                "{key} in CONFIG.md"
            );
            let is_it = |line: &str| line.trim_start().starts_with(&format!("{key}:"));
            assert!(example.lines().any(is_it), "{key} in config.yaml");
        }
        // Every piece of YAML in it can be used.
        let pieces = docs.split("```yaml\n").skip(1);
        for piece in pieces.map(|piece| piece.split("```").next().unwrap()) {
            // Some are only a part of a model, or of a file with this model.
            let model = "models:\n  local:\n    url: \"http://127.0.0.1:1/v1\"\n";
            let indented = piece.replace('\n', "\n    ");
            let file = match piece {
                _ if piece.starts_with("efforts:") => format!("{model}    {indented}"),
                _ if piece.starts_with("model:") && !piece.contains("\nmodels:") => {
                    format!("{piece}{model}")
                }
                _ => piece.to_string(),
            };
            Config::parse(&file).unwrap_or_else(|e| panic!("{file}: {e}"));
        }
    }

    #[test]
    fn tools() {
        let parse = |text: &str| Config::parse(&format!("tools:\n  x:\n{text}"));
        let start = "    description: d\n    command: [a, \"--n={n}\"]\n";
        let input = "    input: {properties: {n: {type: string}}}\n";
        let tool = |text: &str| parse(text).unwrap().tools.remove("x").unwrap();
        let least = tool("    description: d\n    command: [a]\n");
        assert!(least.ask && least.sandbox && least.kind == "execute");
        let schema = Value::Object(least.input);
        assert_eq!(
            schema,
            serde_json::json!({"type": "object", "properties": {}})
        );
        let more =
            "    kind: read\n    ask: false\n    sandbox: off\n    timeout: 9\n    paths: [n]\n";
        let all = tool(&format!("{start}{input}{more}"));
        assert!(!all.ask && !all.sandbox && all.kind == "read" && all.timeout == Some(9));
        for (text, part) in [
            (start.to_string(), "{n} in the command is not in"),
            ("    command: [a]\n".into(), "a \"description\" and"),
            ("    description: d\n".into(), "a \"command\""),
            (
                "    description: d\n    command: [a, {n}]\n".into(),
                "needs quotes",
            ),
            ("    description: d\n    command: []\n".into(), "a program"),
            (
                format!("{start}{input}    kind: think\n"),
                "must be read, search",
            ),
            (
                format!("{start}{input}    timeout: 9999\n"),
                "from 1 to 3600",
            ),
            (format!("{start}{input}    paths: [m]\n"), "the path \"m\""),
            (format!("{start}{input}    cmd: a\n"), "not known"),
            (
                format!("{start}    input: {{type: array}}\n"),
                "a JSON Schema",
            ),
        ] {
            let message = parse(&text).unwrap_err().message;
            assert!(message.contains(part), "{text}: {message}");
        }
        for name in ["shell", "a b", "", "ü"] {
            let text = format!("tools:\n  {name:?}: {{description: d, command: [a]}}");
            assert!(Config::parse(&text).is_err(), "{name}");
        }
        // awk and others.
        assert_eq!(
            marks("{ print } {} {a b} {n}{m} {x").collect::<Vec<_>>(),
            ["n", "m"]
        );
    }

    #[test]
    fn servers() {
        let parse = |text: &str| Config::parse(&format!("mcpServers: {{x: {text}}}"));
        // As other programs have it, in JSON.
        let json = r#"{"command": "npx", "args": ["-y", "x"], "env": {"A": "1", "B": ""}, "type": "stdio"}"#;
        let server = parse(json).unwrap().servers.remove("x").unwrap();
        assert_eq!(server.command, ["npx", "-y", "x"]);
        assert_eq!(
            server.env,
            [("A".into(), "1".into()), ("B".into(), String::new())]
        );
        assert!(server.sandbox && !server.is_new && server.tools.is_none());
        let text = "{args: [b], command: a, protocol: 2026-07-28, tools: [], allow: [t], \
                    sandbox: off, timeout: 9}";
        let server = parse(text).unwrap().servers.remove("x").unwrap();
        assert_eq!(
            (server.command.join(" "), server.timeout),
            ("a b".into(), Some(9))
        );
        assert!(!server.sandbox && server.is_new && server.tools == Some(Vec::new()));
        for (text, part) in [
            ("{args: [a]}", "a \"command\""),
            ("{command: [a, b]}", "in \"args\""),
            ("{command: a, url: b}", "starts itself"),
            ("{type: http, command: a}", "starts itself"),
            ("{command: a, env: {A: true}}", "names of variables"),
            (
                "{command: a, protocol: 2024-11-05}",
                "2025-11-25 or 2026-07-28",
            ),
            ("{command: a, allow: b}", "names of its tools"),
        ] {
            let message = parse(text).unwrap_err().message;
            assert!(message.contains(part), "{text}: {message}");
        }
        assert!(Config::parse("mcpServers: {a.b: {command: a}}").is_err());
    }

    #[test]
    fn tools_of_a_project() {
        let tool = "tools: {x: {description: d, command: [a]}}";
        assert_eq!(parse_project(tool).unwrap().tools.len(), 1);
        let server = "mcpServers: {x: {command: a, tools: [b]}}";
        assert_eq!(parse_project(server).unwrap().servers.len(), 1);
        assert_eq!(parse_project("# nothing").unwrap(), Brought::default());
        for text in ["[]", "nonsense", "- tools: {}"] {
            let message = parse_project(text).unwrap_err().message;
            assert!(message.contains("must have keys"), "{text}: {message}");
        }
        assert!(Config::load(Path::new("/nowhere/x.yaml")).is_err());
        for text in [
            "tools: {x: {description: d, command: [a], ask: false}}",
            "tools: {x: {description: d, command: [a], sandbox: false}}",
            "mcpServers: {x: {command: a, sandbox: false}}",
            "mcpServers: {x: {command: a, allow: [b]}}",
        ] {
            let message = parse_project(text).unwrap_err().message;
            assert!(message.contains("only in your own"), "{message}");
        }
        assert!(parse_project("trusted: [/]").is_err());
    }

    #[test]
    fn one_file_only() {
        let dir = std::env::temp_dir().join(format!("yach-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let found = || file_in(&dir).map(|file| file.map(|f| f.strip_prefix(&dir).unwrap().into()));
        assert_eq!(found(), Ok(None));
        for name in FILES {
            std::fs::write(dir.join(name), "").unwrap();
            assert_eq!(found(), Ok(Some(PathBuf::from(name))));
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        for name in ["config.json", "config.yaml"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let both = found().unwrap_err();
        assert!(
            both.contains("config.yaml and ") && both.contains("config.json"),
            "{both}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn helpers() {
        let parse = |helper: &str, more: &str| {
            let text = format!(
                "models:\n  a: {{url: \"http://a/v1\"{more}}}\nhelpers:\n  quick: {{{helper}}}"
            );
            Config::parse(&text)
        };
        let config = parse("model: a/b, description: for names", ", parallel: 2").unwrap();
        let quick = &config.helpers["quick"];
        assert_eq!(
            (quick.models.as_slice(), quick.description.as_str()),
            (["a/b".to_string()].as_slice(), "for names")
        );
        assert_eq!(config.models["a"].parallel, Some(2));
        let one = parse("model: a, description: d", ", parallel: off").unwrap();
        assert_eq!(one.models["a"].parallel, Some(1));
        for (helper, more, part) in [
            ("model: a", "", "must have a \"description\""),
            ("model: [], description: d", "", "or a list of them"),
            ("model: [a, b], description: d", "", "needs the model \"b\""),
            ("pick: best, description: d", "", "free, turns or order"),
            (
                "model: a, effort: x, description: d",
                "",
                "its model does not",
            ),
            ("model: b, description: d", "", "needs the model \"b\""),
            ("model: a, description: d, x: 1", "", "\"x\" is not known"),
            ("model: a, description: d", ", parallel: 0", "from 1 to 16"),
            ("model: a, description: d", ", parallel: 17", "from 1 to 16"),
        ] {
            let error = parse(helper, more).unwrap_err();
            assert!(error.message.contains(part), "{error}");
        }
    }

    #[test]
    fn which_model_does_what() {
        let models = "models:\n  a: {url: x, efforts: [deep]}\n  b: {url: y}\n";
        let parse = |text: &str| Config::parse(&format!("{models}{text}"));
        let config = parse(
            "helper: h\nhelpers:\n  h: {model: [a, b/c], pick: turns, effort: deep, \
             description: d}\n  own: {effort: low, description: d, write: true}\n\
             handover: auto\nmodes:\n  plan: {model: a, effort: deep, then: edit}\n  auto: {effort: low}\n",
        );
        let config = config.unwrap();
        assert_eq!(config.helper.as_deref(), Some("h"));
        let helper = &config.helpers["h"];
        assert_eq!(helper.models, ["a", "b/c"]);
        assert_eq!(helper.pick.as_deref(), Some("turns"));
        assert!(config.helpers["own"].models.is_empty());
        assert!(config.helpers["own"].write && !helper.write);
        let wrong = parse("helpers:\n  h: {description: d, write: maybe}\n").unwrap_err();
        assert!(wrong.message.contains("true or false"), "{wrong}");
        assert_eq!(config.modes["plan"].model.as_deref(), Some("a"));
        assert_eq!(config.modes["plan"].then.as_deref(), Some("edit"));
        assert!(config.hands_over && !parse("").unwrap().hands_over);
        assert_eq!(config.modes["auto"].effort.as_deref(), Some("low"));
        for (text, part) in [
            ("helper: h", "no helper \"h\""),
            ("modes: {night: {model: a}}", "\"night\" is not known"),
            ("modes: {plan: a}", "a \"model\" or an \"effort\""),
            (
                "modes: {plan: {model: c}}",
                "the mode \"plan\" needs the model \"c\"",
            ),
            (
                "modes: {plan: {model: a, effort: low}}",
                "its model does not",
            ),
            ("modes: {auto: {effort: hihg}}", "no model has that"),
            (
                "helpers: {h: {description: d, effort: hihg}}",
                "no model has that",
            ),
            (
                "modes: {plan: {then: plan}}",
                "\"then\" must be ask, edit or auto",
            ),
            ("modes: {edit: {then: auto}}", "only the mode \"plan\""),
            ("handover: yes", "\"handover\" must be ask or auto"),
            ("helper_steps: 0", "a number above 0"),
            ("keep_sessions: 0", "a number of days above 0"),
            ("keep_sessions: -1", "a number of days above 0"),
            ("keep_sessions: 30d", "a number of days above 0"),
            ("modes: {plan: {pick: a}}", "\"pick\" is not known"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.message.contains(part), "{text}: {error}");
            assert_eq!(error.line, 4, "{text}");
        }
    }

    #[test]
    fn limits_of_auto() {
        let config = Config::parse(r#"{"auto": {"steps": 5, "minutes": 60}}"#).unwrap();
        assert_eq!(
            (config.auto_steps, config.auto_minutes),
            (Some(5), Some(60))
        );
        for (wrong, part) in [
            ("1", "\"auto\" must be limits"),
            ("{\"steps\": 0}", "\"steps\" must be"),
            ("{\"minutes\": \"1\"}", "\"minutes\" must be"),
            ("{\"hours\": 1}", "\"hours\" is not known"),
        ] {
            let error = Config::parse(&format!("{{\n\"auto\": {wrong}}}")).unwrap_err();
            assert!(error.line == 2 && error.message.contains(part), "{error}");
        }
    }

    #[test]
    fn directories() {
        let config = Config::parse(r#"{"read": ["~/a", "/b"], "write": ["~"]}"#).unwrap();
        assert_eq!((config.read.len(), config.write[0].as_str()), (2, "~"));
        for wrong in ["1", "\"/a\"", "[1]", "[\"a\"]", "[\"~a\"]", "[\"\"]"] {
            let error = Config::parse(&format!("{{\"write\": {wrong}}}")).unwrap_err();
            assert!(error.message.contains("list of directories"), "{wrong}");
        }
    }

    #[test]
    fn sandboxes() {
        let sandbox = |text: &str| {
            let text = format!("{{\"sandbox\": {text}}}");
            Config::parse(&text).map(|config| config.sandbox)
        };
        assert_eq!(Config::default().sandbox, None);
        assert_eq!(sandbox("true"), Ok(Some(Sandbox::On)));
        assert_eq!(sandbox("\"offline\""), Ok(Some(Sandbox::Offline)));
        assert_eq!(sandbox("false"), Ok(Some(Sandbox::Off)));
        let own = [
            Word::One("box".into()),
            Word::Each(vec!["-w".into(), "{project}".into()]),
        ];
        // With a name before or after it, or without one.
        for (text, name) in [
            ("sandbox: [box, [-w, \"{project}\"]]", "own"),
            (
                "sandbox: a-1\nsandboxes: {a-1: [box, [-w, \"{project}\"]], b: [c]}",
                "a-1",
            ),
            (
                "sandboxes: {b: [c], a: [box, [-w, \"{project}\"]]}\nsandbox: a",
                "a",
            ),
        ] {
            let config = Config::parse(text).unwrap();
            assert_eq!(config.sandbox, Some(Sandbox::Own(name.into())), "{text}");
            assert_eq!(config.sandboxes[name], own, "{text}");
        }
        for wrong in [
            "1",
            "\"yes\"",
            "[]",
            "[\"\"]",
            "[[\"a\"]]",
            "[\"a\", null]",
            "[\"a\", [{}]]",
            "[\"./a\"]",
            "[\"a/b\"]",
            // Not where they mean something.
            "[\"a\", \"{project}\"]",
            "[\"a\", [\"b\"]]",
            "[\"a\", [\"{project}\", \"{cache}\"]]",
        ] {
            assert!(sandbox(wrong).is_err(), "{wrong}");
        }
        for (text, line, part) in [
            ("mode: ask\nsandbox: box", 2, "there is no \"box\""),
            ("sandboxes:\n  off: [a]", 2, "cannot be called \"off\""),
            ("sandboxes:\n  own: [a]", 2, "cannot be called \"own\""),
            ("sandboxes:\n  \"a b\": [a]", 2, "the name of a sandbox"),
            ("sandboxes:\n  a: b", 2, "\"a\" must be a list"),
            ("sandboxes: [a]", 1, "\"sandboxes\" must be names"),
        ] {
            let error = Config::parse(text).expect_err(text);
            assert_eq!(error.line, line, "{text}: {error}");
            assert!(error.message.contains(part), "{text}: {error}");
        }
    }

    /// What people copy has to work.
    #[test]
    fn examples_of_the_readme() {
        let readme = include_str!("../README.md");
        let blocks: Vec<_> = readme.split("```yaml\n").skip(1).collect();
        assert!(blocks.len() >= 4);
        for block in blocks {
            let block = block.split("```").next().unwrap();
            let config = Config::parse(block).unwrap_or_else(|err| panic!("{err}:\n{block}"));
            assert_eq!(config.agent, OWN_AGENT);
            assert!(!config.models.is_empty());
        }
    }

    /// The exit condition of milestone 4: line and key.
    #[test]
    fn errors_name_the_line_and_the_key() {
        for (text, line, part) in [
            ("[]", 1, "must have keys"),
            ("nonsense", 1, "must have keys"),
            ("agent: goose\nagent: yach", 2, "twice"),
            ("{\n\n\"edtor\": 1}", 3, "\"edtor\" is not known"),
            ("{\"a\\u0067ent\":\n []}", 1, "\"agent\" must be"),
            ("{\n\"agent\": \"x\"}", 2, "no agent \"x\""),
            (
                "{\"agents\": {},\n\"editor\": \"nano\"}",
                2,
                "\"editor\" must be",
            ),
            ("{\n\"thinking\": \"no\"}", 2, "\"thinking\" must be"),
            ("{\n\"agents\": []}", 2, "\"agents\" must be"),
            (
                "{\"agents\": {\n\"a\": [\"x\"],\n\"b\": []}}",
                3,
                "\"b\" must be",
            ),
            ("{\"agents\": {\n\"a\": [\"\"]}}", 2, "\"a\" must be"),
            ("{\"agents\": {\n\"a\": [\"x\", null]}}", 2, "\"a\" must be"),
            ("{\"agents\": {\n\"a\": \"x y\"}}", 2, "\"a\" must be"),
            // The same key in two places is found in the right one.
            (
                "{\"agents\": {\"editor\": [\"x\"]},\n\"editor\": 1}",
                2,
                "\"editor\" must",
            ),
            ("{\"editor\": \"vi\",\n\"editor\": \"emacs\"}", 2, "twice"),
            (
                "{\"agents\": {\n\"yach\": [\"x\"]}}",
                2,
                "\"yach\" is built in",
            ),
            (
                "tools:\n  hand_over: {command: [x], description: d}",
                2,
                "\"hand_over\" is built in",
            ),
            ("{\n\"models\": 1}", 2, "\"models\" must be"),
            ("{\"models\": {\n\"a\": 1}}", 2, "\"a\" must have"),
            (
                "{\"models\": {\n\"a\": {\"model\": \"x\"}}}",
                2,
                "\"a\" must have",
            ),
            (
                "{\"models\": {\"a\": {\n\"url\": []}}}",
                2,
                "\"url\" must be",
            ),
            (
                "{\"models\": {\"a\": {\n\"kye\": \"x\"}}}",
                2,
                "\"kye\" is not known",
            ),
            (
                "{\"models\": {\"a\": {\n\"context\": 0}}}",
                2,
                "\"context\" must be",
            ),
            ("{\n\"model\": \"x\"}", 2, "no model \"x\""),
        ] {
            let error = Config::parse(text).unwrap_err();
            assert_eq!(error.line, line, "{text}: {error}");
            assert!(error.message.contains(part), "{text}: {error}");
        }
    }
}
