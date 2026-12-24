//! The transcript as Markdown, and what `/copy` copies.

use std::fmt::Write as _;

use crate::model::state::{Block, Kind, State, Tool, ToolState};
use crate::model::{Diff, ToolContent};
use crate::model::{PlanEntry, PlanState};
use crate::ui::diff;
use crate::ui::numbers::summary;
use crate::ui::sanitize::SafeText;

/// The whole transcript, nothing folded. The text is as safe as on the screen.
pub fn markdown(state: &State) -> String {
    let mut out = String::new();
    let title = state.title.as_deref().unwrap_or("Session");
    let _ = writeln!(out, "# {}\n", SafeText::one_line(title));
    let cwd = state.cwd.to_string_lossy();
    let _ = writeln!(out, "- Directory: {}", code(&cwd));
    if let Some(id) = state.session_id() {
        let _ = writeln!(out, "- Session: {}", code(&id.0));
    }
    if !state.agent.name.is_empty() {
        let _ = writeln!(out, "- Agent: {}", SafeText::one_line(&state.agent.name));
    }
    for block in &state.blocks {
        out.push('\n');
        write_block(&mut out, block);
    }
    out
}

fn write_block(out: &mut String, block: &Block) {
    let text = SafeText::new(block.text());
    let text = text.as_str().trim_end();
    match &block.kind {
        Kind::Prompt => {
            let _ = writeln!(out, "## Prompt\n");
            fenced(out, "", text);
        }
        Kind::Answer => {
            let _ = writeln!(out, "## Answer\n\n{text}");
            // Cut off in a code block: what follows is not part of it.
            if let (_, Some(fence)) = code_blocks(text) {
                let _ = writeln!(out, "{fence}");
            }
        }
        Kind::Thought => {
            let _ = writeln!(out, "### Thought\n");
            for line in text.lines() {
                let _ = writeln!(out, "{}", format!("> {line}").trim_end());
            }
        }
        Kind::Tool(tool) => write_tool(out, tool, block.text()),
        Kind::Plan(entries) => {
            let _ = writeln!(out, "### Plan\n");
            entries.iter().for_each(|entry| write_entry(out, entry));
        }
        Kind::Ended(ended) => {
            let text = summary(ended, "·");
            let _ = writeln!(out, "*{}*", SafeText::one_line(&text));
        }
        Kind::Notice(_) => {
            let _ = writeln!(out, "### yach\n");
            fenced(out, "", text);
        }
    }
}

fn write_entry(out: &mut String, entry: &PlanEntry) {
    let mark = if entry.state == PlanState::Completed {
        'x'
    } else {
        ' '
    };
    let _ = writeln!(out, "- [{mark}] {}", SafeText::one_line(&entry.text));
}

fn write_tool(out: &mut String, tool: &Tool, live: &str) {
    let state = match tool.state {
        ToolState::Pending => "not started",
        ToolState::Running => "running",
        ToolState::Completed => "done",
        ToolState::Failed => "failed",
        ToolState::Interrupted => "interrupted",
    };
    let _ = writeln!(out, "### Tool ({state}): {}\n", code(&tool.title));
    for (name, value) in &tool.input {
        let _ = writeln!(out, "{}:\n", SafeText::one_line(name));
        exact(out, "", value);
    }
    for edit in &tool.edits {
        write_diff(out, edit);
    }
    for content in &tool.content {
        match content {
            ToolContent::Text(text) => exact(out, "", text),
            ToolContent::Diff(diff) => write_diff(out, diff),
        }
    }
    if !live.is_empty() {
        exact(out, "", live);
    }
}

fn write_diff(out: &mut String, diff: &Diff) {
    let mut text = format!("+++ {}\n", diff.path);
    for line in diff::lines(diff, 1) {
        text.push_str(&line.text);
        text.push('\n');
    }
    exact(out, "diff", &text);
}

/// A code block with everything visible.
fn exact(out: &mut String, language: &str, text: &str) {
    fenced(out, language, SafeText::exact(text).as_str());
}

/// A code block that the text cannot end.
fn fenced(out: &mut String, language: &str, text: &str) {
    let fence = "`".repeat(longest_run(text).max(2) + 1);
    let _ = writeln!(out, "{fence}{language}\n{}\n{fence}\n", text.trim_end());
}

/// Code in a line.
fn code(text: &str) -> String {
    let text = SafeText::one_line(text);
    let text = text.as_str();
    let marks = "`".repeat(longest_run(text) + 1);
    if marks.len() > 1 {
        format!("{marks} {text} {marks}")
    } else {
        format!("`{text}`")
    }
}

/// The most backticks in a row.
fn longest_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// The last answer.
pub fn last_answer(state: &State) -> Option<String> {
    answers(state).next()
}

/// The last code block of the answers.
pub fn last_code(state: &State) -> Option<String> {
    answers(state).find_map(|answer| code_blocks(&answer).0.pop())
}

fn answers(state: &State) -> impl Iterator<Item = String> {
    let answers = state.blocks.iter().rev().filter(|b| b.kind == Kind::Answer);
    answers.map(|b| SafeText::new(b.text()).as_str().trim_end().to_string())
}

/// The contents of fenced code blocks, and the fence that is missing at the end if
/// the last one is still open.
fn code_blocks(text: &str) -> (Vec<String>, Option<String>) {
    let mut blocks = Vec::new();
    // The fence that ends it, how far it was indented, and its lines.
    let mut open: Option<(String, usize, Vec<&str>)> = None;
    for line in text.lines() {
        let content = line.trim_start_matches(' ');
        let indent = line.len() - content.len();
        match &mut open {
            Some((fence, by, lines)) => {
                let mark = fence.chars().next().unwrap_or('`');
                let is_end = content.starts_with(fence.as_str())
                    && content.trim_end().chars().all(|c| c == mark);
                if is_end {
                    blocks.push(lines.join("\n"));
                    open = None;
                } else {
                    lines.push(line.get(indent.min(*by)..).unwrap_or(line));
                }
            }
            None => {
                let mark = content.chars().next().filter(|c| matches!(c, '`' | '~'));
                let Some(mark) = mark else { continue };
                let fence: String = content.chars().take_while(|c| *c == mark).collect();
                // Backticks after it make it code in a line.
                let rest = content.get(fence.len()..).unwrap_or_default();
                if fence.len() >= 3 && !(mark == '`' && rest.contains('`')) {
                    open = Some((fence, indent, Vec::new()));
                }
            }
        }
    }
    let missing = open.map(|(fence, _, lines)| {
        blocks.push(lines.join("\n"));
        fence
    });
    (blocks, missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::state::Level;
    use crate::model::*;
    use std::time::Instant;

    fn session(events: Vec<AgentEvent>) -> State {
        let now = Instant::now();
        let mut state = State::new("/work".into());
        let id = SessionId("s".into());
        state.apply(AgentEvent::SessionStarted { session: id }, now);
        for event in events {
            state.apply(event, now);
        }
        state
    }

    fn text(role: Role, text: &str) -> AgentEvent {
        AgentEvent::Text {
            session: SessionId("s".into()),
            role,
            message: Some(MessageId(text.into())),
            text: text.into(),
        }
    }

    #[test]
    fn code_in_answers() {
        let all = "a ``` b\n```rust\nfn a() {}\n```\ntext\n  ~~~~\n  x\n  ~~~\n    y\n  ~~~~\n\
                   ```no`t```\n`````\n```\ninner\n```\n`````\n";
        assert_eq!(
            code_blocks(all).0,
            ["fn a() {}", "x\n~~~\n  y", "```\ninner\n```"]
        );
        let open = (vec!["not done".to_string()], Some("```".to_string()));
        assert_eq!(code_blocks("```\nnot done"), open);
        let state = session(vec![
            text(Role::Agent, "```\none\n```"),
            text(Role::User, "```\nprompt\n```"),
            text(Role::Agent, "no code \x1b[2J\n"),
        ]);
        assert_eq!(last_code(&state).as_deref(), Some("one"));
        assert_eq!(last_answer(&state).as_deref(), Some("no code \u{fffd}[2J"));
        assert_eq!(last_answer(&session(vec![])), None);
    }

    /// Requirement M7, and nothing gets out of its code block.
    #[test]
    fn an_export_is_as_safe_as_the_screen() {
        let evil = "a\x1b]0;t\x07 \u{202e}\u{200b} \u{9b}2J\r```\n# out\n````";
        let mut state = session(vec![
            AgentEvent::Title {
                session: SessionId("s".into()),
                title: Some(evil.into()),
            },
            text(Role::User, evil),
            text(Role::Agent, evil),
            text(Role::Thought, evil),
            AgentEvent::Plan {
                session: SessionId("s".into()),
                entries: vec![PlanEntry {
                    text: evil.into(),
                    state: PlanState::Completed,
                }],
            },
            AgentEvent::Tool {
                session: SessionId("s".into()),
                id: ToolId("t".into()),
                patch: ToolPatch {
                    title: Some(evil.into()),
                    input: Some(vec![(evil.into(), evil.into())]),
                    content: Some(vec![
                        ToolContent::Text(evil.into()),
                        ToolContent::Diff(Diff {
                            path: evil.into(),
                            old: Some(evil.into()),
                            new: format!("{evil} x"),
                            is_part: false,
                        }),
                    ]),
                    live_output: Some(evil.into()),
                    ..ToolPatch::default()
                },
            },
        ]);
        state.notice(Level::Error, evil);
        let all = markdown(&state);
        let bad = all.chars().find(|c| c.is_control() && *c != '\n');
        assert_eq!(bad, None, "{all}");
        // Bidirectional ones only where the screen shows them too, in prose.
        let tool = all.split("### Tool").nth(1).unwrap();
        let tool = tool.split("### yach").next().unwrap();
        assert!(!tool.contains(['\u{202e}', '\u{200b}']), "{tool}");
        // The line "# out" of each code block is inside of one.
        let mut fence: Option<&str> = None;
        let mut outside = 0;
        for line in all.lines() {
            let marks = &line[..line.len() - line.trim_start_matches('`').len()];
            match fence {
                Some(open) if line == open => fence = None,
                None if marks.len() >= 3
                    && line[marks.len()..].chars().all(char::is_alphabetic) =>
                {
                    fence = Some(marks);
                }
                None if line == "# out" => outside += 1,
                _ => {}
            }
        }
        // Only that of the answer, which is Markdown itself.
        assert!(outside <= 1, "{outside}\n{all}");
    }

    #[test]
    fn looks_like_this() {
        let mut state = session(vec![
            text(Role::User, "fix it"),
            text(Role::Agent, "Done:\n\n- a\n"),
        ]);
        state.title = Some("Fix".into());
        assert_eq!(
            markdown(&state),
            "# Fix\n\n- Directory: `/work`\n- Session: `s`\n\n## Prompt\n\n```\nfix it\n```\n\n\n\
             ## Answer\n\nDone:\n\n- a\n"
        );
    }
}
