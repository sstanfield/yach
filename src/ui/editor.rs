//! The prompt that the user types, with sl-liner.
//!
//! sl-liner draws at the cursor and reads keys itself in its usual form. Here it
//! writes to memory, and each frame takes a whole drawing from it (design,
//! section 6).

use std::cell::RefCell;
use std::io::{self, Write};
use std::path::Path;
use std::rc::Rc;

use sl_console::event::Key;
use sl_liner::{
    Completer, DefaultEditorRules, Editor, Emacs, EmptyCompleter, Event, EventKind,
    FilenameCompleter, History, KeyMap, Prompt, Vi,
};
use unicode_width::UnicodeWidthStr;

use super::sanitize::SafeText;
use crate::model::AgentCommand;

/// The editor draws a tab as so many spaces.
const TAB: usize = 4;

/// Where the editor writes to.
#[derive(Clone, Default)]
struct Memory(Rc<RefCell<Vec<u8>>>);

impl Memory {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

impl Write for Memory {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What an [`EditorBox`] borrows for the time of one prompt.
pub struct Parts {
    memory: Memory,
    writer: Memory,
    history: History,
    buffer: String,
    rules: DefaultEditorRules<sl_liner::DefaultWordDivideRule, sl_liner::DefaultNewlineRule>,
    keymap: Box<dyn KeyMap>,
    vi: bool,
}

/// Where the text before the cursor can go on.
pub struct Completions<'a> {
    /// Commands of yach, with the slash.
    pub own: &'a [&'static str],
    pub agent: &'a [AgentCommand],
    /// For file names.
    pub cwd: &'a Path,
}

struct Complete<'a> {
    from: Completions<'a>,
    /// The word is the first thing in the prompt.
    is_first: bool,
}

impl Completer for Complete<'_> {
    fn completions(&mut self, start: &str) -> Vec<String> {
        let mut found = Vec::new();
        if self.is_first && start.starts_with('/') {
            let agent = self.from.agent.iter().map(|c| format!("/{}", c.name));
            let own = self.from.own.iter().map(|c| c.to_string());
            // One that both have is ours, and once in the list.
            let agent = agent.filter(|c| !self.from.own.contains(&c.as_str()));
            found.extend(own.chain(agent).filter(|c| c.starts_with(start)));
        }
        if found.is_empty() {
            // Such as /etc.
            found = FilenameCompleter::new(Some(self.from.cwd)).completions(start);
        }
        // Names can have anything in them, and the editor draws what it gets.
        found.retain(|name| SafeText::one_line(name).as_str() == name);
        found
    }

    fn on_event(&mut self, event: Event<'_, '_>) {
        if matches!(event.kind, EventKind::BeforeComplete) {
            let cursor = event.editor.cursor();
            let buffer = event.editor.current_buffer();
            let before = buffer.range_graphemes(0, cursor).slice();
            self.is_first = !before.contains(char::is_whitespace);
        }
    }
}

impl Parts {
    /// With the keys of vi, or those of emacs.
    pub fn new(vi: bool) -> Self {
        let keymap: Box<dyn KeyMap> = if vi {
            let mut vi = Vi::new();
            // As wide as each other, so that the text does not move.
            vi.set_insert_prompt_prefix(Some("i".into()));
            vi.set_normal_prompt_prefix(Some("n".into()));
            Box::new(vi)
        } else {
            Box::new(Emacs::new())
        };
        let memory = Memory::default();
        Self {
            writer: memory.clone(),
            memory,
            history: History::new(),
            buffer: String::new(),
            rules: DefaultEditorRules::default(),
            keymap,
            vi,
        }
    }

    /// Keep the prompts in this file too, and load those that are there. Only the
    /// user can read it.
    pub fn use_file(&mut self, path: &Path) -> io::Result<()> {
        self.history.set_file_name_and_load_history(path)?;
        Ok(())
    }

    /// Keep a prompt for the arrow keys.
    pub fn remember(&mut self, prompt: &str) {
        // Without the file they are still in memory.
        let _ = self.history.push(prompt);
    }
}

/// The drawing of the editor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Drawing {
    /// To write with the cursor at the start of its first row. It clears all below.
    pub text: String,
    pub rows: usize,
    pub cursor_row: usize,
    pub cursor_column: usize,
}

/// The editor for one prompt.
pub struct EditorBox<'a> {
    editor: Editor<'a>,
    keymap: &'a mut dyn KeyMap,
    memory: Memory,
    prompt: String,
    vi: bool,
    /// With the keys of vi, Esc does something while text is typed.
    needs_escape: bool,
}

impl<'a> EditorBox<'a> {
    pub fn new(parts: &'a mut Parts, prompt: &str) -> io::Result<Self> {
        parts.buffer.clear();
        let mut editor = Editor::new(
            &mut parts.writer,
            Prompt::from(prompt),
            None,
            &mut parts.history,
            &mut parts.buffer,
            &parts.rules,
        )?;
        parts.keymap.init(&mut editor);
        Ok(Self {
            editor,
            keymap: parts.keymap.as_mut(),
            memory: parts.memory.clone(),
            prompt: prompt.into(),
            vi: parts.vi,
            needs_escape: parts.vi,
        })
    }

    /// The same with a text in it, and the cursor at its end.
    pub fn with(parts: &'a mut Parts, prompt: &str, text: &str) -> io::Result<Self> {
        let mut editor = Self::new(parts, prompt)?;
        if !text.is_empty() {
            editor.paste(text)?;
        }
        Ok(editor)
    }

    pub fn is_empty(&self) -> bool {
        self.editor.current_buffer().is_empty()
    }

    /// Esc means something to the editor now: it leaves the insert mode of vi. As of
    /// the last drawing.
    pub fn needs_escape(&self) -> bool {
        self.needs_escape
    }

    /// The keys go to a search in the old prompts.
    pub fn is_searching(&self) -> bool {
        self.editor.is_searching()
    }

    pub fn text(&self) -> String {
        self.editor.current_buffer().to_string()
    }

    /// Handle a key. True if the prompt is complete.
    pub fn key(&mut self, key: Key, completions: Completions<'_>) -> io::Result<bool> {
        let mut complete = Complete {
            from: completions,
            is_first: false,
        };
        let done = self.keymap.handle_key(key, &mut self.editor, &mut complete);
        self.memory.take();
        done
    }

    /// Start a new line. A paste does not: the editor leaves out line ends after it.
    pub fn new_line(&mut self) -> io::Result<()> {
        let done = self.editor.insert_newline();
        self.memory.take();
        done
    }

    /// Add a text on a line of its own.
    pub fn append(&mut self, text: &str) -> io::Result<()> {
        if self.is_empty() {
            return self.paste(text);
        }
        self.with_line_ends(|editor| {
            editor.editor.move_cursor_to_end_of_buffer()?;
            editor.new_line()?;
            editor.paste(text)
        })
    }

    /// Do something with a cursor that can be after the last character of a line. In the normal
    /// mode of vi each drawing takes it back from there.
    fn with_line_ends(
        &mut self,
        change: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> io::Result<()> {
        let is_normal = self.vi && !self.needs_escape;
        self.editor.set_no_eol(false);
        let done = change(self);
        self.editor.set_no_eol(is_normal);
        done
    }

    pub fn paste(&mut self, text: &str) -> io::Result<()> {
        let done = self
            .keymap
            .handle_paste(text, &mut self.editor, &mut EmptyCompleter::new());
        self.memory.take();
        done
    }

    /// Draw it with at most `screen_rows - reserved` rows.
    pub fn draw(&mut self, reserved: usize) -> io::Result<Drawing> {
        self.editor.set_reserved_rows(reserved);
        self.editor.erase_display()?;
        self.memory.take();
        self.editor.display_term()?;
        let bytes = self.memory.take();
        let text = without_mode_changes(&String::from_utf8_lossy(&bytes));
        // The prompt comes first and begins with the mode.
        let mode = text.split("> ").next().unwrap_or_default();
        self.needs_escape = mode.ends_with('i');
        let layout = self.editor.screen_layout();
        Ok(Drawing {
            text,
            rows: layout.rows.max(1),
            cursor_row: layout.cursor_row,
            cursor_column: layout.cursor_col,
        })
    }

    /// Move the cursor to a row and column of the drawing.
    pub fn click(&mut self, reserved: usize, row: usize, column: usize) -> io::Result<()> {
        // To know the mode, and which rows are shown.
        let here = self.draw(reserved)?;
        if self.is_searching() {
            // It shows an old prompt.
            return Ok(());
        }
        let (columns, _) = sl_console::terminal_size()?;
        let places = self.places(usize::from(columns).max(1));
        let cursor = self.editor.cursor().min(places.len() - 1);
        let top = places[cursor].0.saturating_sub(here.cursor_row);
        // A click in a line past its end goes to its end, never to the next row.
        let target = (top + row, column);
        let after = places.partition_point(|place| *place <= target);
        // One before the start of a line goes there, and not to the end of the line above.
        let is_before = places.get(after).is_some_and(|place| place.0 == target.0)
            && !after
                .checked_sub(1)
                .is_some_and(|at| places[at].0 == target.0);
        let after = after + usize::from(is_before);
        self.with_line_ends(|editor| {
            editor.editor.move_cursor_to(after.saturating_sub(1))?;
            editor.memory.take();
            Ok(())
        })
    }

    /// The row and the column of the cursor before each character, and after the last one, as the
    /// editor draws them. It shows only some rows of a long text, and says nothing about the rest.
    fn places(&self, columns: usize) -> Vec<(usize, usize)> {
        let next = |(row, column): (usize, usize), width: usize| match column + width > columns {
            true if column > 0 => (row + 1, 0),
            _ => (row, column),
        };
        let add = |at: (usize, usize), width: usize| {
            let (row, column) = next(at, width);
            (row, column + width)
        };
        let prompt = self.prompt.width() + usize::from(self.vi);
        let mut at = (0..prompt).fold((0, 0), |at, _| add(at, 1));
        let mut places = Vec::new();
        for one in self.editor.current_buffer().range_graphemes_all() {
            if one == "\n" || one == "\r\n" {
                places.push((at.0, at.1.min(columns - 1)));
                at = (at.0 + 1, prompt.min(columns - 1));
                continue;
            }
            let (spaces, width) = match one {
                "\t" => (TAB, 1),
                one => (
                    1,
                    one.split(char::is_control)
                        .map(UnicodeWidthStr::width)
                        .sum(),
                ),
            };
            places.push(match next(at, width) {
                (row, column) if column >= columns => (row + 1, 0),
                place => place,
            });
            at = (0..spaces).fold(at, |at, _| add(at, width));
        }
        places.push(if at.1 >= columns { (at.0 + 1, 0) } else { at });
        places
    }
}

/// The editor turns these modes off each time it draws. That is right for a shell,
/// but here it would turn the mouse off.
fn without_mode_changes(text: &str) -> String {
    text.replace("\x1b[?1000l", "").replace("\x1b[?1l", "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_both_have_is_offered_once() {
        let agent = ["version", "vermin"].map(|name| AgentCommand {
            name: name.into(),
            description: String::new(),
            hint: None,
        });
        let from = Completions {
            own: &["/version", "/quit"],
            agent: &agent,
            cwd: Path::new("/"),
        };
        let mut complete = Complete {
            from,
            is_first: true,
        };
        assert_eq!(complete.completions("/ver"), ["/version", "/vermin"]);
    }
}
