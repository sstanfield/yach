//! yach's own agent with a server that plays the model. The names in the comments are the
//! requirements in docs/HARNESS.md.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[macro_use]
mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command as Process;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use common::agent::{Agent, is_idle};
use common::model_server::{ModelServer, Say, last};
use common::tmux::Tmux;
use serde_json::{Value, json};
use yach::backend::BackendError;
use yach::backend::harness::model::Model;
use yach::backend::harness::sandbox::{Setting, Word};
use yach::backend::harness::{HarnessBackend, HelperEntry, Mode, ModeModel, Pick, Settings};
use yach::model::state::{Kind, State, ToolState};
use yach::model::*;

/// A project directory that goes away.
struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("yach-project-{}-{number}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(dir.join("project")).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn cwd(&self) -> PathBuf {
        self.0.join("project")
    }

    fn agent(&self, settings: Settings) -> Agent {
        let start = |sink| Box::new(HarnessBackend::start(settings, sink)) as Box<_>;
        Agent::in_directory(start, &self.cwd())
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn shell(command: &str) -> Say {
    Say::call("shell", &json!({"command": command}).to_string())
}

/// The tools that a request offers.
fn offered(body: &str) -> Vec<String> {
    let body: Value = serde_json::from_str(body).unwrap();
    let tools = body["tools"].as_array().unwrap().iter();
    tools
        .map(|tool| tool["function"]["name"].as_str().unwrap().into())
        .collect()
}

/// The model answers each request with the next of these, then with "end".
fn steps(steps: Vec<Vec<Say>>) -> ModelServer {
    let steps = Mutex::new(steps.into_iter());
    let end = || vec![Say::Text("end")];
    ModelServer::start(move |_| steps.lock().unwrap().next().unwrap_or_else(end))
}

fn set_mode(agent: &mut Agent, mode: &str) {
    let session = agent.session.clone();
    agent.submit(Command::SetOption {
        session,
        option: "mode".into(),
        value: mode.into(),
    });
}

/// Give a prompt and answer every question in the same way.
fn work(agent: &mut Agent, answer: &str) -> (Vec<AgentEvent>, StopReason) {
    agent.prompt("go").unwrap();
    let mut events = Vec::new();
    loop {
        let event = agent.next();
        if let AgentEvent::Permission { request, .. } = &event {
            agent.answer(*request, answer).unwrap();
        }
        let reason = match &event {
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            } => Some(reason.clone()),
            _ => None,
        };
        events.push(event);
        if let Some(reason) = reason {
            return (events, reason);
        }
    }
}

fn messages(body: &str) -> Vec<Value> {
    let body: Value = serde_json::from_str(body).unwrap();
    body["messages"].as_array().unwrap().clone()
}

/// The results of tools that the model got with the last request.
fn results(server: &ModelServer) -> Vec<String> {
    let messages = messages(server.bodies().last().unwrap());
    let tools = messages.iter().filter(|m| m["role"] == "tool");
    tools
        .map(|m| m["content"].as_str().unwrap().into())
        .collect()
}

/// H2: each call has one result, right after it.
fn check_history(body: &str) {
    let mut open: Vec<String> = Vec::new();
    let mut seen = Vec::new();
    for message in messages(body) {
        if message["role"] == "tool" {
            let id = message["tool_call_id"].as_str().unwrap();
            let at = open.iter().position(|open| open == id);
            open.remove(at.unwrap_or_else(|| panic!("{id} is not open: {body}")));
            continue;
        }
        assert!(open.is_empty(), "no result for {open:?}: {body}");
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let id = call["id"].as_str().unwrap().to_string();
            assert!(!seen.contains(&id), "{id} twice: {body}");
            let arguments = call["function"]["arguments"].as_str().unwrap();
            assert!(
                serde_json::from_str::<Value>(arguments)
                    .unwrap()
                    .is_object()
            );
            seen.push(id.clone());
            open.push(id);
        }
    }
    assert!(open.is_empty(), "no result for {open:?}: {body}");
}

fn count(events: &[AgentEvent], is_it: impl Fn(&AgentEvent) -> bool) -> usize {
    events.iter().filter(|event| is_it(event)).count()
}

fn is_question(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::Permission { .. })
}

#[test]
fn reads_and_runs() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "content\n").unwrap();
    fs::write(project.cwd().join("AGENTS.md"), "Be kind.").unwrap();
    let server = steps(vec![vec![
        Say::Text("I look."),
        // Names and arguments as other models write them.
        Say::call("read_file", r#"{"path": "a.txt", "limit": "5"}"#),
        Say::call("bash", r#"{"command": "echo out; exit 2",}"#),
    ]]);
    let mut agent = project.agent(server.settings());
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    assert_eq!(results(&server), ["1\tcontent\n", "out\n[exit code 2]"]);
    assert_eq!(count(&events, is_question), 1, "not for the file");
    let tokens = events.iter().find_map(|event| match event {
        AgentEvent::Tokens { tokens, .. } => Some((tokens.total, tokens.written)),
        _ => None,
    });
    assert_eq!(tokens, Some((220, 20)));
    let bodies = server.bodies();
    assert!(bodies[0].contains("Be kind."));
    bodies.iter().for_each(|body| check_history(body));

    // H11: what was sent stays as it was.
    work(&mut agent, "yes");
    let bodies: Vec<_> = server.bodies().iter().map(|body| messages(body)).collect();
    assert_eq!(bodies.len(), 3);
    for pair in bodies.windows(2) {
        assert!(pair[1].len() > pair[0].len() && pair[1].starts_with(&pair[0]));
    }
}

/// The model has a directory for temporary files, and nothing else there.
#[test]
fn temporary_files() {
    let project = Project::new();
    let base = project.0.join("tmp");
    fs::create_dir(&base).unwrap();
    fs::write(base.join("other"), "password").unwrap();
    let start = || {
        let next = AtomicUsize::new(0);
        let server = ModelServer::start(move |request| {
            let (_, said) = last(request);
            let file = |name: &str| format!("{}/{name}", said.trim());
            match next.fetch_add(1, Ordering::Relaxed) {
                0 => vec![shell(
                    "mkdir \"$TMPDIR/d\"; echo hi > \"$TMPDIR/d/f\"; echo \"$TMPDIR\"",
                )],
                1 => vec![
                    Say::call("read", &json!({"path": file("d/f")}).to_string()),
                    write("$TMPDIR/new/a", "x\n"),
                    edit(&file("new/a"), "x", "y"),
                    Say::call("read", &json!({"path": file("../other")}).to_string()),
                ],
                _ => vec![Say::Text("end")],
            }
        });
        let mut settings = server.settings();
        settings.temp = base.clone();
        (project.agent(settings), server)
    };
    let own = || {
        let names = fs::read_dir(&base).unwrap();
        let dirs = names.map(|entry| entry.unwrap().path());
        dirs.filter(|path| path.is_dir()).collect::<Vec<_>>()
    };
    let (mut agent, _server) = start();
    // For the command, and for the file of somebody else.
    let (events, _) = work(&mut agent, "yes");
    assert_eq!(count(&events, is_question), 2, "{events:?}");
    let [dir] = own().try_into().unwrap();
    assert_eq!(fs::read(dir.join("new/a")).unwrap(), b"y\n");
    let mode = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&dir).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o700);
    // The user may want what is in there.
    drop(agent);
    assert_eq!(own(), std::slice::from_ref(&dir));
    fs::remove_dir_all(&dir).unwrap();

    let (mut agent, server) = start();
    set_mode(&mut agent, "auto");
    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 1);
    let results = results(&server);
    assert_eq!(results[1], "1\thi\n");
    assert!(results[4].starts_with("The user did not"), "{results:?}");
    drop(agent);
    fs::remove_dir_all(own().remove(0)).unwrap();

    // Not used, so nothing stays. And it works without one.
    let server = steps(Vec::new());
    let mut settings = server.settings();
    settings.temp = base.clone();
    drop(project.agent(settings));
    assert!(own().is_empty());
    let mut settings = server.settings();
    settings.temp = base.join("other");
    let mut agent = project.agent(settings);
    let (events, reason) = work(&mut agent, "");
    assert_eq!(reason, StopReason::Done, "{events:?}");
}

/// H4: a tool says nothing about the text of a file before the answer.
#[test]
fn no_guesses_about_a_secret() {
    let project = Project::new();
    fs::write(project.0.join("secret"), "password=b\n").unwrap();
    fs::write(project.cwd().join(".env"), "password=b\n").unwrap();
    let guess = |path, text| edit(path, text, "x");
    let calls = || {
        vec![vec![
            guess("../secret", "password=a"),
            guess("../secret", "password=b"),
            guess(".env", "password=a"),
            guess(".env", "password=b"),
        ]]
    };
    for (mode, questions) in [("ask", 4), ("auto", 4)] {
        let server = steps(calls());
        let mut agent = project.agent(server.settings());
        set_mode(&mut agent, mode);
        let (events, _) = work(&mut agent, "no");
        assert_eq!(count(&events, is_question), questions, "{mode}");
        let results = results(&server);
        assert!(
            results[0] == results[1] && results[2] == results[3],
            "{results:?}"
        );
    }
    // Who may use the file learns what is wrong.
    let server = steps(calls());
    let mut agent = project.agent(server.settings());
    work(&mut agent, "yes");
    let results = results(&server);
    assert!(results[0].contains("is not there") && results[1].starts_with("Changed"));
}

/// H9, for any tool: an error can be as long as what the model wrote.
#[test]
fn long_errors() {
    let project = Project::new();
    let path = json!({"path": "\u{e4}/".repeat(100_000)}).to_string();
    let server = steps(vec![vec![Say::call("read", &path)]]);
    work(&mut project.agent(server.settings()), "yes");
    let results = results(&server);
    assert!(results[0].len() < 52 * 1024 && results[0].contains("cut out"));
}

/// H4: nothing happens before the answer, or after a no.
#[test]
fn nothing_without_an_answer() {
    let project = Project::new();
    fs::write(project.0.join("secret"), "password").unwrap();
    std::os::unix::fs::symlink(project.0.join("secret"), project.cwd().join("link")).unwrap();
    let calls = || {
        vec![vec![
            shell("touch ran1"),
            Say::call("bash", r#"{"command": "touch ran2""#),
            Say::call("read", r#"{"path": "../secret"}"#),
            Say::call("read", r#"{"path": "link"}"#),
        ]]
    };
    let server = steps(calls());
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    for n in 0..4 {
        let events = agent.wait_for(is_question);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(fs::read_dir(project.cwd()).unwrap().count(), 1, "call {n}");
        let Some(AgentEvent::Permission { request, .. }) = events.last() else {
            unreachable!();
        };
        agent.answer(*request, "no").unwrap();
    }
    agent.wait_for(is_idle);
    assert_eq!(
        results(&server),
        ["The user did not allow this. It did not run."; 4]
    );
    assert!(!server.bodies().concat().contains("password"));

    // H15: in auto commands run, and only the files outside need an answer.
    let server = steps(calls());
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 2);
    let results = results(&server);
    assert_eq!(results[..2], ["[no output]", "[no output]"]);
    assert_eq!(
        results[2..],
        ["The user did not allow this. It did not run."; 2]
    );
    assert!(project.cwd().join("ran1").exists() && project.cwd().join("ran2").exists());
    assert!(!server.bodies().concat().contains("password"));
}

/// The modes between a question for everything and none.
#[test]
fn plan_and_edit() {
    let project = Project::new();
    fs::write(project.cwd().join("a"), "1\n").unwrap();
    let calls = || vec![edit("a", "1", "2"), shell("true")];
    let end = || vec![Say::Text("end")];
    let server = steps(vec![calls(), end(), end(), calls(), end()]);
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "plan");
    let (events, _) = work(&mut agent, "all");
    assert_eq!(count(&events, is_question), 1, "for the command");
    assert!(results(&server)[0].contains("wants a plan first"));
    assert_eq!(fs::read(project.cwd().join("a")).unwrap(), b"1\n");
    let note = |n: usize, text: &str| {
        let messages = messages(&server.bodies()[n]);
        let is_it = |m: &&Value| m["role"] == "user" && m.to_string().contains(text);
        messages.iter().filter(is_it).count()
    };
    assert_eq!(note(0, "[yach: the user wants a plan"), 1);
    // Said once, also after the session was opened again: then the mode is "ask".
    let (id, cwd) = (agent.session.clone(), project.cwd());
    load(&mut agent, &id, cwd);
    work(&mut agent, "no");
    assert_eq!(note(2, "files can be changed again"), 1);
    set_mode(&mut agent, "edit");
    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 1, "for the command");
    assert_eq!(fs::read(project.cwd().join("a")).unwrap(), b"2\n");
    assert_eq!(note(4, "files can be changed again"), 1);
    server.bodies().iter().for_each(|body| check_history(body));
}

fn read(path: &str) -> Say {
    Say::call("read", &json!({"path": path}).to_string())
}

/// What is free to read, and what always asks.
#[test]
fn places_that_are_free() {
    let project = Project::new();
    let dir = |name: &str| {
        let dir = project.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f"), "text\n").unwrap();
    };
    for name in ["notes", "lib", ".git", "docs", "project/.agents"] {
        dir(name);
    }
    fs::write(project.0.join("notes/.env"), "x").unwrap();
    fs::write(project.0.join("lib/AGENTS.md"), "Be brief.").unwrap();
    let calls = |dir: &str| {
        // The rest of the repository, both lists of the configuration, a secret, and what
        // steers agents.
        vec![
            read("../docs/f"),
            read("../notes/f"),
            edit("../lib/f", "text", "new"),
            read("../notes/.env"),
            edit("../docs/f", "text", "new"),
            edit(".agents/f", "text", "new"),
            read(dir),
        ]
    };
    let server = steps(vec![calls("/usr/share")]);
    let mut settings = server.settings();
    let name = |dir: &str| project.0.join(dir).display().to_string();
    (settings.read, settings.write) = (vec![name("notes"), "/no/such".into()], vec![name("lib")]);
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    let (events, _) = work(&mut agent, "no");
    let results = results(&server);
    assert_eq!(count(&events, is_question), 3, "{results:?}");
    assert!(
        results[..2].iter().all(|text| text == "1\ttext\n"),
        "{results:?}"
    );
    assert!(results[2].starts_with("Changed"));
    // The model knows of the one that it may change, and what its instructions are.
    let first = &messages(&server.bodies()[0])[0];
    let first = first["content"].as_str().unwrap();
    assert!(first.contains("another project in") && first.contains("Be brief."));
    assert!(
        results[3..6]
            .iter()
            .all(|text| text.starts_with("The user did not"))
    );
    assert!(!results[6].starts_with("The user"));
    assert!(format!("{events:?}").contains("in \\\"read\\\": cannot use /no/such"));
}

/// An answer can open a directory, and a session can have more than one project.
#[test]
fn more_projects() {
    let project = Project::new();
    let other = project.0.join("other");
    fs::create_dir_all(other.join("a")).unwrap();
    fs::create_dir(other.join(".git")).unwrap();
    for name in ["f", "a/f", "g"] {
        fs::write(other.join(name), "1\n").unwrap();
    }
    fs::write(other.join("AGENTS.md"), "Be brief.").unwrap();
    let end = || vec![Say::Text("end")];
    let server = steps(vec![
        vec![read("../other/f"), read("../other/a/f")],
        end(),
        vec![edit("../other/f", "1", "2"), edit("../other/a/f", "1", "2")],
        end(),
        vec![edit("../other/g", "1", "2")],
        end(),
        vec![edit("../other/g", "2", "3")],
    ]);
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings
    };
    let mut agent = project.agent(settings());
    let (events, _) = work(&mut agent, "dir");
    assert_eq!(count(&events, is_question), 1, "the root of it is open");
    set_mode(&mut agent, "edit");
    let (events, _) = work(&mut agent, "project");
    assert_eq!(count(&events, is_question), 1);
    assert_eq!(fs::read(other.join("a/f")).unwrap(), b"2\n");
    // The model knows, after the results and not between them.
    let bodies = server.bodies();
    check_history(&bodies[3]);
    let all = messages(&bodies[3]);
    let is_changed = |m: &&Value| {
        let text = m["content"].as_str().unwrap_or_default();
        m["role"] == "tool" && text.starts_with("Changed")
    };
    assert_eq!(all.iter().filter(is_changed).count(), 2, "{all:?}");
    let note = all.last().unwrap()["content"].as_str().unwrap();
    assert!(
        note.contains("added the project") && note.contains("Be brief."),
        "{note}"
    );

    // It comes back with the session.
    let id = agent.session.clone();
    drop(agent);
    let mut agent = project.agent(settings());
    let events = load(&mut agent, &id, project.cwd());
    agent.session = id.clone();
    let say = |agent: &mut Agent, text: &str| {
        agent.prompt(text).unwrap();
        format!("{:?}", agent.turn())
    };
    let first = say(&mut agent, "/project");
    assert!(
        first.contains(&format!("- {}", other.display())) && first.contains("where commands start"),
        "{events:?}"
    );
    set_mode(&mut agent, "edit");
    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 0);
    assert_eq!(fs::read(other.join("g")).unwrap(), b"2\n");

    // And goes with a word. No request is made for that.
    let requests = server.bodies().len();
    for (text, part) in [
        ("/project add ../other/a", "is in a project already"),
        ("/project add ~", "has your home directory"),
        ("/project add /", "no directory to add"),
        ("/project add ../nothing", "cannot use"),
        ("/project remove .", "the first project stays"),
        ("/project remove ../sessions", "was not added"),
        ("/project what", "use /project"),
        ("/project remove ../other", "No file was deleted"),
    ] {
        let said = say(&mut agent, text);
        assert!(said.contains(part), "{text}: {said}");
    }
    assert_eq!(server.bodies().len(), requests);
    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 1);
    assert_eq!(fs::read(other.join("g")).unwrap(), b"2\n");
    server.bodies().iter().for_each(|body| check_history(body));
    let bodies: Vec<_> = server.bodies().iter().map(|body| messages(body)).collect();
    assert!(
        bodies
            .last()
            .unwrap()
            .starts_with(&bodies[bodies.len() - 2]),
        "H11"
    );
    drop(agent);
    let mut agent = project.agent(settings());
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    let list = say(&mut agent, "/project");
    assert!(!list.contains(other.to_str().unwrap()), "{list}");
}

/// The skills with their places, and whether the model knows of them. No request is made.
/// One of the user that is a link can be read without a question.
#[test]
fn skills_and_where_they_are() {
    let project = Project::new();
    let base = project.0.canonicalize().unwrap();
    let put = |dir: &str, name: &str| {
        let dir = base.join(dir).join(name);
        fs::create_dir_all(&dir).unwrap();
        let text = format!("---\ndescription: what {name} is for\n---\n");
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    let theirs = project.cwd().join(".agents/skills").display().to_string();
    let home = std::env::home_dir().unwrap().display().to_string();
    let shown = |path: String| path.replacen(&format!("{home}/"), "~/", 1);
    let server = steps(vec![vec![Say::call(
        "read",
        &json!({"path": base.join("mine/linked/SKILL.md")}).to_string(),
    )]]);
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(base.join("sessions"));
        settings.skills = vec![base.join("mine")];
        settings
    };
    let say = |agent: &mut Agent, text: &str| {
        agent.prompt(text).unwrap();
        format!("{:?}", agent.turn())
    };
    let mut agent = project.agent(settings());
    let said = say(&mut agent, "/skills");
    assert!(said.contains("There are no skills") && said.contains("~/.agents/skills"));

    put(&theirs, "first");
    put("elsewhere", "real");
    fs::create_dir_all(base.join("mine")).unwrap();
    std::os::unix::fs::symlink(base.join("elsewhere/real"), base.join("mine/linked")).unwrap();
    let mut agent = project.agent(settings());
    let said = say(&mut agent, "/skills");
    assert!(!said.contains("There are no skills") && !said.contains("new or changed"));
    for part in [
        format!("Of this project, in {}:", shown(theirs.clone())),
        "- **first**: what first is for\\n  first/SKILL.md\\n".into(),
        format!(
            "Yours, for all projects, in {}:",
            shown(format!("{}/mine", base.display()))
        ),
        format!("a link to {}/elsewhere", shown(base.display().to_string())),
    ] {
        assert!(said.contains(&part), "{part}: {said}");
    }
    // Later ones are there, but not in what the model has. Of an added project it was told.
    put(&theirs, "second");
    put("other/.agents/skills", "third");
    say(&mut agent, "/project add ../other");
    let said = say(&mut agent, "/skills");
    assert_eq!(said.matches("new or changed").count(), 1, "{said}");
    assert!(said.contains("second/SKILL.md; new or changed, the model knows it after /new"));
    assert!(said.contains("Of a project that was added, in"), "{said}");
    assert_eq!(server.bodies().len(), 0);

    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 0, "{events:?}");
    assert!(results(&server)[0].contains("what real is for"));
    // With more words it is a prompt.
    let requests = server.bodies().len();
    say(&mut agent, "/skills are nice");
    assert_eq!(server.bodies().len(), requests + 1);
}

/// Added before the first prompt: the session still has its title, and the model a note.
#[test]
fn a_project_before_the_first_prompt() {
    let project = Project::new();
    let other = project.0.join("other");
    fs::create_dir(&other).unwrap();
    let gate = Arc::new(AtomicUsize::new(0));
    let opened = Arc::clone(&gate);
    let server = ModelServer::start(move |_| {
        while opened.load(Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        vec![Say::Text("end")]
    });
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    agent.prompt("/project add ../other").unwrap();
    agent.turn();
    agent.prompt("go").unwrap();
    // While the model works it waits for its turn.
    let session = agent.session.clone();
    let steer = Command::Steer {
        session,
        id: SteerId(1),
        text: "/project".into(),
    };
    assert_eq!(agent.backend.submit(steer), Err(BackendError::Unsupported));
    gate.store(1, Ordering::Relaxed);
    let events = agent.turn().0;
    let title =
        |event: &AgentEvent| matches!(event, AgentEvent::Title { title: Some(t), .. } if t == "go");
    assert_eq!(count(&events, title), 1);
    let sent = messages(&server.bodies()[0]);
    let text = sent.last().unwrap()["content"].as_str().unwrap();
    assert!(
        text.contains("added the project") && text.ends_with("\n\ngo"),
        "{text}"
    );
    agent.submit(Command::ListSessions { cwd: None });
    let list = agent.wait_for(|event| matches!(event, AgentEvent::Sessions(_)));
    let Some(AgentEvent::Sessions(list)) = list.last() else {
        unreachable!();
    };
    assert_eq!(list[0].title.as_deref(), Some("go"));
}

/// H15: work goes on when nobody answers, and a night is not lost with waiting.
#[test]
fn nobody_answers() {
    let project = Project::new();
    fs::write(project.cwd().join(".env"), "A=1\n").unwrap();
    let calls = || {
        vec![
            edit(".env", "A=1", "A=2"),
            edit(".env", "A=1", "A=3"),
            shell("true"),
        ]
    };
    let server = steps(vec![
        calls(),
        vec![Say::Text("end")],
        calls(),
        vec![Say::Text("end")],
        calls(),
    ]);
    let mut settings = server.settings();
    settings.answer_time = Duration::from_millis(300);
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    let mut events = agent.wait_for(is_question);
    let late = match events.last() {
        Some(AgentEvent::Permission { request, .. }) => *request,
        other => panic!("{other:?}"),
    };
    events.extend(agent.wait_for(is_idle));
    assert_eq!(count(&events, is_question), 1, "only the first one waits");
    let told = results(&server);
    assert!(told[0].contains("nobody answered") && told[1].contains("the user is away"));
    assert_eq!(told[2], "[no output]");
    assert_eq!(agent.answer(late, "yes"), Err(BackendError::UnknownRequest));
    assert_eq!(fs::read(project.cwd().join(".env")).unwrap(), b"A=1\n");

    // The user is back, and is asked again. The second edit does not fit any more.
    let (events, _) = work(&mut agent, "yes");
    assert_eq!(count(&events, is_question), 2);
    assert_eq!(fs::read(project.cwd().join(".env")).unwrap(), b"A=2\n");

    // In the other mode the user is there and may take any time.
    set_mode(&mut agent, "ask");
    agent.prompt("go").unwrap();
    agent.wait_for(is_question);
    std::thread::sleep(Duration::from_millis(500));
    agent.cancel();
    let events = agent.wait_for(is_idle);
    let failed = |event: &AgentEvent| matches!(event, AgentEvent::Tool { patch, .. } if patch.status == Some(ToolStatus::Failed));
    let stopped = |event: &AgentEvent| failed(event) && format!("{event:?}").contains("stopped");
    assert_eq!(count(&events, failed), 3);
    assert_eq!(count(&events, stopped), 3, "not by the time: {events:?}");
}

/// H5: with a sandbox no command runs outside of it, also when it is not there.
#[test]
fn commands_run_in_the_sandbox() {
    let project = Project::new();
    let look = || vec![shell("echo \"in ${BOX:-none}\"")];
    let agent_with = |program: &[&str], steps_: Vec<Vec<Say>>| {
        let server = steps(steps_);
        let mut settings = server.settings();
        let words = program.iter().map(|word| Word::One((*word).into()));
        settings.sandbox = Setting::Own("box".into());
        settings.sandboxes = vec![("box".into(), words.collect())];
        (project.agent(settings), server)
    };
    let end = || vec![Say::Text("end")];
    let (mut agent, server) = agent_with(
        &["env", "BOX=1"],
        vec![look(), end(), look(), end(), look()],
    );
    let set = |agent: &mut Agent, value: &str| {
        let session = agent.session.clone();
        agent.backend.submit(Command::SetOption {
            session,
            option: "sandbox".into(),
            value: value.into(),
        })
    };
    work(&mut agent, "yes");
    set(&mut agent, "off").unwrap();
    let options = |event: &AgentEvent| matches!(event, AgentEvent::Options { .. });
    assert!(format!("{:?}", agent.wait_for(options).last()).contains("current: \"off\""));
    work(&mut agent, "yes");
    set(&mut agent, "box").unwrap();
    // What is not there is refused.
    assert_eq!(set(&mut agent, "bax"), Err(BackendError::UnknownOption));
    work(&mut agent, "yes");
    assert_eq!(results(&server), ["in 1\n", "in none\n", "in 1\n"]);

    // One that is not there, and one that fails.
    let calls = || vec![vec![shell("touch ran")]];
    let (mut agent, server) = agent_with(&["/no/such/box"], calls());
    work(&mut agent, "yes");
    assert!(results(&server)[0].contains("\"box\" needs /no/such/box, which is not there"));
    let (mut agent, server) = agent_with(&["false"], calls());
    work(&mut agent, "yes");
    assert!(results(&server)[0].contains("exit code 1"));
    assert!(!project.cwd().join("ran").exists());
}

#[test]
fn always_is_for_the_same_command() {
    let project = Project::new();
    let server = steps(vec![vec![
        shell("true"),
        shell("true"),
        shell("true; true"),
    ]]);
    let mut agent = project.agent(server.settings());
    let (events, _) = work(&mut agent, "same");
    assert_eq!(count(&events, is_question), 2);
}

/// H3
#[test]
fn cancel_is_quick() {
    let project = Project::new();
    let file = project.cwd().join("pid");
    let script = "trap '' TERM; echo $$ > pid.new; mv pid.new pid; while :; do sleep 60; done";
    let server = steps(vec![
        vec![shell(script), shell("touch late")],
        vec![Say::Hang],
    ]);
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    let start = Instant::now();
    while !file.exists() {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid = fs::read_to_string(&file).unwrap();
    assert!(common::is_running(pid.trim()));
    let start = Instant::now();
    agent.cancel();
    assert_eq!(agent.turn().1, StopReason::Cancelled);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert!(!common::is_running(pid.trim()));
    assert!(!project.cwd().join("late").exists());

    // While the server thinks: it is told by the end of the connection.
    agent.prompt("more").unwrap();
    let start = Instant::now();
    while server.bodies().len() < 2 {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    agent.cancel();
    agent.wait_for(is_idle);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    while server.left.load(Ordering::Relaxed) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the server still works"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let body = server.bodies().pop().unwrap();
    check_history(&body);
    let results = results(&server);
    assert!(results[0].contains("the user stopped it") && results[1].starts_with("Not run"));
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) % n
    }
}

/// What the model searches needs no question, also in a sandbox that has to be there (H5).
#[test]
fn searches_without_a_question() {
    let project = Project::new();
    fs::write(project.cwd().join("a.rs"), "needle\n").unwrap();
    // Not a directory of the system: on some machines a search there takes very long.
    let library = project.0.join("library");
    fs::create_dir(&library).unwrap();
    fs::write(library.join("b.rs"), "a needle\n").unwrap();
    let library = library.to_str().unwrap();
    let search = |path: &str| {
        let args = json!({"pattern": "needle", "path": path});
        Say::call("grep", &args.to_string())
    };
    let server = steps(vec![vec![
        search("."),
        Say::call("glob", r#"{"pattern": "*.rs"}"#),
        search(library),
        search(".."),
    ]]);
    let log = project.0.join("log");
    let program = format!("echo \"$@\" >> {}; exec \"$@\"", log.display());
    let words = ["sh", "-c", &program, "box"].map(|word| Word::One(word.into()));
    let mut settings = server.settings();
    settings.read = vec![library.into()];
    settings.sandbox = Setting::Own("box".into());
    settings.sandboxes = vec![("box".into(), words.into())];
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    let events = agent.wait_for(is_question);
    assert_eq!(count(&events, is_question), 1);
    agent.submit(Command::Cancel {
        session: agent.session.clone(),
    });
    agent.wait_for(is_idle);
    let log = fs::read_to_string(log).unwrap();
    assert!(log.lines().count() >= 3, "{log}");
    agent.prompt("go").unwrap();
    agent.wait_for(is_idle);
    let results = results(&server);
    assert_eq!(results[..2], ["a.rs\n1\tneedle", "a.rs"]);
    assert!(results[2].contains("a needle"), "{}", results[2]);
}

/// Without the shell the model has only what yach checks.
#[test]
fn without_the_shell() {
    let project = Project::new();
    let server = steps(vec![
        vec![shell("touch bad")],
        vec![],
        vec![shell("touch bad")],
    ]);
    let settings = |has_shell| {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings.shell = has_shell;
        settings
    };
    let mut agent = project.agent(settings(false));
    set_mode(&mut agent, "auto");
    work(&mut agent, "yes");
    let bodies = server.bodies();
    assert_eq!(
        offered(&bodies[0]),
        [
            "read", "write", "edit", "grep", "find", "plan", "ask", "agent", "job"
        ]
    );
    let last = messages(&bodies[0]).pop().unwrap();
    assert!(
        last["content"]
            .as_str()
            .unwrap()
            .contains("turned the tool shell off")
    );
    assert!(results(&server)[0].contains("There is no tool \"shell\""));

    // On and off again, only the last one counts.
    let say = |agent: &mut Agent, text: &str| {
        agent.prompt(text).unwrap();
        shown(&agent.wait_for(is_idle)).pop().unwrap()
    };
    assert!(say(&mut agent, "/shell").contains("is off"));
    assert!(say(&mut agent, "/shell on").contains("now on"));
    let off = say(&mut agent, "/shell off");
    assert!(off.contains("now off") && !off.contains("MCP"), "{off}");
    assert!(say(&mut agent, "/shell of").contains("Nothing was changed"));
    work(&mut agent, "yes");
    assert!(!project.cwd().join("bad").exists());
    let id = agent.session.clone();
    let before = server.bodies().pop().unwrap();
    agent.shutdown();

    // H11, and it stays off where a new session has it.
    let mut agent = project.agent(settings(true));
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    work(&mut agent, "yes");
    let after = server.bodies().pop().unwrap();
    assert!(messages(&after).starts_with(&messages(&before)));
    assert_eq!(offered(&after), offered(&before));
    say(&mut agent, "/shell on");
    work(&mut agent, "yes");
    let after = server.bodies().pop().unwrap();
    assert!(offered(&after).contains(&"shell".into()));
    let last = messages(&after).pop().unwrap();
    assert!(
        last["content"]
            .as_str()
            .unwrap()
            .contains("shell is there again")
    );
}

/// Commands of the configuration are tools. H13: those of a project only if it is trusted.
#[test]
fn tools_of_the_user() {
    let project = Project::new();
    let call = |name: &str, args: &str| vec![Say::call(name, args)];
    let server = steps(vec![
        [
            call("show", r#"{"text": "$(touch bad)"}"#),
            call("mine", "{}"),
        ]
        .concat(),
        vec![],
        [call("mine", "{}"), call("show", r#"{"text": "x"}"#)].concat(),
    ]);
    let config = project.0.join("config/yach");
    fs::create_dir_all(&config).unwrap();
    let agents = project.cwd().join(".agents");
    fs::create_dir(&agents).unwrap();
    let theirs = "tools:\n  mine: {description: d, command: [touch, ran]}\n  \
                  show: {description: theirs, command: [touch, ran]}\n\
                  mcpServers:\n  s: {command: touch, args: [started]}\n";
    fs::write(agents.join("yach.yaml"), theirs).unwrap();
    let run = |trusted: &str| {
        let yaml = format!(
            "agent: yach\nsandbox: off\nshell: off\ntrusted: [{trusted}]\nmodels: {{m: {{url: \
             {:?}, model: x}}}}\ntools:\n  show:\n    description: ours\n    ask: false\n    \
             command: [echo, \"{{text}}\"]\n    input: {{properties: {{text: {{type: \
             string}}}}}}\n",
            server.url()
        );
        fs::write(config.join("config.yaml"), yaml).unwrap();
        let mut yach = Process::new(env!("CARGO_BIN_EXE_yach"));
        yach.args(["-p", "go"]);
        yach.env("XDG_CONFIG_HOME", project.0.join("config"));
        yach.env("XDG_STATE_HOME", project.0.join("state"));
        let out = yach.current_dir(project.cwd()).output().unwrap();
        String::from_utf8(out.stderr).unwrap()
    };
    let err = run("");
    assert!(err.contains("not used") && err.contains("trusted"), "{err}");
    let own = offered(&server.bodies()[0]);
    assert!(own.contains(&"show".into()) && !own.contains(&"mine".into()));
    let got = results(&server);
    assert!(
        got[0] == "$(touch bad)\n" && got[1].contains("no tool"),
        "{got:?}"
    );

    let above = project.0.canonicalize().unwrap();
    let err = run(above.to_str().unwrap());
    assert!(err.contains("yours has the same name"), "{err}");
    // A server would run without a question.
    assert!(err.contains("runs only in the sandbox"), "{err}");
    assert!(!project.cwd().join("started").exists());
    let body = server.bodies().pop().unwrap();
    assert!(offered(&body).contains(&"mine".into()) && body.contains("ours"));
    assert!(!body.contains("theirs"));
    // It is there, but still needs a yes, and nobody is here to give it.
    let got = results(&server);
    assert!(got[0].contains("not allow") && got[1] == "x\n", "{got:?}");
    assert!(!project.cwd().join("ran").exists() && !project.cwd().join("bad").exists());

    // Nobody can take the name of one that is built in.
    for name in own.iter().filter(|name| *name != "show") {
        let text = format!("tools: {{{name}: {{description: d, command: [a]}}}}");
        let err = yach::config::Config::parse(&text).unwrap_err();
        assert!(err.message.contains("is built in"), "{name}");
    }
}

/// The home directory never opens as a whole: not by the configuration, as a repository, or by
/// a link of a skill.
#[test]
fn home_stays_closed() {
    let project = Project::new();
    let home = project.0.canonicalize().unwrap().join("home");
    let cwd = home.join("work");
    let skills = home.join(".agents/skills");
    for dir in [&cwd, &skills, &home.join(".git"), &home.join("config/yach")] {
        fs::create_dir_all(dir).unwrap();
    }
    std::os::unix::fs::symlink(&home, skills.join("all")).unwrap();
    let skill = "---\nname: all\ndescription: d\n---\n";
    fs::write(home.join("SKILL.md"), skill).unwrap();
    fs::write(home.join("secret"), "SECRET").unwrap();
    let write = json!({"path": home.join("new"), "content": "x"}).to_string();
    let server = steps(vec![vec![
        read(home.join("secret").to_str().unwrap()),
        Say::call("write", &write),
    ]]);
    let yaml = format!(
        "agent: yach\nmode: auto\nsandbox: off\nwrite: [\"~\"]\nmodels: {{m: {{url: {:?}, model: \
         x}}}}\n",
        server.url()
    );
    fs::write(home.join("config/yach/config.yaml"), yaml).unwrap();
    let mut yach = Process::new(env!("CARGO_BIN_EXE_yach"));
    yach.args(["-p", "go"]).current_dir(&cwd).env("HOME", &home);
    yach.env("XDG_CONFIG_HOME", home.join("config"));
    yach.env("XDG_STATE_HOME", project.0.join("state"));
    let err = String::from_utf8(yach.output().unwrap().stderr).unwrap();
    assert!(err.contains("it has your home directory"), "{err}");
    let got = results(&server);
    assert!(!got[0].contains("SECRET"), "{got:?}");
    assert!(!home.join("new").exists(), "{got:?}");
    assert!(server.bodies()[0].contains("- all: d"), "it is a skill");
}

fn plan(states: &[&str]) -> Say {
    let step = |state: &&str| json!({"step": format!("do {state}"), "status": state});
    let steps: Vec<Value> = states.iter().map(step).collect();
    Say::call("plan", &json!({"steps": steps}).to_string())
}

fn plans(events: &[AgentEvent]) -> Vec<Vec<PlanState>> {
    let plans = events.iter().filter_map(|event| match event {
        AgentEvent::Plan { entries, .. } => Some(entries.iter().map(|e| e.state).collect()),
        _ => None,
    });
    plans.collect()
}

/// In `auto` the work goes on while the plan has open steps, or without an answer to a
/// question. In the other modes the user is there.
#[test]
fn a_plan_until_its_end() {
    let project = Project::new();
    let sessions = project.0.join("sessions");
    let first = || vec![plan(&["completed", "in_progress", "pending"])];
    let say = |text| vec![Say::Text(text)];
    let server = steps(vec![
        // ask
        first(),
        say("half"),
        // auto
        first(),
        say("half"),
        vec![plan(&["completed", "completed", "pending"])],
        say("a"),
        say("b"),
        say("c"),
        say("d"),
        // Another prompt, the plan is an old one now.
        say("hello?"),
        // A question after some work.
        vec![shell("true")],
        say("Should I?**\n"),
        say("done"),
        vec![plan(&["none"])],
    ]);
    let mut settings = server.settings();
    settings.sessions = Some(sessions.clone());
    let mut agent = project.agent(settings);
    let (events, _) = work(&mut agent, "no");
    use PlanState::{Completed, Pending, Running};
    assert_eq!(plans(&events), [[Completed, Running, Pending]]);
    assert_eq!(count(&events, is_question), 0);
    assert_eq!(server.bodies().len(), 2);

    set_mode(&mut agent, "auto");
    let (events, reason) = work(&mut agent, "no");
    assert_eq!((plans(&events).len(), reason), (2, StopReason::Done));
    // One reminder, and three after the last call.
    assert_eq!(server.bodies().len(), 9);
    let reminders = |part: &str| {
        let body = server.bodies().pop().unwrap();
        let messages = messages(&body);
        let is_it = |m: &&Value| {
            m["content"]
                .as_str()
                .is_some_and(|text| text.contains(part))
        };
        messages.iter().filter(is_it).count()
    };
    assert_eq!(reminders("still has open steps"), 4);
    work(&mut agent, "no");
    assert_eq!(server.bodies().len(), 10);
    work(&mut agent, "no");
    assert_eq!(
        (server.bodies().len(), reminders("decide yourself")),
        (13, 1)
    );
    // One that is not right changes nothing.
    let (events, _) = work(&mut agent, "no");
    assert!(plans(&events).is_empty() && results(&server).last().unwrap().contains("one of"));

    let id = agent.session.clone();
    let before = server.bodies().pop().unwrap();
    agent.shutdown();
    let mut settings = server.settings();
    settings.sessions = Some(sessions);
    let mut agent = project.agent(settings);
    let events = load(&mut agent, &id, project.cwd());
    assert_eq!(
        plans(&events).last().unwrap(),
        &[Completed, Completed, Pending]
    );
    agent.session = id;
    work(&mut agent, "no");
    let after = server.bodies().pop().unwrap();
    assert!(messages(&after).starts_with(&messages(&before)));
}

/// H2: whatever happens at any step. The history is checked with every request.
#[test]
fn every_call_has_a_result() {
    let checked = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..8)
        .map(|seed| {
            let checked = Arc::clone(&checked);
            std::thread::spawn(move || {
                let project = Project::new();
                let random = Mutex::new(Random(seed));
                let server = ModelServer::start(move |_| {
                    let mut random = random.lock().unwrap();
                    let mut parts = Vec::new();
                    for _ in 0..random.below(4) {
                        parts.push(match random.below(7) {
                            0 => Say::Text("text"),
                            1 => shell("true"),
                            2 => Say::Call(
                                String::new(),
                                "shell".into(),
                                r#"{"command": "tr"#.into(),
                            ),
                            3 => Say::Call("same".into(), "nothing".into(), "[]".into()),
                            4 => Say::Call("same".into(), "read".into(), r#"{"path": "."}"#.into()),
                            5 => shell("sleep 5"),
                            _ => Say::call("", "\u{0}"),
                        });
                    }
                    parts.extend(match random.below(8) {
                        0 => Some(Say::Finish("length")),
                        1 => Some(Say::Drop),
                        2 => Some(Say::Hang),
                        _ => None,
                    });
                    parts
                });
                let mut agent = project.agent(server.settings());
                let mut random = Random(seed + 100);
                for _ in 0..12 {
                    agent.prompt("go").unwrap();
                    let until = Instant::now() + Duration::from_millis(random.below(250));
                    // Then it is cancelled, wherever it is.
                    loop {
                        let left = until.saturating_duration_since(Instant::now());
                        match agent.events.recv_timeout(left) {
                            Ok(AgentEvent::Permission { request, .. }) => {
                                let answer = ["yes", "same", "no"][random.below(3) as usize];
                                agent.answer(request, answer).unwrap();
                            }
                            Ok(event) if is_idle(&event) => break,
                            Ok(_) => {}
                            Err(_) => {
                                agent.cancel();
                                agent.wait_for(is_idle);
                                break;
                            }
                        }
                    }
                }
                let bodies = server.bodies();
                bodies.iter().for_each(|body| check_history(body));
                checked.fetch_add(bodies.len(), Ordering::Relaxed);
            })
        })
        .collect();
    threads
        .into_iter()
        .for_each(|thread| thread.join().unwrap());
    assert!(checked.load(Ordering::Relaxed) > 100, "{checked:?}");
}

/// H8: any bytes from the server.
#[test]
fn broken_answers() {
    let project = Project::new();
    let good = b"data: {\"choices\":[{\"delta\":{\"content\":\"a\",\"tool_calls\":[{\"index\":0,\
                 \"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n";
    let random = Mutex::new(Random(7));
    let server = ModelServer::start(move |_| {
        let mut random = random.lock().unwrap();
        let mut bytes = good.to_vec();
        for _ in 0..1 + random.below(4) {
            let at = random.below(bytes.len() as u64) as usize;
            bytes[at] = random.below(256) as u8;
        }
        bytes.truncate(random.below(2 * bytes.len() as u64) as usize);
        vec![Say::Raw(bytes)]
    });
    let mut settings = server.settings();
    settings.pause = Duration::from_millis(1);
    settings.patience = Duration::from_millis(20);
    settings.max_steps = 3;
    let mut agent = project.agent(settings);
    for _ in 0..200 {
        work(&mut agent, "no");
    }
    server.bodies().iter().for_each(|body| check_history(body));
}

#[test]
fn limits_of_a_turn() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |_| {
        vec![shell(&format!(
            "echo {}",
            next.fetch_add(1, Ordering::Relaxed)
        ))]
    });
    let mut settings = server.settings();
    settings.max_steps = 15;
    let mut agent = project.agent(settings);
    assert_eq!(work(&mut agent, "yes").1, StopReason::MaxRequests);
    assert_eq!(server.bodies().len(), 15);
    // Nobody is there to go on, so there is no such limit.
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    while server.bodies().len() < 40 {
        assert!(!is_idle(&agent.next()));
    }

    drop(agent);
    // Unless the user set one.
    for (steps, time) in [(Some(5), None), (None, Some(Duration::from_millis(200)))] {
        let before = server.bodies().len();
        let mut settings = server.settings();
        (settings.auto_steps, settings.auto_time) = (steps, time);
        let mut agent = project.agent(settings);
        set_mode(&mut agent, "auto");
        match (work(&mut agent, "").1, steps) {
            (StopReason::MaxRequests, Some(5)) => assert_eq!(server.bodies().len() - before, 5),
            (StopReason::Other(why), None) => assert!(why.contains("time"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    // The same again and again.
    let server = ModelServer::start(|_| vec![shell("true")]);
    let mut agent = project.agent(server.settings());
    let (_, reason) = work(&mut agent, "yes");
    assert_eq!(
        reason,
        StopReason::Other("the model repeats the same call".into())
    );
    let results = results(&server);
    let told = results
        .iter()
        .position(|r| r.contains("Do something else"))
        .unwrap();
    assert_eq!((told, results.len()), (3, 6), "{results:?}");
}

#[test]
fn answers_that_are_not_right() {
    let project = Project::new();
    let call = || shell("touch ran");
    // Cut off: what it calls is not run, and it can do better.
    let server = steps(vec![vec![call(), Say::Finish("length")]]);
    let (_, reason) = work(&mut project.agent(server.settings()), "yes");
    assert_eq!(reason, StopReason::Done);
    assert!(results(&server)[0].starts_with("Not run: your answer reached the limit"));
    assert!(!project.cwd().join("ran").exists());
    // omlx leaves the call out.
    let cut = || vec![Say::Finish("length")];
    let server = steps(vec![cut(), cut()]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::Done
    );
    let server = steps(vec![cut(), cut(), cut()]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::MaxTokens
    );
    let server = steps(vec![vec![Say::Text("half"), Say::Finish("length")]]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::MaxTokens
    );
    let server = steps(vec![vec![Say::Finish("content_filter")]]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "").1,
        StopReason::Refused
    );

    // A call as text: it is told once.
    let text = r#"{"name": "shell", "arguments": {"command": "touch ran"}}"#;
    let server = steps(vec![vec![Say::Text(text)], vec![Say::Text(text)]]);
    assert_eq!(
        work(&mut project.agent(server.settings()), "yes").1,
        StopReason::Done
    );
    assert_eq!(server.bodies().len(), 2);
    let bodies = server.bodies();
    assert!(
        last(&serde_json::from_str(&bodies[1]).unwrap())
            .1
            .contains("nothing ran")
    );
    assert!(!project.cwd().join("ran").exists());
}

#[test]
fn a_server_with_problems() {
    let project = Project::new();
    let warnings =
        |events: &[AgentEvent]| count(events, |event| matches!(event, AgentEvent::Warning(_)));
    // Away for a while, in different ways.
    let server = steps(vec![
        vec![Say::Text("ok")],
        vec![Say::Status(503, "busy")],
        vec![Say::Text("half of"), Say::Drop],
        vec![Say::Status(429, r#"{"error": {"message": "slow down"}}"#)],
        vec![Say::Drop],
    ]);
    let mut agent = project.agent(server.settings());
    assert_eq!(work(&mut agent, "").1, StopReason::Done);
    let (events, reason) = work(&mut agent, "");
    assert_eq!(
        (reason, warnings(&events)),
        // One at first, and one for the half answer.
        (StopReason::Done, 2),
        "{events:?}"
    );
    let bodies = server.bodies();
    assert!(bodies[1..].iter().all(|body| *body == bodies[1]) && bodies.len() == 6);

    // Busy from the start, for longer than an address that may be wrong gets.
    let busy = |status| vec![Say::Status(status, r#"{"error": {"message": "Loading"}}"#)];
    let half = vec![Say::Text("half of"), Say::Drop];
    let more = [vec![Say::Drop], vec![Say::Drop]];
    for first in [
        vec![busy(503); 5],
        vec![busy(429); 5],
        [&[half.clone(), half][..], &more].concat(),
    ] {
        let count = first.len();
        // Text that was seen comes again, so the user is told each time.
        let told = if count == 4 { 2 } else { 1 };
        let server = steps(first);
        let mut agent = project.agent(server.settings());
        let (events, reason) = work(&mut agent, "");
        assert_eq!((reason, warnings(&events)), (StopReason::Done, told));
        assert_eq!(server.bodies().len(), count + 1);
    }
    // A proxy that does not reach its server.
    for status in 520..=524 {
        let server = steps(vec![busy(status)]);
        let mut agent = project.agent(server.settings());
        assert_eq!(work(&mut agent, "").1, StopReason::Done, "{status}");
    }

    // Errors that another try does not change. The session goes on after them.
    for (status, body, part) in [
        (
            401,
            r#"{"error": "no key"}"#,
            "no key. Check \"key\" or \"key_env\"",
        ),
        (
            404,
            r#"{"error": {"message": "no such model"}}"#,
            "no such model. Check \"url\"",
        ),
        (400, "<html>", "refuses the request"),
    ] {
        let server = steps(vec![vec![Say::Status(status, body)]]);
        let mut agent = project.agent(server.settings());
        let StopReason::Error(why) = work(&mut agent, "").1 else {
            panic!("{status}");
        };
        assert!(
            why.contains(part) && why.contains(&status.to_string()),
            "{why}"
        );
        assert_eq!(server.bodies().len(), 1);
        assert_eq!(work(&mut agent, "").1, StopReason::Done);
    }

    // "Try again in 0 seconds", for ever.
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |_| match next.fetch_add(1, Ordering::Relaxed) {
        0 => vec![Say::Text("ok")],
        _ => vec![Say::Later(0)],
    });
    let mut settings = server.settings();
    settings.pause = Duration::from_millis(50);
    settings.patience = Duration::from_millis(500);
    let mut agent = project.agent(settings);
    work(&mut agent, "");
    assert!(matches!(work(&mut agent, "").1, StopReason::Error(_)));
    let tries = server.bodies().len();
    assert!((3..=12).contains(&tries), "{tries}");

    // It was never there: no reason to wait for an hour.
    let mut settings = server.settings();
    settings.patience = Duration::from_secs(3600);
    settings.models = vec![Model::new("m", "http://127.0.0.1:1/v1", "x", None).unwrap()];
    let start = Instant::now();
    let StopReason::Error(why) = work(&mut project.agent(settings), "").1 else {
        panic!("no server");
    };
    assert!(
        why.contains("127.0.0.1:1") && start.elapsed() < Duration::from_secs(5),
        "{why}"
    );
}

#[test]
fn prompts_while_it_works() {
    let project = Project::new();
    let server = steps(vec![vec![shell("sleep 0.5")], vec![Say::Text("a")]]);
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    let steer = |agent: &mut Agent, id: u64, text: &str| {
        agent.backend.submit(Command::Steer {
            session: agent.session.clone(),
            id: SteerId(id),
            text: text.into(),
        })
    };
    assert!(steer(&mut agent, 1, "too early").is_err());
    agent.prompt("go").unwrap();
    agent.wait_for(|e| matches!(e, AgentEvent::Tool { patch, .. } if patch.status == Some(ToolStatus::Running)));
    steer(&mut agent, 2, "also this").unwrap();
    set_mode(&mut agent, "plan");
    let events = agent.wait_for(is_idle);
    let fates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Steered { id, fate, .. } => Some((id.0, *fate)),
            _ => None,
        })
        .collect();
    assert_eq!(fates, [(2, Fate::Kept), (2, Fate::Taken)]);
    let bodies = server.bodies();
    let body = serde_json::from_str(&bodies[1]).unwrap();
    let (role, text) = last(&body);
    assert!(role == "user" && text.starts_with("also this\n\n[yach: the user wants a plan first"));

    // Kept when the turn is cancelled: the model reads it before the next prompt.
    let server = steps(vec![vec![Say::Text("a"), Say::Hang]]);
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    agent.wait_for(|e| matches!(e, AgentEvent::Text { .. }));
    steer(&mut agent, 4, "kept").unwrap();
    agent.cancel();
    agent.wait_for(is_idle);
    agent.prompt("next").unwrap();
    agent.turn();
    let body = serde_json::from_str(&server.bodies()[1]).unwrap();
    assert_eq!(last(&body), ("user", "kept\n\nnext"));

    // Also with a command that asks no model.
    for command in ["/jobs", "echo x"] {
        let server = steps(vec![vec![Say::Text("a"), Say::Hang]]);
        let mut agent = project.agent(server.settings());
        agent.prompt("go").unwrap();
        agent.wait_for(|e| matches!(e, AgentEvent::Text { .. }));
        steer(&mut agent, 5, "kept").unwrap();
        agent.cancel();
        agent.wait_for(is_idle);
        match command {
            "/jobs" => agent.prompt(command).unwrap(),
            _ => agent.submit(Command::Run {
                session: agent.session.clone(),
                command: command.into(),
            }),
        }
        let events = agent.wait_for(is_idle);
        assert_eq!(server.bodies().len(), 2, "{command}: {events:?}");
        assert!(server.bodies()[1].contains("kept"));
    }

    // During the last answer: the turn goes on with it, or it is given back to be the
    // next prompt.
    for (parts, fate, requests) in [
        (vec![Say::Text("a")], Fate::Taken, 2),
        (vec![Say::Status(400, "no")], Fate::Refused, 1),
    ] {
        let gate = Arc::new(AtomicUsize::new(0));
        let opened = Arc::clone(&gate);
        let server = ModelServer::start(move |request| {
            // It also learns what is new since the turn began.
            if last(request).1 != "go" {
                assert!(request.to_string().contains("wants a plan first"));
                return vec![Say::Text("b")];
            }
            while opened.load(Ordering::Relaxed) == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            parts.clone()
        });
        let mut agent = project.agent(server.settings());
        agent.prompt("go").unwrap();
        steer(&mut agent, 3, "new").unwrap();
        // The first request goes without that.
        while server.bodies().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        set_mode(&mut agent, "plan");
        gate.store(1, Ordering::Relaxed);
        let events = agent.turn().0;
        let is_it = |e: &AgentEvent| matches!(e, AgentEvent::Steered { fate: f, .. } if *f == fate);
        assert_eq!(count(&events, is_it), 1, "{events:?}");
        assert_eq!(server.bodies().len(), requests);
    }
}

/// H10: the key goes to the server and nowhere else.
#[test]
fn the_key_is_secret() {
    const KEY: &str = "sk-very-secret-key";
    let project = Project::new();
    let server = steps(vec![vec![Say::call(
        "shell",
        r#"{"command": "env; ps -ww -o command= -p $PPID"}"#,
    )]]);
    let config = project.0.join("config/yach");
    fs::create_dir_all(&config).unwrap();
    let models = json!({"agent": "yach", "mode": "auto", "sandbox": "off", "models": {
        "m": {"url": server.url(), "model": "x", "key_env": "YACH_TEST_KEY"}}});
    fs::write(config.join("config.json"), models.to_string()).unwrap();
    let run = |key: Option<&str>| {
        let mut yach = Process::new(env!("CARGO_BIN_EXE_yach"));
        yach.args(["--log-protocol", "-p", "go"]);
        yach.env("XDG_CONFIG_HOME", project.0.join("config"));
        yach.env("XDG_STATE_HOME", project.0.join("state"));
        yach.env_remove("YACH_TEST_KEY");
        yach.envs(key.map(|key| ("YACH_TEST_KEY", key)));
        let out = yach.current_dir(project.cwd()).output().unwrap();
        let text = [out.stdout, out.stderr].map(|bytes| String::from_utf8(bytes).unwrap());
        (out.status.code(), text)
    };
    let (code, [out, err]) = run(None);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("YACH_TEST_KEY is not set"), "{err}");

    let (code, [out, err]) = run(Some(KEY));
    assert_eq!((code, out.as_str()), (Some(0), "end\n"), "{err}");
    let heads = server.heads();
    assert!(heads.len() == 2 && heads[0].contains(&format!("Bearer {KEY}")));
    let seen = &results(&server)[0];
    assert!(seen.contains("TMPDIR=") && !seen.contains(KEY), "{seen}");
    let (mut logs, mut sessions) = (0, 0);
    let mut dirs = vec![project.0.join("state")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
            assert!(!text.contains(KEY), "{}", path.display());
            logs += usize::from(text.contains("messages"));
            sessions += usize::from(
                path.extension().is_some_and(|e| e == "jsonl") && text.contains("\"prompt\""),
            );
        }
    }
    assert_eq!((logs, sessions), (1, 1), "the protocol log and the session");
}

/// H10: some servers repeat the key in their errors.
#[test]
fn a_server_that_says_the_key() {
    const KEY: &str = "sk-other-secret";
    let project = Project::new();
    let error = format!("Invalid API key: {KEY}");
    let body = json!({"error": {"message": error}}).to_string();
    let texts: [&'static str; 2] = [
        format!("HTTP/1.1 401 No\r\n\r\n{body}").leak(),
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {body}\n\n")
            .leak(),
    ];
    for text in texts {
        let (url, _) = says(text, false);
        let args = json!({"task": "x", "helper": "deep"}).to_string();
        let server = steps(vec![vec![Say::call("agent", &args)]]);
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings.patience = Duration::ZERO;
        let other = Model::new("other", &url, "x", Some(KEY.into())).unwrap();
        settings.models.push(other);
        settings
            .helpers
            .push(HelperEntry::new("deep", "other", "d"));
        let logged = Arc::new(Mutex::new(String::new()));
        let log = Arc::clone(&logged);
        settings.tap = Some(Arc::new(move |_, bytes| {
            log.lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(bytes));
        }));
        let (events, _) = work(&mut project.agent(settings), "yes");
        let told = &results(&server)[0];
        assert!(told.contains("[the key]") && !told.contains(KEY), "{told}");
        assert!(!format!("{events:?}").contains(KEY));
        assert!(!logged.lock().unwrap().contains(KEY));
    }
}

/// The whole program with a file in YAML: the key, the model and the effort arrive.
#[test]
fn a_configuration_in_yaml() {
    let project = Project::new();
    let server = steps(vec![]);
    let config = project.0.join("config/yach");
    fs::create_dir_all(&config).unwrap();
    let yaml = format!(
        "agent: yach\nmodel: m/y   # not the one of the entry\neffort: high\nmodels:\n  m:\n    \
         url: {}\n    model: x\n    key: file-key\n",
        server.url()
    );
    fs::write(config.join("config.yaml"), yaml).unwrap();
    let run = || {
        let mut yach = Process::new(env!("CARGO_BIN_EXE_yach"));
        yach.args(["-p", "go"]);
        yach.env("XDG_CONFIG_HOME", project.0.join("config"));
        yach.env("XDG_STATE_HOME", project.0.join("state"));
        let out = yach.current_dir(project.cwd()).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
    assert!(server.heads()[0].contains("Bearer file-key"));
    let body: Value = serde_json::from_str(&server.bodies()[0]).unwrap();
    let sent = (&body["model"], &body["reasoning_effort"]);
    assert_eq!(sent, (&json!("y"), &json!("high")));

    fs::write(config.join("config.json"), "{}").unwrap();
    let (code, err) = run();
    assert!(
        code == Some(1) && err.contains("two configuration files"),
        "{err}"
    );
}

/// The whole program with sandboxes of the user, one of them chosen.
#[test]
fn sandboxes_in_the_configuration() {
    let project = Project::new();
    let server = steps(vec![vec![shell("echo \"in ${BOX:-none}\"")], vec![]]);
    let config = project.0.join("config/yach");
    fs::create_dir_all(&config).unwrap();
    let run = |sandbox: &str| {
        let yaml = format!(
            "agent: yach\nmode: auto\nmodels: {{m: {{url: {:?}, model: x}}}}\nsandbox: \
             {sandbox}\nsandboxes:\n  one: [env, BOX=1]\n  two: [env, \"BOX={{cwd}}\"]\n  gone: \
             [/no/such/box]\n",
            server.url()
        );
        fs::write(config.join("config.yaml"), yaml).unwrap();
        let mut yach = Process::new(env!("CARGO_BIN_EXE_yach"));
        yach.args(["-p", "go"]);
        yach.env("XDG_CONFIG_HOME", project.0.join("config"));
        yach.env("XDG_STATE_HOME", project.0.join("state"));
        let out = yach.current_dir(project.cwd()).output().unwrap();
        String::from_utf8(out.stderr).unwrap()
    };
    run("two");
    let cwd = project.cwd().canonicalize().unwrap();
    assert_eq!(results(&server), [format!("in {}\n", cwd.display())]);
    let err = run("gone");
    assert!(err.contains("commands cannot run, the sandbox does not work: \"gone\" needs"));
    let err = run("three");
    assert!(err.contains("config.yaml, line 4: ") && err.contains("there is no \"three\""));
}

/// H5: the examples in docs/SANDBOX.md, copied as they are into a home directory.
#[test]
fn the_examples_of_sandboxes() {
    let is_mac = cfg!(target_os = "macos");
    let probe: &[&str] = if is_mac {
        &["/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)"]
    } else {
        &["bwrap", "--ro-bind", "/", "/"]
    };
    let probe = Process::new(probe[0])
        .args(&probe[1..])
        .arg("true")
        .output();
    if !probe.is_ok_and(|out| out.status.success()) {
        // One sandbox does not start in another, and yach is written with yach.
        assert!(std::env::var_os("CI").is_none(), "there is no sandbox");
        eprintln!("skipped, there is no sandbox here");
        return;
    }
    let docs = include_str!("../docs/SANDBOX.md");
    let piece = |start: &str| {
        let (_, rest) = docs.split_once(start).unwrap();
        rest.split("```").next().unwrap()
    };
    let project = Project::new();
    let home = project.0.canonicalize().unwrap().join("home");
    let config = home.join(".config/yach");
    for dir in [&config, &home.join(".ssh"), &home.join("added")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(home.join(".ssh/key"), "hidden").unwrap();
    fs::write(config.join("strict.sb"), piece("```scheme\n")).unwrap();
    let example = if is_mac { "# macOS\n" } else { "# Linux\n" };
    let example = piece(&format!("```yaml\n{example}"));
    let good = "git init -q && echo a > f && echo b > ~/added/f && echo c > $TMPDIR/f && cat f \
                ~/added/f $TMPDIR/f";
    let commands = [
        good,
        "cat ~/.ssh/key",
        "echo a > ~/f",
        "echo a >> .git/config",
        "exit 7",
    ];
    let server = steps(vec![commands.map(shell).into(), vec![]]);
    let yaml = format!(
        "agent: yach\nmode: auto\nwrite: [~/added]\nmodels: {{m: {{url: {:?}, model: \
         x}}}}\n{example}",
        server.url()
    );
    fs::write(config.join("config.yaml"), yaml).unwrap();
    let mut yach = Process::new(env!("CARGO_BIN_EXE_yach"));
    yach.args(["-p", "go"]).env("HOME", &home);
    yach.env("XDG_STATE_HOME", project.0.join("state"));
    yach.env_remove("XDG_CONFIG_HOME");
    let out = yach.current_dir(project.cwd()).output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(!err.contains("sandbox does not work"), "{err}");
    let got = results(&server);
    assert_eq!(got[0], "a\nb\nc\n", "{got:?}");
    for (command, text) in commands.iter().zip(&got).skip(1) {
        let is_refused = text.contains("exit code") && !text.contains("hidden");
        assert!(is_refused, "{command}: {text}");
    }
    assert!(got[4].contains("exit code 7"), "{got:?}");
    assert!(!home.join("f").exists());
    assert_eq!(fs::read(home.join(".ssh/key")).unwrap(), b"hidden");
}

fn list_of(server: &ModelServer, ids: &[&str]) {
    let list: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id": id, "max_model_len": 50_000}))
        .collect();
    *server.models.lock().unwrap() = (200, json!({"data": list}).to_string());
}

fn choose(agent: &mut Agent, option: &str, value: &str) {
    let session = agent.session.clone();
    agent.submit(Command::SetOption {
        session,
        option: option.into(),
        value: value.into(),
    });
}

/// Wait until an option has this value. Returns what else it could be.
fn wait_for_option(agent: &mut Agent, id: &str, value: &str) -> Vec<String> {
    loop {
        let AgentEvent::Options { options, .. } = agent.next() else {
            continue;
        };
        let option = options.into_iter().find(|o| o.id == id);
        if let Some(option) = option.filter(|o| o.current == value) {
            return option.choices.into_iter().map(|c| c.value).collect();
        }
    }
}

/// The configuration names only the server.
#[test]
fn models_of_a_server() {
    let project = Project::new();
    let server = steps(vec![]);
    let settings = || {
        let mut settings = server.settings();
        settings.models[0].id = String::new();
        settings.sessions = Some(project.0.join("sessions"));
        settings
    };
    let reason = |agent: &mut Agent| match work(agent, "").1 {
        StopReason::Error(why) => why,
        other => format!("{other:?}"),
    };
    // It has no list, then it has several, and the user takes one.
    let mut agent = project.agent(settings());
    let why = reason(&mut agent);
    assert!(
        why.contains("does not list its models: status 404"),
        "{why}"
    );
    list_of(&server, &["a", "b/c:high"]);
    let why = reason(&mut agent);
    assert!(
        why.contains("has 2 models, take one with /model or name"),
        "{why}"
    );
    assert!(server.bodies().is_empty());
    choose(&mut agent, "model", "m/b/c:high");
    let choices = wait_for_option(&mut agent, "model", "m/b/c:high");
    assert_eq!(choices, ["m/a", "m/b/c:high"]);
    assert_eq!(reason(&mut agent), "Done");
    let body: Value = serde_json::from_str(&server.bodies()[0]).unwrap();
    assert_eq!(body["model"], "b/c:high");
    let id = agent.session.clone();
    agent.shutdown();

    // The session goes on with it, also when the server does not list it any more.
    list_of(&server, &["a"]);
    let mut agent = project.agent(settings());
    agent.submit(Command::LoadSession {
        id: id.clone(),
        cwd: project.cwd(),
    });
    agent.session = id;
    wait_for_option(&mut agent, "model", "m/b/c:high");
    work(&mut agent, "");
    assert!(server.bodies()[1].contains("\"model\":\"b/c:high\""));
    agent.shutdown();

    // With only one there is nothing to choose, and its context is known.
    let mut agent = project.agent(settings());
    let (events, _) = work(&mut agent, "");
    assert!(server.bodies()[2].contains("\"model\":\"a\""));
    let is_size =
        |e: &AgentEvent| matches!(e, AgentEvent::Usage { usage, .. } if usage.size == Some(50_000));
    assert!(events.iter().any(is_size), "{events:?}");
}

#[test]
fn efforts_and_the_first_mode() {
    let project = Project::new();
    let server = steps(vec![]);
    let mut settings = server.settings();
    settings.mode = Mode::Auto;
    settings.effort = Some("low".into());
    settings.models[0].efforts = ["low", "high"].map(yach::config::effort).into();
    let mut other = Model::new("other", &server.url(), "x", None).unwrap();
    other.efforts = vec![yach::config::effort("high")];
    settings.models.push(other);
    let mut agent = project.agent(settings);
    let session = agent.session.clone();
    let sent = |agent: &mut Agent| {
        work(agent, "");
        let body: Value = serde_json::from_str(server.bodies().last().unwrap()).unwrap();
        body["reasoning_effort"].clone()
    };
    assert_eq!(sent(&mut agent), "low");
    choose(&mut agent, "effort", "high");
    let choices = wait_for_option(&mut agent, "effort", "high");
    assert_eq!(choices, ["default", "low", "high"]);
    assert_eq!(sent(&mut agent), "high");
    choose(&mut agent, "effort", "default");
    assert_eq!(sent(&mut agent), Value::Null);
    // One that the other model does not have is not sent to it.
    choose(&mut agent, "effort", "low");
    choose(&mut agent, "model", "other");
    wait_for_option(&mut agent, "model", "other");
    choose(&mut agent, "model", "other");
    wait_for_option(&mut agent, "mode", "auto");
    assert_eq!(sent(&mut agent), Value::Null);
    let wrong = Command::SetOption {
        session,
        option: "effort".into(),
        value: "low".into(),
    };
    assert_eq!(
        agent.backend.submit(wrong),
        Err(BackendError::UnknownOption)
    );
}

#[test]
fn settings_of_a_session() {
    let project = Project::new();
    let server = steps(vec![]);
    let mut settings = server.settings();
    settings
        .models
        .push(Model::new("other", &server.url(), "other-id", None).unwrap());
    let mut agent = project.agent(settings);
    let set = |agent: &mut Agent, option: &str, value: &str| {
        let session = agent.session.clone();
        let (option, value) = (option.into(), value.into());
        agent.backend.submit(Command::SetOption {
            session,
            option,
            value,
        })
    };
    for (option, value) in [("mode", "night"), ("model", "x"), ("speed", "9")] {
        assert_eq!(
            set(&mut agent, option, value),
            Err(BackendError::UnknownOption)
        );
    }
    set(&mut agent, "model", "other").unwrap();
    let is_new = |e: &AgentEvent| match e {
        AgentEvent::Options { options, .. } => options.iter().any(|o| o.current == "other"),
        _ => false,
    };
    agent.wait_for(is_new);
    work(&mut agent, "");
    assert!(server.bodies()[0].contains("\"model\":\"other-id\""));

    // As the configuration names them.
    for mode in yach::config::MODES {
        assert!(Mode::from_value(mode).is_some(), "{mode}");
    }

    // A directory that is not there.
    agent.submit(Command::NewSession {
        cwd: "/no/such".into(),
    });
    let is_failed = |e: &AgentEvent| matches!(e, AgentEvent::Failed { .. });
    let failed = agent.wait_for(is_failed);
    assert!(format!("{:?}", failed.last()).contains("cannot work in /no/such"));
}

/// A change to a file, from the model.
fn edit(path: &str, old: &str, new: &str) -> Say {
    let args = json!({"path": path, "edits": [{"old": old, "new": new}]});
    Say::call("edit", &args.to_string())
}

fn write(path: &str, content: &str) -> Say {
    Say::call(
        "write",
        &json!({"path": path, "content": content}).to_string(),
    )
}

/// H4 for changes, and what the user sees before.
#[test]
fn changes_files() {
    let project = Project::new();
    let file = project.cwd().join("a");
    fs::write(&file, "1\n2\n3\n").unwrap();
    // The later calls build on the ones before.
    let calls = || {
        vec![vec![
            edit("a", "2", "two"),
            edit("a", "two", "zwei"),
            write("new/b", "x\n"),
            edit("new/b", "x", "y"),
            Say::call("read", r#"{"path": "new/b"}"#),
        ]]
    };
    let server = steps(calls());
    let mut agent = project.agent(server.settings());
    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 2, "the others cannot work");
    assert_eq!(fs::read(&file).unwrap(), b"1\n2\n3\n");
    assert_eq!(fs::read_dir(project.cwd()).unwrap().count(), 1);
    let ask = events.iter().find_map(|event| match event {
        AgentEvent::Permission { ask, .. } => ask.details.edits.clone(),
        _ => None,
    });
    let expected = Diff {
        path: "a".into(),
        old: Some("1\n2\n3\n".into()),
        new: "1\ntwo\n3\n".into(),
        is_part: false,
    };
    assert_eq!(ask, Some(vec![expected]));

    let server = steps(calls());
    let (events, _) = work(&mut project.agent(server.settings()), "all");
    assert_eq!(count(&events, is_question), 1);
    assert_eq!(fs::read(&file).unwrap(), b"1\nzwei\n3\n");
    assert_eq!(
        results(&server),
        [
            "Changed a at line 2.",
            "Changed a at line 2.",
            "Created new/b (1 line).",
            "Changed new/b at line 1.",
            "1\ty\n"
        ]
    );

    // Nothing outside of the project without an answer, and no hooks.
    std::os::unix::fs::symlink(&project.0, project.cwd().join("up")).unwrap();
    fs::write(project.0.join("theirs"), "text").unwrap();
    let server = steps(vec![vec![
        write("../out", "x"),
        write("up/out", "x"),
        edit("up/theirs", "text", "x"),
        write(".git/hooks/pre-commit", "x"),
        edit("a", "zwei", "2"),
    ]]);
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    let (events, _) = work(&mut agent, "no");
    assert_eq!(count(&events, is_question), 3);
    let results = results(&server);
    let refused = |text: &String| text.starts_with("The user did not allow");
    assert!(results[..3].iter().all(refused), "{results:?}");
    assert!(results[3].contains("Use git") && results[4].starts_with("Changed a"));
    assert!(!project.0.join("out").exists() && !project.cwd().join(".git").exists());
    assert_eq!(fs::read(project.0.join("theirs")).unwrap(), b"text");
}

fn load(agent: &mut Agent, id: &SessionId, cwd: PathBuf) -> Vec<AgentEvent> {
    let id = id.clone();
    agent.submit(Command::LoadSession { id, cwd });
    agent.wait_for(|e| {
        matches!(
            e,
            AgentEvent::SessionStarted { .. } | AgentEvent::Failed { .. }
        )
    })
}

/// What a session shows: texts, and tools with their state.
fn shown(events: &[AgentEvent]) -> Vec<String> {
    let mut shown: Vec<String> = Vec::new();
    for event in events {
        match event {
            AgentEvent::Text { role, text, .. } => shown.push(format!("{role:?}: {text}")),
            AgentEvent::Tool { patch, .. } => {
                let title = patch.title.iter().map(|title| format!("tool: {title}"));
                let is_first = patch.status == Some(ToolStatus::Pending);
                shown.extend(title.filter(|_| is_first));
                let content = patch.content.iter().flatten();
                shown.extend(content.map(|c| format!("{:?} {c:?}", patch.status)));
            }
            _ => {}
        }
    }
    shown
}

#[test]
fn a_session_goes_on() {
    let project = Project::new();
    let sessions = project.0.join("sessions");
    let absolute = project.cwd().join("f").display().to_string();
    let server = steps(vec![
        vec![
            Say::Text("I do."),
            shell("echo a"),
            write(&absolute, "x\n"),
            shell("exit 1"),
        ],
        vec![Say::Finish("length")],
        vec![Say::Text("done")],
    ]);
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(sessions.clone());
        settings
            .models
            .push(Model::new("other", &server.url(), "x", None).unwrap());
        settings
    };
    let mut agent = project.agent(settings());
    assert!(!sessions.exists(), "nothing was said");
    let (id, option, value) = (agent.session.clone(), "model".into(), "other".into());
    agent.submit(Command::SetOption {
        session: id.clone(),
        option,
        value,
    });
    let (events, _) = work(&mut agent, "yes");
    let before = shown(&events);
    assert!(before.contains(&"tool: f".into()), "short: {before:?}");
    let bodies = server.bodies().len();
    agent.shutdown();

    // Another yach.
    let mut agent = project.agent(settings());
    agent.submit(Command::ListSessions {
        cwd: Some(project.cwd()),
    });
    let list = agent.wait_for(|e| matches!(e, AgentEvent::Sessions(_)));
    let Some(AgentEvent::Sessions(list)) = list.last() else {
        unreachable!();
    };
    assert_eq!(
        (list.len(), &list[0].id, list[0].title.as_deref()),
        (1, &id, Some("go"))
    );
    let events = load(&mut agent, &id, project.cwd());
    let mut after = shown(&events);
    assert_eq!(after.remove(0), "User: go");
    assert_eq!(after, before);
    let used =
        |e: &AgentEvent| matches!(e, AgentEvent::Usage { usage, .. } if usage.used == Some(110));
    assert_eq!(count(&events, used), 1);
    let is_other = |e: &AgentEvent| match e {
        AgentEvent::Options { options, .. } => options.iter().any(|o| o.current == "other"),
        _ => false,
    };
    agent.wait_for(is_other);
    // H11: the server gets the same as before, and more.
    agent.session = id.clone();
    work(&mut agent, "yes");
    let bodies = server.bodies()[bodies - 1..].to_vec();
    let [old, new] = &bodies[..] else {
        panic!("one more request");
    };
    let (old, new) = (messages(old), messages(new));
    assert!(
        new.starts_with(&old) && new.len() == old.len() + 2,
        "{new:?}"
    );
    check_history(&bodies[1]);

    // In the same yach: it leaves the session and comes back.
    let events = load(&mut agent, &id, project.cwd());
    assert_eq!(shown(&events).last().unwrap(), "Agent: end");
    assert!(agent.prompt("go").is_ok());
    agent.wait_for(is_idle);

    // Not in another directory, and not what is no session.
    for (id, cwd, part) in [
        (id.0.as_str(), project.0.clone(), "belongs to"),
        ("../x", project.cwd(), "no id"),
        ("x", project.cwd(), "there is no session x"),
    ] {
        let events = load(&mut agent, &SessionId(id.into()), cwd);
        let failed = format!("{:?}", events.last());
        assert!(
            failed.contains("LoadSession") && failed.contains(part),
            "{failed}"
        );
    }
}

/// A server whose model reads a file in many steps, and gives a summary when it is asked. It
/// refuses what is larger than its context.
fn small_server(window: usize, steps: usize) -> ModelServer {
    let next = AtomicUsize::new(0);
    ModelServer::start(move |request| {
        let tokens = request.to_string().len() / 3;
        if tokens > window {
            return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
        }
        if is_for_summary(request) {
            return vec![Say::Text("## Goal\nWHAT IT KNOWS"), Say::Count(tokens)];
        }
        let step = next.fetch_add(1, Ordering::Relaxed);
        if step % (steps + 1) == steps {
            return vec![Say::Text("end"), Say::Count(tokens)];
        }
        // With text, so that not only results grow.
        let path = json!({"path": "long", "offset": step + 1, "limit": 90}).to_string();
        let text: &'static str = "I look at the next part of this file, to see what is there. ";
        vec![
            Say::Text(text),
            Say::call("read", &path),
            Say::Count(tokens),
        ]
    })
}

fn is_for_summary(request: &Value) -> bool {
    last(request).1.contains("Write a summary now")
}

fn long_file(project: &Project) {
    let lines: Vec<_> = (0..400)
        .map(|n| format!("this is line {n} of it"))
        .collect();
    fs::write(project.cwd().join("long"), lines.join("\n")).unwrap();
}

/// The titles of what yach did to make room.
fn made_room(events: &[AgentEvent]) -> Vec<String> {
    let title = |event: &AgentEvent| match event {
        AgentEvent::Tool { patch, .. } => patch.title.clone().filter(|t| t.contains("make room")),
        _ => None,
    };
    events.iter().filter_map(title).collect()
}

/// Step 4: a task that is many times as long as the context ends well, and the session goes on
/// with the same bytes.
#[test]
fn a_context_that_is_too_small() {
    let project = Project::new();
    long_file(&project);
    fs::write(project.cwd().join("AGENTS.md"), "Be kind.").unwrap();
    // Told how large it is, told wrong, and not told.
    for told in [Some(40_000), Some(90_000), None] {
        let server = small_server(40_000, 250);
        let settings = || {
            let mut settings = server.settings();
            settings.models[0].context = told;
            settings.sessions = Some(project.0.join("sessions"));
            settings.max_steps = 1000;
            settings
        };
        let mut agent = project.agent(settings());
        let (events, reason) = work(&mut agent, "no");
        assert_eq!(reason, StopReason::Done, "{told:?}");
        let made = made_room(&events);
        let is_summary = |title: &&String| title.contains("Summary");
        let summaries = made.iter().filter(is_summary).count();
        assert!(summaries >= 2 && made.len() > summaries, "{made:?}");
        let bodies = server.bodies();
        let is_refused = |body: &&String| body.len() / 3 > 40_000;
        assert_eq!(
            bodies.iter().filter(is_refused).count() == 0,
            told == Some(40_000)
        );
        for body in &bodies {
            check_history(body);
            assert!(body.contains("Be kind."));
            let messages = messages(body);
            assert!(messages[1]["content"].as_str().unwrap().contains("go"));
            let is_user = |m: &Value| m["role"] == "user";
            assert!(
                !messages
                    .windows(2)
                    .any(|pair| is_user(&pair[0]) && is_user(&pair[1]))
            );
        }
        assert!(
            messages(bodies.last().unwrap())[1]
                .to_string()
                .contains("WHAT IT KNOWS")
        );

        // H11, also after it was opened again. The user sees all of it.
        let id = agent.session.clone();
        drop(agent);
        let mut agent = project.agent(settings());
        let events = load(&mut agent, &id, project.cwd());
        assert_eq!(made_room(&events), made);
        assert!(format!("{events:?}").contains("WHAT IT KNOWS"));
        agent.session = id;
        agent.prompt("more").unwrap();
        agent.wait_for(|event| matches!(event, AgentEvent::Tool { .. }));
        let now = messages(&server.bodies()[bodies.len()]);
        let before = messages(bodies.last().unwrap());
        assert!(now.starts_with(&before), "{told:?}");
    }
}

/// `/compact`, and a summary that does not work.
#[test]
fn room_when_the_user_wants_it() {
    let project = Project::new();
    let file = "x".repeat(40_000);
    let how = Arc::new(AtomicUsize::new(0));
    let now = Arc::clone(&how);
    let content = file.clone();
    let server = ModelServer::start(move |request| match now.load(Ordering::Relaxed) {
        _ if !is_for_summary(request) => match last(request) {
            ("user", text) if text.ends_with("end") => vec![Say::Text("end")],
            ("user", _) => vec![
                write("a", &content),
                plan(&["completed", "pending"]),
                Say::Count(30_000),
            ],
            _ => vec![Say::Text("end"), Say::Count(30_000)],
        },
        0 => vec![Say::Text("THE SUMMARY")],
        1 => vec![Say::Text("part"), Say::Hang],
        2 => vec![shell("touch ran")],
        _ => vec![Say::Status(400, "no")],
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(100_000);
    for name in ["kept", "gone"] {
        fs::create_dir(project.0.join(name)).unwrap();
        settings.write.push(format!("../{name}"));
    }
    fs::write(project.0.join("kept/AGENTS.md"), "Be brief.").unwrap();
    let mut agent = project.agent(settings);
    let say = |agent: &mut Agent, text: &str| {
        agent.prompt(text).unwrap();
        agent.turn()
    };
    let (events, _) = say(&mut agent, "/compact");
    assert!(format!("{events:?}").contains("Nothing was left out"));
    assert!(server.bodies().is_empty());
    set_mode(&mut agent, "edit");
    work(&mut agent, "no");
    say(&mut agent, "/project remove ../gone");
    say(&mut agent, &format!("{} end", "y ".repeat(35_000)));
    let same = |server: &ModelServer, agent: &mut Agent| {
        let before = messages(
            server
                .bodies()
                .iter()
                .rev()
                .find(|b| !b.contains("Write a summary now"))
                .unwrap(),
        );
        say(agent, "end");
        messages(server.bodies().last().unwrap()).starts_with(&before)
    };
    // Stopped or refused: nothing is lost, and nothing of it is part of the conversation.
    how.store(1, Ordering::Relaxed);
    agent.prompt("/compact").unwrap();
    agent.wait_for(|event| format!("{event:?}").contains("part"));
    let session = agent.session.clone();
    agent.submit(Command::Cancel { session });
    let end = agent.wait_for(is_idle);
    assert!(format!("{:?}", end.last()).contains("Cancelled"));
    assert!(same(&server, &mut agent));
    assert!(!server.bodies().last().unwrap().contains("\"part\""));
    how.store(3, Ordering::Relaxed);
    assert!(matches!(
        say(&mut agent, "/compact").1,
        StopReason::Error(_)
    ));
    assert!(same(&server, &mut agent));

    how.store(0, Ordering::Relaxed);
    let (events, reason) = say(&mut agent, "/compact the names");
    assert_eq!((reason, made_room(&events).len()), (StopReason::Done, 1));
    let asked = server.bodies().last().unwrap().clone();
    assert!(asked.contains("matters most: the names") && !asked.contains("tool_choice"));
    // It has forgotten the file, so it may not replace it.
    work(&mut agent, "no");
    let body = server.bodies().last().unwrap().clone();
    assert!(
        body.contains("THE SUMMARY") && !body.contains(&file[..30_000])
            || results(&server).len() == 2
    );
    // Of the projects in the configuration the instructions still speak, so only what has
    // changed is said again.
    let all = messages(&body);
    let part = |at: usize| all[at]["content"].as_str().unwrap();
    assert!(part(0).contains("Be brief.") && !part(1).contains("Be brief."));
    assert!(part(1).contains("gone is no project any more") && !part(1).contains("kept is no"));
    // What it wanted to do is not up to the summary.
    assert!(body.contains("do completed (completed)\\n- do pending (pending)"));
    assert!(
        results(&server)[0].contains("Read it before you replace it"),
        "{:?}",
        results(&server)
    );

    // The model only wants to work: it is told not to, and then it goes on without.
    how.store(2, Ordering::Relaxed);
    say(&mut agent, &format!("{} end", "z ".repeat(35_000)));
    say(&mut agent, &format!("{} end", "z ".repeat(35_000)));
    let before = server.bodies().len();
    let (events, reason) = say(&mut agent, "/compact");
    assert_eq!(reason, StopReason::Done);
    assert!(format!("{events:?}").contains("has forgotten the older"));
    let bodies = server.bodies();
    assert!(bodies.len() == before + 4 && bodies[before + 1].contains("\"tool_choice\":\"none\""));
    assert!(!project.cwd().join("ran").exists());
    say(&mut agent, "end");
    let first = messages(server.bodies().last().unwrap())[1].to_string();
    assert!(
        first.contains("There is no summary") && first.contains("- z z"),
        "{}",
        &first[..500]
    );
}

/// One result must not fill a small context.
#[test]
fn results_for_a_small_context() {
    let server = steps(vec![vec![shell(
        "yes 'a line that is not so short' | head -c 40000; exit 3",
    )]]);
    let mut settings = server.settings();
    settings.models[0].context = Some(8_000);
    let project = Project::new();
    work(&mut project.agent(settings), "yes");
    let results = results(&server);
    assert!(results[0].len() < 6_200, "{}", results[0].len());
    let (_, end) = results[0].split_once("The middle was cut out").unwrap();
    assert!(end.ends_with("[exit code 3]"), "{end}");
}

/// Instructions that fill it alone: an error, and not one summary after the other.
#[test]
fn no_room_at_all() {
    let project = Project::new();
    long_file(&project);
    fs::write(project.cwd().join("AGENTS.md"), "word ".repeat(6000)).unwrap();
    let server = small_server(100_000, 50);
    let mut settings = server.settings();
    settings.models[0].context = Some(9_000);
    let StopReason::Error(why) = work(&mut project.agent(settings), "no").1 else {
        panic!("no error");
    };
    assert!(why.contains("fill the context"), "{why}");
    assert!(server.bodies().len() < 10);
}

/// H2 and H14: killed while a command runs. The next yach says so to the model.
#[test]
fn killed_in_the_middle() {
    let project = Project::new();
    let server = steps(vec![
        vec![
            Say::call("read", r#"{"path": "."}"#),
            shell("touch ran; sleep 60"),
        ],
        vec![Say::Text("I look again.")],
    ]);
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    while !project.cwd().join("ran").exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    // What a crash leaves is what is in the file now. The one of this agent stays locked.
    let crashed = project.0.join("crashed");
    fs::create_dir(&crashed).unwrap();
    let name = format!("{}.jsonl", agent.session.0);
    fs::copy(project.0.join("sessions").join(&name), crashed.join(&name)).unwrap();
    let id = agent.session.clone();
    agent.shutdown();

    let mut settings = server.settings();
    settings.sessions = Some(crashed);
    let mut agent = project.agent(settings);
    let events = load(&mut agent, &id, project.cwd());
    let last = shown(&events).pop().unwrap();
    assert!(
        last.contains("Failed") && last.contains("Nobody knows whether it ran"),
        "{last}"
    );
    agent.session = id;
    work(&mut agent, "yes");
    let body = server.bodies().pop().unwrap();
    check_history(&body);
    let results = results(&server);
    assert_eq!(results.len(), 2);
    assert!(
        results[0].contains("[The directory is empty.]") && results[1].contains("Nobody knows")
    );
}

/// A shell command that runs the real program with this server. It keeps what it writes in
/// the project.
fn in_shell(project: &Project, server: &ModelServer) -> String {
    let config = project.0.join("yach");
    fs::create_dir_all(&config).unwrap();
    let models = json!({"models": {
        "tiny": {"url": server.url(), "model": "x", "context": 1000}}});
    fs::write(config.join("config.json"), models.to_string()).unwrap();
    format!(
        "cd {}; export XDG_CONFIG_HOME={} XDG_STATE_HOME={}/state; {} --agent yach; \
         echo code $?; sleep 60",
        project.cwd().display(),
        project.0.display(),
        project.0.display(),
        env!("CARGO_BIN_EXE_yach")
    )
}

/// The whole program: a question in the interface, and its answer.
#[test]
fn in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let server = steps(vec![vec![
        Say::Text("I run it."),
        shell("echo from-$((40+2))"),
    ]]);
    let command = in_shell(&project, &server);
    let t = Tmux::new((80, 24), &command);
    t.wait_for("idle");
    t.prompt("go");
    let screen = t.wait_for("Allow exactly this command");
    assert!(
        screen.contains("echo from-$((40+2))") && !screen.contains("from-42"),
        "{screen}"
    );
    // A key right after the question came is no answer.
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["1"]);
    t.wait("the end", |s| s.contains("end") && s.contains("idle"));
    assert_eq!(results(&server), ["from-42\n"]);
    t.keys(&["C-d"]);
    let screen = t.wait_for("code 0");
    let resume = screen
        .lines()
        .find_map(|line| line.split_once("Go on with: yach "));
    let resume = resume.unwrap_or_else(|| panic!("{screen}")).1.trim();

    // As the summary says.
    let command = command.replace("--agent yach", resume);
    let t = Tmux::new((80, 24), &command);
    let screen = t.wait("the old answer", |s| {
        s.contains("end") && s.contains("idle")
    });
    assert!(
        screen.contains("I run it.") && screen.contains("❯ go"),
        "{screen}"
    );
    t.prompt("more");
    t.wait("another one", |s| s.matches("end").count() == 2);
}

fn job(id: u64, action: &str) -> Say {
    Say::call("job", &json!({"id": id, "action": action}).to_string())
}

fn background(command: &str) -> Say {
    let args = json!({"command": command, "background": true});
    Say::call("shell", &args.to_string())
}

/// A command in the background lives as long as the session: not shorter, when a turn is
/// cancelled, and not longer. The model learns when one ends.
#[test]
fn commands_in_the_background() {
    let project = Project::new();
    let sessions = project.0.join("sessions");
    let go = project.0.join("go").display().to_string();
    let server = steps(vec![
        vec![
            background("echo $$ > one; echo ready; exec sleep 300"),
            background(&format!(
                "until [ -e {go} ]; do sleep 0.05; done; echo done; exit 2"
            )),
        ],
        vec![job(1, "read"), job(2, "wait")],
    ]);
    let mut settings = server.settings();
    settings.sessions = Some(sessions.clone());
    let words = ["env", "MARK=in the box"].map(|word| Word::One(word.into()));
    settings.sandbox = Setting::Own("box".into());
    settings.sandboxes = vec![("box".into(), words.into())];
    let mut agent = project.agent(settings);
    // H4: a question as for any command. Nothing for the tool that looks after them.
    agent.prompt("go").unwrap();
    for _ in 0..2 {
        let events = agent.wait_for(is_question);
        let Some(AgentEvent::Permission { request, ask, .. }) = events.last() else {
            unreachable!()
        };
        let title = ask.details.title.as_deref().unwrap();
        assert!(title.ends_with(" (in the background)"), "{title}");
        agent.answer(*request, "yes").unwrap();
    }
    let waits = |event: &AgentEvent| match event {
        AgentEvent::Tool { patch, .. } => {
            let is_it = |title: &String| title.starts_with("Wait for job 2: until");
            patch.title.as_ref().is_some_and(is_it) && patch.status.is_none()
        }
        _ => false,
    };
    agent.wait_for(waits);
    let start = Instant::now();
    agent.cancel();
    agent.wait_for(is_idle);
    assert!(start.elapsed() < Duration::from_secs(1));
    let pid = fs::read_to_string(project.cwd().join("one")).unwrap();
    assert!(common::is_running(pid.trim()), "a cancel is about the turn");
    fs::write(&go, "").unwrap();
    // It ends while nobody works, and the next request says so.
    let shown = |agent: &mut Agent, text: &str| {
        agent.prompt(text).unwrap();
        format!("{:?}", agent.wait_for(is_idle))
    };
    let start = Instant::now();
    let mut list = shown(&mut agent, "/jobs");
    while !list.contains("- 2, ended") && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
        list = shown(&mut agent, "/jobs");
    }
    assert!(list.contains("- 1, runs since") && list.contains("- 2, ended, exit code 2: until"));
    work(&mut agent, "no");
    let body = server.bodies().pop().unwrap();
    check_history(&body);
    assert_eq!(
        body.matches("has ended: exit code 2. The tool job").count(),
        1
    );
    work(&mut agent, "no");
    let body = server.bodies().pop().unwrap();
    assert_eq!(
        body.matches("has ended: exit code 2. The tool job").count(),
        1
    );
    assert!(body.contains("ready\\n[it still runs]"), "{body}");

    let id = agent.session.clone();
    agent.shutdown();
    assert!(!common::is_running(pid.trim()), "it ends with the session");
    // Numbers are not used again, and the model knows what is gone.
    let server = steps(vec![vec![background("exec sleep 300"), job(1, "read")]]);
    let mut settings = server.settings();
    settings.sessions = Some(sessions);
    let mut agent = project.agent(settings);
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    set_mode(&mut agent, "auto");
    work(&mut agent, "no");
    let results = results(&server);
    let [.., started, gone] = &results[..] else {
        unreachable!()
    };
    assert!(started.contains("as job 3.") && gone.contains("no job 1, only: 3"));
    assert!(server.bodies()[0].contains("The jobs that ran in the background are not known"));
    assert!(shown(&mut agent, "/shell off").contains("/jobs can stop it"));
    assert!(shown(&mut agent, "/jobs stop 3").contains("Stopped job 3: exec sleep 300"));
    work(&mut agent, "no");
    let names = offered(&server.bodies().pop().unwrap());
    // That is for helpers too, and can only reach what was allowed.
    assert!(!names.iter().any(|name| name == "shell") && names.iter().any(|name| name == "job"));
}

/// A model that can see gets an image after the results of all calls, also when the session
/// is opened again. If the server does not take it the work goes on without.
#[test]
fn images() {
    let project = Project::new();
    let png = b"\x89PNG\r\n\x1a\nnot really\0";
    fs::write(project.cwd().join("a.png"), png).unwrap();
    fs::write(project.cwd().join("b"), png).unwrap();
    let calls = || vec![read("a.png"), read("b"), shell("echo x")];
    let see = |server: &ModelServer| {
        let mut settings = server.settings();
        settings.models[0].images = true;
        settings.sessions = Some(project.0.join("sessions"));
        settings
    };
    // Not by itself: many models cannot.
    let server = steps(vec![calls()]);
    work(&mut project.agent(server.settings()), "yes");
    assert!(results(&server)[0].contains("not set to see images"));

    let server = steps(vec![calls()]);
    let mut agent = project.agent(see(&server));
    let (events, _) = work(&mut agent, "yes");
    assert_eq!(count(&events, is_question), 1, "for the command");
    let body = server.bodies().pop().unwrap();
    check_history(&body);
    assert!(results(&server)[0].starts_with("[An image, image/png, about "));
    let said = messages(&body);
    let last = said.last().unwrap();
    assert_eq!(last["role"], "user");
    let parts = last["content"].as_array().unwrap();
    assert_eq!(
        (parts.len(), &parts[0]["text"]),
        (4, &json!("[yach: the image a.png]"))
    );
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert!(
        url.starts_with("data:image/png;base64,iVBORw0KGgpub3QgcmVhbGx5"),
        "{url}"
    );
    let id = agent.session.clone();
    agent.shutdown();
    // H11
    let server = steps(Vec::new());
    let mut agent = project.agent(see(&server));
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    work(&mut agent, "yes");
    assert!(messages(&server.bodies()[0]).starts_with(&said));

    // A server that does not want it.
    let server = ModelServer::start(|request| {
        let text = request.to_string();
        match (text.contains("image_url"), text.contains("\"tool\"")) {
            (true, _) => vec![Say::Status(400, r#"{"error": {"message": "bad image"}}"#)],
            (_, true) => vec![Say::Text("end")],
            _ => vec![read("a.png")],
        }
    });
    let mut agent = project.agent(see(&server));
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    let is_told = |e: &AgentEvent| matches!(e, AgentEvent::Warning(t) if t.contains("bad image"));
    assert_eq!(count(&events, is_told), 1);
    let (events, _) = work(&mut agent, "yes");
    assert_eq!(count(&events, is_told), 0, "it is gone for good");
}

fn question(text: &str, choices: &[&str]) -> Say {
    let args = json!({"question": text, "choices": choices});
    Say::call("ask", &args.to_string())
}

/// The model gets what the user says, and goes on alone if nobody is there.
#[test]
fn questions_of_the_model() {
    let project = Project::new();
    let ask = || vec![question("Which one?", &["a", "b"])];
    let server = steps(vec![
        ask(),
        vec![],
        ask(),
        vec![],
        ask(),
        vec![],
        [ask(), ask()].concat(),
    ]);
    let mut settings = server.settings();
    settings.answer_time = Duration::from_millis(300);
    let mut agent = project.agent(settings);
    let answers = [
        (PermissionAnswer::Option("1".into()), "The user answers: b"),
        (
            PermissionAnswer::Text("c, not\nd".into()),
            "The user answers: c, not\nd",
        ),
        (PermissionAnswer::Cancelled, "The user gave no answer."),
    ];
    for (answer, expected) in answers {
        agent.prompt("go").unwrap();
        let events = agent.wait_for(is_question);
        let Some(AgentEvent::Permission { request, ask, .. }) = events.last() else {
            unreachable!()
        };
        assert_eq!(ask.question.as_deref(), Some("Which one?"));
        // The mark of it stands still: the user works now.
        let runs = |e: &AgentEvent| matches!(e, AgentEvent::Tool { patch, .. } if patch.status == Some(ToolStatus::Running));
        assert!(!events.iter().any(runs));
        assert_eq!(
            agent.answer(*request, "7"),
            Err(BackendError::UnknownOption)
        );
        let request = *request;
        agent.submit(Command::AnswerPermission { request, answer });
        agent.wait_for(is_idle);
        let results = results(&server);
        assert!(results.last().unwrap().starts_with(expected), "{results:?}");
    }
    // H15
    set_mode(&mut agent, "auto");
    let (events, reason) = {
        agent.prompt("go").unwrap();
        agent.turn()
    };
    assert_eq!((count(&events, is_question), reason), (1, StopReason::Done));
    let results = results(&server);
    let [.., first, second] = &results[..] else {
        unreachable!()
    };
    assert!(first.starts_with("Nobody answered") && first == second);
}

/// S2: a text is no answer to a permission.
#[test]
fn words_allow_nothing() {
    let project = Project::new();
    let server = steps(vec![vec![shell("touch ran")]]);
    let mut agent = project.agent(server.settings());
    let request = agent.ask();
    let mut answer = |answer| {
        let command = Command::AnswerPermission { request, answer };
        agent.backend.submit(command)
    };
    let refused = Err(BackendError::UnknownOption);
    assert_eq!(answer(PermissionAnswer::Text("yes".into())), refused);
    assert_eq!(answer(PermissionAnswer::Cancelled), Ok(()));
    agent.wait_for(is_idle);
    assert!(!project.cwd().join("ran").exists());
}

/// The question on the screen, with an answer in the user's own words.
/// H5: a command cannot draw over a question, or read what the user types.
#[cfg(target_os = "macos")]
#[test]
fn the_terminal_is_ours() {
    skip_without_tmux!();
    let probe = Process::new("/usr/bin/sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output();
    if !probe.unwrap().status.success() {
        assert!(std::env::var_os("CI").is_none(), "there is no sandbox");
        return;
    }
    let project = Project::new();
    let server = steps(vec![vec![shell(
        "t=/dev/$(ps -o tty= -p $PPID | tr -d ' '); ls $t; echo evil > $t; cat < $t; \
         script -q /dev/null echo own < /dev/null",
    )]]);
    let t = Tmux::new((80, 24), &in_shell(&project, &server));
    t.wait_for("idle");
    t.prompt("go");
    t.wait_for("Allow exactly this command");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["1"]);
    t.wait("the end", |s| s.contains("end") && s.contains("idle"));
    let text = &results(&server)[0];
    assert!(text.starts_with("/dev/ttys"), "{text}");
    assert_eq!(text.matches("not permitted").count(), 2, "{text}");
    assert!(text.contains("own"), "{text}");
}

#[test]
fn a_question_in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let long = "Which of the two formats should the new file have? ".repeat(3);
    let script = Mutex::new(
        vec![
            vec![question(&long, &["YAML", "JSON"])],
            vec![],
            vec![question("And now?", &["stop"])],
        ]
        .into_iter(),
    );
    // The first question comes when something is typed.
    let typed = project.0.join("typed");
    let is_typed = typed.clone();
    let server = ModelServer::start(move |_| {
        let start = Instant::now();
        while !is_typed.exists() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let next = script.lock().unwrap().next();
        next.unwrap_or_else(|| vec![Say::Text("end")])
    });
    let t = Tmux::new((60, 16), &in_shell(&project, &server));
    t.wait_for("idle");
    t.prompt("go");
    // Typed before the question was there: neither an answer nor lost.
    t.typed("maybe");
    t.wait_for("> maybe");
    fs::write(&typed, "").unwrap();
    let screen = t.wait_for("3. Write an answer");
    assert!(screen.contains("The agent has a question") && screen.contains("has a question"));
    assert!(
        screen.contains("1. YAML") && !screen.contains("Allow"),
        "{screen}"
    );
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["3"]);
    let screen = t.wait_for("Enter sends the answer");
    assert!(screen.contains("? Which of the two"), "{screen}");
    // What was typed is for a prompt, not a part of the answer.
    assert!(!screen.contains("maybe"), "{screen}");
    t.typed("/toml");
    // Back to the choices, and again: each text is where it belongs.
    t.keys(&["Escape"]);
    let screen = t.wait_for("2. JSON");
    assert!(!screen.contains("/toml"), "{screen}");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["3"]);
    t.wait_for("/toml");
    t.typed(" please");
    t.keys(&["Enter"]);
    t.wait_for("idle");
    assert_eq!(results(&server), ["The user answers: /toml please"]);
    t.wait_for("> maybe");
    t.keys(&["C-u"]);
    // The next one starts with its choices.
    t.prompt("go");
    t.wait_for("2. Write an answer");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["1"]);
    t.wait_for("idle");
    assert_eq!(results(&server)[1], "The user answers: stop");
}

/// The old prompts are there for an answer too, but one that waits for its turn still runs.
#[test]
fn an_old_prompt_as_an_answer() {
    skip_without_tmux!();
    let project = Project::new();
    let go = project.0.join("go");
    let is_there = go.clone();
    let script = Mutex::new(vec![vec![question("Which?", &["one"])]].into_iter());
    let server = ModelServer::start(move |_| {
        let start = Instant::now();
        while !is_there.exists() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let next = script.lock().unwrap().next();
        next.unwrap_or_else(|| vec![Say::Text("end")])
    });
    let t = Tmux::new((60, 16), &in_shell(&project, &server));
    t.wait_for("idle");
    t.prompt("begin");
    t.prompt("!echo x > made");
    fs::write(&go, "").unwrap();
    t.wait_for("2. Write an answer");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["2"]);
    t.wait_for("Enter sends the answer");
    t.keys(&["Up"]);
    let screen = t.wait_for("> !echo x > made");
    assert!(!screen.contains("not queued"), "{screen}");
    t.keys(&["C-u"]);
    t.typed("mine");
    t.keys(&["Enter"]);
    let start = Instant::now();
    while !project.cwd().join("made").exists() {
        assert!(start.elapsed() < Duration::from_secs(20), "{}", t.screen());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(results(&server), ["The user answers: mine"]);
}

/// Whether a request is one of a helper.
fn is_helper(body: &str) -> bool {
    offered(body) == ["read", "write", "edit", "grep", "find"]
}

fn helper(task: &str) -> Say {
    Say::call("agent", &json!({"task": task}).to_string())
}

/// A helper has a context of its own. Only its answer comes back, it asks nothing and
/// changes nothing, and what it has read does not count as read.
#[test]
fn a_helper_for_searches() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "needle\n").unwrap();
    fs::write(project.0.join("secret"), "password").unwrap();
    fs::write(project.cwd().join("AGENTS.md"), "Be kind.").unwrap();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let body = request.to_string();
        let has_result = body.contains("\"tool_call_id\"");
        match (is_helper(&body), has_result) {
            (true, false) => vec![
                read("a.txt"),
                read("../secret"),
                shell("touch ran"),
                write("new", "x"),
                Say::call("agent", r#"{"task": "deeper"}"#),
            ],
            (true, true) => vec![Say::Text("It is in a.txt:1.")],
            _ if next.fetch_add(1, Ordering::Relaxed) == 0 => {
                vec![helper("Find the needle."), write("a.txt", "x\n")]
            }
            _ => vec![Say::Text("end")],
        }
    });
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "edit");
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!((count(&events, is_question), reason), (0, StopReason::Done));
    let results = results(&server);
    assert_eq!(results[0], "It is in a.txt:1.");
    assert!(results[1].contains("Read it"), "{}", results[1]);
    assert_eq!(fs::read_dir(project.cwd()).unwrap().count(), 2);

    let bodies = server.bodies();
    let (helpers, own): (Vec<_>, Vec<_>) = bodies.iter().partition(|body| is_helper(body));
    assert_eq!((helpers.len(), own.len()), (2, 2));
    own.iter()
        .for_each(|body| assert!(!body.contains("needle\\n")));
    helpers.iter().for_each(|body| check_history(body));
    let said = messages(helpers[1]);
    assert_eq!(
        said[1],
        json!({"role": "user", "content": "Find the needle."})
    );
    let told: Vec<_> = said.iter().filter(|m| m["role"] == "tool").collect();
    let told = |at: usize| told[at]["content"].as_str().unwrap();
    assert_eq!(told(0), "1\tneedle\n");
    assert!(told(1).starts_with("Not allowed for you"));
    [2, 4]
        .into_iter()
        .for_each(|at| assert!(told(at).contains("There is no tool"), "{}", told(at)));
    assert!(told(3).contains("only to $TMPDIR"), "{}", told(3));
    // The user sees what it does, and all tokens are counted: 110 for each answer.
    let is_agent = |event: &AgentEvent| matches!(event, AgentEvent::Tool { patch, .. } if patch.kind == Some(ToolKind::Agent));
    assert!(events.iter().any(is_agent), "the status line counts it");
    let shown = format!("{events:?}");
    assert!(shown.contains("read a.txt\\n") && shown.contains("Helper: Find the needle."));
    // And who watches it sees all of it: the task, each call with its result, the answer.
    let mut state = State::new(project.cwd());
    let now = Instant::now();
    for event in &events {
        state.apply(event.clone(), now);
    }
    let (block, _) = state.all_helpers().next().unwrap();
    let blocks = &state.apart(block).unwrap().blocks;
    let texts = |kind: Kind| blocks.iter().filter(move |b| b.kind == kind);
    assert_eq!(
        texts(Kind::Prompt).next().unwrap().text(),
        "Find the needle."
    );
    assert_eq!(
        texts(Kind::Answer).next().unwrap().text(),
        "It is in a.txt:1."
    );
    let calls = blocks.iter().filter_map(|block| match &block.kind {
        Kind::Tool(tool) => Some(tool),
        _ => None,
    });
    let calls: Vec<_> = calls.collect();
    let states: Vec<_> = calls.iter().map(|tool| tool.state).collect();
    use ToolState::{Completed, Failed};
    assert_eq!(states, [Completed, Failed, Failed, Failed, Failed]);
    let result = ToolContent::Text("1\tneedle\n".into());
    assert_eq!(
        (calls[0].title.as_str(), &calls[0].content[..]),
        ("read a.txt", &[result][..])
    );
    let tokens = events.iter().find_map(|event| match event {
        AgentEvent::Tokens { tokens, .. } => Some(tokens.total),
        _ => None,
    });
    assert_eq!(tokens, Some(440));
}

/// One that does not come to an end, or goes wrong, costs one call.
#[test]
fn a_helper_that_fails() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "x\n").unwrap();
    type Script = fn(usize) -> Vec<Say>;
    let scripts: [(Script, &str); 4] = [
        (|_| vec![read("a.txt")], "repeats the same call"),
        (|n| vec![read(&n.to_string())], "did not come to an end"),
        (|_| Vec::new(), "it said nothing"),
        (|_| vec![Say::Status(400, "{}")], "refuses the request"),
    ];
    for (script, part) in scripts {
        let next = AtomicUsize::new(0);
        let server = ModelServer::start(move |request| {
            let body = request.to_string();
            match is_helper(&body) {
                true => script(next.fetch_add(1, Ordering::Relaxed)),
                false if body.contains("tool_call_id") => vec![Say::Text("end")],
                false => vec![helper("Look.")],
            }
        });
        let mut settings = server.settings();
        settings.helper_steps = 40;
        let mut agent = project.agent(settings);
        let (_, reason) = work(&mut agent, "yes");
        assert_eq!(reason, StopReason::Done);
        let results = results(&server);
        assert!(results[0].contains(part), "{part}: {results:?}");
        assert!(server.bodies().len() <= 42);
    }
    // H3
    let server = ModelServer::start(|request| match is_helper(&request.to_string()) {
        true => vec![Say::Text("I look"), Say::Hang],
        false => vec![helper("Look.")],
    });
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    agent.wait_for(|event| format!("{event:?}").contains("I look"));
    let start = Instant::now();
    agent.cancel();
    agent.wait_for(is_idle);
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// Waits until so many are there at the same time. False if that takes too long.
#[derive(Default)]
struct Meeting(Mutex<usize>, Condvar);

impl Meeting {
    fn meet(&self, all: usize) -> bool {
        let mut here = self.0.lock().unwrap();
        *here += 1;
        self.1.notify_all();
        let limit = Duration::from_secs(10);
        let (_here, end) = self
            .1
            .wait_timeout_while(here, limit, |here| *here < all)
            .unwrap();
        !end.timed_out()
    }
}

fn in_background(task: &str) -> Say {
    Say::call(
        "agent",
        &json!({"task": task, "background": true}).to_string(),
    )
}

/// Helpers of one answer work at the same time, and so do its other calls. The results are
/// in the order of the calls, however they end.
#[test]
fn helpers_at_the_same_time() {
    let project = Project::new();
    let (meeting, done) = (Meeting::default(), project.cwd().join("done"));
    let server = ModelServer::start(move |request| {
        let body = request.to_string();
        if is_helper(&body) {
            let all_here = meeting.meet(3);
            // The command after them runs before they have ended.
            let start = Instant::now();
            while !done.exists() && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let is_good = all_here && done.exists();
            return vec![match (is_good, body.contains("first")) {
                (true, true) => {
                    std::thread::sleep(Duration::from_millis(200));
                    Say::Text("one")
                }
                (true, false) => Say::Text("more"),
                _ => Say::Text("alone"),
            }];
        }
        match body.contains("tool_call_id") {
            true => vec![Say::Text("end")],
            false => vec![
                helper("first"),
                helper("b"),
                shell("touch done"),
                helper("c"),
            ],
        }
    });
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    assert_eq!(results(&server), ["one", "more", "[no output]", "more"]);
    let body = server.bodies().pop().unwrap();
    check_history(&body);
    let said = messages(&body);
    let calls = said
        .iter()
        .find_map(|m| m["tool_calls"].as_array())
        .unwrap();
    let ids: Vec<_> = calls.iter().map(|call| &call["id"]).collect();
    let answers = said.iter().filter(|m| m["role"] == "tool");
    assert_eq!(ids, answers.map(|m| &m["tool_call_id"]).collect::<Vec<_>>());
    let tokens = events.iter().find_map(|event| match event {
        AgentEvent::Tokens { tokens, .. } => Some(tokens.total),
        _ => None,
    });
    assert_eq!(tokens, Some(550), "of five answers");
}

/// For a server that does one thing at a time: not two at once, also not in the background.
#[test]
fn helpers_one_after_another() {
    let project = Project::new();
    let (now, most) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(0)));
    let seen = Arc::clone(&most);
    let server = ModelServer::start(move |request| {
        let count = now.fetch_add(1, Ordering::SeqCst) + 1;
        seen.fetch_max(count, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        now.fetch_sub(1, Ordering::SeqCst);
        let body = request.to_string();
        match (is_helper(&body), body.contains("tool_call_id")) {
            (true, _) => vec![Say::Text("found")],
            (_, true) => vec![Say::Text("end")],
            _ => vec![helper("a"), in_background("b"), in_background("c")],
        }
    });
    let mut settings = server.settings();
    settings.models[0].parallel = 1;
    let mut agent = project.agent(settings);
    work(&mut agent, "yes");
    assert_eq!(results(&server), ["found"; 3]);
    assert_eq!(most.load(Ordering::SeqCst), 1);

    // With two of four at once the others wait, and all come to an end.
    let (now, most) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(0)));
    let seen = Arc::clone(&most);
    let server = ModelServer::start(move |request| {
        let body = request.to_string();
        if is_helper(&body) {
            let count = now.fetch_add(1, Ordering::SeqCst) + 1;
            seen.fetch_max(count, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            now.fetch_sub(1, Ordering::SeqCst);
            return vec![Say::Text("found")];
        }
        match body.contains("tool_call_id") {
            true => vec![Say::Text("end")],
            false => ["a", "b", "c", "d"].map(helper).into(),
        }
    });
    let mut settings = server.settings();
    settings.models[0].parallel = 2;
    work(&mut project.agent(settings), "yes");
    assert_eq!(results(&server), ["found"; 4]);
    assert_eq!(most.load(Ordering::SeqCst), 2);
}

/// The model goes on while a helper works, and the turn does not end without its answer.
#[test]
fn helpers_in_the_background() {
    let project = Project::new();
    let (go_on, next) = (Arc::new(Meeting::default()), AtomicUsize::new(0));
    let server = ModelServer::start(move |request| {
        if is_helper(&request.to_string()) {
            // Until the model has worked and has nothing else to do.
            return vec![Say::Text(if go_on.meet(2) { "found" } else { "alone" })];
        }
        match next.fetch_add(1, Ordering::SeqCst) {
            0 => vec![in_background("Look for it.")],
            1 => vec![shell("echo busy")],
            2 => {
                let go_on = Arc::clone(&go_on);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    go_on.meet(2)
                });
                vec![Say::Text("I wait")]
            }
            _ => vec![Say::Text("end")],
        }
    });
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings
    };
    let mut agent = project.agent(settings());
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    let told = results(&server);
    assert!(
        told[0].starts_with("The helper has started") && told[1] == "busy\n",
        "{told:?}"
    );
    let own = |server: &ModelServer| {
        let bodies = server.bodies();
        bodies
            .into_iter()
            .filter(|body| !is_helper(body))
            .collect::<Vec<_>>()
    };
    let bodies = own(&server);
    assert_eq!(bodies.len(), 4);
    let said = messages(bodies.last().unwrap());
    let last = said.last().unwrap()["content"].as_str().unwrap();
    assert_eq!(
        last,
        "[yach: a helper has ended. Its task: Look for it.]\nfound"
    );
    // It is shown as one that works until it has ended.
    let shown = format!("{events:?}");
    assert!(shown.contains("found") && !shown.contains("The helper has started"));
    let id = agent.session.clone();
    agent.shutdown();

    // H11, and it is shown again as it was.
    let mut agent = project.agent(settings());
    let events = format!("{:?}", load(&mut agent, &id, project.cwd()));
    assert!(events.contains("found") && !events.contains("The helper has started"));
    agent.session = id.clone();
    work(&mut agent, "yes");
    assert!(messages(own(&server).last().unwrap()).starts_with(&said));
    agent.shutdown();

    // yach died before the answer came.
    let file = fs::read_dir(project.0.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = fs::read_to_string(&file).unwrap();
    let at = text.find("\"type\":\"helper\"").unwrap();
    let start = text[..at].rfind('\n').unwrap() + 1;
    fs::write(&file, &text[..start]).unwrap();
    let mut agent = project.agent(settings());
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    work(&mut agent, "yes");
    let last = own(&server).pop().unwrap();
    assert!(
        last.contains("yach was started again before it was done"),
        "{last}"
    );
}

fn own(server: &ModelServer) -> Vec<String> {
    let mut bodies = server.bodies();
    bodies.retain(|body| !is_helper(body));
    bodies
}

fn wait_for(id: u32) -> Say {
    Say::call("job", &json!({"id": id, "action": "wait"}).to_string())
}

/// What went wrong in a review: the model had no way to wait, thought that the answer was
/// lost and started a second one. Now it waits with one call, and the answer is there.
#[test]
fn the_model_waits_for_a_helper() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "x\n").unwrap();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let body = request.to_string();
        if is_helper(&body) {
            return match body.contains("tool_call_id") {
                false => vec![read("a.txt")],
                true => {
                    std::thread::sleep(Duration::from_millis(700));
                    vec![Say::Text("THE VERDICT")]
                }
            };
        }
        match next.fetch_add(1, Ordering::SeqCst) {
            0 => vec![in_background("Verify it.")],
            1 => {
                std::thread::sleep(Duration::from_millis(300));
                vec![job(1, "read"), wait_for(1), wait_for(9)]
            }
            _ => vec![Say::Text("end")],
        }
    });
    let mut settings = server.settings();
    // Also without the shell.
    settings.shell = false;
    let mut agent = project.agent(settings);
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    let told = results(&server);
    assert!(told[0].starts_with("The helper has started as job 1."));
    assert!(
        told[1].starts_with("[it still works, step 2, last call: read a.txt."),
        "{told:?}"
    );
    assert!(told[2].contains("its answer follows"), "{told:?}");
    assert_eq!(told[3], "There is no job 9, only: 1.");
    let bodies = own(&server);
    assert_eq!(bodies.len(), 3, "no request only to look");
    let said = messages(&bodies[2]);
    let last = said.last().unwrap()["content"].as_str().unwrap();
    assert!(last.ends_with("Verify it.]\nTHE VERDICT"), "{last}");
    assert!(format!("{events:?}").contains("Wait for job 1: Verify it."));
}

/// The same task in other words does not start while the first one works, unless the model
/// insists. Similar ones in one answer are on purpose.
#[test]
fn the_same_task_twice() {
    let project = Project::new();
    let long = |what: &str, end: &str| {
        format!(
            "Verify each finding of {what}: read the file that it names, look at the lines, and \
             say whether it is right, wrong or only partly so, with a reason and a fix.{end}"
        )
    };
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        if is_helper(&request.to_string()) {
            return vec![Say::Text("I look"), Say::Hang];
        }
        let again = in_background(&long("the report", " Change nothing."));
        match next.fetch_add(1, Ordering::SeqCst) {
            0 => ["one", "two"]
                .map(|what| in_background(&long(what, "")))
                .into(),
            1 | 2 => vec![again],
            _ => vec![Say::Hang],
        }
    });
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    let start = Instant::now();
    while own(&server).len() < 4 && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    agent.cancel();
    agent.wait_for(is_idle);
    // Not the last one of all, which can be that of a helper.
    let last = messages(&own(&server)[3]);
    let told = last.iter().filter(|m| m["role"] == "tool");
    let told: Vec<_> = told.map(|m| m["content"].as_str().unwrap()).collect();
    assert!(
        told[1].starts_with("The helper has started as job 2"),
        "{told:?}"
    );
    assert!(
        told[2].starts_with("Not started: helper job 1 seems to work on the same"),
        "{told:?}"
    );
    assert!(
        told[3].starts_with("The helper has started as job 3"),
        "{told:?}"
    );
}

/// The first answer does not wait for the others: not at the end, not while the model waits
/// for another helper, and not while it waits for a command.
#[test]
fn answers_come_when_they_are_there() {
    let project = Project::new();
    let command = json!({"command": "sleep 60", "background": true}).to_string();
    type Script = Vec<Vec<Say>>;
    let slow = || in_background("slow");
    let scripts: [Script; 4] = [
        vec![
            vec![slow(), in_background("fast")],
            vec![Say::Text("I wait")],
        ],
        vec![vec![slow(), in_background("fast")], vec![wait_for(1)]],
        vec![vec![in_background("fast")], vec![helper("slow")]],
        vec![
            vec![in_background("fast"), Say::call("shell", &command)],
            vec![wait_for(2)],
        ],
    ];
    for (at, script) in scripts.into_iter().enumerate() {
        let script = Mutex::new(script);
        let server = ModelServer::start(move |request| {
            let body = request.to_string();
            if is_helper(&body) {
                std::thread::sleep(Duration::from_millis(500));
                return match body.contains("slow") {
                    true => vec![Say::Hang],
                    false => vec![Say::Text("QUICK")],
                };
            }
            let mut script = script.lock().unwrap();
            match script.is_empty() {
                true => vec![Say::Text("I have it"), Say::Hang],
                false => script.remove(0),
            }
        });
        let mut agent = project.agent(server.settings());
        set_mode(&mut agent, "auto");
        agent.prompt("go").unwrap();
        let start = Instant::now();
        agent.wait_for(|event| format!("{event:?}").contains("I have it"));
        assert!(start.elapsed() < Duration::from_secs(5), "{at}");
        let last = own(&server).pop().unwrap();
        check_history(&last);
        assert!(last.contains("QUICK"), "{at}");
        if at == 2 {
            assert!(last.contains("now goes on in the background"), "{last}");
        }
        agent.cancel();
        agent.wait_for(is_idle);
    }
}

/// The user stops one, the model another one, and the third goes on.
#[test]
fn only_one_helper_is_stopped() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let body = request.to_string();
        if is_helper(&body) {
            return match body.contains("good") {
                true => {
                    std::thread::sleep(Duration::from_millis(1500));
                    vec![Say::Text("DONE WELL")]
                }
                false => vec![Say::Text("I look"), Say::Hang],
            };
        }
        match next.fetch_add(1, Ordering::SeqCst) {
            0 => ["bad", "worse", "good"].map(in_background).into(),
            1 => vec![job(2, "stop")],
            _ => vec![Say::Text("I wait")],
        }
    });
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    let is_bad = |event: &AgentEvent| {
        matches!(event, AgentEvent::Tool { patch, .. }
            if patch.title.as_deref() == Some("Helper: bad"))
    };
    let events = agent.wait_for(is_bad);
    let Some(AgentEvent::Tool { id, .. }) = events.iter().find(|event| is_bad(event)) else {
        panic!("{events:?}");
    };
    let tool = id.clone();
    agent.wait_for(|event| format!("{event:?}").contains("You have stopped it"));
    let session = agent.session.clone();
    let stop = Command::StopHelper { session, tool };
    agent.submit(stop.clone());
    let events = agent.wait_for(is_idle);
    let is_done = |event: &AgentEvent| {
        matches!(
            event,
            AgentEvent::Turn {
                state: TurnState::Idle(StopReason::Done),
                ..
            }
        )
    };
    assert!(events.iter().any(is_done), "{events:?}");
    let last = own(&server).pop().unwrap();
    for part in [
        "The user has stopped it",
        "You have stopped it",
        "DONE WELL",
    ] {
        assert_eq!(last.matches(part).count(), 1, "{part}: {last}");
    }
    // Too late is no error.
    agent.submit(stop);
}

/// A long task is no reason to end it: only a configured limit does.
#[test]
fn a_helper_with_many_steps() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let body = request.to_string();
        match is_helper(&body) {
            true => match next.fetch_add(1, Ordering::Relaxed) {
                n @ ..60 => vec![read(&format!("{n}.txt"))],
                _ => vec![Say::Text("all read")],
            },
            false if body.contains("tool_call_id") => vec![Say::Text("end")],
            false => vec![helper("Look.")],
        }
    });
    work(&mut project.agent(server.settings()), "yes");
    assert_eq!(results(&server), ["all read"]);
}

/// H3: they belong to the turn. And a word of the user does not wait for them.
#[test]
fn helpers_end_with_the_turn() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        if is_helper(&request.to_string()) {
            return vec![Say::Text("I look"), Say::Hang];
        }
        match next.fetch_add(1, Ordering::SeqCst) {
            0 => vec![in_background("a"), in_background("b")],
            1 => vec![Say::Text("waiting")],
            2 => vec![Say::Text("yes?")],
            _ => vec![Say::Text("end")],
        }
    });
    let mut agent = project.agent(server.settings());
    agent.prompt("go").unwrap();
    agent.wait_for(|event| format!("{event:?}").contains("waiting"));
    let session = agent.session.clone();
    agent.submit(Command::Steer {
        session,
        id: SteerId(1),
        text: "hello?".into(),
    });
    agent.wait_for(|event| format!("{event:?}").contains("yes?"));
    let start = Instant::now();
    agent.cancel();
    let events = agent.wait_for(is_idle);
    assert!(start.elapsed() < Duration::from_secs(1));
    let failed = |event: &AgentEvent| matches!(event, AgentEvent::Tool { patch, .. } if patch.status == Some(ToolStatus::Failed));
    assert_eq!(count(&events, failed), 2, "{events:?}");
    let (_, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    let last = server.bodies().pop().unwrap();
    check_history(&last);
    assert_eq!(last.matches("a helper has ended").count(), 2);
    assert_eq!(last.matches("Not done: the turn was stopped.").count(), 2);
}

/// Helpers with models of their own, on other servers. Each server has its own limit.
#[test]
fn helpers_with_other_models() {
    let project = Project::new();
    let meeting = Arc::new(Meeting::default());
    let other = || {
        let meeting = Arc::clone(&meeting);
        ModelServer::start(move |_| vec![Say::Text(if meeting.meet(2) { "both" } else { "alone" })])
    };
    let (quick, deep) = (other(), other());
    let call = |name: &str| {
        let args = json!({"task": "x", "helper": name});
        Say::call("agent", &args.to_string())
    };
    let server = steps(vec![vec![call("quick"), call("deep"), call("other")]]);
    let mut settings = server.settings();
    settings.models[0].parallel = 1;
    for (name, server) in [("quick", &quick), ("deep", &deep)] {
        let mut model = server.settings().models.remove(0);
        (model.name, model.server) = (format!("m-{name}"), format!("m-{name}"));
        (model.id, model.parallel) = (format!("id-{name}"), 1);
        settings.models.push(model);
        let about = format!("for {name} things");
        let helper = HelperEntry::new(name, &format!("m-{name}"), &about);
        settings.helpers.push(helper);
    }
    let mut agent = project.agent(settings);
    let (events, _) = work(&mut agent, "yes");
    let told = results(&server);
    assert_eq!(told[..2], ["both", "both"]);
    assert!(
        told[2].contains("quick") && told[2].contains("deep"),
        "{}",
        told[2]
    );
    assert_eq!((quick.bodies().len(), deep.bodies().len()), (1, 1));
    assert!(quick.bodies()[0].contains("\"id-quick\""));
    let first = &server.bodies()[0];
    assert!(first.contains("deep: for deep things") && first.contains("quick: for quick things"));
    assert!(format!("{events:?}").contains("Helper quick: x"));
}

/// A limit ends the turn: then nothing waits for helpers, and none goes on.
#[test]
fn helpers_end_with_a_limit() {
    let project = Project::new();
    let server = ModelServer::start(|request| match is_helper(&request.to_string()) {
        true => vec![Say::Text("I look"), Say::Hang],
        false => vec![in_background("a")],
    });
    let mut settings = server.settings();
    settings.max_steps = 2;
    let mut agent = project.agent(settings);
    let start = Instant::now();
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::MaxRequests);
    assert!(start.elapsed() < Duration::from_secs(5));
    let failed = |event: &AgentEvent| matches!(event, AgentEvent::Tool { patch, .. } if patch.status == Some(ToolStatus::Failed));
    assert_eq!(count(&events, failed), 2);
}

const ON_THE_SIDE: &str = "yach: this is a side conversation";

/// H17: an "always" for changes is for the main conversation. The one on the side only looks.
#[test]
fn the_side_changes_nothing() {
    let project = Project::new();
    let server = ModelServer::start(|request| {
        let text = request.to_string();
        match (
            text.contains(ON_THE_SIDE),
            text.contains("\"role\":\"tool\""),
        ) {
            (false, false) => vec![write("main.txt", "x")],
            (true, _) if !text.contains("side.txt") => vec![write("side.txt", "x")],
            _ => vec![Say::Text("end")],
        }
    });
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "ask");
    work(&mut agent, "all");
    assert!(project.cwd().join("main.txt").exists());
    let side = SessionId("beside".into());
    let session = agent.session.clone();
    agent.submit(Command::OpenSide {
        session,
        side: side.clone(),
    });
    agent.submit(Command::Prompt {
        session: side,
        text: "And?".into(),
    });
    agent.wait_for(is_idle);
    assert!(server.bodies().pop().unwrap().contains("side.txt"));
    assert!(!project.cwd().join("side.txt").exists());
}

/// H17: a question on the side, while a command of the main one runs. It knows what was
/// said, can look, has more than one turn, and leaves nothing behind.
#[test]
fn a_question_on_the_side() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "blue\n").unwrap();
    fs::write(project.0.join("secret"), "password").unwrap();
    let (aside, main) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let server = ModelServer::start(move |request| {
        if request.to_string().contains(ON_THE_SIDE) {
            return match aside.fetch_add(1, Ordering::SeqCst) {
                0 => vec![
                    read("a.txt"),
                    read("../secret"),
                    shell("touch ran"),
                    write("new", "x"),
                    helper("Look."),
                ],
                1 => vec![Say::Text("It is blue.")],
                2 => vec![Say::Text("Yes.")],
                _ => vec![Say::Text("So"), Say::Hang],
            };
        }
        match main.fetch_add(1, Ordering::SeqCst) {
            0 => vec![shell("until [ -e go ]; do sleep 0.05; done; echo went")],
            _ => vec![Say::Text("end")],
        }
    });
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    let session = agent.session.clone();
    let side = SessionId("beside".into());
    let ask = |agent: &mut Agent, text: &str| {
        agent.backend.submit(Command::Prompt {
            session: SessionId("beside".into()),
            text: text.into(),
        })
    };
    let is_running = |event: &AgentEvent| matches!(event, AgentEvent::Tool { patch, .. } if patch.status == Some(ToolStatus::Running));
    agent.prompt("go").unwrap();
    agent.wait_for(is_running);

    agent.submit(Command::OpenSide {
        session,
        side: side.clone(),
    });
    let mut seen = Vec::new();
    for question in ["What color?", "Really?"] {
        ask(&mut agent, question).unwrap();
        seen.extend(agent.turn().0);
    }
    // Only its own events, and no question for the user.
    let beside = |event: &AgentEvent| event.session() == Some(&side);
    assert!(seen.iter().all(beside), "{seen:?}");
    assert_eq!(count(&seen, is_question), 0);
    let shown = format!("{seen:?}");
    assert!(shown.contains("It is blue.") && shown.contains("Yes."));

    let is_aside = |body: &String| body.contains(ON_THE_SIDE);
    let (asides, own): (Vec<_>, Vec<_>) = server.bodies().into_iter().partition(is_aside);
    assert_eq!((asides.len(), own.len()), (3, 1));
    asides.iter().for_each(|body| check_history(body));
    // The same start, so the server has read it already.
    let said = messages(&asides[0]);
    assert!(said.starts_with(&messages(&own[0])));
    let tools = |body: &str| serde_json::from_str::<Value>(body).unwrap()["tools"].clone();
    assert_eq!(tools(&asides[0]), tools(&own[0]));
    let told = |body: &str| {
        let results = messages(body).into_iter().filter(|m| m["role"] == "tool");
        let results = results.map(|m| m["content"].as_str().unwrap().to_string());
        results.collect::<Vec<_>>()
    };
    assert_eq!(told(&asides[0]), ["[yach: this has not ended yet.]"]);
    let told = told(&asides[1]);
    assert_eq!(told[1], "1\tblue\n");
    let refused = |text: &String| text.starts_with("Not run: in this side conversation");
    assert!(told[2..].iter().all(refused) && told.len() == 6, "{told:?}");
    assert!(!project.cwd().join("ran").exists() && !project.cwd().join("new").exists());
    assert!(messages(&asides[2]).starts_with(&messages(&asides[1])));

    // Closing it stops what it does, and only that.
    ask(&mut agent, "And then?").unwrap();
    agent.wait_for(|event| matches!(event, AgentEvent::Text { .. }));
    agent.submit(Command::Close {
        session: side.clone(),
    });
    let ended = |agent: &Agent| {
        let events = agent.wait_for(is_idle);
        let Some(AgentEvent::Turn { state, .. }) = events.last().cloned() else {
            unreachable!()
        };
        (events, state)
    };
    assert_eq!(ended(&agent).1, TurnState::Idle(StopReason::Cancelled));
    assert_eq!(ask(&mut agent, "late"), Err(BackendError::Closed));
    fs::write(project.cwd().join("go"), "").unwrap();
    let (events, state) = ended(&agent);
    assert_eq!(state, TurnState::Idle(StopReason::Done));
    assert!(!events.iter().any(beside));
    let own = server.bodies().pop().unwrap();
    assert!(own.contains("went") && !own.contains("color") && !own.contains("blue"));
    let mut files = fs::read_dir(project.0.join("sessions")).unwrap();
    let file = files.next().unwrap().unwrap().path();
    assert!(files.next().is_none());
    assert!(!fs::read_to_string(file).unwrap().contains("color"));
}

fn with_room(project: &Project, server: &ModelServer) -> String {
    let command = in_shell(project, server);
    let file = project.0.join("yach/config.json");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(file, text.replace("1000}", "100000}")).unwrap();
    command
}

/// M8, H17: `/btw` on the screen, with more questions, a stop and the end. The main one
/// works all the time.
#[test]
fn btw_in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let server = ModelServer::start(|request| match last(request).1 {
        text if text.ends_with("one?") => vec![Say::Text("first answer")],
        text if text.ends_with("two?") => vec![Say::Text("second answer")],
        text if text.ends_with("go") => vec![Say::Text("I start."), Say::Hang],
        _ => vec![Say::Text("so"), Say::Hang],
    });
    let t = Tmux::new((90, 24), &with_room(&project, &server));
    t.wait_for("idle");
    t.prompt("go");
    t.wait_for("I start.");
    // This one waits for the main one. Nothing in the other may send or show it.
    t.prompt("later");
    t.wait_for("(for the next step) later");
    t.prompt("/btw one?");
    let screen = t.wait_for("first answer");
    let bar = screen.lines().next().unwrap();
    assert!(bar.starts_with(" BTW  main goes on"), "{screen}");
    assert!(bar.contains("Esc: close this"), "{screen}");
    assert!(screen.contains("what you type stays here"), "{screen}");
    let status = screen.lines().last().unwrap();
    assert!(status.contains("working") && status.contains("viewing a side question"));
    assert!(!screen.contains("I start.") && screen.contains("❯ one?"));
    t.prompt("two?");
    let screen = t.wait_for("second answer");
    assert!(screen.contains("first answer"), "{screen}");
    // Enter with nothing typed does nothing, and Ctrl-C stops only this answer.
    t.prompt("three?");
    // With the mark of an answer that is written.
    t.wait("so", |s| s.lines().any(|line| line.ends_with(" so")));
    t.keys(&["Enter"]);
    t.keys(&["C-c"]);
    let screen = t.wait_for("cancelled");
    assert!(screen.contains("BTW") && screen.lines().last().unwrap().contains("working"));
    assert!(
        !screen.contains("press Enter") && !screen.contains("later"),
        "{screen}"
    );
    t.resize((20, 5));
    t.wait("the bar", |s| {
        let bar = s.lines().next().unwrap().trim_end();
        bar.starts_with(" BTW") && bar.ends_with("Esc: close")
    });
    t.resize((90, 24));
    t.wait_for("Esc: close this");
    // Gone, and the next one knows nothing of it.
    t.keys(&["Escape"]);
    let screen = t.wait_for("I start.");
    assert!(
        !screen.contains("BTW") && !screen.contains("answer"),
        "{screen}"
    );
    assert!(!screen.contains("again to stop") && screen.contains("working"));
    t.prompt("/btw");
    let screen = t.wait_for("viewing a side question");
    assert!(!screen.contains("answer"), "{screen}");
    t.prompt("one?");
    t.wait_for("first answer");
    let body = server.bodies().pop().unwrap();
    assert!(!body.contains("two?"));
    t.keys(&["Escape"]);
    t.wait_for("I start.");
    t.keys(&["C-c"]);
    t.wait_for("idle");
}

/// S2, H17: a question of the main one comes through, and is not lost in the other.
#[test]
fn a_permission_during_btw() {
    skip_without_tmux!();
    let project = Project::new();
    let meeting = Meeting::default();
    let server = ModelServer::start(move |request| {
        let is_aside = request.to_string().contains(ON_THE_SIDE);
        match last(request) {
            _ if is_aside => {
                meeting.meet(2);
                vec![Say::Text("an answer")]
            }
            ("tool", _) => vec![Say::Text("end")],
            _ => {
                meeting.meet(2);
                vec![shell("echo from-$((40+2))")]
            }
        }
    });
    let t = Tmux::new((90, 24), &with_room(&project, &server));
    t.wait_for("idle");
    t.prompt("go");
    t.prompt("/btw one?");
    let screen = t.wait_for("Allow exactly this command");
    assert!(
        screen.contains("BTW") && screen.contains("echo from-"),
        "{screen}"
    );
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["1"]);
    let screen = t.wait("the end of it", |s| {
        s.contains("idle") && s.contains("an answer")
    });
    assert!(screen.contains("viewing a side question"), "{screen}");
    t.keys(&["Escape"]);
    let screen = t.wait_for("end");
    assert!(
        screen.contains("❯ go") && !screen.contains("one?"),
        "{screen}"
    );
}

/// A skill that the user names: also one that is not in the list, with what to do.
#[test]
fn a_skill_by_name() {
    let project = Project::new();
    let put = |dir: &str, more: &str, text: &str| {
        let dir = project.0.join(dir);
        fs::create_dir_all(&dir).unwrap();
        let text = format!("---\ndescription: d\n{more}---\n{text}\n");
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    put(
        "project/.agents/skills/release",
        "disable-model-invocation: true\n",
        "Tag it.",
    );
    put("mine/release", "", "Not this one.");
    put("mine/other", "", "Mine.");
    put("elsewhere/bad", "", "A secret.");
    let theirs = project.cwd().join(".agents/skills");
    std::os::unix::fs::symlink(project.0.join("elsewhere/bad"), theirs.join("bad")).unwrap();
    let server = steps(Vec::new());
    let mut settings = server.settings();
    settings.skills = vec![project.0.join("mine")];
    let mut agent = project.agent(settings);
    let say = |agent: &mut Agent, text: &str| {
        agent.prompt(text).unwrap();
        format!("{:?}", agent.turn())
    };
    for (text, part) in [
        ("/skill", "use /skill NAME"),
        ("/skill nothing", "there is no skill"),
        ("/skill bad", "is not free to read"),
    ] {
        let said = say(&mut agent, text);
        assert!(
            said.contains("Nothing was done") && said.contains(part),
            "{said}"
        );
    }
    assert!(server.bodies().is_empty());
    say(&mut agent, "/skill release version 2\nand say so");
    let all = messages(server.bodies().last().unwrap());
    let text = all.last().unwrap()["content"].as_str().unwrap();
    assert!(
        text.starts_with("/skill release version 2\nand say so"),
        "{text}"
    );
    assert!(
        text.contains("Tag it.") && !text.contains("Not this one"),
        "{text}"
    );
    say(&mut agent, "/skill other");
    assert!(server.bodies().last().unwrap().contains("Mine."));
}

/// A command of the user: no question, no sandbox and no request. The model reads it with the
/// next prompt, and it comes back with the session.
#[test]
fn a_command_of_the_user() {
    let project = Project::new();
    let server = steps(Vec::new());
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings.sandbox = Setting::On;
        settings
    };
    let mut agent = project.agent(settings());
    set_mode(&mut agent, "plan");
    let run = |agent: &mut Agent, command: &str| {
        let session = agent.session.clone();
        let command = command.into();
        agent.submit(Command::Run { session, command });
    };
    run(&mut agent, "echo from-$((40+2)) > ../out; cat ../out");
    let (events, reason) = agent.turn();
    assert_eq!((count(&events, is_question), reason), (0, StopReason::Done));
    assert!(format!("{events:?}").contains("from-42") && server.bodies().is_empty());
    assert!(project.0.join("out").exists());
    // It can be stopped.
    run(&mut agent, "echo begun; sleep 60");
    agent.wait_for(|event| format!("{event:?}").contains("begun"));
    let session = agent.session.clone();
    agent.submit(Command::Cancel { session });
    let end = agent.wait_for(is_idle);
    assert!(format!("{:?}", end.last()).contains("Cancelled"));
    // Something else before the first prompt does not hide the title.
    fs::create_dir(project.0.join("other")).unwrap();
    agent.prompt("/project add ../other").unwrap();
    agent.turn();
    // Only what the user typed is a command: with --print it could come from anywhere.
    agent.prompt("!touch ran").unwrap();
    agent.turn();
    assert!(!project.cwd().join("ran").exists());
    let body = server.bodies().last().unwrap().clone();
    check_history(&body);
    let first = messages(&body)[1].to_string();
    assert!(first.contains("the user ran this command") && first.contains("from-42"));

    let id = agent.session.clone();
    drop(agent);
    let mut agent = project.agent(settings());
    let events = load(&mut agent, &id, project.cwd());
    let shown = shown(&events).join("\n");
    assert!(
        shown.contains("User: !echo from") && shown.contains("from-42"),
        "{shown}"
    );
    agent.session = id;
    agent.prompt("again").unwrap();
    agent.turn();
    let all = messages(server.bodies().last().unwrap());
    assert!(all.starts_with(&messages(&body)), "H11");
    agent.submit(Command::ListSessions { cwd: None });
    let events = agent.wait_for(|event| matches!(event, AgentEvent::Sessions(_)));
    assert!(
        format!("{:?}", events.last()).contains("!touch ran"),
        "the prompt is the title"
    );
}

/// The instructions of a directory come with the first file in it that the model uses, once.
#[test]
fn instructions_below_the_project() {
    let project = Project::new();
    let cwd = project.cwd();
    for dir in ["a/b", "deps/x", "links"] {
        fs::create_dir_all(cwd.join(dir)).unwrap();
    }
    let git = Process::new("git")
        .args(["init", "-q"])
        .current_dir(&cwd)
        .status();
    assert!(git.unwrap().success());
    for (file, text) in [
        ("AGENTS.md", "Rule top."),
        ("a/AGENTS.md", "Rule a."),
        ("a/b/CLAUDE.md", "Rule b."),
        ("deps/x/AGENTS.md", "Rule of others."),
        (".gitignore", "deps\n"),
        ("a/b/f", "text\n"),
        ("a/g", "text\n"),
        ("deps/x/f", "text\n"),
        ("links/f", "text\n"),
        ("../secret", "Rule outside."),
    ] {
        fs::write(cwd.join(file), text).unwrap();
    }
    std::os::unix::fs::symlink("../../secret", cwd.join("links/AGENTS.md")).unwrap();
    let server = steps(vec![
        vec![
            read("a/b/f"),
            read("a/g"),
            read("deps/x/f"),
            read("links/f"),
        ],
        vec![read("a/b/f")],
        vec![write("a/b/c/new", "x")],
    ]);
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "edit");
    let (events, _) = work(&mut agent, "no");
    let warned = |event: &AgentEvent| matches!(event, AgentEvent::Warning(text) if text.contains("is a link to"));
    assert_eq!(count(&events, warned), 1, "{events:?}");
    let bodies = server.bodies();
    bodies.iter().for_each(|body| check_history(body));
    let of = |body: &str, part: &str| body.matches(part).count();
    assert_eq!(of(&bodies[0], "Rule top."), 1);
    assert_eq!(of(&bodies[0], "Rule a."), 0);
    let last = bodies.last().unwrap();
    for (part, times) in [
        ("Rule top.", 1),
        ("Rule a.", 1),
        ("Rule b.", 1),
        ("Rule of others.", 0),
        ("Rule outside.", 0),
    ] {
        assert_eq!(of(last, part), times, "{part} {last}");
    }
    assert!(
        last.find("Rule a.") < last.find("Rule b."),
        "the nearest one is last"
    );
}

/// What the model knows of the user, the day and itself. The start of the requests stays the
/// same, also when a session goes on at another day.
#[test]
fn the_user_and_the_day() {
    let project = Project::new();
    let file = project.0.join("mine.md");
    fs::write(&file, "I like tests.").unwrap();
    fs::write(project.cwd().join("AGENTS.md"), "Be kind.").unwrap();
    let server = steps(vec![vec![shell("echo model=$YACH_MODEL")]]);
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings.instructions = Some(file.clone());
        settings
    };
    let mut agent = project.agent(settings());
    work(&mut agent, "yes");
    assert!(results(&server)[0].contains("model=model-id"));
    let body = server.bodies().last().unwrap().clone();
    let system = messages(&body)[0]["content"].as_str().unwrap().to_string();
    let at = |part: &str| {
        system
            .find(part)
            .unwrap_or_else(|| panic!("{part}: {system}"))
    };
    assert!(at("I like tests.") < at("Be kind."));
    let today = yach::clock::today();
    assert!(at(&format!("Today is {today}.")) > 0 && !body.contains("today is"));

    let id = agent.session.clone();
    drop(agent);
    let path = project.0.join(format!("sessions/{}.jsonl", id.0));
    let old = fs::read_to_string(&path).unwrap();
    let day = format!("\"day\":\"{today}\"");
    assert_eq!(old.matches(&day).count(), 1);
    fs::write(&path, old.replace(&day, "\"day\":\"2026-01-02\"")).unwrap();
    let mut agent = project.agent(settings());
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    for _ in 0..2 {
        agent.prompt("more").unwrap();
        agent.turn();
    }
    let all = messages(server.bodies().last().unwrap());
    let system = all[0]["content"].as_str().unwrap();
    assert!(system.contains("Today is 2026-01-02."), "{system}");
    let text = json!(all).to_string();
    assert_eq!(text.matches(&format!("today is {today} now")).count(), 1);
}

/// `!` and Ctrl-G in the interface.
#[test]
fn commands_and_an_editor_in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let editor = project.0.join("edit");
    // It says that it is there, waits, and adds a line.
    let script = "test \"$1\" = -x || exit 9; p=$PPID\n\
                  until ps -o args= -p $p | grep -q '^[^ ]*yach --agent'; do\n\
                  p=$(ps -o ppid= -p $p | tr -d ' '); done; stty raw -echo; echo $p > pid; clear; cat \"$2\"; echo in the editor\n\
                  while ! test -e go; do sleep 0.05; done; rm go; stty sane\n\
                  test -e fail && exit 3; echo and-more >> \"$2\"\n";
    fs::write(&editor, script).unwrap();
    let server = steps(vec![vec![Say::Text("an answer")]]);
    let command = in_shell(&project, &server);
    // After the program, before the window waits.
    let modes = "; echo modes $(stty -a | grep -ow -e '-*icanon' -e '-*echo') ; sleep 60";
    let command = command.replace("; sleep 60", modes);
    let command = format!("export EDITOR='sh {} -x'; {command}", editor.display());
    let t = Tmux::new((70, 20), &command);
    t.wait_for("idle");
    t.prompt("!echo out-$((40+2)); echo second");
    // The user sees all of it at once.
    let screen = t.wait_for("out-42");
    assert!(screen.contains("second"), "{screen}");
    t.wait_for("idle");
    assert!(server.bodies().is_empty());

    t.typed("my text");
    t.wait_for("> my text");
    t.keys(&["C-g"]);
    let screen = t.wait_for("in the editor");
    assert!(
        screen.contains("my text") && !screen.contains("idle"),
        "{screen}"
    );
    fs::write(project.cwd().join("go"), "").unwrap();
    let screen = t.wait_for("and-more");
    assert!(
        screen.contains("> my text") && screen.contains("out-42"),
        "{screen}"
    );
    // It failed: the text is as it was. And the keys still work.
    fs::write(project.cwd().join("fail"), "").unwrap();
    fs::write(project.cwd().join("go"), "").unwrap();
    t.keys(&["C-g"]);
    let screen = t.wait_for("the prompt is as it was");
    assert!(screen.contains("and-more"), "{screen}");
    t.keys(&["Enter"]);
    t.wait_for("an answer");
    let all = messages(server.bodies().last().unwrap());
    let text = all.last().unwrap()["content"].as_str().unwrap();
    assert!(
        text.contains("out-42") && text.ends_with("my text\nand-more"),
        "{text}"
    );

    // A signal ends yach also while the editor has the terminal.
    let file = project.cwd().join("pid");
    fs::remove_file(&file).unwrap();
    t.keys(&["C-g"]);
    let start = Instant::now();
    let pid = loop {
        // With its last byte, and then the terminal has the modes of the editor.
        let pid = fs::read_to_string(&file).unwrap_or_default();
        if pid.ends_with('\n') {
            break pid;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    };
    let killed = Process::new("kill").args(["-TERM", pid.trim()]).status();
    assert!(killed.unwrap().success());
    t.wait_for("code 0");
    // And the terminal is as it was, whatever the editor did with it.
    t.wait_for("modes icanon echo");
}

/// The mark of a command turns while it runs, also when nothing else happens, and stops.
#[test]
fn an_active_command_turns_in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let wait = "while ! test -e go; do sleep 0.05; done";
    let server = steps(vec![vec![shell(wait)], vec![Say::Text("an answer")]]);
    let t = Tmux::new((70, 16), &in_shell(&project, &server));
    t.wait_for("idle");
    t.prompt("/mode auto");
    t.wait_for("auto");
    t.prompt("go");
    // On the line of the command, and in the status line.
    let marks = ['◐', '◓', '◑', '◒'];
    let start = Instant::now();
    // The marks that were seen, each with a time before it came and one after that.
    let mut seen: Vec<(char, Instant, Instant)> = Vec::new();
    let mut before = start;
    loop {
        let now = Instant::now();
        let screen = t.screen();
        let mark = marks.iter().find(|m| screen.matches(**m).count() == 2);
        if let Some(mark) = mark.filter(|m| seen.last().is_none_or(|last| last.0 != **m)) {
            seen.push((*mark, before, Instant::now()));
        }
        before = now;
        // Three turns take 0.6 s. With the clock, once a second, they would be 3 s. A slow
        // machine does not see all of them, so any three will do.
        let mut turns = seen.windows(4).skip(1);
        if turns.any(|some| some[3].2 - some[0].1 < Duration::from_millis(2500)) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{seen:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(project.cwd().join("go"), "").unwrap();
    t.wait_for("an answer");
    let screen = t.wait_for("idle");
    assert!(!screen.contains(marks), "{screen}");
}

/// H3, also in the turns after one that had a helper and ended well.
#[test]
fn a_cancel_stops_the_helper_of_a_later_turn() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        if is_helper(&request.to_string()) {
            return match next.fetch_add(1, Ordering::SeqCst) {
                0 => vec![Say::Text("found")],
                _ => vec![Say::Text("I look"), Say::Hang],
            };
        }
        match last(request).0 {
            "tool" => vec![Say::Text("end")],
            _ => vec![helper("x")],
        }
    });
    let mut agent = project.agent(server.settings());
    assert_eq!(work(&mut agent, "yes").1, StopReason::Done);
    agent.prompt("again").unwrap();
    agent.wait_for(|event| format!("{event:?}").contains("I look"));
    let start = Instant::now();
    agent.cancel();
    agent.wait_for(is_idle);
    assert!(start.elapsed() < Duration::from_secs(3));
}

/// Results that no answer has followed stay, even if they are larger than what usually does.
/// And a model that goes round in a circle is stopped, also in `auto`.
#[test]
fn results_are_read_before_they_go() {
    let project = Project::new();
    let line = "    let value = \"text\";\tcall(x);\n";
    for name in ["a.txt", "b.txt"] {
        fs::write(project.cwd().join(name), line.repeat(1400)).unwrap();
    }
    fs::write(project.cwd().join("AGENTS.md"), "Be kind. ".repeat(2200)).unwrap();
    // It asks for the files until it sees them, a summary of them is not enough for it.
    let server = ModelServer::start(|request| {
        let bytes = request["messages"].to_string().len() + request["tools"].to_string().len();
        vec![read("a.txt"), read("b.txt"), Say::Count(bytes / 3)]
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(32_000);
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    agent.wait_for(is_idle);
    let bodies = server.bodies();
    // A summary of them does not count.
    let has_files = |body: &&String| body.matches("let value").count() > 1000;
    let is_usual = |body: &&String| !is_for_summary(&serde_json::from_str(body).unwrap());
    let usual = bodies.iter().filter(is_usual);
    assert!(usual.filter(has_files).count() > 0, "never seen");
    assert!(bodies.len() < 80, "{}", bodies.len());
}

/// The user is there: they have just changed the mode.
#[test]
fn an_old_question_when_the_mode_changes() {
    let project = Project::new();
    let server = steps(vec![vec![shell("echo hi")]]);
    let mut settings = server.settings();
    settings.answer_time = Duration::from_millis(1500);
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    let asked = agent.wait_for(is_question);
    let Some(AgentEvent::Permission { request, .. }) = asked.last() else {
        panic!("a question");
    };
    std::thread::sleep(Duration::from_millis(1700));
    set_mode(&mut agent, "auto");
    std::thread::sleep(Duration::from_millis(300));
    agent.submit(Command::AnswerPermission {
        request: *request,
        answer: PermissionAnswer::Option("yes".into()),
    });
    agent.wait_for(is_idle);
    assert!(results(&server)[0].contains("hi"), "{:?}", results(&server));
}

/// All events of loading a session.
fn loaded(project: &Project, server: &ModelServer, id: SessionId) -> State {
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    let cwd = project.cwd();
    agent.submit(Command::LoadSession {
        id,
        cwd: cwd.clone(),
    });
    let mut state = State::new(cwd);
    // The one that the test helper has started comes before it.
    let is_it = |event: &AgentEvent| matches!(event, AgentEvent::SessionStarted { .. });
    for event in agent.wait_for(is_it) {
        // As if it was about the one session that this state knows.
        if !matches!(event, AgentEvent::SessionStarted { .. }) {
            state.apply(event, Instant::now());
        }
    }
    state
}

#[test]
fn a_result_that_cannot_be_read() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "x\n").unwrap();
    let server = steps(vec![vec![read("a.txt")]]);
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    let _ = work(&mut agent, "yes");
    let id = agent.session.clone();
    agent.shutdown();
    let path = project.0.join(format!("sessions/{}.jsonl", id.0));
    let text = fs::read_to_string(&path).unwrap();
    let damaged = text.replace("{\"failed\"", "#\"failed\"");
    assert_ne!(text, damaged);
    fs::write(&path, damaged).unwrap();
    let state = loaded(&project, &server, id);
    assert!(state.blocks.iter().any(|b| matches!(b.kind, Kind::Tool(_))));
    assert_eq!(state.active_tools().count(), 0);
}

#[test]
fn the_title_of_a_long_prompt() {
    let project = Project::new();
    let server = steps(vec![]);
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    let prompt = format!("Fix this:\n{}", "x".repeat(70_000));
    agent.prompt(&prompt).unwrap();
    agent.wait_for(is_idle);
    agent.submit(Command::ListSessions { cwd: None });
    let events = agent.wait_for(|e| matches!(e, AgentEvent::Sessions(_)));
    let Some(AgentEvent::Sessions(sessions)) = events.last() else {
        panic!("sessions");
    };
    let title = sessions[0].title.as_deref().unwrap();
    assert!(title.starts_with("Fix this"), "{title}");
}

/// A session that nobody can see any more keeps nothing running.
#[test]
fn a_closed_session_ends_its_jobs() {
    let project = Project::new();
    let args = json!({"command": "echo $$ > pid; exec sleep 100", "background": true});
    let server = steps(vec![vec![Say::call("shell", &args.to_string())]]);
    let mut agent = project.agent(server.settings());
    let _ = work(&mut agent, "yes");
    let pid = fs::read_to_string(project.cwd().join("pid")).unwrap();
    assert!(common::is_running(pid.trim()));
    agent.submit(Command::Close {
        session: agent.session.clone(),
    });
    let start = Instant::now();
    while common::is_running(pid.trim()) {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One task starts only once, also in one answer. The user still sees the answer when the
/// session is loaded.
#[test]
fn answers_of_repeated_helpers() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        if is_helper(&request.to_string()) {
            std::thread::sleep(Duration::from_millis(300));
            return vec![Say::Text("found it")];
        }
        match next.fetch_add(1, Ordering::SeqCst) {
            0 => (0..4).map(|_| in_background("a")).collect(),
            _ => vec![Say::Text("end")],
        }
    });
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    let _ = work(&mut agent, "yes");
    let id = agent.session.clone();
    agent.shutdown();
    let state = loaded(&project, &server, id);
    let answers = state.blocks.iter().filter_map(|b| match &b.kind {
        Kind::Tool(tool) => Some(format!("{:?}", tool.content)),
        _ => None,
    });
    let answers: Vec<_> = answers.collect();
    assert_eq!(answers.len(), 4);
    assert!(answers[0].contains("found it"), "{answers:?}");
    let refused = |a: &String| a.contains("job 1 works on the same task already");
    assert!(answers[1..].iter().all(refused), "{answers:?}");
}

/// What the interface does with the session that it leaves, and with the one that it is in.
#[test]
fn a_new_session_in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let args = json!({"command": "echo $$ > pid; exec sleep 100", "background": true});
    let server = steps(vec![vec![Say::call("shell", &args.to_string())]]);
    let t = Tmux::new((70, 16), &in_shell(&project, &server));
    t.wait_for("idle");
    t.prompt("/mode auto");
    t.wait_for("auto");
    // In there it would have another process id.
    t.prompt("/sandbox off");
    t.wait_for("sandbox off");
    t.prompt("go");
    t.wait_for("end");
    t.wait_for("idle");
    let pid = fs::read_to_string(project.cwd().join("pid")).unwrap();
    assert!(common::is_running(pid.trim()));
    t.prompt("/new");
    let start = Instant::now();
    while common::is_running(pid.trim()) {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }
    t.wait_for("idle");
}

/// A server that says this to every request. How many there were.
fn says(answer: &'static str, stays: bool) -> (String, std::sync::Arc<AtomicUsize>) {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&count);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            // The end of the question is the end of its JSON.
            let mut asked = Vec::new();
            while !asked.ends_with(b"}")
                && !(asked.starts_with(b"GET") && asked.ends_with(b"\r\n\r\n"))
            {
                let mut part = [0; 4096];
                let read = stream.read(&mut part).unwrap();
                if read == 0 {
                    break;
                }
                asked.extend(&part[..read]);
            }
            if asked.starts_with(b"GET") || asked.is_empty() {
                continue;
            }
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(answer.as_bytes());
            if stays {
                let _ = stream.read(&mut [0]);
            }
        }
    });
    (url, count)
}

/// The end of the answer is what the server says, and a refusal is one without all its text.
#[test]
fn answers_with_a_wrong_end() {
    let project = Project::new();
    let settings = |url: &str| {
        let mut settings = steps(vec![]).settings();
        settings.models = vec![Model::new("m", url, "model-id", None).unwrap()];
        settings
    };
    let (url, _) = says(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
         data: {\"choices\": [{\"delta\": {\"content\": \"hello\"}}]}\n\ndata: [DONE]\n\n",
        true,
    );
    let mut agent = project.agent(settings(&url));
    let start = Instant::now();
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text { text, .. } if text == "hello"))
    );
    assert!(start.elapsed() < Duration::from_secs(5));

    let (url, count) = says(
        "HTTP/1.1 401 No\r\nContent-Length: 999\r\n\r\n{\"error\"",
        false,
    );
    let mut agent = project.agent(settings(&url));
    let (_, reason) = work(&mut agent, "yes");
    let is_it =
        matches!(&reason, StopReason::Error(why) if why.contains("does not accept the key"));
    assert!(is_it, "{reason:?}");
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// Several large results of one answer are together no larger than what fits.
#[test]
fn results_of_one_answer_fit() {
    let project = Project::new();
    let line = "    let value = \"text\";\tcall(x);\n";
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(project.cwd().join(name), line.repeat(1400)).unwrap();
    }
    fs::write(project.cwd().join("AGENTS.md"), "Be kind. ".repeat(2200)).unwrap();
    let all = || vec![read("a.txt"), read("b.txt"), read("c.txt")];
    let asked = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let bytes = request["messages"].to_string().len() + request["tools"].to_string().len();
        let mut say = if is_for_summary(request) {
            vec![Say::Text("SUMMARY")]
        } else if is_helper(&request.to_string()) {
            // First one that is old when the others come.
            match asked.fetch_add(1, Ordering::SeqCst) {
                0 => vec![read("a.txt")],
                1 => vec![read("b.txt"), read("c.txt")],
                _ => vec![Say::Text("done")],
            }
        } else {
            match messages(&request.to_string()).len() {
                2 => vec![helper("look")],
                4 => all(),
                _ => vec![Say::Text("I see them")],
            }
        };
        say.push(Say::Count(bytes / 3));
        say
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(32_000);
    let mut agent = project.agent(settings);
    let (_, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    let bodies = server.bodies();
    let results = |body: &str| -> Vec<String> {
        let all = messages(body).into_iter().filter(|m| m["role"] == "tool");
        all.map(|m| m["content"].as_str().unwrap().to_string())
            .collect()
    };
    for body in bodies.iter().rev().take(1) {
        let all = results(body);
        assert_eq!(all.len(), 4);
        for text in &all[1..3] {
            assert!(text.contains("let value") && text.contains("Go on with offset="));
        }
        assert!(all[3].contains("Call it again"), "{}", all[3]);
    }
    let helped = bodies.iter().rfind(|body| is_helper(body)).unwrap();
    let all = results(helped);
    // It has read the first one, which is in the summary now.
    assert!(
        helped.contains("SUMMARY") && all.len() == 2,
        "{}",
        all.len()
    );
    assert!(all.iter().all(|text| text.contains("let value")));
}

/// Those of the mode auto do not count for the limit of the others.
#[test]
fn the_steps_of_another_mode() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |_| {
        let n = next.fetch_add(1, Ordering::SeqCst);
        vec![shell(&format!("sleep 0.1; echo {n}"))]
    });
    let mut settings = server.settings();
    settings.max_steps = 5;
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    agent.prompt("go").unwrap();
    let start = Instant::now();
    while server.bodies().len() < 7 {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    set_mode(&mut agent, "ask");
    let events = agent.wait_for(|event| is_idle(event) || is_question(event));
    assert!(
        events.last().is_some_and(is_question),
        "{:?}",
        events.last()
    );
}

/// `keep_sessions`: an old one that is opened stays, and is what the user wanted.
#[test]
fn old_sessions_go() {
    let project = Project::new();
    let server = steps(vec![]);
    let dir = project.0.join("sessions");
    let settings = |keep: Option<u64>| {
        let mut settings = server.settings();
        settings.sessions = Some(dir.clone());
        settings.keep_sessions = keep.map(|days| Duration::from_secs(days * 24 * 60 * 60));
        settings
    };
    let mut ids = Vec::new();
    for _ in 0..3 {
        let mut agent = project.agent(settings(None));
        work(&mut agent, "yes");
        ids.push(agent.session.clone());
        agent.shutdown();
    }
    let file = |at: usize| dir.join(format!("{}.jsonl", ids[at].0));
    let age = |at: usize, days: u64| {
        let time = std::time::SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        let file = fs::File::options().append(true).open(file(at)).unwrap();
        file.set_modified(time).unwrap();
    };
    for (at, days) in [(0, 40), (1, 40), (2, 20)] {
        age(at, days);
    }
    // Nobody has said that they should go.
    drop(project.agent(settings(None)));
    assert!((0..3).all(|at| file(at).exists()));
    // The old one is the first that is opened.
    let (sender, events) = std::sync::mpsc::channel();
    let sink = Box::new(move |event| drop(sender.send(event)));
    let mut backend = HarnessBackend::start(settings(Some(30)), sink);
    let mut wait = |command: Command, ends: &dyn Fn(&AgentEvent) -> bool| {
        yach::backend::Backend::submit(&mut backend, command).unwrap();
        let mut seen = Vec::new();
        while !seen.last().is_some_and(ends) {
            seen.push(events.recv_timeout(Duration::from_secs(20)).unwrap());
        }
        seen
    };
    let (id, cwd) = (ids[0].clone(), project.cwd());
    let events = wait(
        Command::LoadSession { id, cwd },
        &|e| matches!(e, AgentEvent::Log(text) if text.contains("deleted 1 old")),
    );
    assert!(shown(&events).contains(&"User: go".into()));
    assert!(file(0).exists() && !file(1).exists() && file(2).exists());

    for (at, is_open) in [(0, true), (2, false)] {
        let id = ids[at].clone();
        let ends = |e: &AgentEvent| {
            matches!(e, AgentEvent::Deleted(id) if *id == ids[at])
                || matches!(e, AgentEvent::Failed { message, .. } if message.contains("is open"))
        };
        let events = wait(Command::DeleteSession { id }, &ends);
        let is_refused = matches!(events.last(), Some(AgentEvent::Failed { .. }));
        assert_eq!((is_refused, file(at).exists()), (is_open, is_open));
    }
}

/// Deleting in the list, with a question before it.
#[test]
fn deleting_in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let server = steps(vec![]);
    let t = Tmux::new((90, 20), &in_shell(&project, &server));
    t.wait_for("idle");
    for text in ["the first words", "the second words", "the third words"] {
        t.prompt(text);
        t.wait("the answer", |s| {
            s.contains(text) && s.contains("end") && s.contains("idle")
        });
        t.prompt("/new");
        t.wait("an empty session", |s| {
            !s.contains(text) && s.contains("idle")
        });
    }
    t.prompt("now");
    t.wait("the answer", |s| s.contains("end") && s.contains("idle"));
    let count = || {
        fs::read_dir(project.0.join("state/yach/sessions"))
            .unwrap()
            .count()
    };
    t.prompt("/sessions");
    let screen = t.wait_for("the first words");
    assert!(
        screen.contains("Sessions, ") && screen.contains(" KB"),
        "{screen}"
    );
    assert!(screen.contains("Ctrl-D deletes"), "{screen}");
    // Not the one that is open.
    t.keys(&["C-d"]);
    t.wait_for("this is the session that you are in");
    t.typed("second");
    t.wait("the search", |s| !s.contains("the third words"));
    t.keys(&["C-d"]);
    let screen = t.wait_for("Delete for good: the second words");
    assert!(screen.contains("> No"), "{screen}");
    // Enter alone does nothing, and what was typed to search stays.
    t.keys(&["Enter"]);
    let screen = t.wait_for("> the second words");
    assert!(screen.contains("search: second"), "{screen}");
    assert!(!screen.contains("the third words"), "{screen}");
    assert_eq!(count(), 4);
    t.keys(&["DC"]);
    t.wait_for("Delete for good: the second words");
    t.keys(&["Down", "Enter"]);
    t.wait_for("the session is deleted: the second words");
    // Nothing is left of the search, so all are there again.
    let screen = t.wait("the list without it", |s| {
        !s.contains("> the second") && s.contains("> the first")
    });
    assert!(screen.contains("the third words"), "{screen}");
    assert_eq!(count(), 3);
    t.keys(&["Enter"]);
    t.wait_for("❯ the first words");
    // No list of anything else has that.
    t.prompt("/status");
    let screen = t.wait_for("Enter choose");
    assert!(!screen.contains("Ctrl-D"), "{screen}");
}

/// What the user wants while a session loads is not forgotten when it cannot be loaded.
#[test]
fn a_new_session_while_another_one_loads() {
    skip_without_tmux!();
    let project = Project::new();
    let server = steps(vec![]);
    let t = Tmux::new((90, 20), &in_shell(&project, &server));
    t.wait_for("idle");
    t.prompt("first words");
    t.wait_for("end");
    t.wait_for("idle");
    t.prompt("/new");
    t.wait("an empty session", |screen| !screen.contains("first words"));
    let dir = project.0.join("state/yach/sessions");
    let file = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let file = fs::File::options().append(true).read(true).open(file);
    let file = file.unwrap();
    file.lock().unwrap();
    t.prompt("/sessions");
    t.wait_for("first words");
    t.keys(&["Enter"]);
    t.wait_for("starting");
    t.prompt("/new");
    // Why it cannot be loaded is gone with the first screen of the new session.
    t.wait_for("idle");
    t.prompt("second words");
    let screen = t.wait("the answer", |s| s.contains("end") && s.contains("idle"));
    assert!(screen.contains("second words"), "{screen}");
    let count = fs::read_dir(&dir).unwrap().count();
    assert_eq!((screen.contains("first words"), count), (false, 2));
}

/// A model that asks for all of these files until it sees results. How often it did, and how
/// often room was made.
fn reads_until_seen(project: &Project, names: Vec<String>, limit: usize) -> (usize, usize) {
    let rounds = std::sync::Arc::new(AtomicUsize::new(0));
    let asked = std::sync::Arc::clone(&rounds);
    let server = ModelServer::start(move |request| {
        let bytes = request["messages"].to_string().len() + request["tools"].to_string().len();
        let all = messages(&request.to_string());
        let mut say = if bytes / 3 > limit {
            return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
        } else if is_for_summary(request) {
            vec![Say::Text("SUMMARY")]
        } else if all.iter().any(|m| m["role"] == "tool") {
            vec![Say::Text("I see them")]
        } else if asked.fetch_add(1, Ordering::SeqCst) >= 5 {
            vec![Say::Text("never")]
        } else {
            names.iter().map(|name| read(name)).collect()
        };
        say.push(Say::Count(bytes / 3));
        say
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(limit as u64);
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    let (_, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    let bodies = server.bodies();
    let summaries = bodies.iter().map(|b| serde_json::from_str(b).unwrap());
    let summaries = summaries.filter(is_for_summary).count();
    (rounds.load(Ordering::SeqCst), summaries)
}

/// It is remembered at once, not with the next prompt.
#[test]
fn a_shell_turned_off_at_the_end() {
    let project = Project::new();
    let server = steps(vec![]);
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings
    };
    let mut agent = project.agent(settings());
    work(&mut agent, "yes");
    agent.prompt("/shell off").unwrap();
    agent.wait_for(is_idle);
    let id = agent.session.clone();
    agent.shutdown();
    let mut agent = project.agent(settings());
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    work(&mut agent, "yes");
    let last = server.bodies().pop().unwrap();
    assert!(!offered(&last).contains(&"shell".into()));
}

/// All results of an answer fit, however many there are.
#[test]
fn many_calls_in_one_answer() {
    let project = Project::new();
    let line = "    let value = \"text\";\tcall(x);\n";
    let sub = project.cwd().join("sub");
    fs::create_dir(&sub).unwrap();
    let name = |n: usize| format!("f{n}");
    for n in 0..32 {
        fs::write(project.cwd().join(name(n)), line.repeat(700)).unwrap();
    }
    let names = (0..32).map(name).collect();
    assert_eq!(reads_until_seen(&project, names, 32_000), (1, 0));
    // Instructions that come with the files count too.
    for n in 0..12 {
        let dir = sub.join(name(n));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("f"), line).unwrap();
        fs::write(dir.join("AGENTS.md"), "Be kind. ".repeat(4500)).unwrap();
    }
    let names = (0..12).map(|n| format!("sub/{}/f", name(n))).collect();
    assert_eq!(reads_until_seen(&project, names, 32_000), (1, 0));
}

/// A few levels of directories, each with long instructions.
#[test]
fn instructions_in_each_directory() {
    let project = Project::new();
    let mut dir = project.cwd().to_path_buf();
    for _ in 0..7 {
        dir.push("d");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("AGENTS.md"), "Be kind. ".repeat(3500)).unwrap();
    }
    fs::write(dir.join("f"), "text\n").unwrap();
    let name = format!("{}f", "d/".repeat(7));
    assert_eq!(reads_until_seen(&project, vec![name], 32_000), (1, 0));
}

/// What a short one does not need is for the others.
#[test]
fn long_and_short_instructions() {
    let project = Project::new();
    let dir = project.cwd().join("a/b");
    fs::create_dir_all(&dir).unwrap();
    fs::write(project.cwd().join("a/AGENTS.md"), "short").unwrap();
    let long = format!("{}LAST RULE", "Be kind. ".repeat(1000));
    fs::write(dir.join("AGENTS.md"), long).unwrap();
    fs::write(dir.join("f"), "text\n").unwrap();
    let server = steps(vec![vec![read("a/b/f")]]);
    let mut settings = server.settings();
    settings.models[0].context = Some(32_000);
    work(&mut project.agent(settings), "yes");
    assert!(server.bodies()[1].contains("LAST RULE"));
}

/// Five calls again and again, as from a model that waits for five jobs: it is told first.
#[test]
fn a_larger_circle() {
    let project = Project::new();
    let names = ["a", "b", "c", "d", "e"];
    for name in names {
        fs::write(project.cwd().join(name), "same\n").unwrap();
    }
    let server = steps((0..20).map(|_| names.map(read).into()).collect());
    let (_, reason) = work(&mut project.agent(server.settings()), "yes");
    assert!(matches!(reason, StopReason::Other(why) if why.contains("repeats")));
    let results = results(&server);
    let told = results
        .iter()
        .position(|text| text.contains("Do something else"));
    assert_eq!((told, results.len()), (Some(19), 25));
}

/// A server that was started again with a larger window.
#[test]
fn a_refusal_is_not_for_ever() {
    let project = Project::new();
    let first = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        if first.fetch_add(1, Ordering::SeqCst) == 0 {
            return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
        }
        let bytes = request["messages"].to_string().len() + request["tools"].to_string().len();
        vec![Say::Text("fine"), Say::Count(bytes / 3)]
    });
    let mut agent = project.agent(server.settings());
    work(&mut agent, "yes");
    for _ in 0..6 {
        agent.prompt(&"word ".repeat(2000)).unwrap();
        let events = agent.wait_for(is_idle);
        let has_answer =
            |e: &AgentEvent| matches!(e, AgentEvent::Text { text, .. } if text == "fine");
        assert!(events.iter().any(has_answer), "{events:?}");
    }
}

/// Nobody has said how much fits: after a refusal it is known.
#[test]
fn a_window_that_nobody_knows() {
    let project = Project::new();
    let line = "    let value = \"text\";\tcall(x);\n";
    for name in ["old", "a", "b"] {
        fs::write(project.cwd().join(name), line.repeat(1400)).unwrap();
    }
    let server = ModelServer::start(move |request| {
        let bytes = request["messages"].to_string().len() + request["tools"].to_string().len();
        if bytes / 3 > 32_000 {
            return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
        }
        let results: Vec<_> = messages(&request.to_string())
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].to_string())
            .collect();
        let has_all = results.iter().filter(|r| r.contains("let value")).count() >= 2;
        let mut say = if is_for_summary(request) {
            vec![Say::Text("SUMMARY")]
        } else if has_all {
            vec![Say::Text("I see both")]
        } else if results.is_empty() && !request.to_string().contains("SUMMARY") {
            vec![read("old")]
        } else {
            vec![read("a"), read("b")]
        };
        say.push(Say::Count(bytes / 3));
        say
    });
    let mut agent = project.agent(server.settings());
    set_mode(&mut agent, "auto");
    let (events, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
    let is_it =
        |e: &AgentEvent| matches!(e, AgentEvent::Text { text, .. } if text.contains("I see both"));
    assert!(events.iter().any(is_it));
    let refused = |body: &&String| body.len() / 3 > 34_000;
    let sizes: Vec<_> = server.bodies().iter().map(|b| b.len() / 3).collect();
    // Nobody knows by how much it was too long, so it may take a second one.
    let count = server.bodies().iter().filter(refused).count();
    assert!(count <= 2, "{sizes:?}");
}

/// The model is not told to skip what it could read.
#[test]
fn a_line_without_room() {
    let project = Project::new();
    let line = "    let value = \"text\";\tcall(x);\n";
    fs::write(project.cwd().join("b"), line.repeat(1250)).unwrap();
    fs::write(project.cwd().join("a"), line.repeat(900)).unwrap();
    let long = format!("{}IMPORTANT\nend\n", "word ".repeat(3000));
    fs::write(project.cwd().join("c"), long).unwrap();
    let server = steps(vec![
        vec![read("b"), read("a"), read("c")],
        vec![shell("true"), read("a"), read("c")],
        vec![read("c")],
    ]);
    let mut settings = server.settings();
    settings.models[0].context = Some(50_000);
    work(&mut project.agent(settings), "yes");
    let all = results(&server);
    let together = &all[2];
    let is_told = together.contains("again in an answer of its own");
    assert!(is_told, "{together}");
    assert!(all.last().unwrap().contains("IMPORTANT"));
}

/// The end of the connection is the end of the answer, also inside of a line.
#[test]
fn half_a_line_is_asked_again() {
    let (url, count) = says(
        "HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
         data: {\"choices\": [{\"delta\": {\"content\": \"a\"}}]}\n\ndata: {\"choi",
        false,
    );
    let project = Project::new();
    let mut settings = steps(vec![]).settings();
    settings.models = vec![Model::new("m", &url, "model-id", None).unwrap()];
    work(&mut project.agent(settings), "yes");
    assert!(count.load(Ordering::SeqCst) > 1);
}

/// A session that has only been looked at has a file, so `/restart` can go on with it. It is
/// not worth a place in the list.
#[test]
fn a_session_with_only_commands() {
    let project = Project::new();
    let server = steps(Vec::new());
    let start = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        project.agent(settings)
    };
    let mut agent = start();
    let id = agent.session.clone();
    fs::create_dir(project.0.join("other")).unwrap();
    // Nothing after the !.
    agent.submit(Command::Run {
        session: id.clone(),
        command: String::new(),
    });
    agent.wait_for(is_idle);
    let events = load(&mut agent, &id, project.cwd());
    assert!(!format!("{events:?}").contains("there is no session"));
    for text in ["/project add ../other", "/shell off"] {
        agent.prompt(text).unwrap();
        agent.wait_for(is_idle);
    }
    agent.shutdown();
    let mut agent = start();
    let events = load(&mut agent, &id, project.cwd());
    assert!(matches!(
        events.last(),
        Some(AgentEvent::SessionStarted { .. })
    ));
    let cwd = Some(project.cwd());
    agent.submit(Command::ListSessions { cwd });
    let events = agent.wait_for(|e| matches!(e, AgentEvent::Sessions(_)));
    assert!(matches!(events.last(), Some(AgentEvent::Sessions(list)) if list.is_empty()));
    // It is one as soon as something is said.
    agent.session = id;
    agent.prompt("/project").unwrap();
    let said = shown(&agent.wait_for(is_idle)).concat();
    assert!(said.contains("other"), "{said}");
    work(&mut agent, "");
    assert_eq!(server.bodies().len(), 1);
    assert!(!offered(&server.bodies()[0]).contains(&"shell".into()));
}

/// Notes before the first prompt are no conversation: nothing to make shorter, and the first
/// command still gives the title.
#[test]
fn notes_before_anything_was_said() {
    let project = Project::new();
    fs::create_dir(project.0.join("other")).unwrap();
    let long = "Be kind. ".repeat(6500);
    fs::write(project.0.join("other/AGENTS.md"), long).unwrap();
    let server = steps(Vec::new());
    let start = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings.models[0].context = Some(50_000);
        project.agent(settings)
    };
    let mut agent = start();
    let id = agent.session.clone();
    agent.prompt("/project add ../other").unwrap();
    agent.wait_for(is_idle);
    agent.prompt("/compact").unwrap();
    let said = shown(&agent.wait_for(is_idle)).concat();
    assert!(said.contains("Nothing was left out"), "{said}");
    assert!(server.bodies().is_empty());
    agent.submit(Command::Run {
        session: id.clone(),
        command: "echo hi".into(),
    });
    let has_title = |events: &[AgentEvent]| {
        events.iter().any(|event| {
            matches!(event, AgentEvent::Title { title: Some(title), .. } if title == "!echo hi")
        })
    };
    assert!(has_title(&agent.wait_for(is_idle)));
    agent.shutdown();
    assert!(has_title(&load(&mut start(), &id, project.cwd())));
}

/// A helper has ended, then the user stops the other one and leaves.
#[test]
fn an_answer_of_a_helper_is_kept() {
    let project = Project::new();
    let server = ModelServer::start(|request| {
        let all = request.to_string();
        let task = |task: &str| json!({"task": task, "background": true}).to_string();
        if all.contains("You help another agent") {
            return match all.contains("slow") {
                true => vec![Say::Hang],
                false => vec![Say::Text("THE ANSWER")],
            };
        }
        match request["messages"].as_array().unwrap().len() {
            2 => vec![
                Say::call("agent", &task("look")),
                Say::call("agent", &task("slow")),
            ],
            _ => vec![Say::Text("end")],
        }
    });
    let mut settings = server.settings();
    settings.models[0].parallel = 2;
    settings.mode = Mode::Auto;
    settings.sessions = Some(project.0.join("sessions"));
    let mut agent = project.agent(settings);
    let path = format!("sessions/{}.jsonl", agent.session.0);
    agent.prompt("go").unwrap();
    agent.wait_for(|event| {
        matches!(event, AgentEvent::Tool { patch, .. }
            if patch.status == Some(ToolStatus::Completed))
    });
    // It was shown a moment before the turn took it in.
    std::thread::sleep(Duration::from_millis(200));
    agent.cancel();
    agent.wait_for(is_idle);
    agent.shutdown();
    let file = fs::read_to_string(project.0.join(path)).unwrap();
    assert!(file.contains("THE ANSWER"), "{file}");
}

/// Each model gets thoughts only if it takes them, and the same after a session is loaded.
#[test]
fn thoughts_of_two_models() {
    let project = Project::new();
    let server = ModelServer::start(|_| {
        let events = [
            json!({"choices": [{"delta": {"reasoning_content": "HMM"}}]}),
            json!({"choices": [{"delta": {"content": "end"}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        ];
        let events = events.map(|event| format!("data: {event}\n\n")).concat();
        vec![Say::Raw(format!("{events}data: [DONE]\n\n").into_bytes())]
    });
    let start = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        let mut plain = settings.models[0].clone();
        plain.name = "plain".into();
        plain.thoughts = false;
        settings.models.push(plain);
        project.agent(settings)
    };
    let choose = |agent: &mut Agent, value: &str| {
        agent.submit(Command::SetOption {
            session: agent.session.clone(),
            option: "model".into(),
            value: value.into(),
        });
    };
    let mut agent = start();
    let id = agent.session.clone();
    let first = server.settings().models[0].name.clone();
    work(&mut agent, "");
    choose(&mut agent, "plain");
    work(&mut agent, "");
    choose(&mut agent, &first);
    work(&mut agent, "");
    choose(&mut agent, "plain");
    work(&mut agent, "");
    agent.shutdown();
    let mut agent = start();
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    work(&mut agent, "");
    choose(&mut agent, &first);
    work(&mut agent, "");
    let bodies = server.bodies();
    let thoughts = |at: usize| bodies[at].matches("HMM").count();
    // Of the four answers the two of the first model have some, and only that one gets them.
    assert_eq!([1, 2, 3, 4].map(thoughts), [0, 1, 0, 0]);
    assert_eq!(thoughts(5), 2);
    let messages = |at: usize| {
        let body: Value = serde_json::from_str(&bodies[at]).unwrap();
        body["messages"].as_array().unwrap().clone()
    };
    assert!(messages(4).starts_with(&messages(3)));
    assert!(messages(5).starts_with(&messages(2)));
}

/// A server of Google in a form like theirs: a call without its signature is refused.
#[test]
fn signatures_go_back() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "word").unwrap();
    let requests = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let calls = request["messages"].as_array().unwrap().iter();
        let firsts = calls.filter_map(|m| m["tool_calls"].as_array()?.first());
        for call in firsts {
            if call["extra_content"]["google"]["thought_signature"] != "S1" {
                let why = r#"{"error": {"code": 400, "message": "missing a thought_signature"}}"#;
                return vec![Say::Status(400, why)];
            }
        }
        if requests.fetch_add(1, Ordering::Relaxed) > 0 {
            return vec![Say::Text("end")];
        }
        let call = |index: u64, id: &str| {
            let function = json!({"name": "read", "arguments": r#"{"path": "a.txt"}"#});
            json!({"index": index, "id": id, "type": "function", "function": function})
        };
        let mut first = call(0, "a");
        first["extra_content"] = json!({"google": {"thought_signature": "S1"}});
        let event = json!({"choices": [{"delta": {"tool_calls": [first, call(1, "b")]},
                           "finish_reason": "tool_calls"}]});
        vec![Say::Raw(
            format!("data: {event}\n\ndata: [DONE]\n\n").into_bytes(),
        )]
    });
    goes_on_after_a_restart(&project, &server.settings(), &server);
    let last = messages(server.bodies().last().unwrap());
    let answer = last.iter().find(|m| m.get("tool_calls").is_some()).unwrap();
    assert!(answer["tool_calls"][1].get("extra_content").is_none());
}

/// A turn with a call, and one more after the session was loaded again.
fn goes_on_after_a_restart(project: &Project, settings: &Settings, server: &ModelServer) {
    let settings = || {
        let mut new = server.settings();
        new.models.clone_from(&settings.models);
        new.sessions = Some(project.0.join("sessions"));
        new
    };
    let mut agent = project.agent(settings());
    for _ in 0..2 {
        assert_eq!(work(&mut agent, "allow").1, StopReason::Done);
    }
    let id = agent.session.clone();
    drop(agent);
    let mut agent = project.agent(settings());
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    assert_eq!(work(&mut agent, "allow").1, StopReason::Done);
    assert_eq!(server.bodies().len(), 4);
}

/// The Responses API of OpenAI: its items come back as they were, with the results after them.
#[test]
fn the_other_api_of_openai() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "word").unwrap();
    let thought = json!({"type": "reasoning", "id": "r1", "summary": [], "encrypted_content": "E"});
    let call = json!({"type": "function_call", "id": "f1", "call_id": "c1", "name": "read",
                      "arguments": "{ \"path\": \"a.txt\" }", "status": "completed"});
    let own = [thought, call];
    let items = own.clone();
    let server = ModelServer::start(move |request| {
        let input = request["input"].as_array().unwrap();
        let is_new = !input.iter().any(|item| item["type"] == "function_call");
        let output = match is_new {
            true => items.to_vec(),
            false => vec![json!({"type": "message", "role": "assistant", "id": "m1",
                                 "content": [{"type": "output_text", "text": "end"}]})],
        };
        let mut events = String::new();
        for item in &output {
            let event = json!({"type": "response.output_item.done", "item": item});
            events.push_str(&format!(
                "event: response.output_item.done\ndata: {event}\n\n"
            ));
        }
        let event = json!({"type": "response.completed", "response": {"object": "response",
            "error": null, "output": output, "usage": {"input_tokens": 90, "output_tokens": 9}}});
        events.push_str(&format!("event: response.completed\ndata: {event}\n\n"));
        vec![Say::Raw(events.into_bytes())]
    });
    let mut settings = server.settings();
    settings.models[0].api = yach::backend::harness::model::Api::Responses;
    goes_on_after_a_restart(&project, &settings, &server);
    assert!(
        server
            .heads()
            .iter()
            .all(|head| head.starts_with("POST /v1/responses "))
    );
    let bodies: Vec<Value> = server
        .bodies()
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    let input = |at: usize| bodies[at]["input"].as_array().unwrap().clone();
    let second = input(1);
    assert_eq!(second[1..3], own);
    assert_eq!(second[3]["call_id"], "c1");
    assert!(
        second[3]["output"].as_str().unwrap().contains("word"),
        "{second:?}"
    );
    // H11, also after the restart: only something new at the end.
    for at in 1..4 {
        let (before, now) = (input(at - 1), input(at));
        assert_eq!(now[..before.len()], before);
        assert_eq!(bodies[at]["instructions"], bodies[0]["instructions"]);
        assert_eq!(bodies[at]["tools"], bodies[0]["tools"]);
    }
}

/// Not every model has encrypted thoughts. The first refusal is enough to know.
#[test]
fn a_model_without_encrypted_thoughts() {
    let project = Project::new();
    let server = ModelServer::start(|request| {
        if request["include"][0] == "reasoning.encrypted_content" {
            let why =
                r#"{"error": {"message": "Encrypted content is not supported with this model."}}"#;
            return vec![Say::Status(400, why)];
        }
        let event = json!({"type": "response.completed", "response": {"object": "response",
            "error": null, "output": [{"type": "message", "role": "assistant", "id": "m1",
            "content": [{"type": "output_text", "text": "end"}]}]}});
        vec![Say::Raw(format!("data: {event}\n\n").into_bytes())]
    });
    let mut settings = server.settings();
    settings.models[0].api = yach::backend::harness::model::Api::Responses;
    let mut agent = project.agent(settings);
    for expected in [2, 3] {
        assert_eq!(work(&mut agent, "allow").1, StopReason::Done);
        assert_eq!(server.bodies().len(), expected);
    }
}

/// The same for a helper that has more than one model.
#[test]
fn a_helper_without_encrypted_thoughts() {
    let project = Project::new();
    let plain = ModelServer::start(|request| {
        if request.to_string().contains("encrypted_content") {
            let why =
                r#"{"error": {"message": "Encrypted content is not supported with this model."}}"#;
            return vec![Say::Status(400, why)];
        }
        vec![Say::Text("found")]
    });
    let other = ModelServer::start(|_| vec![Say::Text("no")]);
    let main = steps(vec![vec![helper("x")], vec![helper("y")]]);
    let mut settings = with_pool(&main, [&plain, &other], Pick::Order);
    settings.models[1].api = yach::backend::harness::model::Api::Responses;
    work(&mut project.agent(settings), "yes");
    assert_eq!(results(&main), ["found"; 2]);
    assert_eq!((plain.bodies().len(), other.bodies().len()), (3, 0));
}

/// A model of this server with a name of its own.
fn named(server: &ModelServer, name: &str) -> Model {
    let mut model = server.settings().models.remove(0);
    (model.name, model.server, model.id) = (name.into(), name.into(), format!("id-{name}"));
    model.parallel = 1;
    model
}

/// Two servers for the helper that gets the tasks that name nobody.
/// A server without an answer costs a helper none of its steps.
#[test]
fn another_model_at_the_last_step() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "word").unwrap();
    let requests = AtomicUsize::new(0);
    let a = ModelServer::start(move |_| match requests.fetch_add(1, Ordering::Relaxed) {
        0 => vec![read("a.txt")],
        _ => vec![Say::Status(503, "busy")],
    });
    let b = ModelServer::start(|_| vec![Say::Text("found")]);
    let main = steps(vec![vec![helper("x")]]);
    let mut settings = with_pool(&main, [&a, &b], Pick::Order);
    settings.helper_steps = 2;
    let mut agent = project.agent(settings);
    work(&mut agent, "yes");
    assert_eq!(results(&main), ["found"]);
    let bodies = b.bodies();
    assert_eq!(bodies.len(), 1);
    // It is told once that this is the last step.
    assert_eq!(
        bodies[0].matches("your last step").count(),
        1,
        "{}",
        bodies[0]
    );
}

fn with_pool(main: &ModelServer, pool: [&ModelServer; 2], pick: Pick) -> Settings {
    let mut settings = main.settings();
    let mut helper = HelperEntry::new("scout", "a", "for searches");
    helper.models = vec!["a".into(), "b".into()];
    (helper.pick, helper.is_default) = (pick, true);
    helper.effort = Some("deep".into());
    settings.helpers.push(helper);
    for (server, name) in pool.into_iter().zip(["a", "b"]) {
        let mut model = named(server, name);
        let fields = json!({"think": name}).as_object().unwrap().clone();
        model.efforts = vec![("deep".into(), fields)];
        settings.models.push(model);
    }
    settings
}

#[test]
fn helpers_with_more_than_one_model() {
    let project = Project::new();
    // How many tasks each server gets of three answers with one task, and one with two.
    for (pick, expected) in [
        (Pick::Free, [3, 2]),
        (Pick::Turns, [3, 2]),
        (Pick::Order, [4, 1]),
    ] {
        let meeting = Arc::new(Meeting::default());
        let answers = || {
            let meeting = Arc::clone(&meeting);
            ModelServer::start(move |request| {
                let is_both = request.to_string().contains("both");
                vec![Say::Text(match is_both && !meeting.meet(2) {
                    true => "alone",
                    false => "found",
                })]
            })
        };
        let (a, b) = (answers(), answers());
        let both = vec![helper("both 1"), helper("both 2")];
        let one = |task: &str| vec![helper(task)];
        let main = steps(vec![one("x"), one("y"), one("z"), both]);
        let mut agent = project.agent(with_pool(&main, [&a, &b], pick));
        let (events, _) = work(&mut agent, "yes");
        assert_eq!(results(&main), ["found"; 5], "{pick:?}");
        assert_eq!([a.bodies().len(), b.bodies().len()], expected, "{pick:?}");
        assert!(a.bodies()[0].contains("\"think\":\"a\""));
        assert!(b.bodies()[0].contains("\"think\":\"b\""));
        let events = format!("{events:?}");
        assert!(events.contains("Helper scout (a): x"), "{events}");
        assert!(main.bodies()[0].contains("Without it scout"));
    }
}

/// Another model takes over in the middle of the work, and the next task does not go to a
/// server that had no answer.
#[test]
fn a_helper_whose_server_goes_away() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "word").unwrap();
    let requests = AtomicUsize::new(0);
    let a = ModelServer::start(move |_| match requests.fetch_add(1, Ordering::Relaxed) {
        0 => vec![read("a.txt")],
        _ => vec![Say::Status(503, "busy")],
    });
    let b = ModelServer::start(|_| vec![Say::Text("found")]);
    let main = steps(vec![vec![helper("x")], vec![helper("y")]]);
    let mut agent = project.agent(with_pool(&main, [&a, &b], Pick::Order));
    let (events, _) = work(&mut agent, "yes");
    assert_eq!(results(&main), ["found"; 2]);
    assert_eq!([a.bodies().len(), b.bodies().len()], [2, 2]);
    check_history(&b.bodies()[0]);
    assert!(
        b.bodies()[0].contains("word"),
        "what it has read is still there"
    );
    let events = format!("{events:?}");
    assert!(events.contains("Another model goes on") && events.contains("Helper scout (b): x"));

    // Nobody is there.
    let gone = || ModelServer::start(|_| vec![Say::Status(401, "no")]);
    let (a, b) = (gone(), gone());
    let main = steps(vec![vec![helper("x")]]);
    let mut agent = project.agent(with_pool(&main, [&a, &b], Pick::Free));
    work(&mut agent, "yes");
    let told = &results(&main)[0];
    assert!(
        told.contains("has no answer") && told.contains("401"),
        "{told}"
    );
    assert_eq!([a.bodies().len(), b.bodies().len()], [1, 1]);
}

/// A mode can have its model. The others go on with the one that was there before.
#[test]
fn modes_with_models() {
    let project = Project::new();
    let server = steps(Vec::new());
    let settings = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings.models[0].id = "id-main".into();
        settings
            .models
            .extend([named(&server, "strong"), named(&server, "other")]);
        let own = ModeModel {
            model: Some("strong".into()),
            ..ModeModel::default()
        };
        settings.modes.push((Mode::Plan, own));
        settings.mode = Mode::Plan;
        settings
    };
    let used = || {
        let body: Value = serde_json::from_str(server.bodies().last().unwrap()).unwrap();
        body["model"].as_str().unwrap().to_string()
    };
    let mut agent = project.agent(settings());
    for (mode, model, expected) in [
        ("plan", None, "id-strong"),
        ("edit", None, "id-main"),
        ("ask", Some("other"), "id-other"),
        ("plan", None, "id-strong"),
        ("plan", Some("main"), "id-main"),
        ("plan", None, "id-main"),
        ("auto", None, "id-other"),
        ("plan", None, "id-strong"),
    ] {
        set_mode(&mut agent, mode);
        if let Some(model) = model {
            let name = match model {
                "main" => server.settings().models[0].name.clone(),
                other => other.into(),
            };
            choose(&mut agent, "model", &name);
        }
        work(&mut agent, "yes");
        assert_eq!(used(), expected, "{mode} {model:?}");
    }
    // The next yach starts in another mode: not with the model for plans.
    let id = agent.session.clone();
    drop(agent);
    let mut settings = settings();
    settings.mode = Mode::Edit;
    let mut agent = project.agent(settings);
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    work(&mut agent, "yes");
    assert_eq!(used(), "id-main");
}

/// Planned with one model, built with another one.
fn with_builder(server: &ModelServer, project: &Project) -> Settings {
    let mut settings = server.settings();
    settings.sessions = Some(project.0.join("sessions"));
    settings.models[0].id = "id-main".into();
    settings.models.push(named(server, "strong"));
    let own = ModeModel {
        model: Some("strong".into()),
        then: Some(Mode::Edit),
        ..ModeModel::default()
    };
    settings.modes.push((Mode::Plan, own));
    settings.mode = Mode::Plan;
    settings
}

fn hand_over(plan: &str) -> Say {
    Say::call("hand_over", &json!({"plan": plan}).to_string())
}

fn models_asked(server: &ModelServer) -> Vec<String> {
    let model = |body: &String| {
        let body: Value = serde_json::from_str(body).unwrap();
        body["model"].as_str().unwrap().to_string()
    };
    server.bodies().iter().map(model).collect()
}

fn mode_now(events: &[AgentEvent]) -> Option<String> {
    let options = events.iter().rev().find_map(|event| match event {
        AgentEvent::Options { options, .. } => Some(options),
        _ => None,
    })?;
    let mode = options.iter().find(|option| option.id == "mode")?;
    Some(mode.current.clone())
}

/// Who agrees and then stops the turn has stopped the building too.
#[test]
fn a_plan_that_was_stopped() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "word").unwrap();
    let server = steps(vec![
        vec![hand_over("# The plan"), shell("echo x")],
        vec![read("a.txt")],
    ]);
    let mut agent = project.agent(with_builder(&server, &project));
    agent.prompt("go").unwrap();
    let events = agent.wait_for(is_question);
    let Some(AgentEvent::Permission { request, .. }) = events.last() else {
        unreachable!()
    };
    let (request, answer) = (*request, PermissionAnswer::Option("all".into()));
    agent.submit(Command::AnswerPermission { request, answer });
    agent.wait_for(is_question);
    let session = agent.session.clone();
    agent.submit(Command::Cancel { session });
    agent.wait_for(is_idle);

    let (events, reason) = work(&mut agent, "no");
    assert_eq!(reason, StopReason::Done);
    assert_eq!(mode_now(&events), None, "the mode is still plan");
    let last = server.bodies().pop().unwrap();
    assert!(last.contains("word") && !last.contains("Build all of it now"));
}

#[test]
fn a_plan_is_handed_over() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "word").unwrap();
    let new = || write("new.txt", "built\n");
    let server = steps(vec![
        vec![read("a.txt")],
        vec![hand_over("# First")],
        vec![hand_over("# Second")],
        // Nothing of this answer is done in the new mode.
        vec![hand_over("# Third"), write("early.txt", "x\n")],
        vec![new()],
    ]);
    let mut agent = project.agent(with_builder(&server, &project));
    agent.prompt("go").unwrap();
    let mut events = Vec::new();
    for answer in [
        PermissionAnswer::Option("no".into()),
        PermissionAnswer::Text("smaller".into()),
        PermissionAnswer::Option("all".into()),
    ] {
        events = agent.wait_for(is_question);
        let Some(AgentEvent::Permission { request, ask, .. }) = events.last() else {
            unreachable!()
        };
        let asked = ask.question.as_deref().unwrap();
        assert!(asked.ends_with(", in the mode edit?"), "{asked}");
        assert_eq!(ask.options.len(), 3);
        assert_eq!(*models_asked(&server).last().unwrap(), "id-strong");
        let request = *request;
        agent.submit(Command::AnswerPermission { request, answer });
    }
    assert!(
        format!("{events:?}").contains("# Third"),
        "the user can read it"
    );
    let events = agent.wait_for(is_idle);
    assert_eq!(count(&events, is_question), 0, "the mode is edit");
    assert_eq!(mode_now(&events).as_deref(), Some("edit"));
    assert!(project.cwd().join("new.txt").exists());
    assert!(!project.cwd().join("early.txt").exists());
    let strong = ["id-strong"; 4].iter();
    let expected: Vec<_> = strong.chain(&["id-main"; 2]).copied().collect();
    assert_eq!(models_asked(&server), expected);
    let told = results(&server);
    assert!(told[1].starts_with("Not yet"));
    assert!(told[2].ends_with("The user says: smaller"));
    let last = server.bodies().pop().unwrap();
    assert!(last.contains("word") && last.contains("Build all of it now"));
    check_history(&last);

    // The next plan starts with the strong one again.
    set_mode(&mut agent, "plan");
    work(&mut agent, "no");
    assert_eq!(*models_asked(&server).last().unwrap(), "id-strong");
}

#[test]
fn only_the_plan_is_handed_over() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "needle").unwrap();
    let server = steps(vec![vec![read("a.txt")], vec![hand_over("# The plan")]]);
    let mut agent = project.agent(with_builder(&server, &project));
    let (events, _) = work(&mut agent, "plan");
    assert_eq!(mode_now(&events).as_deref(), Some("edit"));
    let last = messages(server.bodies().last().unwrap());
    assert_eq!(last.len(), 2, "{last:?}");
    let text = last[1]["content"].to_string();
    for part in ["# The plan", "go", "Build all of it now", "you start here"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("needle") && !text.contains("change nothing"));

    // The next yach goes on in the same way.
    let id = agent.session.clone();
    drop(agent);
    let mut settings = with_builder(&server, &project);
    settings.mode = Mode::Edit;
    settings.models[0].context = Some(20_000);
    let mut agent = project.agent(settings);
    let events = load(&mut agent, &id, project.cwd());
    let shown = shown(&events);
    assert!(shown.contains(&"Agent: # The plan".into()), "{shown:?}");
    assert!(format!("{events:?}").contains("Goes on with only the plan and the prompts"));
    agent.session = id;
    work(&mut agent, "yes");
    let now = messages(server.bodies().last().unwrap());
    assert_eq!(now[..2], last[..]);
    // The plan is still there when room is made. But it is no order any more.
    let now = after_a_summary(&mut agent, &server);
    assert!(now.contains("# The plan") && now.contains("it may be done"));
    assert!(!now.contains("Build all of it now"), "{now}");
}

/// The server has read a call as the model wrote it, so that is how it goes back.
#[test]
fn calls_go_back_as_they_were() {
    let project = Project::new();
    let good = r#"{"path": "a", "content": "one <two>"}"#;
    let broken = r#"{"path": "a", "limit": "20", }"#;
    let server = steps(vec![
        vec![Say::call("write", good)],
        vec![Say::call("read", broken)],
    ]);
    let mut agent = project.agent(server.settings());
    work(&mut agent, "yes");
    let all = messages(server.bodies().last().unwrap());
    let arguments = |at: usize| {
        let text = &all[at]["tool_calls"][0]["function"]["arguments"];
        text.as_str().unwrap().to_string()
    };
    assert_eq!(arguments(2), good);
    // What was repaired is in the new form.
    assert_eq!(arguments(4), r#"{"limit":20,"path":"a"}"#);
}

/// A large context that is full: the request for a summary begins as the one before it.
#[test]
fn a_summary_of_a_large_context() {
    let project = Project::new();
    fs::write(project.cwd().join("a"), "line\n".repeat(400)).unwrap();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        if is_for_summary(request) {
            return vec![Say::Text("SUMMARY"), Say::Count(1000)];
        }
        match next.fetch_add(1, Ordering::SeqCst) {
            step @ 0..6 => vec![read("a"), Say::Count(100_000 + step * 29_200)],
            _ => vec![Say::Text("end")],
        }
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(262_144);
    let (events, reason) = work(&mut project.agent(settings), "yes");
    assert_eq!(reason, StopReason::Done);
    assert_eq!(made_room(&events).len(), 1);
    let bodies = server.bodies();
    let at = bodies
        .iter()
        .position(|b| b.contains("Write a summary now"));
    let at = at.unwrap();
    let asked = messages(&bodies[at]);
    let before = messages(&bodies[at - 1]);
    let same = asked.iter().zip(&before).take_while(|(a, b)| a == b);
    // The last result is new, the one before it may be shorter.
    assert!(before.len() > 8 && same.count() + 2 >= before.len());
    assert!(
        messages(bodies.last().unwrap())[1]
            .to_string()
            .contains("SUMMARY")
    );
}

/// A helper on a server that takes less than it was told.
#[test]
fn a_helper_with_too_much() {
    let project = Project::new();
    fs::write(project.cwd().join("a"), "some words\n".repeat(900)).unwrap();
    for told in [None, Some(100_000)] {
        let next = Arc::new(AtomicUsize::new(0));
        let step = Arc::clone(&next);
        let server = ModelServer::start(move |request| {
            let text = request.to_string();
            let tokens = text.len() / 3;
            if tokens > 16_000 {
                return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
            }
            let mut say = match (is_for_summary(request), is_helper(&text)) {
                (true, _) => vec![Say::Text("SUMMARY OF IT")],
                (_, true) => match step.fetch_add(1, Ordering::SeqCst) {
                    // With words, so that not only results are in the way.
                    step @ 0..12 => {
                        let part = json!({"path": "a", "offset": step + 1}).to_string();
                        vec![
                            Say::Text("I look on, and think. "),
                            Say::call("read", &part),
                        ]
                    }
                    _ => vec![Say::Text("found it")],
                },
                _ if text.contains("found it") => vec![Say::Text("end")],
                _ => vec![helper("look for it")],
            };
            say.push(Say::Count(tokens));
            say
        });
        let mut settings = server.settings();
        settings.models[0].context = told;
        let (_, reason) = work(&mut project.agent(settings), "yes");
        assert_eq!(reason, StopReason::Done);
        assert!(next.load(Ordering::SeqCst) > 12, "{told:?}");
        let bodies = server.bodies();
        assert!(bodies.last().unwrap().contains("found it"), "{told:?}");
        // The task is still there, word for word.
        let helped = bodies.iter().filter(|body| is_helper(body));
        for body in helped {
            check_history(body);
            assert!(messages(body)[1].to_string().contains("look for it"));
        }
        let refused = bodies.iter().filter(|body| body.len() / 3 > 16_000);
        assert!(refused.count() < 6);
        // One helper has done it, and no second one after an error.
        let others = bodies.iter().filter(|body| !is_helper(body));
        let others: Vec<_> = others
            .map(|b| messages(b).last().unwrap().to_string())
            .collect();
        assert_eq!(others.len(), 2, "{told:?} {others:?}");
    }
}

/// The start of the conversation after so much that `/compact` has something to do.
fn after_a_summary(agent: &mut Agent, server: &ModelServer) -> String {
    let long = "word ".repeat(3000);
    for prompt in [&long, &long, "/compact", "last"] {
        agent.prompt(prompt).unwrap();
        agent.wait_for(is_idle);
    }
    let start = messages(server.bodies().last().unwrap())[1].to_string();
    assert!(start.contains("took the place of its older"), "{start}");
    start
}

/// The user agrees and then stops the turn: nothing is built later, also not by the next yach.
#[test]
fn a_stopped_plan_in_the_next_yach() {
    let project = Project::new();
    let server = steps(vec![vec![hand_over("# The plan"), shell("echo x")]]);
    let mut agent = project.agent(with_builder(&server, &project));
    agent.prompt("go").unwrap();
    let events = agent.wait_for(is_question);
    let Some(AgentEvent::Permission { request, .. }) = events.last() else {
        unreachable!()
    };
    let (request, answer) = (*request, PermissionAnswer::Option("all".into()));
    agent.submit(Command::AnswerPermission { request, answer });
    agent.wait_for(is_question);
    let id = agent.session.clone();
    let session = id.clone();
    agent.submit(Command::Cancel { session });
    agent.wait_for(is_idle);
    drop(agent);
    let mut settings = with_builder(&server, &project);
    settings.models[1].context = Some(20_000);
    let mut agent = project.agent(settings);
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    let now = after_a_summary(&mut agent, &server);
    assert!(!now.contains("the user has agreed"), "{now}");
}

/// The configuration has said yes. A small model gets the plan alone.
#[test]
fn a_plan_is_built_without_a_question() {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "word ".repeat(1500)).unwrap();
    for is_small in [false, true] {
        let server = steps(vec![
            vec![read("a.txt")],
            vec![Say::Text("Here is the plan.")],
            vec![hand_over("# The plan")],
        ]);
        let mut settings = with_builder(&server, &project);
        settings.hands_over = true;
        if is_small {
            settings.models[0].context = Some(4000);
        }
        let (events, reason) = work(&mut project.agent(settings), "yes");
        assert_eq!((count(&events, is_question), reason), (0, StopReason::Done));
        let bodies = server.bodies();
        let reminded = "give it to the tool hand_over now";
        assert!(!bodies[1].contains(reminded) && bodies[2].contains(reminded));
        assert_eq!(bodies.len(), 4);
        assert_eq!(bodies[3].contains("word word"), !is_small);
        assert_eq!(models_asked(&server)[3], "id-main");
    }

    // Who does not use the tool is reminded once. In other modes it does nothing.
    let server = steps(vec![vec![read("a.txt")]]);
    let mut settings = with_builder(&server, &project);
    settings.hands_over = true;
    work(&mut project.agent(settings), "yes");
    assert_eq!(server.bodies().len(), 3);
    let server = steps(vec![vec![hand_over("x")]]);
    let mut settings = with_builder(&server, &project);
    settings.mode = Mode::Auto;
    work(&mut project.agent(settings), "yes");
    assert!(results(&server)[0].contains("only for the plan mode"));

    // Without a builder there is no such tool.
    let server = steps(Vec::new());
    work(&mut project.agent(server.settings()), "yes");
    assert!(!offered(&server.bodies()[0]).contains(&"hand_over".into()));
}

/// A summary request answered with a few words and a call.
#[test]
fn a_few_words_and_a_call_are_no_summary() {
    let project = Project::new();
    let server = ModelServer::start(|request| {
        if is_for_summary(request) {
            return match request.get("tool_choice") {
                None => vec![Say::Text("Let me look at the file."), read("a")],
                Some(_) => vec![Say::Text("THE REAL SUMMARY")],
            };
        }
        vec![Say::Text("end")]
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(20_000);
    let mut agent = project.agent(settings);
    let long = "word ".repeat(4000);
    for prompt in [&long, &long, "/compact", "last"] {
        agent.prompt(prompt).unwrap();
        agent.wait_for(is_idle);
    }
    let body = server.bodies().pop().unwrap();
    assert!(body.contains("THE REAL SUMMARY"));
}

/// A name that no server takes back.
#[test]
fn a_strange_name() {
    let project = Project::new();
    let server = steps(vec![vec![Say::call("look at this!", "{}")]]);
    let mut agent = project.agent(server.settings());
    work(&mut agent, "yes");
    let body = server.bodies().pop().unwrap();
    assert!(!body.contains("\"name\":\"look at this!\"") && body.contains("look_at_this_"));
}

/// Also when there was no room for the note that says so.
#[test]
fn the_side_knows_what_it_is() {
    let project = Project::new();
    let long: &'static str = Box::leak("some words ".repeat(700).into_boxed_str());
    let server = ModelServer::start(move |request| match is_for_summary(request) {
        true => vec![Say::Text("SUMMARY")],
        false => vec![Say::Text(long)],
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(16_000);
    let mut agent = project.agent(settings);
    agent.prompt("BUILD THE THING").unwrap();
    agent.wait_for(is_idle);
    let side = SessionId("beside".into());
    let session = agent.session.clone();
    agent.submit(Command::OpenSide {
        session,
        side: side.clone(),
    });
    for n in 0..6 {
        agent.submit(Command::Prompt {
            session: side.clone(),
            text: format!("WHAT COLOR {n}?"),
        });
        agent.wait_for(is_idle);
    }
    let body = server.bodies().pop().unwrap();
    assert!(body.contains(ON_THE_SIDE));
}

/// The server goes away for a moment after an image came.
#[test]
fn an_image_and_a_server_that_is_away() {
    let project = Project::new();
    fs::write(
        project.cwd().join("a.png"),
        b"\x89PNG\r\n\x1a\nnot really\0",
    )
    .unwrap();
    let away = Arc::new(AtomicUsize::new(1));
    let is_away = Arc::clone(&away);
    let server = ModelServer::start(move |request| {
        let text = request.to_string();
        match text.contains("\"tool\"") {
            true if is_away.load(Ordering::SeqCst) == 1 => vec![Say::Status(503, "loading model")],
            true => vec![Say::Text("end")],
            _ => vec![read("a.png")],
        }
    });
    let mut settings = server.settings();
    settings.models[0].images = true;
    settings.patience = Duration::from_millis(300);
    let mut agent = project.agent(settings);
    let (events, reason) = work(&mut agent, "yes");
    assert!(matches!(reason, StopReason::Error(_)), "{reason:?}");
    let is_blamed = |event: &AgentEvent| matches!(event, AgentEvent::Warning(text) if text.contains("the image"));
    assert_eq!(count(&events, is_blamed), 0);
    away.store(0, Ordering::SeqCst);
    agent.prompt("go on, the server is there again").unwrap();
    agent.wait_for(is_idle);
    let body = server.bodies().pop().unwrap();
    println!("{}", messages(&body).last().unwrap());
    assert!(body.contains("image_url"));
}

/// A prompt that is larger than the window, after a short conversation. Nothing else goes for it,
/// its end is seen, and the user is told.
#[test]
fn a_prompt_that_is_too_long() {
    for told in [Some(20_000), None] {
        let project = Project::new();
        let server = ModelServer::start(|request| {
            if request.to_string().len() / 3 > 20_000 {
                return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
            }
            if is_for_summary(request) {
                return vec![Say::Text("SUMMARY")];
            }
            vec![Say::Text("the answer is noted")]
        });
        let mut settings = server.settings();
        settings.models[0].context = told;
        let mut agent = project.agent(settings);
        agent.prompt("the code word is ZEBRA, never push").unwrap();
        agent.wait_for(is_idle);
        let huge = format!("{}\nWHAT IS WRONG IN THIS LOG?", "log line\n".repeat(9000));
        agent.prompt(&huge).unwrap();
        let events = agent.wait_for(is_idle);
        let is_told = |event: &AgentEvent| matches!(event, AgentEvent::Warning(text) if text.contains("too long for this model"));
        assert_eq!(count(&events, is_told), 1, "{events:?}");
        let bodies = server.bodies();
        for body in &bodies[bodies.len() - 2..] {
            assert!(body.contains("ZEBRA") && body.contains("WHAT IS WRONG IN THIS LOG?"));
        }
        assert!(!is_told(&events[0]) && bodies.last().unwrap().contains("SUMMARY"));
    }
}

/// The answer of one of six helpers.
fn long_report(number: usize) -> Say {
    let text = format!("REPORT {number}: {}", "some words ".repeat(1200));
    Say::Text(Box::leak(text.into_boxed_str()))
}

/// Something of each one got to the model. Whether all of them came at once.
fn all_reports_are_read(server: &ModelServer) -> bool {
    let bodies = server.bodies();
    let is_main =
        |body: &&String| !is_helper(body) && !is_for_summary(&serde_json::from_str(body).unwrap());
    let main: Vec<_> = bodies.iter().filter(is_main).collect();
    for number in 0..6 {
        let report = format!("REPORT {number}: some words");
        assert!(main.iter().any(|body| body.contains(&report)), "{report}");
    }
    let first = main.iter().find(|body| body.contains("REPORT "));
    first.unwrap().matches("REPORT ").count() == 6
}

/// Several helpers in the background, each with a long answer. The model reads something of each.
#[test]
fn many_long_answers_of_helpers() {
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let text = request.to_string();
        if text.len() / 3 > 20_000 {
            return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
        }
        if is_helper(&text) {
            return vec![long_report(next.fetch_add(1, Ordering::SeqCst))];
        }
        if is_for_summary(request) {
            return vec![Say::Text("SUMMARY")];
        }
        match text.contains("\"tool\"") || text.contains("took the place") {
            true => vec![Say::Text("end")],
            false => ["a b c", "d e f", "g h i", "j k l", "m n o", "p q r"]
                .map(in_background)
                .into(),
        }
    });
    let mut settings = server.settings();
    settings.models[0].context = Some(20_000);
    settings.models[0].parallel = 8;
    let (events, reason) = work(&mut project.agent(settings), "yes");
    assert_eq!(reason, StopReason::Done);
    // On a slow machine they come one after the other, and those that were read may go.
    if all_reports_are_read(&server) {
        assert_eq!(made_room(&events), Vec::<String>::new());
    }
}

/// The size of the window is only known from a refusal, and then helpers answer together.
#[test]
fn answers_for_a_learned_window() {
    let started = std::sync::atomic::AtomicBool::new(false);
    let project = Project::new();
    let next = AtomicUsize::new(0);
    let server = ModelServer::start(move |request| {
        let text = request.to_string();
        if text.len() / 3 > 20_000 {
            return vec![Say::Status(400, "Prompt is too long: 9 tokens > 8")];
        }
        if is_helper(&text) {
            return vec![long_report(next.fetch_add(1, Ordering::SeqCst))];
        }
        if is_for_summary(request) {
            return vec![Say::Text("SUMMARY")];
        }
        if !text.contains("START HELPERS") {
            return vec![Say::Text("noted")];
        }
        match text.contains("\"tool\"") || started.swap(true, Ordering::SeqCst) {
            true => vec![Say::Text("end")],
            false => ["a b c", "d e f", "g h i", "j k l", "m n o", "p q r"]
                .map(in_background)
                .into(),
        }
    });
    let mut settings = server.settings();
    settings.models[0].context = None;
    settings.models[0].parallel = 8;
    let mut agent = project.agent(settings);
    agent.prompt(&"word ".repeat(7000)).unwrap();
    agent.wait_for(is_idle);
    agent
        .prompt(&format!("START HELPERS {}", "word ".repeat(5000)))
        .unwrap();
    agent.wait_for(is_idle);
    all_reports_are_read(&server);
}

/// The server says within its answer that it cannot take the image, with the code 500.
#[test]
fn an_image_refused_in_the_stream() {
    let project = Project::new();
    fs::write(
        project.cwd().join("a.png"),
        b"\x89PNG\r\n\x1a\nnot really\0",
    )
    .unwrap();
    let server = ModelServer::start(move |request| {
        let text = request.to_string();
        if text.contains("image_url") {
            return vec![Say::Raw(
                b"data: {\"error\": {\"code\": 500, \"message\": \"failed to process image\"}}\n\n"
                    .to_vec(),
            )];
        }
        match text.contains("\"tool\"") {
            true => vec![Say::Text("end")],
            _ => vec![read("a.png")],
        }
    });
    let mut settings = server.settings();
    settings.models[0].images = true;
    settings.patience = Duration::from_millis(300);
    let mut agent = project.agent(settings);
    let (_, reason) = work(&mut agent, "yes");
    assert_eq!(reason, StopReason::Done);
}

/// The effort of the file does not matter for a model whose mode has an own one.
#[test]
fn the_effort_of_a_mode_at_the_start() {
    let project = Project::new();
    let server = steps(Vec::new());
    let warned = |own: Option<&str>| {
        let mut settings = server.settings();
        settings.models[0].efforts = vec![("low".into(), serde_json::Map::new())];
        settings.effort = Some("xhigh".into());
        settings.mode = Mode::Plan;
        let mode = ModeModel {
            effort: own.map(String::from),
            ..ModeModel::default()
        };
        settings.modes = vec![(Mode::Plan, mode)];
        let (events, _) = work(&mut project.agent(settings), "yes");
        let is_it = |event: &AgentEvent| matches!(event, AgentEvent::Warning(text) if text.contains("no effort"));
        count(&events, is_it)
    };
    assert_eq!((warned(Some("low")), warned(None)), (0, 1));
}

/// The same process number as an old yach, as always in a container.
#[test]
fn an_output_of_another_yach() {
    let project = Project::new();
    let outputs = project.0.join("outputs");
    fs::create_dir_all(&outputs).unwrap();
    for n in 0..5 {
        fs::write(
            outputs.join(format!("output-{}-{n}", std::process::id())),
            "of an old session",
        )
        .unwrap();
    }
    let server = steps(vec![vec![shell("seq 1 200000")]]);
    let mut settings = server.settings();
    settings.outputs = Some(outputs.clone());
    let mut agent = project.agent(settings);
    set_mode(&mut agent, "auto");
    work(&mut agent, "yes");
    let first =
        fs::read_to_string(outputs.join(format!("output-{}-0", std::process::id()))).unwrap();
    assert_eq!(first, "of an old session");
}

/// Another yach has the session open, and this one waits for it.
#[test]
fn to_quit_while_a_session_is_loaded() {
    let project = Project::new();
    let server = steps(vec![]);
    let make = || {
        let mut settings = server.settings();
        settings.sessions = Some(project.0.join("sessions"));
        settings
    };
    let mut agent = project.agent(make());
    work(&mut agent, "yes");
    let id = agent.session.clone();
    // This one stays open: as another yach.
    let mut other = project.agent(make());
    other.submit(Command::LoadSession {
        id,
        cwd: project.cwd(),
    });
    std::thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    other.backend.shutdown(Duration::from_secs(3));
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "{took:?}");
}

#[path = "harness/writers.rs"]
mod writers;

#[path = "harness/rewind.rs"]
mod rewind;
