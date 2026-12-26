//! Helpers that write: each in a copy of its own, docs/WRITERS.md.

use super::*;

/// The server plays the model and its helpers. The script gets the task of a helper, or
/// nothing for the main model, and how many answers there were before.
fn start(
    project: &Project,
    script: impl Fn(Option<&str>, usize, &Value) -> Vec<Say> + Send + Sync + 'static,
) -> (ModelServer, Settings) {
    let server = ModelServer::start(move |request| {
        let messages = request["messages"].as_array().unwrap();
        let step = messages.iter().filter(|m| m["role"] == "assistant").count();
        let tools = request["tools"].to_string();
        let first = messages[1]["content"].as_str().unwrap();
        let task = (!tools.contains("\"agent\"")).then_some(first);
        script(task, step, request)
    });
    let mut settings = server.settings();
    let mut builder = HelperEntry::new("builder", "m", "implements a step");
    builder.writes = true;
    settings.helpers.push(builder);
    settings.models[0].parallel = 4;
    settings.copies = Some(project.0.join("copies"));
    settings.outputs = Some(project.0.join("outputs"));
    settings.temp = project.0.clone();
    settings.mode = Mode::Auto;
    (server, settings)
}

fn git(project: &Project, command: &str) -> String {
    let out = Process::new("sh")
        .args(["-c", command])
        .current_dir(project.cwd())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn repository() -> Project {
    let project = Project::new();
    fs::write(project.cwd().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    fs::write(project.cwd().join("AGENTS.md"), "Be kind.").unwrap();
    git(
        &project,
        "git init -q && git add . && git -c user.name=a -c user.email=a@b commit -qm one",
    );
    project
}

fn build(task: &str) -> Say {
    Say::call(
        "agent",
        &json!({"task": task, "helper": "builder"}).to_string(),
    )
}

fn write(path: &str, content: &str) -> Say {
    Say::call(
        "write",
        &json!({"path": path, "content": content}).to_string(),
    )
}

fn read(path: &str) -> Say {
    Say::call("read", &json!({"path": path}).to_string())
}

fn edit(path: &str, old: &str, new: &str) -> Say {
    let args = json!({"path": path, "edits": [{"old": old, "new": new}]});
    Say::call("edit", &args.to_string())
}

fn is_clean(project: &Project) {
    let left = fs::read_dir(project.0.join("copies"));
    assert_eq!(left.map_or(0, Iterator::count), 0);
    if project.cwd().join(".git").exists() {
        let trees = git(project, "git worktree list");
        assert_eq!(trees.lines().count(), 1, "{trees}");
    }
}

/// The questions, and who had them.
fn asked(events: &[AgentEvent]) -> Vec<(String, String)> {
    let ask = |event: &AgentEvent| match event {
        AgentEvent::Permission { ask, .. } => Some((
            ask.from.as_ref().map_or("", |from| &from.name).into(),
            ask.details.title.clone().unwrap(),
        )),
        _ => None,
    };
    events.iter().filter_map(ask).collect()
}

/// It works somewhere else, and its changes are in the project when the main model hears of
/// it, with or without git. Nothing is committed, and nothing is left.
#[test]
fn a_helper_writes() {
    for has_git in [true, false] {
        let project = match has_git {
            true => repository(),
            false => Project::new(),
        };
        fs::write(
            project.cwd().join("a.txt"),
            "one\ntwo\nthree\nnot committed\n",
        )
        .unwrap();
        let cwd = project.cwd().display().to_string();
        let task = format!("change {cwd}/a.txt");
        let given = task.clone();
        let (server, settings) = start(&project, move |task, step, _| match (task, step) {
            (None, 0) => vec![build(&given)],
            // It has not seen what the helper did.
            (None, 1) => vec![write("a.txt", "mine")],
            (None, _) => vec![Say::Text("end")],
            (_, 0) => vec![read("a.txt"), shell("pwd; echo \"$YACH_MODEL\"")],
            (_, 1) => vec![edit("a.txt", "two", "2"), write("sub/new.txt", "new\n")],
            _ => vec![Say::Text("I did it.")],
        });
        let (_, reason) = work(&mut project.agent(settings), "no");
        assert_eq!(reason, StopReason::Done);
        let told = results(&server);
        assert!(
            told[0].starts_with("I did it.\n\n[yach: its changes are in"),
            "{}",
            told[0]
        );
        assert!(told[0].contains("a.txt, sub/new.txt (new)"), "{}", told[0]);
        assert!(
            told[1].contains("Read it before you replace it"),
            "{}",
            told[1]
        );
        let text = fs::read_to_string(project.cwd().join("a.txt")).unwrap();
        assert_eq!(text, "one\n2\nthree\nnot committed\n");
        assert_eq!(
            fs::read_to_string(project.cwd().join("sub/new.txt")).unwrap(),
            "new\n"
        );
        // It knows only the paths of its copy, and the rules of the project.
        let bodies = server.bodies();
        let first = messages(&bodies[1]);
        let system = first[0]["content"].as_str().unwrap();
        assert!(!system.contains(&format!("project is in {cwd}.")) && system.contains("/copies/"));
        assert_eq!(system.contains("Be kind."), has_git);
        let given = first[1]["content"].as_str().unwrap();
        assert!(
            given.contains("/copies/") && given.ends_with("/a.txt"),
            "{given}"
        );
        let names = offered(&bodies[1]);
        assert_eq!(
            names,
            ["read", "write", "edit", "grep", "find", "shell", "job"]
        );
        let seen: Vec<String> = messages(&bodies[2])
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap().into())
            .collect();
        assert!(
            seen[1].contains("/copies/") && seen[1].contains("model-id"),
            "{}",
            seen[1]
        );
        if has_git {
            let state = git(
                &project,
                "git status --porcelain; git rev-list --count HEAD; git stash list",
            );
            assert_eq!(state, " M a.txt\n?? sub/\n1\n");
        }
        is_clean(&project);
    }
}

/// In `ask` the user sees who asks. An "always" holds for the main model too, and for the
/// changes there is one question with all of them.
#[test]
fn questions_have_a_name() {
    let project = repository();
    let (server, mut settings) = start(&project, |task, step, _| match (task, step) {
        (None, 0) => vec![build("work")],
        (None, 1) => vec![shell("echo same")],
        (None, _) => vec![Say::Text("end")],
        (_, 0) => vec![shell("echo same"), write("b.txt", "b")],
        (_, 1) => vec![edit("a.txt", "two", "2")],
        _ => vec![Say::Text("done")],
    });
    settings.mode = Mode::Ask;
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    let mut events = Vec::new();
    while !events.last().is_some_and(is_idle) {
        let event = agent.next();
        if let AgentEvent::Permission { request, ask, .. } = &event {
            let edits = ask.details.edits.as_ref().unwrap().len();
            // Nothing of it is there before the yes.
            assert!(!project.cwd().join("b.txt").exists());
            let answer = if edits == 0 { "same" } else { "yes" };
            assert_eq!(edits, if edits == 0 { 0 } else { 2 });
            agent.answer(*request, answer).unwrap();
        }
        events.push(event);
    }
    let title = "change 2 files of the project";
    let expected = [("builder", "echo same"), ("builder", title)];
    let expected = expected.map(|(who, what)| (who.to_string(), what.to_string()));
    assert_eq!(asked(&events), expected);
    assert_eq!(results(&server)[1], "same\n");
    assert!(project.cwd().join("b.txt").exists());
    is_clean(&project);
}

/// A no to the changes: the project stays as it is, and the work is kept.
#[test]
fn the_user_does_not_want_it() {
    let project = repository();
    let (server, mut settings) = start(&project, |task, step, _| match (task, step) {
        (None, 0) => vec![build("work")],
        (None, _) => vec![Say::Text("end")],
        (_, 0) => vec![write("b.txt", "b")],
        _ => vec![Say::Text("done")],
    });
    settings.mode = Mode::Ask;
    let (events, _) = work(&mut project.agent(settings), "no");
    assert_eq!(asked(&events).len(), 1);
    let told = &results(&server)[0];
    assert!(told.starts_with("The user did not allow this."), "{told}");
    let at = told.find("are in ").unwrap() + 7;
    let dir = told[at..].split(':').next().unwrap();
    assert_eq!(
        fs::read_to_string(PathBuf::from(dir).join("b.txt")).unwrap(),
        "b"
    );
    assert!(!project.cwd().join("b.txt").exists());
    is_clean(&project);
}

/// Several can ask at the same time, and each gets its own answer.
#[test]
fn questions_at_the_same_time() {
    let project = repository();
    let (server, mut settings) = start(&project, |task, step, _| match (task, step) {
        (None, 0) => vec![build("first"), build("second")],
        (None, _) => vec![Say::Text("end")],
        (Some(task), 0) => vec![shell(&format!("echo {task} > {task}.txt"))],
        _ => vec![Say::Text("done")],
    });
    settings.mode = Mode::Edit;
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    let mut open = Vec::new();
    while open.len() < 2 {
        if let AgentEvent::Permission { request, ask, .. } = agent.next() {
            open.push((request, ask.details.title.unwrap()));
        }
    }
    // The last one first.
    for (request, title) in open.iter().rev() {
        let answer = if title.contains("first") { "yes" } else { "no" };
        agent.answer(*request, answer).unwrap();
        assert!(agent.answer(*request, "yes").is_err());
    }
    agent.wait_for(is_idle);
    let told = results(&server);
    assert!(told[0].contains("first.txt (new)"), "{}", told[0]);
    assert!(told[1].contains("nothing new came"), "{}", told[1]);
    assert!(project.cwd().join("first.txt").exists());
    assert!(!project.cwd().join("second.txt").exists());
    is_clean(&project);
}

/// In `plan` nobody writes, whoever does the work.
#[test]
fn not_while_planning() {
    let project = repository();
    let (server, mut settings) = start(&project, |_, step, _| match step {
        0 => vec![build("work")],
        _ => vec![Say::Text("end")],
    });
    settings.mode = Mode::Plan;
    work(&mut project.agent(settings), "yes");
    let told = &results(&server)[0];
    assert!(
        told.starts_with("Not started: the user wants a plan"),
        "{told}"
    );
    assert!(
        !project.0.join("copies").exists()
            || project
                .0
                .join("copies")
                .read_dir()
                .unwrap()
                .next()
                .is_none()
    );
}

/// Two change the same line. The second one gets both versions, and brings them together. If it
/// does not, the first one stays and the work of the second is kept.
#[test]
fn the_same_line() {
    for solves in [true, false] {
        let project = repository();
        let file = project.cwd().join("a.txt");
        let (server, settings) = start(&project, move |task, step, request| match (task, step) {
            (None, 0) => vec![build("first"), build("second")],
            (None, _) => vec![Say::Text("end")],
            (Some(_), 0) => vec![read("a.txt")],
            (Some("first"), 1) => vec![edit("a.txt", "two", "first")],
            (Some(_), 1) => {
                // Until the first one is done.
                let start = Instant::now();
                while !fs::read_to_string(&file).unwrap().contains("first") {
                    assert!(start.elapsed() < Duration::from_secs(20));
                    std::thread::sleep(Duration::from_millis(10));
                }
                vec![edit("a.txt", "two", "second")]
            }
            (Some("second"), 3) => {
                let (role, text) = last(request);
                assert_eq!(role, "user");
                assert!(text.contains("- a.txt: it has both now"), "{text}");
                match solves {
                    true => vec![read("a.txt")],
                    false => vec![Say::Text("I leave it")],
                }
            }
            (Some("second"), 4) => vec![write("a.txt", "one\nfirst and second\nthree\n")],
            _ => vec![Say::Text("done")],
        });
        work(&mut project.agent(settings), "no");
        let told = results(&server);
        assert!(
            told[0].contains("changes are in the project"),
            "{}",
            told[0]
        );
        let text = fs::read_to_string(project.cwd().join("a.txt")).unwrap();
        if solves {
            assert!(
                told[1].contains("changes are in the project"),
                "{}",
                told[1]
            );
            assert_eq!(text, "one\nfirst and second\nthree\n");
        } else {
            assert!(
                told[1].contains("could not bring both together"),
                "{}",
                told[1]
            );
            assert!(
                told[1].contains("Its changes are not in the project. The files"),
                "{}",
                told[1]
            );
            assert_eq!(text, "one\nfirst\nthree\n");
        }
        is_clean(&project);
    }
}

/// The user stops the turn: the copy goes away, also with a command at work, and the work is
/// kept.
#[test]
fn a_writer_is_stopped() {
    let project = repository();
    let (_server, settings) = start(&project, |task, step, _| match (task, step) {
        (None, _) => vec![build("work")],
        (_, 0) => vec![write("b.txt", "b")],
        _ => vec![shell("echo at-work; sleep 60")],
    });
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    agent.wait_for(|event| format!("{event:?}").contains("live_output: Some(\"at-work"));
    agent.cancel();
    agent.wait_for(is_idle);
    is_clean(&project);
    assert!(!project.cwd().join("b.txt").exists());
    let kept = project
        .0
        .join("outputs")
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_to_string(kept.path().join("b.txt")).unwrap(), "b");
}

/// It has no way out of its copy: not with a tool, and with the sandbox not with a command. git
/// is only to look.
#[test]
fn it_stays_in_its_copy() {
    let project = repository();
    let cwd = project.cwd().display().to_string();
    let outside = format!("{cwd}/x.txt");
    let (server, mut settings) = start(&project, move |task, step, _| match (task, step) {
        (None, 0) => vec![build("work")],
        (None, _) => vec![Say::Text("end")],
        (_, 0) => vec![
            write(&outside.replace("project/x", "project/../project/x"), "x"),
            write(".agents/x", "x"),
            shell(&format!("echo x > {cwd}/y.txt")),
            shell("git add -A; git -c user.name=a -c user.email=a@b commit -m x"),
            shell("git status --short; echo z > z.txt; echo ok"),
        ],
        _ => vec![Say::Text("done")],
    });
    settings.sandbox = Setting::On;
    let server_seen = server.clone();
    work(&mut project.agent(settings), "yes");
    let bodies = server_seen.bodies();
    let seen: Vec<String> = messages(&bodies[2])
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().into())
        .collect();
    assert!(seen[0].starts_with("Not allowed for you"), "{}", seen[0]);
    assert!(
        seen[1].contains("tells later sessions what to do"),
        "{}",
        seen[1]
    );
    assert!(!project.cwd().join("x.txt").exists() && !project.cwd().join(".agents").exists());
    if !seen[4].contains("ok") && cfg!(target_os = "linux") {
        assert!(std::env::var_os("CI").is_none(), "{}", seen[4]);
        eprintln!("the rest is skipped, there is no sandbox here: {}", seen[4]);
        return;
    }
    assert!(!project.cwd().join("y.txt").exists(), "{}", seen[2]);
    assert!(!seen[3].contains("1 file changed"), "{}", seen[3]);
    assert!(project.cwd().join("z.txt").exists());
    assert_eq!(git(&project, "git rev-list --all --count"), "1\n");
    is_clean(&project);
}

/// One that only reads needs no copy to write down what it has found: it has the directory for
/// temporary files, and the main model reads it there. In no mode it writes anywhere else.
#[test]
fn a_file_of_its_own() {
    for mode in [Mode::Plan, Mode::Ask, Mode::Auto] {
        let project = repository();
        let (server, mut settings) = start(&project, |task, step, _| match (task, step) {
            (None, 0) => vec![helper("look")],
            (None, 1) => vec![read("$TMPDIR/found.md")],
            (None, _) => vec![Say::Text("end")],
            (_, 0) => vec![
                write("$TMPDIR/found.md", "much\n"),
                write("b.txt", "b"),
                read("a.txt"),
            ],
            (_, 1) => vec![
                edit("a.txt", "two", "2"),
                edit("$TMPDIR/found.md", "much", "more"),
            ],
            _ => vec![Say::Text("It is in $TMPDIR/found.md")],
        });
        settings.mode = mode;
        let (events, _) = work(&mut project.agent(settings), "yes");
        assert!(asked(&events).is_empty());
        let told = results(&server);
        assert!(told[1].contains("more"), "{}", told[1]);
        assert!(!project.cwd().join("b.txt").exists());
        assert!(!git(&project, "git status --porcelain").contains("a.txt"));
        is_clean(&project);
        assert!(!project.0.join("copies").exists());
    }
}

/// The user says yes to the changes, but meanwhile the project has changed at the same place.
#[test]
fn a_yes_that_came_too_late() {
    let project = repository();
    let file = project.cwd().join("a.txt");
    let (_server, mut settings) = start(&project, |task, step, _| match (task, step) {
        (None, 0) => vec![build("work")],
        (None, _) => vec![Say::Text("end")],
        (_, 0) => vec![read("a.txt")],
        (_, 1) => vec![edit("a.txt", "two", "mine")],
        (_, 3) => vec![read("a.txt")],
        (_, 4) => vec![write("a.txt", "one\nboth\nthree\n")],
        _ => vec![Say::Text("done")],
    });
    settings.mode = Mode::Ask;
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    let mut events = Vec::new();
    while !events.last().is_some_and(is_idle) {
        let event = agent.next();
        if let AgentEvent::Permission { request, .. } = &event {
            if fs::read_to_string(&file).unwrap().contains("two") {
                fs::write(&file, "one\ntheirs\nthree\n").unwrap();
            }
            agent.answer(*request, "yes").unwrap();
        }
        events.push(event);
    }
    // The call that the user has allowed does not wait for ever.
    let ends = |call: &str| {
        let is_it = |event: &&AgentEvent| {
            let text = format!("{event:?}");
            text.contains(&format!("ToolId(\"{call}\")")) && text.contains("status: Some(")
        };
        let last = events.iter().rfind(is_it).map(|event| format!("{event:?}"));
        last.unwrap_or_default()
    };
    assert!(
        ends("merge-1").contains("Some(Failed)"),
        "{}",
        ends("merge-1")
    );
    assert!(
        ends("merge-2").contains("Some(Completed)"),
        "{}",
        ends("merge-2")
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "one\nboth\nthree\n");
}

/// a.txt goes through a filter of the user (as git-lfs or git-crypt), which does this.
fn with_filter(project: &Project, script: &str) {
    let file = project.0.join("filter.sh");
    fs::write(&file, script).unwrap();
    git(
        project,
        &format!(
            "echo '*.txt filter=slow' > .gitattributes; git config filter.slow.clean 'sh {}'; \
             git config filter.slow.smudge cat",
            file.display()
        ),
    );
}

fn wait_for_file(path: &std::path::Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(start.elapsed() < Duration::from_secs(20), "{path:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// H3: a cancel does not wait for git, here with a filter that takes 8 s. Looking for work to keep
/// may take 2 s.
#[test]
fn a_cancel_while_the_copy_is_made() {
    let project = repository();
    let mark = project.0.join("mark");
    with_filter(
        &project,
        &format!("touch {}; sleep 8; cat\n", mark.display()),
    );
    fs::write(project.cwd().join("a.txt"), "changed\n").unwrap();
    let (_server, settings) = start(&project, |task, _, _| match task {
        None => vec![build("work")],
        _ => vec![Say::Text("done")],
    });
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    wait_for_file(&mark);
    let start = Instant::now();
    agent.cancel();
    agent.wait_for(is_idle);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
}

/// A4: nothing is left when it ends, and it ends within its grace.
#[test]
fn to_quit_while_the_copy_is_made() {
    let project = repository();
    let mark = project.0.join("mark");
    with_filter(
        &project,
        &format!("echo $$ > {}; sleep 30; cat\n", mark.display()),
    );
    fs::write(project.cwd().join("a.txt"), "changed\n").unwrap();
    let (_server, settings) = start(&project, |task, _, _| match task {
        None => vec![build("work")],
        _ => vec![Say::Text("done")],
    });
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    wait_for_file(&mark);
    std::thread::sleep(Duration::from_millis(50));
    let pid = fs::read_to_string(&mark).unwrap();
    let start = Instant::now();
    agent.backend.shutdown(Duration::from_secs(3));
    let took = start.elapsed();
    let runs = common::is_running(pid.trim());
    assert!(!runs && took < Duration::from_secs(4), "{took:?} {runs}");
}

/// The user stops the turn while the changes are compared: they must not come in after that.
#[test]
fn a_cancel_while_it_merges() {
    let project = repository();
    let (flag, mark) = (project.0.join("flag"), project.0.join("mark"));
    let script = format!(
        "if [ -e {} ]; then touch {}; sleep 1; fi; cat\n",
        flag.display(),
        mark.display()
    );
    with_filter(&project, &script);
    let set = format!("touch {}", flag.display());
    let (_server, settings) = start(&project, move |task, step, _| match (task, step) {
        (None, 0) => vec![build("work")],
        (None, _) => vec![Say::Text("end")],
        (_, 0) => vec![read("a.txt")],
        (_, 1) => vec![edit("a.txt", "two", "2")],
        (_, 2) => vec![shell(&set)],
        _ => vec![Say::Text("done")],
    });
    let mut agent = project.agent(settings);
    agent.prompt("go").unwrap();
    wait_for_file(&mark);
    let before = fs::read_to_string(project.cwd().join("a.txt")).unwrap();
    assert!(before.contains("two"));
    agent.cancel();
    agent.wait_for(is_idle);
    let after = fs::read_to_string(project.cwd().join("a.txt")).unwrap();
    assert_eq!(before, after, "changed after the cancel");
}

/// What a helper brought into the project is in the note about a part that was taken out.
#[test]
fn forgotten_work_of_a_helper() {
    let project = repository();
    let (server, settings) = start(&project, |task, step, _| match (task, step) {
        (None, 0) => vec![build("work")],
        (Some(_), 0) => vec![read("a.txt")],
        (Some(_), 1) => vec![edit("a.txt", "two", "2")],
        _ => vec![Say::Text("done")],
    });
    let mut agent = project.agent(settings);
    // The model starts a helper with each prompt that has nothing before it.
    for prompt in ["go", "/forget"] {
        agent.prompt(prompt).unwrap();
        agent.wait_for(is_idle);
    }
    agent.prompt("next").unwrap();
    agent.wait_for(is_idle);
    let is_main = |body: &String| body.contains("\\nnext") && !body.contains("tool_calls");
    let body = server.bodies().into_iter().find(is_main).unwrap();
    let all = messages(&body);
    let last = all.last().unwrap()["content"].as_str().unwrap();
    assert!(
        last.contains("- go\n") && last.contains("stay so: a.txt."),
        "{last}"
    );
}
