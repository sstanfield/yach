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
use sl_liner::{DefaultEditorRules, Editor, Emacs, EmptyCompleter, History, KeyMap, Prompt};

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
    keymap: Emacs,
}

impl Default for Parts {
    fn default() -> Self {
        let memory = Memory::default();
        Self {
            writer: memory.clone(),
            memory,
            history: History::new(),
            buffer: String::new(),
            rules: DefaultEditorRules::default(),
            keymap: Emacs::new(),
        }
    }
}

impl Parts {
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
    keymap: &'a mut Emacs,
    memory: Memory,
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
            keymap: &mut parts.keymap,
            memory: parts.memory.clone(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.editor.current_buffer().is_empty()
    }

    pub fn text(&self) -> String {
        self.editor.current_buffer().to_string()
    }

    /// Handle a key. True if the prompt is complete.
    pub fn key(&mut self, key: Key) -> io::Result<bool> {
        let done = self
            .keymap
            .handle_key(key, &mut self.editor, &mut EmptyCompleter::new());
        self.memory.take();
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
        let layout = self.editor.screen_layout();
        Ok(Drawing {
            text: without_mode_changes(&String::from_utf8_lossy(&bytes)),
            rows: layout.rows.max(1),
            cursor_row: layout.cursor_row,
            cursor_column: layout.cursor_col,
        })
    }

    /// Move the cursor to a row and column of the drawing. The editor only knows
    /// where its cursor is, so walk there: it stays in the rows that are shown.
    pub fn click(&mut self, reserved: usize, row: usize, column: usize) -> io::Result<()> {
        let end = self.editor.current_buffer().num_graphemes();
        let mut here = self.draw(reserved)?;
        let place = |d: &Drawing| (d.cursor_row, d.cursor_column);
        let target = (row, column);
        // A click in a line past its end goes to its end, never to the next row.
        while place(&here) < target && self.editor.cursor() < end {
            let before = self.editor.cursor();
            self.editor.move_cursor_to(before + 1)?;
            let next = self.draw(reserved)?;
            if place(&next) > target {
                self.editor.move_cursor_to(before)?;
                break;
            }
            here = next;
        }
        while place(&here) > target && self.editor.cursor() > 0 {
            self.editor.move_cursor_to(self.editor.cursor() - 1)?;
            here = self.draw(reserved)?;
        }
        self.memory.take();
        Ok(())
    }
}

/// The editor turns these modes off each time it draws. That is right for a shell,
/// but here it would turn the mouse off.
fn without_mode_changes(text: &str) -> String {
    text.replace("\x1b[?1000l", "").replace("\x1b[?1l", "")
}
