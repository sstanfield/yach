//! Going back in the conversation, docs/REWIND.md.

use super::*;

/// The model does what the prompt says: "write FILE TEXT", "run COMMAND", or it answers "did"
/// with the first words.
fn start(project: &Project) -> (ModelServer, impl Fn() -> Settings) {
    let server = ModelServer::start(move |request| {
        let (role, text) = last(request);
        if is_for_summary(request) {
            return vec![Say::Text("THE SUMMARY")];
        }
        let line = text.lines().last().unwrap_or_default();
        let words: Vec<_> = line.splitn(3, ' ').collect();
        match words[..] {
            _ if role != "user" => vec![Say::Text("it is done")],
            ["write", file, text] => vec![write(file, text)],
            ["run", command, rest] => vec![shell(&format!("{command} {rest}"))],
            ["steps", ..] => vec![plan(&["completed", "pending"])],
            _ => vec![Say::Text("an answer")],
        }
    });
    let sessions = project.0.join("sessions");
    let model = server.settings().models[0].clone();
    let settings = move || {
        let mut settings = Settings::new(vec![model.clone()]);
        settings.sessions = Some(sessions.clone());
        settings.mode = Mode::Auto;
        settings
    };
    (server, settings)
}

fn say(agent: &mut Agent, text: &str) -> String {
    agent.prompt(text).unwrap();
    let (events, reason) = agent.turn();
    assert_eq!(reason, StopReason::Done, "{text}: {events:?}");
    let texts = events.iter().filter_map(|event| match event {
        AgentEvent::Text { role, text, .. } if *role == Role::Agent => Some(text.as_str()),
        _ => None,
    });
    texts.collect()
}

fn last_messages(server: &ModelServer) -> Vec<Value> {
    messages(server.bodies().last().unwrap())
}

/// What the model gets with a prompt, without this last message, and that one.
fn before_and_last(server: &ModelServer, agent: &mut Agent, prompt: &str) -> (Vec<Value>, String) {
    say(agent, prompt);
    let bodies = server.bodies();
    let is_it = |body: &&String| {
        last(&serde_json::from_str(body).unwrap())
            .1
            .ends_with(prompt)
    };
    let mut all = messages(bodies.iter().rev().find(is_it).unwrap());
    let last = all.pop().unwrap()["content"].as_str().unwrap().to_string();
    (all, last)
}

/// A side quest with several prompts leaves only a note, and a session that is opened again goes
/// on with the same bytes.
#[test]
fn a_side_quest() {
    let project = Project::new();
    let (server, settings) = start(&project);
    let mut agent = project.agent(settings());
    say(&mut agent, "first");
    say(&mut agent, "/mark");
    say(&mut agent, "write a.txt SECRET");
    say(&mut agent, "run echo LOUD");
    say(&mut agent, "why so");
    let said = say(&mut agent, "/forget");
    assert!(
        said.contains("Took out 3 prompts from »write a.txt SECRET« on") && said.contains("/back"),
        "{said}"
    );
    let (before, last) = before_and_last(&server, &mut agent, "go on");
    // The instructions, the first prompt and its answer.
    assert_eq!(before.len(), 3, "{before:?}");
    assert!(before[2].to_string().contains("an answer"));
    for part in [
        "- write a.txt SECRET\n- run echo LOUD\n- why so\n",
        "Files changed in it, and they stay so: a.txt.",
        "One command ran",
        "Your last answer in it: an answer]",
    ] {
        assert!(last.contains(part), "{part}: {last}");
    }
    assert!(
        fs::read_to_string(project.cwd().join("a.txt"))
            .unwrap()
            .contains("SECRET")
    );
    // It has not seen the file any more.
    say(&mut agent, "write a.txt other");
    assert!(results(&server).last().unwrap().contains("Read it before"));
    let known = last_messages(&server);
    // The mark is gone with it, so the next one is only the last prompt.
    let said = say(&mut agent, "/forget");
    assert!(
        said.contains("Took out 1 prompt from »write a.txt other"),
        "{said}"
    );
    say(&mut agent, "/back");

    let id = agent.session.clone();
    drop(agent);
    let mut agent = project.agent(settings());
    let events = load(&mut agent, &id, project.cwd());
    let shown = format!("{events:?}");
    assert!(shown.contains("Took 3 prompts out of the context") && shown.contains("go on"));
    agent.session = id;
    let (before, _) = before_and_last(&server, &mut agent, "more");
    assert!(before.starts_with(&known), "{known:?}\n{before:?}");
    let titles = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Title { .. }));
    assert_eq!(titles.count(), 1);
}

/// Places by number, and what is none changes nothing.
#[test]
fn places_have_numbers() {
    let project = Project::new();
    let (server, settings) = start(&project);
    let mut agent = project.agent(settings());
    assert!(say(&mut agent, "/forget").contains("there is no prompt"));
    assert!(say(&mut agent, "/back").contains("nothing was taken out"));
    for prompt in ["one", "two", "three", "four", "five"] {
        say(&mut agent, prompt);
    }
    let asked = server.bodies().len();
    for (command, why) in [
        ("/forget 0", "there are 5 prompts, from the start 1 to 5"),
        ("/forget 6", "there are 5 prompts"),
        ("/forget -6", "there are 5 prompts"),
        ("/forget -9223372036854775808", "there are 5 prompts"),
        ("/forget name", "there is no mark name"),
        ("/forget a b", "is no name of a mark"),
        ("/mark a b", "use /mark"),
        ("/mark 1 a", "use /mark"),
        ("/mark a: 1", "is no name of a mark"),
    ] {
        let said = say(&mut agent, command);
        assert!(
            said.starts_with("Nothing was changed") && said.contains(why),
            "{command}: {said}"
        );
    }
    assert!(say(&mut agent, "/forget -2").contains("2 prompts from »four« on"));
    let (before, _) = before_and_last(&server, &mut agent, "six");
    assert_eq!(before.len(), 7);
    // Only those that are there count: one, two, three, six.
    let said = say(&mut agent, "/mark base 3");
    assert!(said.contains("base, before »three«"), "{said}");
    assert!(say(&mut agent, "/forget nase").contains("only base"));
    assert!(say(&mut agent, "/forget base").contains("2 prompts from »three« on"));
    assert_eq!(before_and_last(&server, &mut agent, "seven").0.len(), 5);
    // It can be used again.
    assert!(say(&mut agent, "/forget base").contains("Took out 1 prompt"));
    assert!(say(&mut agent, "/forget base").contains("nothing was said since then"));
    say(&mut agent, "/mark");
    assert!(say(&mut agent, "/forget").contains("nothing was said since then"));
    assert!(say(&mut agent, "/forget 1").contains("2 prompts from »one« on"));
    // The mark is after what is gone now.
    assert!(say(&mut agent, "/forget base").contains("was taken out"));
    let (before, last) = before_and_last(&server, &mut agent, "eight");
    assert!(
        before.len() == 1 && last.contains("- one\n- two\n"),
        "{last}"
    );
    assert_eq!(server.bodies().len(), asked + 3);
}

/// `/back` brings the same bytes again, and with it one goes from one to the other.
#[test]
fn back_and_forth() {
    let project = Project::new();
    let (server, settings) = start(&project);
    let mut agent = project.agent(settings());
    say(&mut agent, "one");
    say(&mut agent, "two");
    let (all, _) = before_and_last(&server, &mut agent, "three");
    say(&mut agent, "/forget 2");
    let said = say(&mut agent, "/back");
    assert!(
        said.starts_with("Back where it was, with 2 prompts again."),
        "{said}"
    );
    let (again, last) = before_and_last(&server, &mut agent, "four");
    // Nothing has happened meanwhile, so there is nothing to say.
    assert!(again.starts_with(&all) && again.len() == all.len() + 2 && last == "four");

    say(&mut agent, "/forget 2");
    say(&mut agent, "write b.txt B");
    let (branch, _) = before_and_last(&server, &mut agent, "five");
    let said = say(&mut agent, "/back");
    assert!(
        said.contains("with 3 prompts again and 2 prompts taken out"),
        "{said}"
    );
    let (now, last) = before_and_last(&server, &mut agent, "six");
    assert!(now.starts_with(&again) && now.len() == again.len() + 2);
    assert!(
        last.contains("has now come back here") && last.contains("stay so: b.txt."),
        "{last}"
    );
    say(&mut agent, "/back");
    let (now, last) = before_and_last(&server, &mut agent, "seven");
    assert!(now.starts_with(&branch) && now.len() == branch.len() + 2 && last == "seven");
}

/// Over a summary: what it took the place of is there again.
#[test]
fn back_over_a_summary() {
    let project = Project::new();
    let (server, settings) = start(&project);
    let mut agent = project.agent(settings());
    let long = |c: &str| format!("{c} {}", "word ".repeat(18_000));
    say(&mut agent, &long("one"));
    let (all, _) = before_and_last(&server, &mut agent, &long("two"));
    say(&mut agent, "/mark quest");
    say(&mut agent, "three");
    say(&mut agent, "/compact");
    let now = before_and_last(&server, &mut agent, "four").0;
    assert!(now[1].to_string().contains("THE SUMMARY"));
    say(&mut agent, "/forget quest");
    let (now, last) = before_and_last(&server, &mut agent, "five");
    assert!(now.starts_with(&all) && now.len() == all.len() + 2);
    assert!(last.contains("- three\n- four\n"));
}

/// Settings of the user stay, and the model knows them where it goes on.
#[test]
fn settings_stay() {
    let project = Project::new();
    let (server, settings) = start(&project);
    fs::create_dir(project.0.join("other")).unwrap();
    fs::write(project.0.join("other/AGENTS.md"), "Be brief.").unwrap();
    let mut agent = project.agent(settings());
    say(&mut agent, "one");
    say(&mut agent, "/project add ../other");
    say(&mut agent, "/shell off");
    say(&mut agent, "steps");
    set_mode(&mut agent, "plan");
    say(&mut agent, "two");
    agent.prompt("/forget 2").unwrap();
    let (events, _) = agent.turn();
    // The plan was made after that.
    assert_eq!(plans(&events), [Vec::new()]);
    let id = agent.session.clone();
    drop(agent);
    let mut agent = project.agent(settings());
    load(&mut agent, &id, project.cwd());
    agent.session = id;
    set_mode(&mut agent, "plan");
    say(&mut agent, "three");
    let body = server.bodies().last().unwrap().clone();
    assert!(!offered(&body).contains(&"shell".to_string()));
    for part in [
        "Be brief.",
        "turned the tool shell off",
        "wants a plan first",
    ] {
        assert_eq!(body.matches(part).count(), 1, "{part}: {body}");
    }
    say(&mut agent, "/project remove ../other");
    say(&mut agent, "/back");
    let (_, last) = before_and_last(&server, &mut agent, "four");
    assert!(last.contains("other is no project any more"), "{last}");
}

/// What the user ran before a prompt goes with it. One without an answer does not take the notes of
/// the one before it along.
#[test]
fn what_belongs_to_a_prompt() {
    let project = Project::new();
    let (server, settings) = start(&project);
    let mut agent = project.agent(settings());
    say(&mut agent, "one");
    let session = agent.session.clone();
    agent.submit(Command::Run {
        session,
        command: "echo LOUD".into(),
    });
    agent.wait_for(is_idle);
    say(&mut agent, "two");
    say(&mut agent, "/forget -1");
    let (before, last) = before_and_last(&server, &mut agent, "three");
    assert!(before.len() == 3 && !last.contains("LOUD") && last.contains("One command ran"));
}

fn marked(events: &[AgentEvent]) -> Option<Option<u64>> {
    events.iter().rev().find_map(|event| match event {
        AgentEvent::Usage { usage, .. } => Some(usage.mark),
        _ => None,
    })
}

/// `/once` leaves only a note when it is done, also with a skill. If it was stopped it stays.
#[test]
fn only_once() {
    let project = Project::new();
    let skill = project.cwd().join(".agents/skills/neat");
    fs::create_dir_all(&skill).unwrap();
    let text = "---\nname: neat\ndescription: d\n---\nBE NEAT\nwrite n.txt N";
    fs::write(skill.join("SKILL.md"), text).unwrap();
    let (server, settings) = start(&project);
    let mut agent = project.agent(settings());
    say(&mut agent, "one");
    for wrong in [
        "/once",
        "/once /compact",
        "/once /once x",
        "/once /skill nope",
    ] {
        assert!(
            say(&mut agent, wrong).starts_with("Nothing was done"),
            "{wrong}"
        );
    }
    // It may have several lines.
    agent.prompt("/once please\nwrite a.txt A").unwrap();
    let (events, reason) = agent.turn();
    assert_eq!(reason, StopReason::Done);
    assert!(format!("{events:?}").contains("Took 1 prompt out of the context"));
    let (before, last) = before_and_last(&server, &mut agent, "two");
    assert_eq!(before.len(), 3);
    assert!(
        last.contains("- please write a.txt A\n") && last.contains("stay so: a.txt."),
        "{last}"
    );
    say(&mut agent, "/once /skill neat");
    assert!(server.bodies().last().unwrap().contains("BE NEAT"));
    let (before, last) = before_and_last(&server, &mut agent, "three");
    assert_eq!(before.len(), 5);
    assert!(
        last.contains("- /skill neat") && !last.contains("BE NEAT"),
        "{last}"
    );
    // Inside of a side quest the mark stays open.
    say(&mut agent, "/mark");
    say(&mut agent, "/once x");
    say(&mut agent, "/forget");
    let said = say(&mut agent, "/forget");
    assert!(said.contains("Took out 1 prompt from »three« on"), "{said}");
    say(&mut agent, "/back");

    agent.prompt("/once run sleep 20").unwrap();
    agent.wait_for(|event| format!("{event:?}").contains("Running"));
    std::thread::sleep(Duration::from_millis(50));
    agent.cancel();
    let events = agent.wait_for(is_idle);
    assert!(
        format!("{events:?}").contains("stays in the context"),
        "{events:?}"
    );
    let (before, _) = before_and_last(&server, &mut agent, "four");
    assert!(
        before
            .iter()
            .any(|m| m.to_string().contains("run sleep 20"))
    );
}

/// The interface knows how much came since the mark, also when the session is opened again.
#[test]
fn the_size_of_a_side_quest() {
    let project = Project::new();
    let (_server, settings) = start(&project);
    let mut agent = project.agent(settings());
    let said = |agent: &mut Agent, text: &str| {
        agent.prompt(text).unwrap();
        marked(&agent.turn().0)
    };
    say(&mut agent, "one");
    let mark = said(&mut agent, "/mark").unwrap();
    assert!(mark.is_some());
    assert_eq!(said(&mut agent, "two"), Some(mark));
    let id = agent.session.clone();
    drop(agent);
    let mut agent = project.agent(settings());
    let mut events = load(&mut agent, &id, project.cwd());
    events.retain(|event| matches!(event, AgentEvent::Usage { .. }));
    agent.session = id;
    assert_eq!(said(&mut agent, "three"), Some(mark));
    assert_eq!(marked(&events), Some(mark));
    assert_eq!(said(&mut agent, "/forget"), Some(None));
    assert_eq!(said(&mut agent, "/back"), Some(mark));
}

/// The mark in the status line. A click only types the command.
#[test]
fn a_side_quest_in_a_terminal() {
    skip_without_tmux!();
    let project = Project::new();
    let (server, _) = start(&project);
    let t = Tmux::new((90, 20), &in_shell(&project, &server));
    t.wait_for("idle");
    t.prompt("one");
    t.wait_for("an answer");
    t.prompt("/mark");
    let screen = t.wait_for("mark +0");
    let last = screen.lines().last().unwrap();
    let column = last[..last.find("mark +0").unwrap()].chars().count();
    t.prompt("two");
    t.wait_for("❯ two");
    t.wait_for("idle");
    t.click((column, 19));
    t.wait_for("> /forget");
    t.keys(&["Enter"]);
    let screen = t.wait_for("undoes it");
    assert!(
        screen.contains("Took out 1 prompt from »two« on"),
        "{screen}"
    );
    t.wait("no mark", |screen| {
        !screen.lines().last().unwrap().contains("mark")
    });
}
