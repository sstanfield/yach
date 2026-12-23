//! Text from an agent can have anything in it. This makes it safe for a terminal.

use std::fmt;

/// Text without control characters other than newline and tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SafeText(String);

impl SafeText {
    /// Each character is looked at by itself, so pieces of a text can be made safe
    /// one by one.
    pub fn new(text: &str) -> Self {
        Self(text.chars().filter_map(safe).collect())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SafeText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The character to show for c. `None` for nothing.
fn safe(c: char) -> Option<char> {
    match c {
        '\n' | '\t' => Some(c),
        // Part of a line end on some systems.
        '\r' => None,
        // C0, DEL and C1. Escape sequences start with one of these.
        c if c.is_control() => Some(char::REPLACEMENT_CHARACTER),
        // Direction changes can make a command look like another one.
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => Some(char::REPLACEMENT_CHARACTER),
        c => Some(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_text_stays() {
        let text = "a\tb\nπ 漢字 👩‍👩‍👧 e\u{301} \u{200f}";
        assert_eq!(SafeText::new(text).as_str(), text);
        assert_eq!(SafeText::new("a\r\nb").as_str(), "a\nb");
    }

    #[test]
    fn no_control_characters_are_left() {
        for text in [
            "\x1b[2J",
            "\x1b]52;c;aGk=\x07",
            "\u{9b}31m",
            "\u{9d}0;title\u{9c}",
            "\x1bP+q\x1b\\",
            "\0\x08\x0b\x0c\x0e\x7f",
            "rm \u{202e}fdsa",
        ] {
            let safe = SafeText::new(text);
            assert!(!safe.as_str().contains(char::is_control), "{safe:?}");
            assert!(!safe.as_str().contains('\u{202e}'), "{safe:?}");
        }
        for c in (0..=0x10ffff).filter_map(char::from_u32) {
            let shown = safe(c);
            assert!(shown.is_none_or(|c| !c.is_control() || c == '\n' || c == '\t'));
        }
    }
}
