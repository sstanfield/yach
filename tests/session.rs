//! Working with sessions, in the real program with a fake agent, in tmux. The names
//! in the comments are the requirements in docs/DESIGN.md.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[macro_use]
mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::tmux::Tmux;

const SIZE: (usize, usize) = (100, 30);

fn start(args: &str, mode: &str) -> Tmux {
    let t = Tmux::yach(SIZE, args, mode);
    t.wait_for("idle");
    t
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The processes of the agent.
fn agents(t: &Tmux) -> Vec<String> {
    let shell = t.variable("pane_pid");
    let children = |pid: &str| {
        let out = Command::new("pgrep").args(["-P", pid]).output().unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        out.lines().map(str::to_string).collect::<Vec<_>>()
    };
    children(&shell).iter().flat_map(|y| children(y)).collect()
}

fn count(screen: &str, text: &str) -> usize {
    screen.matches(text).count()
}

/// A3: it exits, by itself or by a signal. The typed text stays, and Enter goes on.
#[test]
fn the_agent_dies() {
    skip_without_tmux!();
    let t = start("", "");
    t.prompt("hello");
    t.wait_for("hello there");
    t.prompt("exit 3");
    let screen = t.wait_for("disconnected");
    assert!(screen.contains("exit status: 3"), "{screen}");
    assert!(screen.contains("last words"), "stderr:\n{screen}");
    t.wait_for("Enter starts the agent again");
    t.keys(&["Enter"]);
    t.wait_for("idle");
    let screen = t.screen();
    // The transcript is ours, not a second one from the agent's history.
    assert!(screen.contains("hello there") && !screen.contains("old answer"));
    assert!(!screen.contains("stray words"), "{screen}");

    // Killed while text is typed and a prompt waits.
    t.prompt("slow");
    t.wait_for("tick tick");
    t.prompt("where");
    t.wait_for("queued 1");
    t.typed("half a thought");
    t.wait_for("> half a thought");
    let agent = agents(&t);
    assert_eq!(agent.len(), 1);
    let killed = Command::new("kill").args(["-9", &agent[0]]).status();
    assert!(killed.unwrap().success());
    let screen = t.wait_for("disconnected");
    assert!(screen.contains("half a thought"), "{screen}");
    let screen = t.wait("the queued prompt", |s| count(s, "where") == 1);
    assert!(!screen.contains("❯ where"), "it was not sent:\n{screen}");
    // Only the queued one is sent again.
    t.keys(&["C-c"]);
    t.wait("an empty prompt", |s| !s.contains("half a thought"));
    t.prompt("where");
    t.wait_for("in s1");
    t.wait_for("idle");
}

/// An agent that takes prompts while it works.
#[test]
fn a_prompt_for_the_next_step() {
    skip_without_tmux!();
    let t = start("", "steer");
    t.prompt("slow");
    t.wait_for("tick");
    t.prompt("look here");
    let screen = t.wait_for("I heard look here");
    assert!(screen.contains("❯ look here"), "{screen}");
    assert!(screen.contains("working"), "the same turn:\n{screen}");
    t.prompt("enough");
    let screen = t.wait_for("idle");
    assert!(!screen.contains("cancelled") && !screen.contains("queued"));
}

/// It keeps what it has not read when it is stopped, so nobody gives it twice.
#[test]
fn a_prompt_that_the_agent_keeps() {
    skip_without_tmux!();
    let t = start("", "steer");
    t.prompt("slow");
    t.wait_for("tick");
    t.prompt("later");
    t.wait_for("❯ (for the next step) later");
    t.keys(&["Escape"]);
    t.wait_for("press Esc again");
    t.keys(&["Escape"]);
    let screen = t.wait_for("❯ (read with the next prompt) later");
    assert!(!screen.contains("> later"), "not in the editor:\n{screen}");
    t.prompt("where");
    let screen = t.wait_for("in s1");
    assert!(screen.contains("❯ later\n\n❯ where"), "{screen}");
    // Sent at once: it needs a prompt, so it is that.
    t.prompt("slow");
    t.wait_for("working");
    t.prompt("later");
    t.wait_for("(for the next step) later");
    t.keys(&["Enter"]);
    t.wait_for("press Enter again");
    t.keys(&["Enter"]);
    t.wait_for("you said: later");
}

/// One that does not: they wait, can be taken back, and can be sent at once.
#[test]
fn prompts_that_wait() {
    skip_without_tmux!();
    let t = start("", "");
    t.prompt("slow");
    t.wait_for("tick");
    for text in ["one", "two", "three", "four"] {
        t.prompt(text);
    }
    let screen = t.wait_for("and 2 more");
    assert!(
        screen.contains("❯ (queued) one\n❯ (queued) two\n"),
        "{screen}"
    );
    let dim = t.run(&["capture-pane", "-p", "-e"]);
    assert!(dim.contains("\x1b[2m❯ (queued) one"), "{dim}");
    // Back to it, further back and forth: only the one in the editor does not wait.
    t.keys(&["Up"]);
    t.wait_for("> four");
    t.wait("the others", |s| {
        s.contains("queued 3") && s.contains("(queued) three")
    });
    t.keys(&["Up"]);
    t.wait_for("> three");
    t.wait_for("queued 3");
    t.keys(&["Down"]);
    t.wait_for("> four");
    // Changed, it is another one.
    t.typed("teen");
    t.keys(&["BSpace", "BSpace", "Enter"]);
    t.wait("it to wait", |s| {
        s.contains("queued 4") && s.contains("\n>\n")
    });
    t.keys(&["Up"]);
    t.wait_for("> fourte");
    t.keys(&["C-c"]);
    // The turn runs: Ctrl-C stopped it, and all of them are in the editor.
    t.wait_for("cancelled");
    let screen = t.wait_for("three");
    assert!(!screen.contains("(queued)"), "{screen}");
    t.keys(&["C-c"]);
    t.wait("an empty prompt", |s| !s.contains("three"));

    // Enter twice with nothing typed.
    t.prompt("slow");
    t.wait_for("working");
    t.prompt("where");
    t.wait_for("(queued) where");
    t.keys(&["Enter"]);
    let screen = t.wait_for("press Enter again");
    assert!(screen.contains("working"), "{screen}");
    // Another key in between, then it does not count.
    t.typed("x");
    t.keys(&["BSpace", "Enter"]);
    t.wait_for("press Enter again");
    assert!(t.screen().contains("(queued) where"));
    t.keys(&["Enter"]);
    let screen = t.wait_for("in s1");
    assert_eq!(count(&screen, "❯ where"), 1, "{screen}");
}

#[test]
fn escape_twice_stops_the_agent() {
    skip_without_tmux!();
    let t = start("", "");
    t.prompt("slow");
    t.wait_for("tick");
    t.typed("kept");
    t.keys(&["Escape"]);
    let screen = t.wait_for("press Esc again to stop");
    assert!(screen.contains("working"), "{screen}");
    t.keys(&["Escape"]);
    t.wait_for("cancelled");
    t.wait_for("> kept");
    t.keys(&["C-c"]);
    // Also while it asks, and not at all when it does nothing.
    t.prompt("ask");
    t.wait_for("Allow this?");
    t.keys(&["Escape"]);
    t.wait_for("press Esc again to stop");
    t.keys(&["Escape"]);
    t.wait("the end", |s| count(s, "cancelled") == 2);
    t.wait("the message to end", |s| !s.contains("press Esc"));
    t.keys(&["Escape"]);
    assert!(!t.settled().contains("press Esc"));
}

/// It dies before it was ready: what was typed until then comes back.
#[test]
fn the_agent_dies_while_starting() {
    skip_without_tmux!();
    let t = Tmux::yach(SIZE, "", "mute");
    t.wait_for("starting");
    t.prompt("early");
    t.wait_for("queued 1");
    let killed = Command::new("kill").arg("-9").args(agents(&t)).status();
    assert!(killed.unwrap().success());
    t.wait_for("disconnected");
    t.wait_for("> early");
    t.keys(&["C-c"]);
    t.keys(&["C-d"]);
    t.wait_for("code 0");
}

/// A4: the old one is still being stopped when yach ends.
#[test]
fn quit_right_after_a_restart() {
    skip_without_tmux!();
    let t = start("", "stubborn");
    let old = agents(&t);
    assert!(!old.is_empty());
    t.prompt("/restart");
    t.prompt("/quit");
    t.wait_for("code 0");
    assert!(old.iter().all(|pid| !common::is_running(pid)));
}

/// A2 and A3: it does not react to anything, also not to a cancel.
#[test]
fn the_agent_hangs() {
    skip_without_tmux!();
    let t = start("", "stubborn");
    t.prompt("silent");
    t.wait_for("working");
    let old = agents(&t);
    t.keys(&["C-c"]);
    t.wait_for("cancelling");
    t.typed("I can type");
    t.wait_for("> I can type");
    t.keys(&["C-c"]);
    t.wait("the hint", |s| s.contains("/restart kills it"));
    t.keys(&["C-u"]);
    t.prompt("/restart");
    t.wait_for("idle");
    t.prompt("hello");
    // At once, while the old one is still being stopped.
    t.wait_for("hello there");
    let new = agents(&t);
    assert!(new.iter().any(|pid| !old.contains(pid)));
    // The end of the old one is not the end of this one.
    t.wait("the old one to end", |_| {
        old.iter().all(|pid| !common::is_running(pid))
    });
    std::thread::sleep(Duration::from_millis(1300));
    t.prompt("where");
    let screen = t.wait_for("in s1");
    assert!(!screen.contains("Enter starts the agent again"), "{screen}");
    t.keys(&["C-d"]);
    t.wait_for("code 0");
    // A4: also the one that was replaced is gone.
    for pid in old.iter().chain(&new) {
        assert!(!common::is_running(pid), "{pid} is still there");
    }
}

/// The agent can be stopped while it asks.
#[test]
fn cancel_a_question() {
    skip_without_tmux!();
    let t = start("", "");
    t.prompt("ask");
    t.wait_for("Allow this?");
    t.keys(&["C-c"]);
    t.wait_for("cancelled");
    let screen = t.wait_for("idle");
    assert!(!screen.contains("Allow this?"), "{screen}");
}

#[test]
fn no_session_after_a_restart() {
    skip_without_tmux!();
    let t = start("", "forgets");
    t.prompt("hello");
    t.wait_for("hello there");
    t.prompt("/restart");
    let screen = t.wait_for("no session");
    let why = "cannot load the session: no such session. /new starts an empty one";
    assert!(screen.contains(why), "{screen}");
    // What is typed now is not lost, and the transcript is still there.
    t.prompt("where");
    t.wait("it to come back", |s| {
        s.contains("> where") && count(s, "no such session") == 2
    });
    t.keys(&["C-u"]);
    t.prompt("/new");
    t.wait_for("idle");
    t.prompt("where");
    t.wait_for("in s1");
}

#[test]
fn not_signed_in() {
    skip_without_tmux!();
    let t = Tmux::yach(SIZE, "", "signed-out");
    let screen = t.wait_for("no session");
    assert!(screen.contains("Run `fake login`"), "{screen}");
    t.prompt("hello");
    t.wait("the prompt to come back", |s| {
        s.contains("> hello") && count(s, "not signed in") == 2
    });
    t.keys(&["C-c"]);
    t.keys(&["C-d"]);
    t.wait_for("code 0");
}

/// Listing and loading, with keys and with the mouse.
#[test]
fn sessions() {
    skip_without_tmux!();
    let t = start("", "options");
    t.prompt("hello");
    t.wait_for("hello there");
    t.prompt("/sessions");
    let screen = t.wait_for("an old one");
    // As the clock of the user has it, and that is not known here.
    assert!(
        screen.contains("2026-1") && screen.contains(":20"),
        "{screen}"
    );
    assert!(screen.contains("a lost one  "), "{screen}");
    // Esc leaves it as it was.
    t.keys(&["Escape"]);
    t.wait("the editor", |s| !s.contains("an old one"));
    assert!(t.screen().contains("hello there"));

    // One that cannot be loaded costs nothing.
    t.prompt("/sessions all");
    t.wait_for("a lost one");
    t.typed("lost");
    t.wait("the search", |s| !s.contains("an old one"));
    t.keys(&["Enter"]);
    let screen = t.wait_for("cannot load the session: no such session");
    assert!(
        screen.contains("hello there") && screen.contains("idle"),
        "{screen}"
    );
    t.prompt("where");
    t.wait_for("in s1");

    t.prompt("/sessions");
    let screen = t.wait_for("an old one");
    let row = screen
        .lines()
        .position(|r| r.contains("an old one"))
        .unwrap();
    // Faster than that is the second click of two.
    std::thread::sleep(Duration::from_millis(500));
    t.click((8, row));
    let screen = t.wait_for("old answer");
    assert!(screen.contains("❯ old question"), "{screen}");
    assert!(!screen.contains("hello there"), "{screen}");
    t.prompt("where");
    t.wait_for("in old");
    t.prompt("/new");
    t.wait("an empty transcript", |s| {
        !s.contains("old answer") && s.contains("idle")
    });
    t.prompt("where");
    t.wait_for("in s2");
}

/// An agent that takes its time: the list changes only where the user is not.
#[test]
fn a_slow_list() {
    skip_without_tmux!();
    let t = start("", "slow-list");
    t.prompt("/sessions");
    t.typed("gam");
    let screen = t.wait_for("> gamma");
    assert!(!screen.contains("alpha"), "{screen}");
    t.keys(&["BSpace", "BSpace", "BSpace"]);
    t.wait_for("> alpha");
    // Gone while the user is asked about another one.
    t.keys(&["C-d"]);
    t.wait_for("Delete for good: alpha");
    t.keys(&["Down", "Enter"]);
    t.wait_for("> alpha");
    t.keys(&["Down", "C-d"]);
    t.wait_for("Delete for good: beta");
    t.wait_for("the session is deleted: alpha");
    t.keys(&["Enter"]);
    let screen = t.wait_for("> beta");
    assert!(!screen.contains("  alpha"), "{screen}");
    // Gone while the user looks at another one.
    t.keys(&["C-d"]);
    t.wait_for("Delete for good: beta");
    t.keys(&["Down", "Enter"]);
    t.wait_for("> beta");
    t.keys(&["Down", "Down"]);
    t.wait_for("> delta");
    t.wait_for("the session is deleted: beta");
    let screen = t.wait_for("> delta");
    assert!(!screen.contains("  beta"), "{screen}");
}

/// The second click of two was meant for what was there before.
#[test]
fn a_double_click_in_a_list() {
    skip_without_tmux!();
    let t = start("", "options");
    t.prompt("/options");
    let screen = t.wait_for("> Mode");
    let row = screen.lines().position(|r| r.contains("> Mode")).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    t.click((4, row));
    t.click((4, row));
    let screen = t.wait_for("Never ask");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(t.screen(), screen);
    // Another one, later, counts.
    let row = screen.lines().position(|r| r.contains("Never ask"));
    t.click((4, row.unwrap()));
    t.wait_for("│ trust │");
}

#[test]
fn a_list_that_fails() {
    skip_without_tmux!();
    let t = start("", "no-list");
    t.prompt("/sessions");
    let screen = t.wait_for("cannot list the sessions: the disk is gone");
    assert!(!screen.contains("type to search"), "{screen}");
}

#[test]
fn settings() {
    skip_without_tmux!();
    let t = start("", "options");
    t.wait_for("│ ask │");
    t.prompt("/mode trust");
    t.wait_for("│ trust │");
    t.prompt("/mode");
    let screen = t.wait_for("Never ask");
    assert!(
        screen.contains("> trust"),
        "the current one is chosen:\n{screen}"
    );
    t.keys(&["Up", "Enter"]);
    t.wait_for("│ ask │");
    t.prompt("/options");
    t.wait_for("Settings");
    t.keys(&["Enter"]);
    t.wait_for("Never ask");
    t.keys(&["Down", "Enter"]);
    t.wait_for("│ trust │");
    t.prompt("/mode nonsense");
    t.wait_for("there is no mode nonsense");
    t.prompt("/model");
    t.wait_for("no model to change");
    t.prompt("/effort high");
    t.wait_for("│ effort high");
    t.prompt("/effort x");
    t.wait_for("there is no effort x, /effort shows all");
    // With the mouse.
    let click = |name: &str| {
        let screen = t.wait_for(name);
        let last = screen.lines().last().unwrap().to_string();
        let column = last[..last.find(name).unwrap()].chars().count();
        t.click((column, 29));
    };
    click("effort high");
    let screen = t.wait_for("Slow");
    let row = screen.lines().position(|r| r.contains("Quick")).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    t.click((3, row));
    t.wait_for("│ effort low");
}

/// A question is more important than a list, and the list comes back.
#[test]
fn a_question_while_choosing() {
    skip_without_tmux!();
    let t = start("", "options");
    t.prompt("slow");
    t.wait_for("tick");
    t.prompt("/mode");
    t.wait_for("Never ask");
    // Ctrl-C stops the agent, the list stays open.
    t.keys(&["C-c"]);
    t.wait_for("cancelled");
    assert!(t.screen().contains("Never ask"));
    t.keys(&["C-c"]);
    t.wait("the editor", |s| !s.contains("Never ask"));
    // Not possible while the agent works.
    t.prompt("slow");
    t.wait_for("working");
    t.prompt("/new");
    t.wait_for("stop it first");
    t.keys(&["C-c"]);
    t.wait_for("idle");

    t.prompt("ask soon");
    t.wait_for("tick");
    t.prompt("/mode");
    t.wait_for("Never ask");
    let screen = t.wait_for("Allow this?");
    assert!(!screen.contains("Never ask"), "{screen}");
    // Keys that come at once are no answer.
    std::thread::sleep(Duration::from_millis(700));
    t.keys(&["1"]);
    t.wait("the list again", |s| {
        s.contains("answer: yes") && s.contains("Never ask")
    });
}

/// A click on the status line cannot put a list behind a question, where it would
/// take the next keys.
#[test]
fn a_click_during_a_question() {
    skip_without_tmux!();
    let t = start("", "options");
    t.prompt("ask");
    let screen = t.wait_for("Allow this?");
    let last = screen.lines().last().unwrap().to_string();
    let mode = last[..last.find("│ ask").unwrap()].chars().count() + 2;
    t.click((mode, 29));
    t.keys(&["C-c"]);
    t.wait_for("cancelled");
    let screen = t.settled();
    assert!(!screen.contains("Never ask"), "{screen}");
    t.click((mode - 2, 29));
    t.prompt("/mode");
    t.wait_for("Never ask");
}

#[test]
fn copy_and_save() {
    skip_without_tmux!();
    let t = start("", "");
    t.prompt("/copy");
    t.wait_for("there is no answer");
    t.prompt("code");
    t.wait_for("fn a() {}");
    t.wait_for("idle");
    t.prompt("/copy code");
    t.wait("the code", |_| {
        t.has_buffer() && t.clipboard() == "fn a() {}"
    });
    t.prompt("/copy");
    t.wait("the answer", |_| t.clipboard().starts_with("Like this:"));

    t.prompt("/save");
    t.wait_for("saved to yach-s1.md");
    let file = t.state.join("yach-s1.md");
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("```rust\nfn a() {}\n```"), "{text}");
    assert_eq!(mode_of(&file), 0o600);
    // It asks before it overwrites, and Enter alone does not.
    fs::write(&file, "mine").unwrap();
    t.prompt("/save");
    t.wait_for("Keep it");
    t.keys(&["Enter"]);
    t.wait("the editor", |s| !s.contains("Keep it"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
    t.prompt("/save");
    t.wait_for("Keep it");
    t.keys(&["Down", "Enter"]);
    t.wait("the new text", |_| {
        fs::read_to_string(&file).unwrap() == text
    });
    t.prompt("/save no/such/dir.md");
    t.wait_for("cannot save: No such");
    let screen = t.settled();
    assert_eq!(count(&screen, "cannot save"), 1, "not in the transcript");
}

#[test]
fn help_and_unknown_commands() {
    skip_without_tmux!();
    let t = start("", "");
    t.prompt("/help");
    t.wait_for("start an empty session");
    // A list like the others: it can be searched, and choosing types the command.
    t.typed("last answer");
    t.wait("only that one", |s| {
        s.contains("> /copy") && !s.contains("an empty session")
    });
    t.keys(&["Enter"]);
    t.wait("the command alone", |s| {
        s.contains("> /copy") && !s.contains("last answer")
    });
    t.typed("x");
    t.wait_for("> /copy x");
    t.keys(&["C-c"]);
    t.prompt("/help");
    t.typed("fold copy");
    t.wait_for("> Ctrl-O");
    t.keys(&["Escape"]);
    t.wait("the editor", |s| !s.contains("Help"));
    t.prompt("/quit now");
    t.wait_for("takes nothing after it");
    t.prompt("/unknown thing");
    t.wait_for("you said: /unknown thing");
    // With a space in front it is not ours.
    t.prompt(" /quit");
    t.wait_for("you said:  /quit");
    t.prompt("/quit");
    t.wait_for("code 0");
}

/// The history is kept in a file, also prompts with several lines.
#[test]
fn history() {
    skip_without_tmux!();
    let t = Tmux::yach(SIZE, "", "");
    t.wait_for("idle");
    t.typed("one");
    t.bytes(b"\n");
    t.typed("# two");
    t.prompt("");
    t.wait_for("you said: one");
    t.keys(&["C-d"]);
    t.wait_for("code 0");
    let dir = t.state.join("yach");
    assert_eq!(mode_of(&dir), 0o700);
    assert_eq!(mode_of(&dir.join("history")), 0o600);
    assert_eq!(mode_of(&dir.join("log")), 0o600);

    // The same files, in another run.
    let yach = env!("CARGO_BIN_EXE_yach");
    let agent = common::example("fake_agent");
    let state = t.state.display();
    let second = Tmux::new(SIZE, &format!("XDG_STATE_HOME='{state}' {yach} -- {agent}"));
    second.wait_for("idle");
    second.keys(&["Up"]);
    second.wait("the old prompt", |s| {
        s.contains("> one") && s.contains("  # two")
    });
}

/// The summary, and the command in it works.
#[test]
fn exit_summary() {
    skip_without_tmux!();
    let t = start("", "options");
    t.prompt("edit");
    t.wait_for("edit ");
    t.wait_for("idle");
    t.keys(&["C-d"]);
    let screen = t.wait_for("code 0");
    assert!(screen.contains("1 prompt in"), "{screen}");
    assert!(screen.contains("  src/a.rs"), "{screen}");
    assert!(screen.contains("Session s1"), "{screen}");
    assert!(!screen.contains("The transcript is in"), "{screen}");
    assert!(
        screen.contains("Go on with: yach --resume s1 -- "),
        "{screen}"
    );

    let t = start("--resume old", "options");
    let screen = t.screen();
    assert!(screen.contains("old answer"), "{screen}");
    t.prompt("where");
    t.wait_for("in old");
}

/// A signal: what was said is not lost. With --log-protocol there is a log of it,
/// without it there is not (S4).
#[test]
fn rescue_and_logs() {
    skip_without_tmux!();
    for args in ["", "--log-protocol"] {
        let t = start(args, "");
        t.prompt("hello");
        t.wait_for("hello there");
        std::thread::sleep(Duration::from_millis(50));
        let shell = t.variable("pane_pid");
        let mut pkill = Command::new("pkill");
        assert!(
            pkill
                .args(["-TERM", "-P", &shell])
                .status()
                .unwrap()
                .success()
        );
        let screen = t.wait_for("code 0");
        assert!(screen.contains("The transcript is in"), "{screen}");
        let files = fs::read_dir(t.state.join("yach")).unwrap();
        let files: Vec<_> = files.map(|f| f.unwrap().path()).collect();
        let named = |part: &str| {
            let name = |p: &Path| p.file_name().unwrap().to_str().unwrap().contains(part);
            files.iter().find(|p| name(p))
        };
        let transcript = named("transcript-").unwrap();
        assert!(
            fs::read_to_string(transcript)
                .unwrap()
                .contains("hello there")
        );
        assert_eq!(mode_of(transcript), 0o600);
        let log = fs::read_to_string(named("log").unwrap()).unwrap();
        assert!(!log.contains("hello there"), "{log}");
        let protocol = named("protocol-");
        assert_eq!(protocol.is_some(), !args.is_empty());
        if let Some(protocol) = protocol {
            assert!(screen.contains("the protocol log is"), "{screen}");
            assert_eq!(mode_of(protocol), 0o600);
            let text = fs::read_to_string(protocol).unwrap();
            assert!(
                text.contains("session/prompt") && text.contains("there"),
                "{text}"
            );
        }
    }
}
