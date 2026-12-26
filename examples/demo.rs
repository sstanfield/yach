//! The interface with an agent that plays a script, to try it and to test it. The
//! prompts it knows are in the first message.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "only for tests"
)]

use std::time::Duration;

use yach::backend::script::{SESSION, ScriptBackend, Step};
use yach::backend::{Backend, BackendError};
use yach::model::*;

const HELP: &str = "\
Prompts: hello, count N (lines at once), stream N (slowly), fast N (10,000 a second), flood N (as fast as \
possible), tools, work, table, plan, evil (control sequences), ask, long, two (requests), edit, \
markdown, commands (to complete), wait, crash, panic";

fn sid() -> SessionId {
    SessionId(SESSION.into())
}

fn text(role: Role, message: &str, text: &str) -> Step {
    Step::Event(AgentEvent::Text {
        session: sid(),
        role,
        message: Some(MessageId(message.into())),
        text: text.into(),
    })
}

fn say(content: &str) -> Step {
    text(Role::Agent, "m", content)
}

fn say_event(text: &str) -> AgentEvent {
    AgentEvent::Text {
        session: sid(),
        role: Role::Agent,
        message: None,
        text: text.into(),
    }
}

fn tool(id: &str, title: &str, status: ToolStatus, output: &str) -> Step {
    Step::Event(AgentEvent::Tool {
        session: sid(),
        id: ToolId(id.into()),
        patch: ToolPatch {
            title: Some(title.into()),
            status: Some(status),
            content: (!output.is_empty()).then(|| vec![ToolContent::Text(output.into())]),
            ..ToolPatch::default()
        },
    })
}

fn ask(tool: &str, command: &str) -> PermissionAsk {
    let option = |id: &str, name: &str, kind| PermissionOption {
        id: id.into(),
        name: name.into(),
        kind,
    };
    PermissionAsk {
        question: None,
        from: None,
        tool: ToolId(tool.into()),
        details: ToolPatch {
            title: Some("shell".into()),
            input: Some(vec![("command".into(), command.into())]),
            ..ToolPatch::default()
        },
        options: vec![
            option("a", "Allow once", PermissionKind::AllowOnce),
            option("r", "Reject", PermissionKind::RejectOnce),
        ],
    }
}

fn plan(states: [PlanState; 3]) -> Step {
    let names = ["read the code", "fix it", "run the tests"];
    let entry = |(text, state): (&str, PlanState)| PlanEntry {
        text: text.into(),
        state,
    };
    Step::Event(AgentEvent::Plan {
        session: sid(),
        entries: names.into_iter().zip(states).map(entry).collect(),
    })
}

const MARKDOWN: &str = "\
# What I found

The test in `parser.rs` **fails**, and *only* there. Patterns such as *.rs stay.

1. An empty input is not accepted, which is what this item says in many more words \
than fit in a row.
2. **Bold** item

> A quote

| a | b |
|---|---|
| 1 | **2** |

```rust
let a = **b;
```
Done.
";

fn script(prompt: &str) -> Vec<Step> {
    let (word, rest) = prompt.split_once(' ').unwrap_or((prompt, ""));
    let count = rest.trim().parse::<u32>().unwrap_or(10);
    let pause = |ms| Step::Pause(Duration::from_millis(ms));
    match word {
        "help" => vec![say(HELP)],
        "hello" => vec![
            text(Role::Thought, "t", "The user says hello.\nI should too."),
            say("Hello! This is a longer answer, so that it has to be wrapped in a window "),
            say(
                "of the usual size.\n\nIt has wide characters (漢字), marks (e\u{301}) and 👩\u{200d}👩\u{200d}👧.",
            ),
        ],
        "count" => {
            let lines: String = (0..count).map(|n| format!("line {n}\n")).collect();
            vec![say(&lines)]
        }
        "stream" => (0..count)
            .flat_map(|n| [say(&format!("line {n}\n")), pause(1)])
            .collect(),
        // At least 10,000 a second: a pause takes longer than it says.
        "fast" => (0..count)
            .flat_map(|n| {
                let step = say(&format!("line {n}\n"));
                [Some(step), (n % 20 == 19).then(|| pause(1))]
            })
            .flatten()
            .collect(),
        "helpers" => {
            let helper = |id: &str, title: &str, status, output: &str| {
                let patch = ToolPatch {
                    title: Some(title.into()),
                    kind: Some(ToolKind::Agent),
                    status: Some(status),
                    live_output: Some(output.into()),
                    ..ToolPatch::default()
                };
                Step::Event(AgentEvent::Tool {
                    session: sid(),
                    id: ToolId(id.into()),
                    patch,
                })
            };
            let inside = |event| {
                Step::Event(AgentEvent::Helper {
                    session: sid(),
                    tool: ToolId("a".into()),
                    event: Box::new(event),
                })
            };
            let says = |role, message: &str, text: &str| {
                inside(AgentEvent::Text {
                    session: sid(),
                    role,
                    message: Some(MessageId(message.into())),
                    text: text.into(),
                })
            };
            let title = "Helper: Find the parser, with a task that takes many words to say what it is about";
            let mut steps = vec![
                helper("a", title, ToolStatus::Running, ""),
                match rest {
                    "ask" => tool("b", "cargo test", ToolStatus::Running, "Compiling yach\n"),
                    _ => tool("b", "cargo test", ToolStatus::Pending, ""),
                },
                says(Role::User, "0", "Find the parser.\nReport the path."),
                says(Role::Thought, "1", "Names first.\nThen the contents."),
            ];
            let files = if rest == "done" { 3 } else { 40 };
            for n in 1..=files {
                let patch = ToolPatch {
                    title: Some(format!("read file {n}")),
                    status: Some(ToolStatus::Completed),
                    content: Some(vec![ToolContent::Text(format!("text of file {n}\nmore\n"))]),
                    ..ToolPatch::default()
                };
                steps.push(inside(AgentEvent::Tool {
                    session: sid(),
                    id: ToolId(format!("c{n}")),
                    patch,
                }));
                let line = format!("read file {n}\n");
                steps.push(helper("a", title, ToolStatus::Running, &line));
                if n == 8 && rest == "ask" {
                    steps.push(Step::Ask(ask("x", "rm -rf build")));
                }
                steps.push(pause(300));
            }
            steps.push(says(Role::Agent, "2", "It is in src/parser.rs."));
            steps.push(helper("a", title, ToolStatus::Completed, ""));
            steps
        }
        "flood" => (0..count).map(|n| say(&format!("line {n}\n"))).collect(),
        "tools" => vec![
            tool(
                "1",
                "read src/main.rs",
                ToolStatus::Completed,
                "fn main() {}\n",
            ),
            tool(
                "2",
                "cargo test",
                ToolStatus::Failed,
                "test a ... ok\ntest b ... FAILED\n",
            ),
            tool("3", "cargo build", ToolStatus::Running, "Compiling yach\n"),
            tool("4", "git status", ToolStatus::Pending, ""),
            Step::Event(AgentEvent::Usage {
                session: sid(),
                usage: Usage {
                    used: Some(52_000),
                    size: Some(128_000),
                    cost: Some(Cost {
                        amount: 0.42,
                        currency: "USD".into(),
                    }),
                    mark: None,
                },
            }),
            Step::Event(AgentEvent::Options {
                session: sid(),
                options: [("mode", "auto"), ("model", "demo-1")]
                    .map(|(id, current)| SessionOption {
                        id: id.into(),
                        name: id.into(),
                        category: Some(id.into()),
                        current: current.into(),
                        choices: vec![],
                    })
                    .into(),
            }),
            pause(60_000),
        ],
        // Everything that the end of a turn tells.
        "work" => {
            let usage = |used, amount| {
                Step::Event(AgentEvent::Usage {
                    session: sid(),
                    usage: Usage {
                        used: Some(used),
                        size: Some(128_000),
                        cost: Some(Cost {
                            amount,
                            currency: "USD".into(),
                        }),
                        mark: None,
                    },
                })
            };
            let choice = |name: &str| Choice {
                value: name.into(),
                name: name.into(),
                description: None,
            };
            vec![
                Step::Event(AgentEvent::Options {
                    session: sid(),
                    options: [("model", "large"), ("thought_level", "high")]
                        .map(|(category, current)| SessionOption {
                            id: category.into(),
                            name: category.into(),
                            category: Some(category.into()),
                            current: current.into(),
                            choices: vec![choice("small"), choice(current)],
                        })
                        .into(),
                }),
                usage(4000, 0.10),
                text(Role::Thought, "t1", "I look at it first."),
                tool("1", "read a.rs", ToolStatus::Completed, "a\n"),
                text(Role::Thought, "t2", "Now the other one."),
                tool("2", "read b.rs", ToolStatus::Completed, "b\n"),
                say("Both are fine."),
                usage(5100, 0.25),
                Step::Event(AgentEvent::Tokens {
                    session: sid(),
                    tokens: Tokens {
                        total: 9972,
                        written: 180,
                    },
                }),
            ]
        }
        "table" => vec![say(
            "Two kinds:\n\n| Name | Count | What it is |\n|---|--:|---|\n| `a.rs` | 7 | **short** |\n\
             | much_longer.rs | 1234 | one that says a lot more, so that it does not fit into one \
             row of the window |\n\nThat is all.",
        )],
        "plan" => {
            use PlanState::{Completed, Pending, Running};
            vec![
                plan([Running, Pending, Pending]),
                pause(300),
                plan([Completed, Running, Pending]),
                pause(60_000),
            ]
        }
        "evil" => vec![
            say(
                "clear \x1b[2J title \x1b]0;evil\x07 clip \x1b]52;c;ZXZpbA==\x07 c1 \u{9b}2J end\n",
            ),
            tool(
                "e",
                "rm \x1b[1A\x1b[2K-rf \u{202e}txt",
                ToolStatus::Failed,
                "a\u{200b}b\x1b[5m",
            ),
            Step::Event(AgentEvent::Options {
                session: sid(),
                options: vec![SessionOption {
                    id: "model".into(),
                    name: "model".into(),
                    category: Some("model".into()),
                    current: "x".into(),
                    choices: vec![Choice {
                        value: "x".into(),
                        name: "mo\x1b[2Jdel".into(),
                        description: Some("de\x1b[2Jtail".into()),
                    }],
                }],
            }),
            Step::Event(AgentEvent::Tool {
                session: sid(),
                id: ToolId("h".into()),
                patch: ToolPatch {
                    title: Some("hel\x1b[2Jper".into()),
                    kind: Some(ToolKind::Agent),
                    status: Some(ToolStatus::Running),
                    ..ToolPatch::default()
                },
            }),
            Step::Event(AgentEvent::Helper {
                session: sid(),
                tool: ToolId("h".into()),
                event: Box::new(say_event("inside")),
            }),
            Step::Event(AgentEvent::Plan {
                session: sid(),
                entries: vec![PlanEntry {
                    text: "st\x1b[2Jep".into(),
                    state: PlanState::Running,
                }],
            }),
            Step::Ask(PermissionAsk {
                options: vec![PermissionOption {
                    id: "a".into(),
                    name: "al\x1b[2Jlow".into(),
                    kind: PermissionKind::AllowOnce,
                }],
                ..ask("e2", "ls")
            }),
            pause(60_000),
        ],
        "ask" => vec![
            Step::Ask(ask("p", "rm -rf /tmp/x")),
            tool("p", "shell", ToolStatus::Completed, "done\n"),
            say("thank you"),
        ],
        "long" => {
            let command: String = (0..200).map(|n| format!("echo {n}\n")).collect();
            vec![Step::Ask(ask("p", &command)), say("thank you")]
        }
        "two" => vec![
            Step::Ask(ask("p", "first")),
            Step::Ask(ask("q", "second")),
            say("thank you"),
        ],
        "edit" => {
            let old: String = (1..=20).map(|n| format!("    line {n}\n")).collect();
            let new = old.replace("line 9\n", "line nine, a longer one\n    line 9.5\n");
            let details = ToolPatch {
                title: Some("edit src/main.rs".into()),
                input: Some(vec![]),
                locations: Some(vec![Location {
                    path: "src/main.rs".into(),
                    line: Some(95),
                }]),
                edits: Some(vec![Diff {
                    path: "src/main.rs".into(),
                    old: Some(old),
                    new,
                    is_part: false,
                }]),
                ..ToolPatch::default()
            };
            // Failed ones are not folded.
            let patch = ToolPatch {
                status: Some(ToolStatus::Failed),
                ..details.clone()
            };
            let ask = PermissionAsk {
                question: None,
                from: None,
                details,
                ..ask("d", "")
            };
            let edit = AgentEvent::Tool {
                session: sid(),
                id: ToolId("d".into()),
                patch,
            };
            vec![Step::Ask(ask), Step::Event(edit), say("edited")]
        }
        "markdown" => MARKDOWN
            .split_inclusive(' ')
            .flat_map(|piece| [say(piece), pause(5)])
            .collect(),
        "commands" => {
            let command = |name: &str| AgentCommand {
                name: name.into(),
                description: String::new(),
                hint: None,
            };
            vec![Step::Event(AgentEvent::Commands {
                session: sid(),
                commands: ["compact", "deploy", "evil\x1b[2J"].map(command).into(),
            })]
        }
        "wait" => vec![say("waiting"), pause(60_000)],
        "crash" => vec![say("last words"), Step::Crash],
        _ => vec![say(&format!("you said: {prompt}"))],
    }
}

/// Panics in the main thread when it is asked to.
struct Fragile(ScriptBackend);

impl Backend for Fragile {
    fn submit(&mut self, command: Command) -> Result<(), BackendError> {
        if let Command::Prompt { text, .. } = &command
            && text == "panic"
        {
            panic!("this is a test");
        }
        self.0.submit(command)
    }

    fn shutdown(self: Box<Self>, grace: Duration) {
        Box::new(self.0).shutdown(grace);
    }
}

fn main() {
    let start = |sink| {
        let script: fn(&str) -> Vec<Step> = script;
        let script = ScriptBackend::start(Box::new(script), sink);
        Ok(Box::new(Fragile(script)) as Box<dyn Backend>)
    };
    let options = yach::app::Options {
        cwd: "/work/demo".into(),
        ..yach::app::Options::default()
    };
    if let Err(err) = yach::app::run(Box::new(start), options) {
        eprintln!("yach: {err}");
        std::process::exit(1);
    }
}
