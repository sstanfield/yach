//! The interface in a real terminal (tmux), with the demo agent. The names in the
//! comments are the requirements in docs/DESIGN.md.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use common::tmux::{self, Tmux, demo_path};

const SIZE: (usize, usize) = (80, 24);

/// Without tmux these tests fail, unless the person who runs them says it is fine.
/// The row with this text.
fn find(screen: &str, text: &str) -> usize {
    let row = screen.lines().position(|row| row.contains(text));
    row.unwrap_or_else(|| panic!("no {text:?} in:\n{screen}"))
}

/// T1: typing while output arrives, and every line once and in order.
fn stream_and_type(size: (usize, usize)) {
    let t = Tmux::demo(size);
    t.prompt("stream 1000");
    let typed = "the quick brown fox jumps over the lazy dog, twice ";
    let mut while_it_streams = 0;
    for c in typed.chars() {
        t.typed(&c.to_string());
        while_it_streams += usize::from(t.screen().contains("working"));
    }
    // Not all of it on a slow machine.
    assert!(while_it_streams > 5, "{while_it_streams}");
    let is_last = |s: &str| s.contains("line 999") && s.contains("idle");
    t.wait("the last line", is_last);
    let screen = t.settled();
    // The prompt can be on several rows.
    let at = find(&screen, "> the quick");
    let shown: String = screen.lines().skip(at).collect();
    let squeeze = |s: &str| s.replace(' ', "");
    assert!(squeeze(&shown).contains(&squeeze(typed)), "{shown}");
    t.keys(&["C-o"]);
    t.keys(&["y"]);
    t.wait_for("copied");
    let expected: Vec<String> = (0..1000).map(|n| format!("line {n}")).collect();
    assert!(t.clipboard() == expected.join("\n"), "lines are missing");
}

#[test]
fn stream_and_type_80x24() {
    skip_without_tmux!();
    stream_and_type((80, 24));
}

#[test]
fn stream_and_type_40x12() {
    skip_without_tmux!();
    stream_and_type((40, 12));
}

/// T2: after a resize the screen is the same as drawn from nothing.
#[test]
fn resize_is_like_new() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    for prompt in ["hello", "count 40", "tools"] {
        t.prompt(prompt);
        t.settled_without_clock();
    }
    t.keys(&["C-c"]);
    t.wait_for("idle");
    t.typed("some text that is long enough to need more than one row in a small window");
    let mut seed = 5_usize;
    for round in 0..20 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let size = (20 + (seed >> 33) % 100, 5 + (seed >> 43) % 35);
        t.resize(size);
        if round % 3 == 0 {
            t.keys(&["PageUp"]);
        }
        // On a busy machine a drawing can stop in the middle for longer than that takes.
        let whole = || {
            t.wait_for("idle");
            t.settled()
        };
        let mut resized = whole();
        while !resized.contains("idle") {
            resized = whole();
        }
        t.keys(&["C-l"]);
        assert_eq!(whole(), resized, "{size:?}");
    }
    let sent = Sent::new(&t);
    t.keys(&["C-l"]);
    t.wait("a new drawing", |_| sent.text().contains("\x1b[2J"));
}

/// Many terminals cut rows off when they get smaller, also when they have the old
/// size again before yach looks. tmux keeps them, so this looks at what is sent.
#[test]
fn quick_resize_is_drawn_again() {
    skip_without_tmux!();
    // With a shell between them: tmux wakes its own children when they stop.
    let t = Tmux::new(SIZE, &format!("{}; true", demo_path()));
    t.wait_for("idle");
    t.prompt("hello");
    t.wait_for("marks");
    let before = t.settled();
    let sent = Sent::new(&t);
    // Stopped, so that it sees only the last size. tmux passes on a second size
    // after a quarter of a second.
    let shell = t.variable("pane_pid");
    let signal = |name: &str| {
        let mut pkill = std::process::Command::new("pkill");
        let done = pkill.args([name, "-P", &shell]).status();
        assert!(done.unwrap().success());
    };
    signal("-STOP");
    t.wait("it to stop", |_| {
        let mut ps = std::process::Command::new("ps");
        let out = ps.args(["-ax", "-o", "ppid=,stat="]).output().unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        let mut processes = out.lines().map(|line| line.split_whitespace());
        processes.any(|mut p| p.next() == Some(&*shell) && p.next().unwrap().starts_with('T'))
    });
    t.resize((30, 24));
    std::thread::sleep(Duration::from_millis(400));
    t.resize(SIZE);
    std::thread::sleep(Duration::from_millis(400));
    signal("-CONT");
    t.wait("a new drawing", |_| {
        let sent = sent.text();
        sent.contains("\x1b[2J") && sent.contains("longer answer")
    });
    assert_eq!(t.settled(), before);
}

/// Everything the program sends to the terminal from now on.
struct Sent(std::path::PathBuf);

impl Sent {
    fn new(t: &Tmux) -> Self {
        let name = format!(
            "yach-sent-{}-{}",
            std::process::id(),
            t.variable("pane_pid")
        );
        let file = std::env::temp_dir().join(name);
        t.run(&["pipe-pane", "-O", &format!("cat > '{}'", file.display())]);
        Self(file)
    }

    fn text(&self) -> String {
        // Not there before the first byte.
        let bytes = std::fs::read(&self.0).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl Drop for Sent {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Tmux {
    /// As settled, but the time of a running turn may go on.
    fn settled_without_clock(&self) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// T3: the terminal is as before, however it ends.
fn restores(end: impl Fn(&Tmux), expected: &str) {
    let demo = demo_path();
    // Without a state that macOS sets by itself if something typed was not read yet.
    let stty = "echo stty $(stty -a | sed 's/-*pendin//' | cksum)";
    let command = format!("{stty}; {demo}; echo code $?; {stty}; sleep 60");
    let t = Tmux::new(SIZE, &command);
    t.wait_for("idle");
    for flag in ["alternate_on", "mouse_any_flag"] {
        assert_eq!(t.variable(flag), "1", "{flag}");
    }
    // tmux before 3.7 does not know this one, and Ubuntu 24.04 has 3.4.
    let paste = t.variable("bracket_paste_flag");
    assert!(["1", ""].contains(&paste.as_str()), "{paste}");
    let sent = Sent::new(&t);
    end(&t);
    let screen = t.wait_for("code ");
    assert!(screen.contains(expected), "{screen}");
    let screen = t.settled();
    for flag in ["alternate_on", "mouse_any_flag"] {
        assert_eq!(t.variable(flag), "0", "{flag}");
    }
    let sent = sent.text();
    let last = sent.rfind("\x1b[?2004").and_then(|at| sent.get(at + 7..));
    assert!(last.is_some_and(|rest| rest.starts_with('l')), "{sent:?}");
    assert_eq!(t.variable("cursor_flag"), "1");
    let settings: Vec<&str> = screen.lines().filter(|r| r.contains("stty ")).collect();
    assert_eq!(settings.len(), 2, "{screen}");
    assert_eq!(settings[0], settings[1]);
}

#[test]
fn restores_after_ctrl_d() {
    skip_without_tmux!();
    restores(|t| t.keys(&["C-d"]), "code 0");
}

#[test]
fn restores_after_ctrl_c() {
    skip_without_tmux!();
    let twice = |t: &Tmux| {
        t.keys(&["C-c"]);
        t.wait_for("again to quit");
        t.keys(&["C-c"]);
    };
    restores(twice, "code 0");
}

#[test]
fn restores_after_a_panic() {
    skip_without_tmux!();
    restores(|t| t.prompt("panic"), "this is a test");
}

#[test]
fn restores_after_the_agent_crashed() {
    skip_without_tmux!();
    let crash = |t: &Tmux| {
        t.prompt("crash");
        t.wait_for("disconnected");
        // It is still usable.
        t.typed("abc");
        t.wait_for("> abc");
        t.keys(&["C-c"]);
        t.keys(&["C-d"]);
    };
    restores(crash, "code 0");
}

/// The queue of events is full, and a thread waits to put a key into it.
#[test]
fn quits_during_a_flood() {
    skip_without_tmux!();
    let quit = |t: &Tmux| {
        t.prompt("flood 5000000");
        t.wait("the flood", |s| {
            s.contains("working") && s.contains("line ")
        });
        let pid = t.variable("pane_pid");
        for _ in 0..10 {
            t.bytes(&[b'x'; 200]);
        }
        let mut pkill = std::process::Command::new("pkill");
        assert!(
            pkill
                .args(["-TERM", "-P", &pid])
                .status()
                .unwrap()
                .success()
        );
        // Not many: what comes after the end is shown by the terminal itself, and must not
        // move the lines away that are compared.
        for _ in 0..10 {
            t.bytes(&[b'x'; 20]);
        }
    };
    restores(quit, "code 0");
}

#[test]
fn restores_after_signals() {
    skip_without_tmux!();
    for signal in ["TERM", "HUP"] {
        let kill = |t: &Tmux| {
            let pid = t.variable("pane_pid");
            let mut pkill = std::process::Command::new("pkill");
            let done = pkill.args([&format!("-{signal}"), "-P", &pid]).status();
            assert!(done.unwrap().success());
        };
        restores(kill, "code 0");
    }
}

/// T5
#[test]
fn a_long_prompt_leaves_room() {
    skip_without_tmux!();
    for size in [(80, 24), (40, 12), (30, 7)] {
        let t = Tmux::demo(size);
        t.prompt("count 50");
        t.wait_for("line 49");
        for n in 0..40 {
            t.typed(&format!("row {n}"));
            t.bytes(b"\n");
        }
        t.typed("the end");
        let screen = t.wait_for("the end");
        let rows: Vec<&str> = screen.lines().collect();
        assert!(rows[size.1 - 1].contains("idle"), "{screen}");
        // At least three rows of the transcript, with its end, and the line.
        assert!(find(&screen, "───") >= 3, "{screen}");
        find(&screen, "line 49");
        assert_eq!(t.variable("cursor_y"), (size.1 - 2).to_string());
        // Up to the start of the text.
        t.keys(&["-N", "45", "Up"]);
        let screen = t.wait_for("> row 0");
        assert!(screen.lines().nth(size.1 - 1).unwrap().contains("idle"));
    }
}

/// T6
#[test]
fn a_tiny_window() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("count 5");
    t.wait_for("line 4");
    t.typed("text");
    for size in [(19, 10), (40, 4), (5, 2), (1, 1)] {
        t.resize(size);
        t.wait("the message", |s| s.starts_with('w') && !s.contains("line"));
        // Input is still possible.
        t.typed("x");
    }
    t.resize(SIZE);
    let screen = t.wait_for("> textxxxx");
    assert!(screen.contains("line 4"), "{screen}");
}

/// S1
#[test]
fn control_sequences_are_text() {
    skip_without_tmux!();
    let t = Tmux::demo((90, 40));
    let title = t.variable("pane_title");
    t.run(&["set-buffer", "untouched"]);
    t.prompt("evil");
    let screen = t.wait_for("-rf \u{fffd}txt");
    assert!(screen.contains("❯ evil"), "nothing was cleared:\n{screen}");
    assert!(
        screen.contains("rm \u{fffd}[1A\u{fffd}[2K-rf \u{fffd}txt"),
        "{screen}"
    );
    assert!(screen.contains("a\u{fffd}b\u{fffd}[5m"), "{screen}");
    // Everywhere else that shows what an agent says.
    let evil = |text: &str| text.replace('^', "\u{fffd}[2J");
    let screen = t.wait_for(&evil("al^low"));
    for text in ["st^ep", "hel^per", "mo^del"] {
        assert!(screen.contains(&evil(text)), "{text}:\n{screen}");
    }
    t.keys(&["C-c"]);
    t.wait_for("● idle");
    t.prompt("/model");
    let screen = t.wait_for(&evil("de^tail"));
    let count = screen.matches(&evil("mo^del")).count();
    assert_eq!(count, 2, "in the list and the status line:\n{screen}");
    t.keys(&["Escape"]);
    t.wait("the end of the list", |s| !s.contains(&evil("de^tail")));
    t.prompt("/agents");
    t.wait_for("Agents: choose one");
    t.keys(&["Down", "Enter"]);
    let screen = t.wait_for("viewing a subagent");
    assert!(screen.contains(&evil("hel^per")), "{screen}");
    assert_eq!(t.variable("pane_title"), title);
    assert_eq!(t.clipboard(), "untouched");
}

/// M1 and M2: the mouse, and the same with keys.
#[test]
fn select_and_copy() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("hello");
    let screen = t.wait_for("marks");
    let first = find(&screen, "Hello!");
    t.drag((9, first), (8, first + 3));
    t.wait_for("copied");
    let expected = "This is a longer answer, so that it has to be wrapped in a window of the \
                    usual size.\n\nIt has ";
    assert_eq!(t.clipboard(), expected);
    // Twice for a word, three times for the line.
    let at = (36, first + 3);
    assert!(screen.lines().nth(at.1).unwrap().contains("marks"));
    t.click(at);
    t.click(at);
    t.wait("the word", |_| t.clipboard() == "marks");
    // So that it does not count as the third one.
    std::thread::sleep(Duration::from_millis(500));
    for _ in 0..3 {
        t.click(at);
    }
    t.wait("the line", |_| {
        t.clipboard()
            .starts_with("It has wide characters (漢字), marks (e\u{301})")
    });

    // With keys: browse, select with the caret.
    t.keys(&["C-o"]);
    t.wait_for("y copy");
    t.keys(&["v"]);
    t.wait_for("marks the start");
    t.keys(&[
        "Right", "Right", "Space", "Right", "Right", "Right", "Down", "Enter",
    ]);
    t.wait("the selection", |_| t.clipboard().starts_with("llo! This"));
    assert!(
        t.clipboard().ends_with("window of the us"),
        "{}",
        t.clipboard()
    );
}

/// M2: folding, scrolling and the button, with the mouse and with keys.
#[test]
fn fold_and_scroll() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("hello");
    let closed = t.wait_for("marks");
    let row = find(&closed, "▸ thought");
    t.click((5, row));
    let open = t.wait_for("I should too.");
    assert_eq!(find(&open, "▾ thought"), row);
    t.click((0, row));
    t.wait("it to close", |s| s == closed);
    // The same with keys.
    t.keys(&["C-o", "Up", "Enter"]);
    t.wait_for("I should too.");
    t.keys(&["Enter"]);
    t.wait("it to close", |s| !s.contains("I should too."));
    t.keys(&["Escape"]);
    t.wait("the mode to end", |s| !s.contains("y copy"));

    t.prompt("count 100");
    t.wait("the end", |s| s.contains("line 99") && s.contains("idle"));
    let end = t.settled();
    for _ in 0..3 {
        t.mouse(64, (5, 5), 'M');
    }
    // Three events of three rows each.
    t.wait("nine rows up", |s| {
        s.contains("line 92") && !s.contains("line 93")
    });
    for _ in 0..3 {
        t.mouse(65, (5, 5), 'M');
    }
    t.wait("the end", |s| s == end);
    t.keys(&["PageUp"]);
    let up = t.wait_for("more");
    let button = up.lines().position(|r| r.contains("more")).unwrap();
    t.click((75, button));
    t.wait("the end", |s| s == end);
    t.keys(&["C-Home"]);
    t.wait_for("❯ hello");
    t.keys(&["C-End"]);
    t.wait("the end", |s| s == end);
}

/// Selecting past the edge scrolls.
#[test]
fn drag_past_the_edge() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("count 100");
    t.wait_for("line 99");
    let last = find(&t.screen(), "line 99");
    t.mouse(0, (6, last), 'M');
    t.mouse(32, (2, 0), 'M');
    t.wait_for("line 50");
    t.mouse(0, (2, 0), 'm');
    t.wait_for("copied");
    let copied = t.clipboard();
    let lines: Vec<&str> = copied.lines().collect();
    assert!(lines.len() > 45, "{copied}");
    assert_eq!(lines.last(), Some(&"line "));
}

#[test]
fn click_moves_the_cursor() {
    skip_without_tmux!();
    let t = Tmux::demo((40, 12));
    t.typed("one two three");
    t.bytes(b"\n");
    t.typed("four five six");
    let screen = t.wait_for("six");
    let row = find(&screen, "one two");
    t.click((6, row));
    t.typed("X");
    t.wait_for("one Xtwo");
    // Past the end of a line.
    t.click((35, row));
    t.typed("Y");
    t.wait_for("threeY");
    t.click((30, row + 1));
    t.typed("Z");
    t.wait_for("sixZ");
}

/// M3: a flood of mouse events in pieces, none of it is typed.
#[test]
fn mouse_events_in_pieces() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    // The answer of a terminal with the kitty protocol: then yach waits longer for the rest of a
    // sequence. Each piece is a program that has to start, and a busy machine takes its time.
    t.bytes(b"\x1b[?0u");
    t.prompt("count 60");
    t.wait_for("line 59");
    let mut all = Vec::new();
    for n in 0..3000_usize {
        let (x, y) = (1 + n % 79, 1 + n % 20);
        let (button, kind) = [(0, 'M'), (32, 'M'), (0, 'm'), (64, 'M'), (65, 'M')][n % 5];
        all.extend(format!("\x1b[<{button};{x};{y}{kind}").bytes());
    }
    for piece in all.chunks(100) {
        t.bytes(piece);
    }
    t.typed("done");
    let screen = t.wait_for("done");
    assert_eq!(screen.lines().nth(22), Some("> done"), "{screen}");
}

/// M3: pieces that arrive slowly, as over a bad connection.
#[test]
fn mouse_events_in_slow_pieces() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.wait_for("idle");
    let slowly = |pieces: &[&[u8]]| {
        for piece in pieces {
            t.bytes(piece);
            std::thread::sleep(Duration::from_millis(220));
        }
    };
    slowly(&[b"\x1b[<64;1", b"0;", b"5M"]);
    // With the kitty protocol Esc alone is never the key. tmux does not answer the
    // question about it, so the test does.
    t.bytes(b"\x1b[?0u");
    slowly(&[b"\x1b", b"[<64;10;5M"]);
    t.typed("done");
    let screen = t.wait_for("done");
    assert_eq!(screen.lines().nth(22), Some("> done"), "{screen}");
}

/// The editor turns the mouse off when it draws, that must not get through.
#[test]
fn the_mouse_stays_on() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    assert_eq!(t.variable("mouse_any_flag"), "1");
    t.typed("abc");
    t.prompt(" and more");
    t.wait_for("you said");
    assert_eq!(t.variable("mouse_any_flag"), "1");
}

/// A line between the transcript and the prompt, if there is room.
#[test]
fn a_line_above_the_prompt() {
    skip_without_tmux!();
    for (size, row) in [((80, 24), Some(21)), ((30, 6), Some(3)), ((30, 5), None)] {
        let t = Tmux::demo(size);
        let screen = t.settled();
        let line = "─".repeat(size.0);
        assert_eq!(screen.lines().position(|r| r == line), row, "{screen}");
        if let Some(row) = row {
            // It is no text: nothing is selected and the prompt stays.
            t.click((3, row));
            t.typed("ab");
            t.wait_for("> ab");
        }
    }
}

/// The end of a turn, and the status line with the mouse and with keys.
#[test]
fn the_status_line_can_be_used() {
    skip_without_tmux!();
    let t = Tmux::demo((100, 30));
    t.prompt("work");
    let screen = t.wait_for("context 5.1k");
    let end = "2 tools · 9.9k tokens (9.7k in, 180 out) · 0.25 USD · context 5.1k of 128k (3%)";
    assert!(screen.contains(end), "{screen}");
    // Copying with keys starts at the answer.
    t.keys(&["C-o"]);
    t.wait_for("y copy");
    t.keys(&["y"]);
    t.wait("the answer", |_| t.clipboard() == "Both are fine.");
    // The message is over.
    let click = |name: &str| {
        let screen = t.wait("the field", |s| {
            let last = s.lines().last().unwrap_or_default();
            last.contains(name) && !last.contains("copied") && !last.contains("Esc")
        });
        let last = screen.lines().last().unwrap().to_string();
        let column = last[..last.find(name).unwrap()].chars().count();
        t.click((column + 1, 29));
    };
    click("ctx 3%");
    t.wait_for("ctx 3% 5.1k of 128k");
    click("ctx 3%");
    t.wait("only the share", |s| !s.contains("ctx 3% 5.1k"));
    click("large");
    t.wait_for("> large");
    t.wait_for("  small");
    t.keys(&["Escape"]);
    t.wait("the list to close", |s| !s.contains("  small"));
    click("effort high");
    t.wait_for("> high");
    t.keys(&["Escape"]);
    t.wait("the list to close", |s| !s.contains("> high"));
    // The same with keys.
    t.prompt("/effort");
    t.wait_for("> high");
    t.keys(&["Escape"]);
    t.wait("the list to close", |s| !s.contains("> high"));
    t.prompt("/status");
    t.wait_for("> Context  5.1k of 128k (3%), 0.25 USD");
    t.keys(&["Enter"]);
    t.wait_for("ctx 3% 5.1k of 128k");
    // Copies the whole path.
    click("/work/demo");
    t.wait("the directory", |_| t.clipboard() == "/work/demo");
}

/// Columns are aligned and wrap, and copying gives the source.
#[test]
fn a_table() {
    skip_without_tmux!();
    let t = Tmux::demo((60, 24));
    t.prompt("table");
    let screen = t.wait_for("That is all.");
    let expected = "
  │ Name           │ Count │ What it is                    │
  ├────────────────┼───────┼───────────────────────────────┤
  │ a.rs           │     7 │ short                         │
  │ much_longer.rs │  1234 │ one that says a lot more, so  │
  │                │       │ that it does not fit into one │
  │                │       │ row of the window             │
";
    assert!(screen.contains(expected), "{screen}");
    let row = find(&screen, "a.rs");
    t.drag((0, row), (59, row));
    t.wait("the source", |_| {
        t.clipboard().trim_end() == "| `a.rs` | 7 | **short** |"
    });
    // A cell that wraps, without what is next to it.
    t.drag((29, row + 1), (45, row + 3));
    let cell = "one that says a lot more, so that it does not fit into one row of the window";
    t.wait("the cell", |_| t.clipboard() == cell);
    // It is laid out again.
    t.resize((100, 24));
    t.wait_for("so that it does not fit into one row of the │\n");
    t.resize((36, 24));
    t.wait_for("│ much_longer.r │  1234 │ one    │\n");
    t.resize((24, 24));
    t.wait_for("| Name | Count |");
}

/// A click on the plan shows it, wherever the view is.
#[test]
fn click_the_plan() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("count 100");
    t.wait("the end", |s| s.contains("line 99") && s.contains("idle"));
    t.prompt("plan");
    t.wait_for("plan 1/3");
    t.keys(&["C-Home"]);
    let screen = t.wait_for("❯ count 100");
    assert!(!screen.contains("] fix it"), "{screen}");
    let last = screen.lines().last().unwrap().to_string();
    let column = last[..last.find("plan").unwrap()].chars().count();
    t.click((column, 23));
    // Its mark turns.
    t.wait_for("] fix it");
}

/// More than the line at the start: also how it was built.
#[test]
fn the_version_is_shown() {
    skip_without_tmux!();
    let t = Tmux::demo((120, 30));
    t.prompt("/version");
    let screen = t.wait_for("debug build");
    let version = concat!("yach ", env!("CARGO_PKG_VERSION"));
    assert_eq!(screen.matches(version).count(), 2, "{screen}");
}

/// Hidden thoughts leave nothing behind, not for the keyboard and not in what is
/// copied.
#[test]
fn thoughts_can_be_hidden() {
    skip_without_tmux!();
    let t = Tmux::demo((100, 30));
    t.prompt("work");
    let before = t.wait_for("context 5.1k");
    assert_eq!(before.matches("▸ thought").count(), 2, "{before}");
    t.prompt("/thinking");
    let screen = t.wait_for("thoughts are hidden");
    assert!(!screen.contains("▸ thought"), "{screen}");
    // The tools stay together.
    assert_eq!(find(&screen, "b.rs"), find(&screen, "a.rs") + 1, "{screen}");
    t.prompt("/find look at it first");
    t.wait_for("is not in the transcript");
    t.keys(&["C-o", "Up", "Up"]);
    t.wait_for("y copy");
    t.keys(&["y"]);
    t.wait("the first tool", |_| t.clipboard() == "read a.rs\na");
    let (top, bottom) = (find(&screen, "❯ work"), find(&screen, "Both are"));
    t.drag((2, top), (5, bottom));
    t.wait("the selection", |_| t.clipboard().ends_with("Both"));
    assert!(!t.clipboard().contains("thought"), "{}", t.clipboard());
    t.prompt("/thinking on");
    let screen = t.wait_for("thoughts are shown");
    assert_eq!(screen.matches("▸ thought").count(), 2, "{screen}");
}

#[test]
fn new_lines_and_paste() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.typed("a");
    t.bytes(b"\n");
    t.typed("b");
    t.bytes(b"\x1b\r");
    t.typed("c");
    // Marked as pasted, with an escape sequence in it.
    t.bytes(b"\x1b[200~d\re\x1b[31mf\x1b[201~");
    // The first line has the id of the commit, so a few letters could be there already.
    let screen = t.wait_for("e\u{fffd}[31mf");
    let at = find(&screen, "> a");
    let rows: Vec<&str> = screen.lines().skip(at).take(4).map(str::trim).collect();
    assert_eq!(rows[..3], ["> a", "b", "cd"], "{screen}");
    assert_eq!(rows[3], "e\u{fffd}[31mf", "{screen}");
    t.keys(&["Enter"]);
    t.wait_for("you said: a");
    // Up gets it back.
    t.keys(&["Up"]);
    t.wait("the prompt again", |s| {
        s.matches("e\u{fffd}[31mf").count() == 3
    });
}

/// M5: a terminal that does not mark pasted text. Its newlines do not send.
#[test]
fn unmarked_paste() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.bytes(b"first\rsecond\rthird");
    let screen = t.wait_for("third");
    assert!(!screen.contains("you said"), "{screen}");
    assert!(!screen.contains("firstsecond"), "{screen}");
    t.keys(&["Enter"]);
    t.wait_for("you said: first");

    // Longer than what is read at once, with an Enter wherever that ends.
    let t = Tmux::demo(SIZE);
    t.run(&["set-buffer", &format!("start{}the end", "\n".repeat(700))]);
    t.run(&["paste-buffer"]);
    // The prompt would be out of sight.
    let screen = t.wait_for("the end");
    assert!(screen.contains("● idle"), "{screen}");
}

/// S2: what was typed before a question is no answer.
#[test]
fn typing_ahead_approves_nothing() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("ask");
    t.typed("111111");
    let screen = t.wait_for("Allow this?");
    assert!(screen.contains("rm -rf /tmp/x"), "{screen}");
    t.keys(&["Enter"]);
    std::thread::sleep(Duration::from_millis(400));
    assert!(t.screen().contains("needs approval"), "Enter is no answer");
    // A number in a text that somebody types, long after the question came.
    for _ in 0..5 {
        t.typed("step 1 ");
        std::thread::sleep(Duration::from_millis(150));
    }
    let screen = t.wait_for("wait a moment and press one number");
    assert!(screen.contains("needs approval"), "typed text is no answer");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["2"]);
    t.wait_for("thank you");

    // With the mouse, and the next request waits.
    t.keys(&["C-c"]);
    t.prompt("two");
    let screen = t.wait_for("command: first");
    std::thread::sleep(Duration::from_millis(350));
    t.click((5, find(&screen, "2. Reject")));
    t.wait_for("command: second");
    // The second click of a double click comes too soon.
    t.click((5, find(&screen, "2. Reject")));
    assert!(t.screen().contains("needs approval"));
    t.keys(&["C-c"]);
    t.wait_for("cancelled");
}

/// Every state and field of the status line.
#[test]
fn status_line() {
    skip_without_tmux!();
    let t = Tmux::demo((120, 24));
    t.wait_for("● idle │ /work/demo");
    t.prompt("tools");
    t.wait_for("working");
    t.wait_for("agents 1 │ tasks 2 │ ctx 40% │ 0.42 USD │ auto │ demo-1 │ /work/demo");
    t.prompt("plan");
    t.wait_for("queued 1");
    t.keys(&["C-c"]);
    // It comes back to be edited.
    t.wait_for("> plan");
    t.wait_for("● idle");
    t.keys(&["Enter"]);
    t.wait_for("plan 0/3");
    t.wait_for("plan 1/3");
    t.keys(&["C-c"]);
    t.wait_for("● idle");
    // One that was looked at while the work ended does not go on by itself.
    t.prompt("tools");
    t.wait_for("working");
    t.prompt("later");
    t.wait_for("queued 1");
    t.keys(&["Up"]);
    t.wait_for("not queued any more");
    t.keys(&["C-c"]);
    t.wait_for("● idle");
    t.keys(&["Down"]);
    t.wait_for("that prompt was not sent");
    t.prompt("ask");
    t.wait_for("needs approval");
    t.keys(&["C-c"]);
    t.wait_for("● idle");
    t.prompt("crash");
    t.wait_for("disconnected");
}

/// Where to click for a text in the last row.
fn field(t: &Tmux, name: &str) -> (usize, usize) {
    let screen = t.screen();
    let (y, line) = screen.lines().enumerate().last().unwrap();
    let before = &line[..line.find(name).unwrap()];
    (before.chars().count(), y)
}

fn first_row(screen: &str) -> &str {
    screen.lines().next().unwrap()
}

/// M8: the numbers lead to a list, and from there to one agent or task alone. It is always
/// clear which one is on the screen, and how to get back.
#[test]
fn watch_agents_and_tasks() {
    skip_without_tmux!();
    let t = Tmux::demo((100, 24));
    t.prompt("helpers");
    // The helper works, the command waits for it.
    t.wait_for("agents 2 │ tasks 2");
    // A list also with only one of them, since the main one is a choice too.
    t.click(field(&t, "agents 2"));
    let screen = t.wait_for("Agents: choose one");
    assert!(screen.contains("main  you are here, works"), "{screen}");
    assert!(screen.contains(": read file"), "{screen}");
    t.typed("parser");
    t.keys(&["Enter"]);
    let screen = t.wait_for("❯ Find the parser.");
    let bar = first_row(&screen);
    assert!(
        bar.contains("SUBAGENT  Helper: Find the parser"),
        "{screen}"
    );
    assert!(bar.contains("works") && bar.contains("Esc: back to main"));
    assert!(screen.contains("what you type goes to main"), "{screen}");
    assert!(screen.contains("viewing a subagent"), "{screen}");
    assert!(!screen.contains("❯ helpers"), "{screen}");
    // It goes on, and the screen with it.
    t.wait_for("read file 22");
    t.keys(&["C-Home"]);
    t.wait("its start", |s| {
        s.contains("❯ Find the parser.") && !s.contains("read file 25")
    });
    // Back, and the agent does not stop for that.
    t.keys(&["Escape"]);
    let screen = t.wait_for("❯ helpers");
    assert!(!screen.contains("SUBAGENT") && !screen.contains("viewing"));
    assert!(!screen.contains("again to stop"), "{screen}");

    // A task that is no agent, and a click on the bar.
    t.click(field(&t, "tasks 2"));
    t.wait_for("cargo test  waits");
    t.typed("cargo");
    t.keys(&["Enter"]);
    let screen = t.wait_for("viewing a task");
    assert!(first_row(&screen).contains("TASK  cargo test"), "{screen}");
    t.click((5, 0));
    t.wait("main", |s| !s.contains("viewing a task"));

    // With the keyboard. A prompt goes to the main agent, and the screen too.
    t.prompt("/agents");
    t.wait_for("Agents: choose one");
    t.keys(&["Down", "Enter"]);
    t.wait_for("viewing a subagent");
    t.prompt("hello");
    let screen = t.wait_for("❯ (queued) hello");
    assert!(!screen.contains("viewing"), "{screen}");
    t.keys(&["C-c"]);
}

/// M8: one that has ended can still be looked at, with folding, copying and the mouse as
/// in the main view.
#[test]
fn watch_one_that_has_ended() {
    skip_without_tmux!();
    let t = Tmux::demo((100, 24));
    t.prompt("helpers done");
    t.wait("the end", |s| {
        s.contains("❯ helpers done") && s.contains("● idle")
    });
    t.prompt("/agents");
    let screen = t.wait_for("Agents: choose one");
    assert!(screen.contains("main  you are here, idle"), "{screen}");
    assert!(screen.contains("...  done"), "{screen}");
    t.keys(&["Down", "Enter"]);
    let screen = t.wait_for("It is in src/parser.rs.");
    assert!(first_row(&screen).contains("done"), "{screen}");
    assert!(!screen.contains("text of file 2"), "{screen}");
    let row = screen.lines().position(|l| l.contains("read file 2"));
    t.click((4, row.unwrap()));
    let screen = t.wait_for("text of file 2");
    assert!(!screen.contains("text of file 3"), "{screen}");
    // Its size changes, down to one that shows nothing.
    for size in [(40, 10), (20, 5)] {
        t.resize(size);
        t.wait("the bar", |s| {
            let bar = first_row(s);
            bar.starts_with(" SUBAGENT") && bar.trim_end().ends_with("  Esc: main")
        });
    }
    t.resize((10, 3));
    t.wait_for("window");
    t.resize((100, 24));
    t.wait_for("viewing a subagent");
    t.prompt("/find file 3");
    t.wait_for("2 of 2");
    t.wait_for("text of file 3");
    t.keys(&["Escape"]);
    let screen = t.wait("the end of the search", |s| !s.contains("N down"));
    assert!(screen.contains("viewing a subagent"), "{screen}");
    // Another session has nothing of it.
    t.prompt("/new");
    t.wait("main", |s| {
        !s.contains("SUBAGENT") && !s.contains("viewing")
    });
}

/// M8, S2: a question has the same place, whatever the user watches.
#[test]
fn a_question_while_watching() {
    skip_without_tmux!();
    let t = Tmux::demo((100, 24));
    t.prompt("helpers ask");
    t.wait_for("agents 2");
    t.prompt("/agents");
    t.wait_for("Agents: choose one");
    t.keys(&["Down", "Enter"]);
    t.wait_for("viewing a subagent");
    let screen = t.wait_for("Allow once");
    assert!(screen.contains("rm -rf build") && screen.contains("SUBAGENT"));
    // Here Esc is about the question.
    t.keys(&["Escape"]);
    let screen = t.wait_for("again to stop");
    assert!(screen.contains("SUBAGENT"), "{screen}");
    std::thread::sleep(Duration::from_secs(1));
    t.typed("1");
    t.wait("the answer", |s| !s.contains("Allow once"));
    t.wait_for("viewing a subagent");
    // From one to the other. The output of a command is there without unfolding it.
    t.click(field(&t, "tasks 3"));
    t.wait_for("cargo test  works");
    t.typed("cargo");
    t.keys(&["Enter"]);
    let screen = t.wait_for("viewing a task");
    assert!(screen.contains("Compiling yach"), "{screen}");
    t.keys(&["Escape"]);
    t.wait_for("❯ helpers ask");
    t.keys(&["C-c"]);
}

/// Not in a terminal: say what to do.
#[test]
fn needs_a_terminal() {
    skip_without_tmux!();
    let t = Tmux::new(
        SIZE,
        &format!("{} | cat; TERM=dumb {}; sleep 60", demo_path(), demo_path()),
    );
    let start = Instant::now();
    let screen = t.wait("both messages", |s| s.matches("yach --print").count() == 2);
    assert!(screen.contains("not a terminal") && screen.contains("TERM=dumb"));
    assert!(start.elapsed() < tmux::LIMIT);
}

/// T3: the kitty flag is set and removed on the alternate screen. tmux does not
/// have it, so the answer of a terminal that does is typed.
#[test]
fn kitty_flag_is_removed() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    let sent = Sent::new(&t);
    t.bytes(b"\x1b[?0u");
    t.wait("the flag", |_| sent.text().contains("\x1b[>1u"));
    // Ctrl-O and Esc as the protocol sends them, with Num Lock on.
    t.bytes(b"\x1b[111;133u");
    t.prompt("x");
    t.bytes(b"\x1b[27;129u");
    t.typed("still here");
    t.wait_for("> still here");
    t.bytes(b"\x1b[99;133u");
    t.wait("an empty prompt", |s| !s.contains("still here"));
    t.keys(&["C-d"]);
    t.wait("the end", |_| sent.text().contains("\x1b[?1049l"));
    let sent = sent.text();
    let off = sent.find("\x1b[<u").unwrap();
    assert!(off < sent.find("\x1b[?1049l").unwrap());
    assert_eq!(sent.matches("\x1b[>1u").count(), 1);
}

/// S3: a command of 200 lines can be read before it is allowed.
#[test]
fn a_long_command_is_shown() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    t.prompt("long");
    let screen = t.wait_for("echo 0");
    assert!(screen.contains("1. Allow once") && screen.contains("needs approval"));
    let mut seen = String::new();
    for _ in 0..14 {
        seen.push_str(&t.settled());
        t.keys(&["-N", "15", "Down"]);
    }
    seen.push_str(&t.settled());
    let missing: Vec<usize> = (0..200)
        .filter(|n| {
            !seen
                .lines()
                .any(|row| row.trim_end().ends_with(&format!("echo {n}")))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "{missing:?} were never shown in:\n{seen}"
    );
    t.keys(&["1"]);
    t.wait_for("thank you");
}

/// M5: no UTF-8 and no color.
#[test]
fn plain_terminal() {
    skip_without_tmux!();
    let t = Tmux::new(SIZE, &format!("env LC_ALL=C NO_COLOR=1 {}", demo_path()));
    t.wait_for("idle");
    t.prompt("tools");
    t.wait_for("ctx 40%");
    let screen = t.run(&["capture-pane", "-p", "-e"]);
    assert!(screen.is_ascii(), "{screen}");
    let color = |n: &u32| screen.contains(&format!("[{n}m")) || screen.contains(&format!(";{n}m"));
    assert_eq!((30..=47).find(color), None, "{screen}");
}

/// The real program with an agent as a child process.
#[test]
fn yach_with_an_agent() {
    skip_without_tmux!();
    let t = Tmux::yach(SIZE, "", "");
    t.wait_for("idle");
    t.prompt("hello");
    t.wait_for("hello there");
    t.prompt("ask");
    t.wait_for("Allow this?");
    std::thread::sleep(Duration::from_millis(800));
    t.keys(&["2"]);
    t.wait_for("answer: no");
    t.prompt("slow");
    t.wait_for("tick tick");
    t.keys(&["C-c"]);
    t.wait_for("cancelled");
    t.wait_for("idle");
    t.keys(&["C-d"]);
    t.wait_for("code 0");
}

/// An agent that cannot be started: a message, and the terminal is not touched.
#[test]
fn no_agent() {
    skip_without_tmux!();
    let yach = env!("CARGO_BIN_EXE_yach");
    let t = Tmux::new(
        SIZE,
        &format!("{yach} -- /no/such/agent; echo code $?; sleep 60"),
    );
    let screen = t.wait_for("code 1");
    assert!(screen.contains("cannot start the agent"), "{screen}");
}

/// The version is the first thing that is said, and it is no warning.
#[test]
fn starts_with_the_version() {
    skip_without_tmux!();
    let t = Tmux::demo(SIZE);
    let screen = t.settled();
    let first = screen.lines().next().unwrap().trim();
    assert_eq!(first, format!("yach {}", yach::cli::VERSION));
}
