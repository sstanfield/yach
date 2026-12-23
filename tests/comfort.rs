//! Milestone 4 in a terminal: Markdown, changes, finding text, completion, the keys
//! of vi and the configuration file.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use common::tmux::Tmux;

const SIZE: (usize, usize) = (60, 24);

/// The row and column of a text.
fn place(screen: &str, text: &str) -> (usize, usize) {
    let mut rows = screen.lines().enumerate();
    let found = rows.find_map(|(y, row)| Some((y, row[..row.find(text)?].chars().count())));
    found.unwrap_or_else(|| panic!("no {text:?} in:\n{screen}"))
}

/// yach with this configuration file, in a directory with some files.
fn configured(config: &str, args: &str) -> Tmux {
    let yach = env!("CARGO_BIN_EXE_yach");
    let command = format!(
        "cd $XDG_STATE_HOME; mkdir -p config/yach 'a dir'; touch 'a dir/one.rs' two.rs; \
         printf %s '{config}' > config/yach/config.json; {yach} {args}; echo code $?; sleep 60"
    );
    Tmux::new(SIZE, &command)
}

fn agents(editor: &str) -> String {
    let agent = common::example("fake_agent");
    format!(
        r#"{{"agent": "none", "editor": "{editor}",
            "agents": {{"none": ["/no/such/agent"], "fake": ["{agent}", "options"]}}}}"#
    )
}

#[test]
fn markdown_while_it_streams() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("markdown");
    t.wait_for("Done.");
    let screen = t.settled();
    for row in [
        "  # What I found",
        "  The test in parser.rs fails, and only there. Patterns such",
        "  as *.rs stay.",
        "  1. An empty input is not accepted, which is what this item",
        "     says in many more words than fit in a row.",
        "  2. Bold item",
        "  > A quote",
        "  ├───┼───┤",
        "  │ 1 │ 2 │",
        "  ```rust",
        "  let a = **b;",
    ] {
        assert!(screen.lines().any(|l| l == row), "{row:?} in:\n{screen}");
    }
    // What is copied is what the agent wrote.
    let (y, _) = place(&screen, "The test in");
    t.drag((2, y), (31, y));
    t.wait_for("copied");
    assert_eq!(t.clipboard(), "The test in `parser.rs` **fails**, a");
}

#[test]
fn changes_in_a_question_and_after_it() {
    skip_without_tmux!();
    let t = Tmux::demo((60, 30));
    t.prompt("edit");
    let screen = t.wait_for("Allow this?");
    for part in ["path: src/main.rs", "-     line 9", "+     line 9.5"] {
        assert!(screen.contains(part), "{part:?} in:\n{screen}");
    }
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["1"]);
    let screen = t.wait_for("edited");
    for row in [
        "  102       line 8",
        "  103 -     line 9",
        "  103 +     line nine, a longer one",
        "  104 +     line 9.5",
        "  105       line 10",
    ] {
        assert!(screen.lines().any(|l| l == row), "{row:?} in:\n{screen}");
    }
    assert!(screen.contains("(5 lines without changes)"), "{screen}");
}

/// Requirement S2: an answer that is not on the screen is none.
#[test]
fn a_question_in_a_tiny_window() {
    skip_without_tmux!();
    let t = Tmux::demo((30, 5));
    t.prompt("edit");
    let screen = t.wait_for("1. Allow once");
    assert!(!screen.contains("2. Reject"), "{screen}");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["2"]);
    // Cut off, there is not much room.
    t.wait_for("│ make");
    t.resize((30, 6));
    t.wait_for("2. Reject");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["2"]);
    t.wait_for("● idle");
}

/// The exit condition: also in blocks that are folded.
#[test]
fn find() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    // Its thought is folded, and says "I should too".
    t.prompt("hello");
    t.wait_for("wide characters");
    t.prompt("count 100");
    t.wait_for("line 99");
    t.settled();
    assert!(!t.screen().contains("should too"));
    t.prompt("/find SHOULD");
    t.wait_for("SHOULD is not in the transcript");
    t.prompt("/find should");
    let screen = t.wait_for("1 of 1, n up");
    assert!(screen.contains("I should too."), "{screen}");
    t.keys(&["Escape"]);
    t.wait_for("● idle │ /work");
    // Not hidden by the message before it.
    t.prompt("/find SHOULD");
    t.wait_for("SHOULD is not");
    t.prompt("/find should");
    let start = Instant::now();
    t.wait_for("1 of 1");
    assert!(start.elapsed() < Duration::from_secs(2));
    t.keys(&["Escape"]);
    // Together with the next key it would be Alt.
    t.wait_for("● idle │ /work");

    t.prompt("/find line 1");
    // 1, 10 to 19.
    t.wait_for("11 of 11");
    t.keys(&["n"]);
    assert!(t.wait_for("10 of 11").contains("line 18"));
    t.keys(&["N"]);
    t.wait_for("11 of 11");
    t.keys(&["N"]);
    t.wait_for("1 of 11");
    t.keys(&["n"]);
    t.wait_for("11 of 11");
    t.keys(&["C-c"]);
    t.prompt("/find");
    t.wait_for("use /find TEXT");
}

#[test]
fn completion() {
    skip_without_tmux!();
    let t = configured(&agents("emacs"), "--agent fake");
    t.wait_for("● idle");
    t.typed("/sess");
    t.keys(&["Tab"]);
    t.wait_for("> /sessions");
    t.keys(&["C-c"]);
    // More than one: a list, and the next Tab takes the first one.
    t.typed("/mod");
    t.keys(&["Tab"]);
    t.wait_for("> /mode");
    t.keys(&["Tab"]);
    let screen = t.wait_for("/model");
    assert!(
        screen.contains("● idle"),
        "the status line stays:\n{screen}"
    );
    t.keys(&["C-c"]);
    // Files of the session's directory.
    t.typed("look at tw");
    t.keys(&["Tab"]);
    t.wait_for("> look at two.rs");
    t.keys(&["C-c"]);
    t.typed("a");
    t.keys(&["Tab"]);
    t.wait_for(r"> a\ dir/");
    t.keys(&["Tab"]);
    t.wait_for(r"> a\ dir/one.rs");
    // A file whose name could move the cursor is left out.
    std::fs::write(t.state.join("zz\x1b[2Jx"), "").unwrap();
    t.keys(&["C-c"]);
    t.typed("zz");
    t.keys(&["Tab"]);
    assert!(t.settled().contains("> zz\n"));

    let t = Tmux::demo(SIZE);
    t.prompt("commands");
    t.wait_for("● idle");
    t.typed("/dep");
    t.keys(&["Tab"]);
    t.wait_for("> /deploy");
    t.keys(&["C-c"]);
    t.typed("/ev");
    t.keys(&["Tab"]);
    assert!(t.settled().contains("> /ev\n"));
}

#[test]
fn keys_of_vi() {
    skip_without_tmux!();
    let t = configured(&agents("vi"), "-a fake");
    t.wait_for("i>");
    t.wait_for("● idle");
    t.typed("hello xx");
    t.keys(&["Escape"]);
    t.wait_for("n> hello xx");
    t.typed("db");
    t.typed("x");
    t.wait_for("n> hello\n");
    t.typed("Ahi");
    t.wait_for("i> hello hi");
    t.keys(&["Escape"]);
    t.typed("xx");
    // It sends in this mode too, and starts to insert again.
    t.keys(&["Enter"]);
    t.wait_for("hello there");
    t.wait_for("i>");
    t.keys(&["Up"]);
    t.wait_for("> hello");
    // Esc is for the editor first, and stops the agent only in normal mode.
    t.keys(&["C-c"]);
    t.prompt("slow");
    t.wait_for("tick");
    t.typed("a");
    t.wait_for("i> a");
    t.keys(&["Escape"]);
    let screen = t.wait_for("n> a");
    assert!(!screen.contains("press Esc"), "{screen}");
    t.keys(&["Escape"]);
    t.wait_for("press Esc again");
    t.keys(&["Escape"]);
    t.wait_for("cancelled");
}

/// Exit condition: a second agent, and the summary says how to get it back.
#[test]
fn agents_of_the_configuration() {
    skip_without_tmux!();
    let t = configured(&agents("emacs"), "--agent fake");
    t.wait_for("● idle");
    t.prompt("hello");
    t.wait_for("hello there");
    t.keys(&["C-d"]);
    let screen = t.wait_for("code 0");
    assert!(screen.contains("yach --resume s1 --agent fake"), "{screen}");

    let t = configured(&agents("emacs"), "");
    let screen = t.wait_for("code 1");
    assert!(screen.contains("/no/such/agent"), "{screen}");
    let t = configured(&agents("emacs"), "--agent nobody");
    let screen = t.wait_for("code 1").replace('\n', "");
    assert!(screen.contains("there is no agent \"nobody\""), "{screen}");
}

/// Exit condition: file, line and key.
#[test]
fn a_wrong_configuration() {
    skip_without_tmux!();
    let t = configured("{\n\"agent\": \"goose\",\n\"edtor\": \"vi\"\n}", "");
    let screen = t.wait_for("code 1").replace('\n', "");
    assert!(
        screen.contains("config/yach/config.json, line 3: \"edtor\""),
        "{screen}"
    );
    let t = configured("nonsense", "--version");
    t.wait_for("code 0");
}
