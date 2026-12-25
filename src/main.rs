//! The yach binary.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use yach::app;
use yach::backend::acp::AcpBackend;
use yach::backend::harness;
use yach::backend::harness::{
    Brought, HarnessBackend, HelperEntry, Mode, ModeModel, Pick, Settings, ToolEntry, mcp, model,
    models, sandbox,
};
use yach::backend::{Backend, Tap, Way};
use yach::cli::{self, Action, Agent};
use yach::config::{self, Config, Sandbox, Word};
use yach::log::ProtocolLog;
use yach::model::{SessionId, ToolKind};
use yach::serve::{Host, Wanted};
use yach::ui::sanitize::SafeText;

/// Exit code for wrong arguments, as most programs use.
const USAGE_ERROR: u8 = 2;

fn main() -> ExitCode {
    let action = match cli::parse(std::env::args_os().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            complain(&err.to_string());
            return ExitCode::from(USAGE_ERROR);
        }
    };
    let result = match action {
        Action::Help => print(cli::HELP),
        Action::Version => print(&format!("yach {}\n", cli::VERSION_LONG)),
        Action::Run {
            agent,
            resume,
            log_protocol,
        } => run_interface(agent, resume, log_protocol),
        Action::Print {
            prompt,
            agent,
            log_protocol,
        } => print_answer(&prompt, agent, log_protocol),
        Action::Serve { log_protocol } => serve(log_protocol),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            complain(&message);
            ExitCode::FAILURE
        }
    }
}

/// Which agent to start.
enum Kind {
    /// The program and its arguments, it speaks ACP.
    Program(Vec<String>),
    /// The one that is built in.
    Own,
}

/// What to run.
struct Setup {
    agent: Kind,
    /// The arguments for yach to get this agent again.
    arguments: Vec<String>,
    cwd: PathBuf,
    config: Config,
}

fn load_config() -> Result<Config, String> {
    match config::config_file()? {
        Some(path) => Ok(Config::load(&path)?),
        None => Ok(Config::default()),
    }
}

fn setup(agent: Agent) -> Result<Setup, String> {
    let cwd = std::env::current_dir().map_err(|err| format!("no current directory: {err}"))?;
    let config = load_config()?;
    let kind = |name: &str| match name {
        config::OWN_AGENT => Ok(Kind::Own),
        name => Ok::<_, String>(Kind::Program(config.command(name)?.to_vec())),
    };
    let (agent, arguments) = match agent {
        Agent::Default => (kind(&config.agent)?, Vec::new()),
        Agent::Named(name) => (kind(&name)?, vec!["--agent".into(), name]),
        Agent::Command(command) => {
            let arguments = [vec!["--".into()], command.clone()].concat();
            (Kind::Program(command), arguments)
        }
    };
    Ok(Setup {
        agent,
        arguments,
        cwd,
        config,
    })
}

/// What the agent that is built in needs, from the configuration.
fn own_settings(config: &Config, tap: Option<Tap>) -> Result<Settings, String> {
    let mut models = Vec::new();
    let first = config.model.as_deref().unwrap_or_default();
    let used = config.server_of(first);
    for (name, model) in &config.models {
        let is_used = Some(name.as_str()) == used;
        let helpers = config.helpers.values().flat_map(|one| &one.models);
        let modes = config.modes.values().filter_map(|mode| mode.model.as_ref());
        let is_named = helpers
            .chain(modes)
            .any(|model| config.server_of(model) == Some(name));
        let key = match &model.key_env {
            // Only the one that is used has to be there.
            Some(variable) => match std::env::var(variable).unwrap_or_default().trim() {
                key if !key.is_empty() => Some(key.to_string()),
                _ if !is_used && !is_named => continue,
                _ => {
                    return Err(format!(
                        "the model {name:?} needs a key, but the environment variable \
                         {variable} is not set"
                    ));
                }
            },
            None => model.key.clone(),
        };
        let id = model.model.as_deref().unwrap_or_default();
        let made = model::Model::new(name, &model.url, id, key);
        let mut made = made.map_err(|why| {
            let file = config::config_path().unwrap_or_default();
            format!("{}: the model {name:?}: {why}", file.display())
        })?;
        made.context = model.context;
        if model.is_responses {
            made.api = model::Api::Responses;
        }
        made.request = model.request.clone();
        made.efforts = match &model.efforts {
            Some(efforts) => efforts.clone(),
            None => config::EFFORTS.map(config::effort).into(),
        };
        made.thoughts = model.thoughts;
        made.images = model.images;
        made.parallel = model.parallel.unwrap_or(made.parallel);
        // The first one is used.
        if is_used {
            let id = first.strip_prefix(&format!("{name}/"));
            let other = id.map(|id| made.other(id, None));
            models.insert(0, made);
            other.into_iter().for_each(|other| models.insert(0, other));
        } else {
            models.push(made);
        }
    }
    let mut warnings = Vec::new();
    if config.models.is_empty() {
        let found = models::find_local(&models::LOCAL_PORTS);
        if found.models.is_empty() {
            return Err(no_model(&found.locked));
        }
        for mut model in found.models {
            model.efforts = config::EFFORTS.map(config::effort).into();
            models.push(model);
        }
        let servers: Vec<_> = models.iter().map(|m| m.target.authority()).collect();
        warnings.push(format!(
            "no models in the configuration, so this uses what runs on this machine: {}",
            servers.join(", ")
        ));
    }
    let mut settings = Settings::new(models);
    settings.warnings = warnings;
    let mode = config.mode.as_deref().map(Mode::from_value);
    settings.mode = mode.flatten().unwrap_or_default();
    settings.effort.clone_from(&config.effort);
    settings.outputs = config::state_dir().map(|dir| dir.join("outputs"));
    settings.copies = config::state_dir().map(|dir| dir.join("copies"));
    settings.sessions = config::state_dir().map(|dir| dir.join("sessions"));
    settings.hidden = config
        .models
        .values()
        .filter_map(|m| m.key_env.clone())
        .collect();
    settings.sandbox = match &config.sandbox {
        None => sandbox::Setting::Unset,
        Some(Sandbox::On) => sandbox::Setting::On,
        Some(Sandbox::Offline) => sandbox::Setting::Offline,
        Some(Sandbox::Off) => sandbox::Setting::Off,
        Some(Sandbox::Own(name)) => sandbox::Setting::Own(name.clone()),
    };
    let word = |word: &Word| match word {
        Word::One(word) => sandbox::Word::One(word.clone()),
        Word::Each(words) => sandbox::Word::Each(words.clone()),
    };
    let own = config.sandboxes.iter();
    let own = own.map(|(name, words)| (name.clone(), words.iter().map(word).collect()));
    settings.sandboxes = own.collect();
    settings.shell = config.shell;
    // Other agents use the second one.
    let home = std::env::home_dir().unwrap_or_default();
    settings.skills = [".agents/skills", ".claude/skills"]
        .map(|dir| home.join(dir))
        .into();
    settings.instructions = Some(home.join(".agents/AGENTS.md"));
    settings.tools = config.tools.iter().map(tool_entry).collect();
    let trusted = trusted(config);
    settings.find_brought = Some(Box::new(move |cwd| brought(cwd, &trusted)));
    settings.servers = config.servers.iter().map(server_entry).collect();
    settings.read.clone_from(&config.read);
    settings.write.clone_from(&config.write);
    let helper = |(name, helper): (&String, &config::Helper)| HelperEntry {
        name: name.clone(),
        models: helper.models.clone(),
        pick: match helper.pick.as_deref() {
            Some("turns") => Pick::Turns,
            Some("order") => Pick::Order,
            _ => Pick::Free,
        },
        effort: helper.effort.clone(),
        description: helper.description.clone(),
        is_default: config.helper.as_ref() == Some(name),
        writes: helper.write,
    };
    settings.helpers = config.helpers.iter().map(helper).collect();
    let mode = |(name, mode): (&String, &config::ModeModel)| {
        let model = ModeModel {
            model: mode.model.clone(),
            effort: mode.effort.clone(),
            then: mode.then.as_deref().and_then(Mode::from_value),
        };
        Some((Mode::from_value(name)?, model))
    };
    settings.modes = config.modes.iter().filter_map(mode).collect();
    settings.hands_over = config.hands_over;
    settings.helper_steps = config.helper_steps.unwrap_or(settings.helper_steps);
    let days = |n: u32| Duration::from_secs(24 * 60 * 60 * u64::from(n));
    settings.keep_sessions = config.keep_sessions.map(days);
    settings.auto_steps = config.auto_steps;
    let minutes = |n: u32| Duration::from_secs(60 * u64::from(n));
    settings.auto_time = config.auto_minutes.map(minutes);
    settings.tap = tap;
    Ok(settings)
}

/// There is nothing in the configuration, and nothing was found.
fn no_model(locked: &[String]) -> String {
    let (what, todo, url, key) = match locked.first() {
        Some(server) => (
            format!("the model server at {server} wants a key"),
            "Write it",
            format!("http://{server}/v1"),
            "\n      key: THE-KEY",
        ),
        None => {
            let ports = models::LOCAL_PORTS.map(|port| port.to_string()).join(", ");
            (
                format!("no model server answers on this machine (127.0.0.1, ports {ports})"),
                "Start one, or write the one to use",
                "http://127.0.0.1:8000/v1".into(),
                "",
            )
        }
    };
    let file = config::config_path().map_or("the configuration file".into(), |path| {
        path.display().to_string()
    });
    format!(
        "{what}.\n{todo} into {file}:\n\n  models:\n    local:\n      \
         url: {url}{key}\n\nMore, also for cloud providers: \
         https://github.com/sstanfield/yach#connect-a-model\nFor another agent: yach --agent goose"
    )
}

fn tool_entry((name, tool): (&String, &config::Tool)) -> ToolEntry {
    let mut entry = ToolEntry::new(name, tool.command.clone());
    entry.description.clone_from(&tool.description);
    entry.input = tool.input.clone().into();
    entry.kind = match tool.kind.as_str() {
        "read" => ToolKind::Read,
        "search" => ToolKind::Search,
        "edit" => ToolKind::Edit,
        "delete" => ToolKind::Delete,
        "move" => ToolKind::Move,
        "fetch" => ToolKind::Fetch,
        "other" => ToolKind::Other,
        _ => ToolKind::Execute,
    };
    entry.asks = tool.ask;
    entry.in_sandbox = tool.sandbox;
    entry.timeout = tool.timeout.unwrap_or(entry.timeout);
    entry.paths.clone_from(&tool.paths);
    entry
}

/// The directories that the user trusts, without links. One that is not there is nothing.
fn trusted(config: &Config) -> Vec<PathBuf> {
    let home = std::env::home_dir().unwrap_or_default();
    let full = |dir: &String| match dir.strip_prefix('~') {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => dir.into(),
    };
    let dirs = config.trusted.iter().map(full);
    dirs.filter_map(|dir| dir.canonicalize().ok()).collect()
}

fn server_entry((name, server): (&String, &config::Server)) -> mcp::Entry {
    let mut entry = mcp::Entry::new(name, server.command.clone());
    entry.env.clone_from(&server.env);
    entry.tools.clone_from(&server.tools);
    entry.allow.clone_from(&server.allow);
    entry.in_sandbox = server.sandbox;
    entry.timeout = server.timeout.map_or(entry.timeout, Duration::from_secs);
    entry.is_new = server.is_new;
    entry
}

/// What a project brings, if the user trusts it.
fn brought(cwd: &Path, trusted: &[PathBuf]) -> Brought {
    let nothing = |why| Brought {
        warnings: vec![why],
        ..Brought::default()
    };
    let (file, dir) = match config::project_file(cwd) {
        Ok(Some(found)) => found,
        Ok(None) => return Brought::default(),
        Err(why) => return nothing(why),
    };
    if !trusted.iter().any(|known| dir.starts_with(known)) {
        return nothing(format!(
            "this project has tools of its own, which are not used. Look at {}, and add {} to \
             \"trusted\" in the configuration if they are fine",
            file.display(),
            dir.display()
        ));
    }
    let brought = match config::brought(&file) {
        Ok(brought) => brought,
        Err(why) => return nothing(why),
    };
    let mut servers: Vec<_> = brought.servers.iter().map(server_entry).collect();
    for server in &mut servers {
        server.is_from_project = true;
    }
    Brought {
        tools: brought.tools.iter().map(tool_entry).collect(),
        servers,
        warnings: Vec::new(),
    }
}

/// How to start the agent, once or again.
fn starter(agent: Kind, config: Config, cwd: PathBuf, tap: Option<Tap>) -> app::Start {
    Box::new(move |sink| match &agent {
        Kind::Program(command) => {
            match AcpBackend::start_with_tap(command, &cwd, sink, tap.clone()) {
                Ok(backend) => Ok(Box::new(backend) as Box<dyn Backend>),
                Err(err) => Err(app::cannot_start(command, &err)),
            }
        }
        Kind::Own => {
            let settings = own_settings(&config, tap.clone())?;
            Ok(Box::new(HarnessBackend::start(settings, sink)))
        }
    })
}

/// The protocol log, if the user wants it. Its path goes to stderr at the end.
fn protocol_log(wanted: bool) -> Result<Option<(PathBuf, Tap)>, String> {
    if !wanted {
        return Ok(None);
    }
    let dir = config::state_dir().ok_or("no home directory for the protocol log")?;
    let log = config::make_private_dir(&dir).and_then(|()| ProtocolLog::create(&dir));
    let log = log.map_err(|err| format!("no protocol log in {}: {err}", dir.display()))?;
    let path = log.path.clone();
    let tap = move |way, line: &[u8]| log.message(way == Way::ToAgent, line);
    Ok(Some((path, Arc::new(tap))))
}

fn say_where(log: Option<(PathBuf, Tap)>) {
    if let Some((path, _)) = log {
        complain(&format!("the protocol log is {}", path.display()));
    }
}

fn run_interface(agent: Agent, resume: Option<String>, log_protocol: bool) -> Result<(), String> {
    let Setup {
        agent,
        arguments,
        cwd,
        config,
    } = setup(agent)?;
    let log = protocol_log(log_protocol)?;
    let tap = log.as_ref().map(|(_, tap)| Arc::clone(tap));
    let options = app::Options {
        cwd: cwd.clone(),
        resume: resume.map(SessionId),
        state_dir: config::state_dir(),
        agent: arguments,
        vi: config.vi,
        hide_thinking: !config.thinking,
    };
    let result = app::run(starter(agent, config, cwd, tap), options);
    say_where(log);
    result
}

fn print_answer(prompt: &str, agent: Agent, log_protocol: bool) -> Result<(), String> {
    let Setup {
        agent, cwd, config, ..
    } = setup(agent)?;
    let log = protocol_log(log_protocol)?;
    let tap = log.as_ref().map(|(_, tap)| Arc::clone(tap));
    let start = starter(agent, config, cwd.clone(), tap);
    let result = app::print::run(prompt, start, &cwd);
    say_where(log);
    result
}

/// Be the agent of a client on stdin and stdout.
fn serve(log_protocol: bool) -> Result<(), String> {
    let log = protocol_log(log_protocol)?;
    let tap = log.as_ref().map(|(_, tap)| Arc::clone(tap));
    // Now, since a client may end this in any way.
    say_where(log);
    if io::stdin().is_terminal() {
        complain("--acp waits for a program such as Zed on stdin, see docs/ACP.md. Ctrl-C ends it");
    }
    let start = |wanted: Wanted, sink| {
        // As it is now: this can run for days.
        let mut settings = own_settings(&load_config()?, None)?;
        for server in wanted.servers {
            // The user's own ones have their names.
            if settings.servers.iter().all(|own| own.name != server.name) {
                settings.servers.push(server);
            }
        }
        let dirs = wanted.dirs.iter().map(|dir| dir.display().to_string());
        settings.write.extend(dirs);
        Ok(Box::new(HarnessBackend::start(settings, sink)) as Box<dyn Backend>)
    };
    let list = |cwd: Option<&Path>| {
        let dir = config::state_dir().map(|dir| dir.join("sessions"));
        dir.map_or(Vec::new(), |dir| harness::sessions(&dir, cwd))
    };
    let delete = |id: &SessionId| match config::state_dir() {
        Some(dir) => harness::delete_session(&dir.join("sessions"), id),
        None => Ok(()),
    };
    yach::serve::run(Host {
        start: Arc::new(start),
        list: Arc::new(list),
        delete: Arc::new(delete),
        tap,
        note: complain,
    })
}

fn print(text: &str) -> Result<(), String> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        // yach --help | head -1 is fine.
        Err(err) if err.kind() != io::ErrorKind::BrokenPipe => {
            Err(format!("cannot write to stdout: {err}"))
        }
        _ => Ok(()),
    }
}

fn complain(message: &str) {
    // Nothing to do when stderr is gone. The message can have text from an agent.
    let _ = writeln!(io::stderr().lock(), "yach: {}", SafeText::new(message));
}
