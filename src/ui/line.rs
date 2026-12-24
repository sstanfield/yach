//! One row of the screen.

use std::fmt::Write;
use std::time::Duration;

use super::text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub color: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub reverse: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Red = 31,
    Green = 32,
    Yellow = 33,
    Cyan = 36,
}

impl Style {
    pub const PLAIN: Self = Self {
        color: None,
        bold: false,
        dim: false,
        italic: false,
        reverse: false,
    };
    pub const BOLD: Self = Self {
        bold: true,
        ..Self::PLAIN
    };
    pub const DIM: Self = Self {
        dim: true,
        ..Self::PLAIN
    };
    pub const ITALIC: Self = Self {
        italic: true,
        ..Self::PLAIN
    };
    pub const REVERSE: Self = Self {
        reverse: true,
        ..Self::PLAIN
    };

    pub const fn color(color: Color) -> Self {
        Self {
            color: Some(color),
            ..Self::PLAIN
        }
    }

    /// Both together. The color of the other one wins.
    pub fn and(self, other: Self) -> Self {
        Self {
            color: other.color.or(self.color),
            bold: self.bold || other.bold,
            dim: self.dim || other.dim,
            italic: self.italic || other.italic,
            reverse: self.reverse || other.reverse,
        }
    }

    pub fn reversed(self, reverse: bool) -> Self {
        Self {
            reverse: self.reverse != reverse,
            ..self
        }
    }
}

/// How long the mark of something active stays the same. Slow, so that it does not distract.
pub const STEP: Duration = Duration::from_millis(200);

/// What the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub color: bool,
    /// False if only ASCII is safe.
    pub unicode: bool,
}

impl Look {
    /// A symbol, or its ASCII form.
    pub fn symbol(self, symbol: &'static str, ascii: &'static str) -> &'static str {
        if self.unicode { symbol } else { ascii }
    }

    /// The mark of something that is active for so long. It turns, one step at a time.
    pub fn turning(self, time: Duration) -> &'static str {
        match time.as_millis() / STEP.as_millis() % 4 {
            0 => self.symbol("◐", "|"),
            1 => self.symbol("◓", "/"),
            2 => self.symbol("◑", "-"),
            _ => self.symbol("◒", "\\"),
        }
    }
}

/// Collects the text of a row, never more than fits.
#[derive(Debug)]
pub struct Line {
    out: String,
    style: Style,
    column: usize,
    /// Where the text ends. Less than the row when something did not fit.
    end: usize,
    width: usize,
    look: Look,
}

impl Line {
    pub fn new(width: usize, look: Look) -> Self {
        Self {
            out: String::new(),
            style: Style::PLAIN,
            column: 0,
            end: width,
            width,
            look,
        }
    }

    /// Columns without text, also when something did not fit.
    pub fn free(&self) -> usize {
        self.width - self.column
    }

    /// Spaces up to the end of the row, also when something did not fit.
    pub fn fill(&mut self, count: usize, style: Style) {
        self.end = self.width;
        self.spaces(count, style);
    }

    pub fn left(&self) -> usize {
        self.end - self.column
    }

    /// Add text without control characters. Tabs count from here.
    pub fn text(&mut self, text: &str, style: Style) {
        for cluster in text::clusters(text) {
            if !self.cluster(cluster.text, cluster.width, style) {
                return;
            }
        }
    }

    /// Add one cluster. False if it does not fit, then nothing more does.
    pub fn cluster(&mut self, text: &str, width: usize, style: Style) -> bool {
        if text == "\t" {
            let width = width.min(self.left());
            self.spaces(width, style);
            return true;
        }
        if width > self.left() {
            self.end = self.column;
            return false;
        }
        self.set(style);
        if self.look.unicode || text.is_ascii() {
            self.out.push_str(text);
        } else {
            self.out.extend(std::iter::repeat_n('?', width));
        }
        self.column += width;
        true
    }

    pub fn spaces(&mut self, count: usize, style: Style) {
        let count = count.min(self.left());
        self.set(style);
        self.out.extend(std::iter::repeat_n(' ', count));
        self.column += count;
    }

    fn set(&mut self, style: Style) {
        let style = Style {
            color: style.color.filter(|_| self.look.color),
            ..style
        };
        if style == self.style {
            return;
        }
        self.out.push_str("\x1b[0");
        for (on, code) in [
            (style.bold, 1),
            (style.dim, 2),
            (style.italic, 3),
            (style.reverse, 7),
        ] {
            if on {
                // Writing to a String does not fail.
                let _ = write!(self.out, ";{code}");
            }
        }
        if let Some(color) = style.color {
            let _ = write!(self.out, ";{}", color as u8);
        }
        self.out.push('m');
        self.style = style;
    }

    /// The text with escape sequences. It ends in the normal style and clears the
    /// rest of the row.
    pub fn finish(mut self) -> String {
        self.set(Style::PLAIN);
        // After the last column the cursor is still on it, and this would clear it.
        if self.column < self.width {
            self.out.push_str("\x1b[K");
        }
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOK: Look = Look {
        color: true,
        unicode: true,
    };

    #[test]
    fn styles_and_clipping() {
        let mut line = Line::new(5, LOOK);
        line.text("ab", Style::color(Color::Red));
        line.text("漢漢", Style::PLAIN);
        // Does not fill the hole with the next one.
        line.text("x", Style::PLAIN);
        assert_eq!(line.finish(), "\x1b[0;31mab\x1b[0m漢\x1b[K");
        let mut line = Line::new(5, LOOK);
        line.text("abcdef", Style::PLAIN);
        assert_eq!(line.finish(), "abcde", "the last column is kept");
        let plain = Look {
            color: false,
            unicode: false,
        };
        let mut line = Line::new(9, plain);
        line.text("漢a", Style::color(Color::Red));
        assert_eq!(line.finish(), "??a\x1b[K");
    }
}
