use super::*;
use crate::model::{
    AgentEvent, Location, MessageId, Role, SessionId, ToolId, ToolPatch, ToolStatus,
};

const LOOK: Look = Look {
    color: false,
    unicode: true,
};

struct Test {
    state: State,
    view: Transcript,
    now: Instant,
}

/// What a person sees: without escape sequences and spaces at the end.
fn plain(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some((text, after)) = rest.split_once("\x1b[") {
        out.push_str(text);
        let end = after.find(|c: char| c.is_ascii_alphabetic()).unwrap();
        // The button is written over the row.
        if after[end..].starts_with('G') {
            let column: usize = after[..end].parse().unwrap();
            let width: usize = text::clusters(&out).map(|c| c.width).sum();
            out = if width < column {
                format!("{out:<w$}", w = column - 1)
            } else {
                out.chars().take(column - 1).collect()
            };
        }
        rest = &after[end + 1..];
    }
    (out + rest).trim_end().to_string()
}

impl Test {
    fn new(width: usize, height: usize) -> Self {
        let mut view = Transcript::new(LOOK);
        view.resize(width, height);
        Self {
            state: State::new("/".into()),
            view,
            now: Instant::now(),
        }
    }

    fn say(&mut self, message: &str, text: &str) {
        let event = AgentEvent::Text {
            session: SessionId("s".into()),
            role: Role::Agent,
            message: Some(MessageId(message.into())),
            text: text.into(),
        };
        self.state.apply(event, self.now);
    }

    fn tool(&mut self, id: &str, status: ToolStatus, output: &str) {
        let event = AgentEvent::Tool {
            session: SessionId("s".into()),
            id: ToolId(id.into()),
            patch: ToolPatch {
                title: Some(format!("run {id}")),
                status: Some(status),
                content: Some(vec![ToolContent::Text(output.into())]),
                ..ToolPatch::default()
            },
        };
        self.state.apply(event, self.now);
    }

    fn rows(&mut self) -> Vec<String> {
        let rows = self.view.draw(&self.state, self.now, None);
        assert_eq!(rows.len(), self.view.height);
        rows.iter().map(|row| plain(row)).collect()
    }

    /// Drag from one column and row to another, and return the text.
    fn drag(&mut self, from: (usize, usize), to: (usize, usize)) -> String {
        self.rows();
        self.view
            .select(&self.state, from.0, from.1, Unit::Character);
        self.view.select_to(&self.state, to.0, to.1);
        self.view.selected_text(&self.state).unwrap_or_default()
    }
}

fn numbers(from: usize, to: usize) -> String {
    (from..to).map(|n| format!("{n}\n")).collect()
}

#[test]
fn follows_the_end() {
    let mut t = Test::new(20, 4);
    t.say("1", "a\nb\n");
    assert_eq!(t.rows(), ["  a", "  b", "", ""]);
    t.say("1", &numbers(0, 10));
    assert_eq!(t.rows(), ["  6", "  7", "  8", "  9"]);
    t.say("2", "x");
    assert_eq!(t.rows(), ["  8", "  9", "", "  x"]);
}

/// Requirement T8.
#[test]
fn new_text_does_not_move_the_view() {
    let mut t = Test::new(30, 4);
    t.say("1", &numbers(0, 20));
    t.tool("t", ToolStatus::Running, "");
    t.rows();
    t.view.scroll(&t.state, -10);
    let before = t.rows();
    assert_eq!(before[0], "  8");
    assert!(before[3].ends_with("↓ more"), "{before:?}");
    t.tool("t", ToolStatus::Failed, "1\n2\n");
    t.say("2", "more\nand more\n");
    t.view.toggle(&t.state, 1);
    let after = t.rows();
    assert_eq!(after[..3], before[..3]);
    assert!(after[3].ends_with("new lines"), "{after:?}");
    // Down again, one row after the other, up to the end and not further.
    t.view.scroll(&t.state, 1);
    assert_eq!(t.rows()[0], "  9");
    t.view.scroll(&t.state, 100);
    assert!(t.view.is_at_end());
    assert_eq!(t.rows()[3], "  and more");
    t.say("2", "last");
    assert_eq!(t.rows()[3], "  last");
    t.view.scroll(&t.state, -1000);
    assert_eq!(t.rows()[0], "  0");
}

#[test]
fn scrolling_visits_every_row_once() {
    let mut t = Test::new(12, 5);
    for block in 0..6 {
        t.say(
            &block.to_string(),
            &format!("{block} some text that wraps\n{block} b"),
        );
        t.tool(&block.to_string(), ToolStatus::Completed, "x\ny");
    }
    t.view.toggle(&t.state, 3);
    // All rows from the end to the start.
    t.view.resize(12, 1000);
    let all = t.rows();
    let end = all.iter().rposition(|row| !row.is_empty()).unwrap();
    t.view.resize(12, 5);
    t.view.show_end();
    for step in 0..=end - 4 {
        let mut expected = all[end - 4 - step..=end - step].to_vec();
        let rows = t.rows();
        // The button covers a part of the last row.
        assert_eq!(rows[..4], expected[..4], "{step}");
        if step == 0 {
            assert_eq!(rows[4], expected.remove(4));
        }
        t.view.scroll(&t.state, -1);
    }
    t.view.scroll(&t.state, isize::MAX / 2);
    assert!(t.view.is_at_end());
}

/// Requirement T9.
#[test]
fn folding_keeps_the_line_in_place() {
    let mut t = Test::new(30, 6);
    t.say("1", &numbers(0, 5));
    t.tool("a", ToolStatus::Completed, &numbers(100, 120));
    t.say("2", "after");
    let rows = t.rows();
    assert_eq!(rows[3], "▸ run a                  ✓ +20");
    assert_eq!(t.view.hit(&t.state, 0, 3), Hit::Header(1));
    let blocks = t.state.blocks.clone();
    t.view.toggle(&t.state, 1);
    let rows = t.rows();
    assert_eq!(rows[3..5], ["▾ run a                      ✓", "  100"]);
    assert!(!t.view.is_at_end());
    t.view.toggle(&t.state, 1);
    assert_eq!(t.rows()[3], "▸ run a                  ✓ +20");
    assert_eq!(t.state.blocks, blocks, "only the view changed");
    // The end is there again: it follows.
    t.say("2", &format!("\n{}", numbers(0, 9)));
    assert_eq!(t.rows()[5], "  8");
    // Folding far down in an open block.
    t.view.toggle(&t.state, 1);
    t.view.scroll(&t.state, -15);
    let first = t.rows()[0].clone();
    assert!(first.starts_with("  1"), "{first}");
    t.view.toggle(&t.state, 1);
    assert!(t.rows()[0].starts_with("▸ run a"));
}

#[test]
fn failed_tools_are_open_and_a_choice_stays() {
    let mut t = Test::new(30, 6);
    t.tool("a", ToolStatus::Running, "x");
    assert!(t.view.is_folded(&t.state, 0));
    t.tool("a", ToolStatus::Failed, "x");
    assert!(!t.view.is_folded(&t.state, 0));
    t.view.toggle(&t.state, 0);
    t.tool("a", ToolStatus::Failed, "y");
    t.view.resize(10, 5);
    assert!(t.view.is_folded(&t.state, 0));
}

#[test]
fn resizing_keeps_the_place() {
    let mut t = Test::new(40, 5);
    let line = |n| format!("{n:03} some words to wrap in a small window\n");
    t.say("1", &(0..50).map(line).collect::<String>());
    t.rows();
    t.view.scroll(&t.state, -20);
    let first = t.rows()[0].clone();
    for width in [17, 9, 33, 40] {
        t.view.resize(width, 5);
        let row = t.rows()[0].clone();
        assert!(row.contains(&first.trim()[..3]), "{width}: {row}");
    }
    assert_eq!(t.rows()[0], first);
}

/// Requirement M1.
#[test]
fn selected_text_is_the_source() {
    let mut t = Test::new(12, 8);
    let text = "hello big wide 漢字 world\n\ttab e\u{301}nd";
    t.say("1", text);
    let rows = t.rows();
    assert_eq!(rows[..3], ["  hello big", "  wide 漢字", "  world"]);
    assert_eq!(t.drag((0, 0), (11, 7)), text);
    // Backwards is the same. Half of a wide character is all of it.
    assert_eq!(t.drag((8, 1), (8, 0)), "big wide 漢");
    assert_eq!(t.drag((8, 0), (7, 1)), "big wide 漢");
    assert_eq!(t.drag((2, 0), (2, 0)), "h");
    // It is shown.
    let shown = t.view.draw(&t.state, t.now, None);
    assert!(shown[0].contains("\x1b[0;7mh\x1b[0mello"), "{shown:?}");
}

#[test]
fn selecting_over_blocks() {
    let mut t = Test::new(30, 12);
    t.say("1", "first\n");
    t.tool("a", ToolStatus::Completed, "hidden");
    t.tool("b", ToolStatus::Failed, "shown\n");
    t.say("2", "last");
    let rows = t.rows();
    assert_eq!(
        rows[..8],
        [
            "  first",
            "",
            "▸ run a                   ✓ +1",
            "",
            "▾ run b                      ✗",
            "  shown",
            "",
            "  last"
        ]
    );
    let all = "first\n\nrun a\n\nrun b\nshown\n\nlast";
    assert_eq!(t.drag((0, 0), (29, 11)), all);
    assert_eq!(t.drag((4, 0), (4, 4)), "rst\n\nrun a\n\nrun");
    assert_eq!(t.drag((0, 5), (29, 5)), "shown");
    assert_eq!(t.drag((29, 6), (3, 7)), "la");
}

#[test]
fn words_and_lines() {
    let mut t = Test::new(12, 6);
    t.say("1", "see ./src/main.rs, ok?\nnext");
    t.rows();
    let mut select = |x, y, unit| {
        t.view.select(&t.state, x, y, unit);
        t.view.selected_text(&t.state).unwrap()
    };
    // The path is on two rows.
    assert_eq!(select(3, 1, Unit::Word), "./src/main.rs");
    assert_eq!(select(3, 0, Unit::Word), "see");
    assert_eq!(select(2, 2, Unit::Line), "see ./src/main.rs, ok?");
    t.view.select(&t.state, 3, 0, Unit::Word);
    t.view.select_to(&t.state, 3, 1);
    let words = t.view.selected_text(&t.state).unwrap();
    assert_eq!(words, "see ./src/main.rs");
}

#[test]
fn a_selection_stays_while_text_arrives() {
    let mut t = Test::new(20, 4);
    t.say("1", &numbers(0, 3));
    t.view.set_hold(&t.state, true);
    assert_eq!(t.drag((0, 1), (9, 1)), "1");
    t.say("1", &numbers(3, 30));
    let held = t.rows();
    assert_eq!(held[0], "  0", "not while the button is down");
    t.view.set_hold(&t.state, false);
    t.rows();
    assert_eq!(t.view.selected_text(&t.state).unwrap(), "1");
    // Its text is replaced: nothing to copy.
    t.tool("a", ToolStatus::Failed, "one");
    t.view.show_end();
    t.drag((0, 3), (9, 3));
    assert!(t.view.has_selection());
    t.tool("a", ToolStatus::Failed, "two");
    assert_eq!(t.view.selected_text(&t.state), None);
}

/// Many changes at random: never a panic, and always the same as a new view.
#[test]
fn growing_is_the_same_as_new() {
    let mut seed = 3_u64;
    let mut next = |limit: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % limit
    };
    let mut t = Test::new(20, 7);
    for _ in 0..4000 {
        let id = (next(3)).to_string();
        let piece = [
            "a",
            " word",
            "\n",
            "漢",
            "\n\n",
            "\t",
            "e\u{301}",
            "\u{1b}",
            "\n| a ",
            " | bcdef gh |\n",
            "\n| x | y |\n|--|-:|\n| a longer word |",
        ][next(11) as usize];
        match next(9) {
            0 => t.tool(&id, ToolStatus::Completed, &piece.repeat(5)),
            1 => t.tool(&id, ToolStatus::Failed, piece),
            2 => {
                let size = (3 + next(30) as usize, 1 + next(9) as usize);
                t.view.resize(size.0, size.1);
            }
            3 => t.view.scroll(&t.state, next(20) as isize - 12),
            4 if !t.state.blocks.is_empty() => {
                let block = next(t.state.blocks.len() as u64) as usize;
                t.view.toggle(&t.state, block);
            }
            5 => {
                let at = |n: u64| (n % 31, n % 11);
                let ((a, b), (c, d)) = (at(next(1000)), at(next(1000)));
                t.drag((a as usize, b as usize), (c as usize, d as usize));
            }
            _ => t.say(&id, piece),
        }
        let rows = t.rows();
        let mut new = Transcript::new(LOOK);
        new.resize(t.view.width, t.view.height);
        new.folds = t.view.folds.clone();
        new.anchor = t.view.anchor;
        new.end_seen = t.view.end_seen;
        new.lines_seen = t.view.lines_seen;
        let fresh = new.draw(&t.state, t.now, None);
        let fresh: Vec<_> = fresh.iter().map(|row| plain(row)).collect();
        assert_eq!(rows, fresh);
    }
}

/// Up to the edge of a row is what this row shows, not the rest of its last cell.
#[test]
fn a_row_of_a_wrapped_table() {
    let mut t = Test::new(26, 6);
    t.say(
        "m",
        "| a | b |\n|---|---|\n| one two three | four five six |\n",
    );
    let expected = [
        "  │ a         │ b        │",
        "  ├───────────┼──────────┤",
        "  │ one two   │ four     │",
        "  │ three     │ five six │",
    ];
    assert_eq!(t.rows()[..4], expected);
    assert_eq!(t.drag((0, 2), (25, 2)), "| one two three | four");
    assert_eq!(t.drag((0, 2), (99, 2)), "| one two three | four");
    assert_eq!(t.drag((16, 2), (24, 2)), "four");
    assert_eq!(t.drag((4, 2), (8, 3)), "one two three");
    assert_eq!(t.drag((0, 2), (25, 3)), "| one two three | four five six |");
}

/// Whatever is in a table and however wide the window is: nothing is lost or shown
/// twice, the lines are straight, and every place is found again.
#[test]
fn tables_of_all_kinds() {
    let mut seed = 5_u64;
    let mut next = |limit: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as usize % limit
    };
    let words = [
        "a",
        "word",
        "**bold one**",
        "`code`",
        "漢字",
        "e\u{301}",
        "much_longer_name.rs",
        "\\|",
        "-",
        "👩‍💻",
        "*it*",
        " ",
        "x  y",
        "**",
        "`a\\|b`",
    ];
    let mut wrapped = 0;
    for _ in 0..3000 {
        let columns = 1 + next(5);
        let mut table = String::new();
        for line in 0..2 + next(5) {
            table.push_str(["", " "][next(8) / 7]);
            // Some lines have more cells or less, or no line at the end.
            let cells = if line == 1 {
                columns
            } else {
                (columns + next(8) / 6).saturating_sub(next(8) / 7).max(1)
            };
            for _ in 0..cells {
                table.push('|');
                if line == 1 {
                    table.push_str(["---", " :-- ", "--:", "-"][next(4)]);
                    continue;
                }
                for _ in 0..next(7) {
                    table.push(' ');
                    table.push_str(words[next(words.len())]);
                }
                table.push_str(["", " "][next(2)]);
            }
            table.push_str(["|", "| ", "|", "|"][next(4)]);
            table.push('\n');
        }
        let width = 8 + next(70);
        let mut t = Test::new(width, 200);
        t.say("m", &table);
        let rows = t.rows();
        let body = &t.view.bodies[&0];
        let count = body.rows.len();
        assert!(body.rows.iter().all(|r| r.start <= r.end));
        assert!(body.rows.is_sorted_by(|a, b| a.start < b.start), "{table}");
        if body.marks.grid.is_empty() {
            continue;
        }
        wrapped += usize::from(count > table.lines().count());
        // Every byte that is seen is in one row only, and that one is found.
        let mut seen = vec![0; table.len()];
        for (index, row) in body.rows.iter().enumerate() {
            for cluster in body.clusters(*row).filter(|c| !c.is_frame) {
                assert_eq!(body.row_at(cluster.at), index, "{table}");
                assert_eq!(cluster.text, &table[cluster.at..cluster.at + cluster.len]);
                seen[cluster.at] += 1;
            }
            assert_eq!(body.row_at(row.start), index, "{table}");
        }
        let mut start = 0;
        for (number, line) in table.split_inclusive('\n').enumerate() {
            let mut before = ' ';
            for (at, c) in line.char_indices() {
                let is_line = c == '|' && before != '\\';
                before = if before == '\\' { ' ' } else { c };
                // Parts of a cluster are not counted.
                let is_start = text::clusters(line).any(|c| c.at == at);
                if number != 1 && is_start && !is_line && !c.is_whitespace() {
                    assert_eq!(seen[start + at], 1, "{c:?} at {at} of {line}{rows:#?}");
                }
            }
            start += line.len();
        }
        // The same columns have lines in every row, and nothing is outside.
        let lines = |row: Row| {
            let mut column = 0;
            let mut lines = Vec::new();
            for cluster in body.clusters(row) {
                if cluster.is_frame && "│├┼┤".contains(cluster.text) {
                    lines.push(column);
                }
                column += cluster.width;
            }
            assert!(column <= width - GUTTER, "{rows:#?}");
            lines
        };
        let first = lines(body.rows[0]);
        assert!(
            body.rows.iter().all(|row| lines(*row) == first),
            "{rows:#?}"
        );
        // All of it, a line, and all of a cell as it was written.
        assert_eq!(
            t.drag((0, 0), (width, count - 1)),
            table.trim_end_matches('\n')
        );
        let body = &t.view.bodies[&0];
        let line = table.lines().next().unwrap();
        let height = body.rows.partition_point(|row| row.start < line.len());
        assert_eq!(t.drag((0, 0), (width, height - 1)), line);
        let inside = line.trim_start().strip_prefix('|').unwrap();
        if !inside.contains('\\') {
            let cell = inside.split('|').next().unwrap().trim_matches(' ');
            let body = &t.view.bodies[&0];
            let last = (0..height).rev().find(|index| {
                let mut parts = body.clusters(body.rows[*index]).filter(|c| !c.is_frame);
                parts.any(|c| {
                    c.at < line.len() - inside.len() + inside.find('|').unwrap_or(inside.len())
                })
            });
            let end = GUTTER + first[1] - 1;
            assert_eq!(
                t.drag((GUTTER + 1, 0), (end, last.unwrap_or(0))),
                cell,
                "{rows:#?}"
            );
        }
        // Going up row by row shows each row once.
        let mut small = Test::new(width, 1);
        small.say("m", &table);
        small.rows();
        for row in (0..count).rev() {
            assert_eq!(small.view.visible, [(0, Part::Body(row))], "{rows:#?}");
            small.view.scroll(&small.state, -1);
            small.rows();
        }
    }
    assert!(wrapped > 500, "{wrapped}");
}

/// Marks are not shown, but they are copied. Rows of a list line up.
#[test]
fn markdown_is_shown_without_marks_and_copied_with_them() {
    let mut t = Test::new(16, 6);
    let text = "- one **two** three four\n\n```\n**x**\n```";
    // As it streams.
    for c in text.chars() {
        t.say("1", &c.to_string());
        t.rows();
    }
    let rows = [
        "  - one two",
        "    three four",
        "",
        "  ```",
        "  **x**",
        "  ```",
    ];
    assert_eq!(t.rows(), rows);
    assert_eq!(t.drag((0, 0), (15, 5)), text);
    // From the t of two to the h of three, in what is seen.
    assert_eq!(t.drag((8, 0), (5, 1)), "two** th");
    assert_eq!(t.drag((0, 1), (4, 1)), "t", "in the margin");
    // Another width is not another text.
    t.view.resize(40, 6);
    assert_eq!(t.rows()[0], "  - one two three four");
    t.view.select(&t.state, 9, 0, Unit::Word);
    assert_eq!(t.view.selected_text(&t.state).as_deref(), Some("two"));
}

fn edit(t: &mut Test, diff: Diff, line: Option<u64>) {
    let event = AgentEvent::Tool {
        session: SessionId("s".into()),
        id: ToolId("e".into()),
        patch: ToolPatch {
            title: Some("edit".into()),
            status: Some(ToolStatus::Failed),
            locations: Some(vec![Location {
                path: diff.path.clone(),
                line,
            }]),
            edits: Some(vec![diff]),
            content: Some(vec![ToolContent::Text("ok".into())]),
            ..ToolPatch::default()
        },
    };
    t.state.apply(event, t.now);
}

#[test]
fn a_tool_says_which_file() {
    let mut t = Test::new(30, 8);
    let diff = Diff {
        path: "/work/src/a.rs".into(),
        old: None,
        new: "x".into(),
        is_part: false,
    };
    edit(&mut t, diff, None);
    let id = ToolId("e".into());
    assert!(t.rows()[0].starts_with("▾ edit · a.rs "));
    let patch = ToolPatch {
        title: Some("change src/a.rs".into()),
        ..ToolPatch::default()
    };
    let session = SessionId("s".into());
    t.state
        .apply(AgentEvent::Tool { session, id, patch }, t.now);
    assert!(t.rows()[0].starts_with("▾ change src/a.rs  "));
}

#[test]
fn diffs_have_numbers_that_are_not_copied() {
    let diff = Diff {
        path: "a.rs".into(),
        old: Some("same\nold\n".into()),
        new: "same\na new line that is long\n".into(),
        is_part: false,
    };
    let mut t = Test::new(20, 8);
    edit(&mut t, diff.clone(), Some(99));
    let rows = [
        "▾ edit · a.rs      ✗",
        "  a.rs",
        "   99   same",
        "  100 - old",
        "  100 + a new line t",
        "        hat is long",
        "  ok",
        "",
    ];
    assert_eq!(t.rows(), rows, "without color, as here");
    let copied = "  same\n- old\n+ a new line that is long";
    assert_eq!(t.drag((0, 2), (19, 5)), copied);
    let part = Diff {
        is_part: true,
        ..diff
    };
    edit(&mut t, part, Some(1));
    assert_eq!(t.rows()[2..4], ["    same", "  - old"]);
}

#[test]
fn code_without_color_keeps_its_marks() {
    let mut t = Test::new(20, 1);
    t.say("1", "`a` **b**");
    assert_eq!(t.rows(), ["  `a` b"]);
    t.view = Transcript::new(Look {
        color: true,
        ..LOOK
    });
    t.view.resize(20, 1);
    assert_eq!(t.rows(), ["  a b"]);
}

/// What the agent works on has a mark that turns, and nothing else has.
#[test]
fn what_is_active_turns() {
    let mut t = Test::new(30, 12);
    let start = t.now;
    let session = || SessionId("s".into());
    let plan = |state| AgentEvent::Plan {
        session: session(),
        entries: vec![crate::model::PlanEntry {
            text: "a > [> b".into(),
            state,
        }],
    };
    t.state.apply(plan(crate::model::PlanState::Running), t.now);
    t.tool("a", ToolStatus::Running, "x");
    t.tool("b", ToolStatus::Pending, "");
    t.say("1", "hello");
    // Loaded, or the turn is over: all of it is history.
    let rows = t.rows();
    assert_eq!([&*rows[0], &*rows[5]], ["  [>] a > [> b", "  hello"]);
    assert!(!t.view.is_moving());

    t.view.set_work(Some(start));
    for (step, mark) in ["◐", "◓", "◑", "◒", "◐"].into_iter().enumerate() {
        t.now = start + crate::ui::line::STEP * step as u32;
        let rows = t.rows();
        assert_eq!(rows[0], format!("  [{mark}] a > [> b"));
        assert!(rows[2].contains(mark), "{rows:?}");
        // It waits for the user.
        assert!(rows[3].contains('○'), "{rows:?}");
        assert_eq!(rows[5], format!("{mark} hello"));
        assert!(t.view.is_moving());
    }
    assert_eq!(t.drag((0, 0), (29, 0)), "[>] a > [> b");
    t.view.clear_selection();

    // Something comes after the answer, and the others end.
    t.now = start + crate::ui::line::STEP;
    let think = AgentEvent::Text {
        session: session(),
        role: Role::Thought,
        message: Some(MessageId("2".into())),
        text: "hm".into(),
    };
    t.state.apply(think, t.now);
    t.tool("a", ToolStatus::Completed, "x");
    t.state
        .apply(plan(crate::model::PlanState::Completed), t.now);
    let rows = t.rows();
    assert_eq!([&*rows[0], &*rows[5]], ["  [x] a > [> b", "  hello"]);
    assert!(rows[2].contains('✓'), "{rows:?}");
    assert!(rows[7].starts_with("▸ thought") && rows[7].ends_with("◓ +1"));
    t.say("3", "done");
    assert!(t.rows()[7].ends_with(" +1") && !t.rows()[7].contains('◓'));
    t.view.set_work(None);
    let rows = t.rows().join("");
    assert!(
        !t.view.is_moving() && !rows.contains(['◐', '◓', '◑', '◒']),
        "{rows}"
    );
}

/// Without Unicode the words stay, and the other marks keep their style.
#[test]
fn active_in_ascii() {
    let mut t = Test::new(30, 6);
    t.view = Transcript::new(Look {
        color: false,
        unicode: false,
    });
    t.view.resize(30, 6);
    t.tool("a", ToolStatus::Running, "x");
    t.view.set_work(Some(t.now));
    for (step, mark) in ["|", "/", "-", "\\"].into_iter().enumerate() {
        let now = t.now;
        t.now += crate::ui::line::STEP * step as u32;
        assert!(
            t.rows()[0].contains(&format!(" {mark} running")),
            "{:?}",
            t.rows()
        );
        t.now = now;
    }
}
