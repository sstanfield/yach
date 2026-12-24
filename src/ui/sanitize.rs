//! Text from an agent can have anything in it. This makes it safe for a terminal.

use std::fmt;

/// Text without control characters other than newline and tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SafeText(String);

impl SafeText {
    /// For messages. Joiners and direction marks that some scripts and emoji need
    /// stay.
    ///
    /// Each character is looked at by itself, so pieces of a text can be made safe
    /// one by one.
    pub fn new(text: &str) -> Self {
        Self(text.chars().filter_map(safe).collect())
    }

    /// For commands, paths, output and what the user has to approve: characters
    /// that cannot be seen are shown too.
    pub fn exact(text: &str) -> Self {
        let show = |c| match c {
            c if is_invisible(c) => Some(char::REPLACEMENT_CHARACTER),
            c => safe(c),
        };
        Self(text.chars().filter_map(show).collect())
    }

    /// Text on one line: a newline or tab is a space.
    pub fn one_line(text: &str) -> Self {
        Self(Self::exact(text).0.replace(['\n', '\t'], " "))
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
        // Line and paragraph separator, some terminals move the cursor.
        '\u{2028}' | '\u{2029}' => Some('\n'),
        c => Some(c),
    }
}

/// Zero-width characters, marks and tags. Variation selectors stay, they only
/// change how the character before them looks.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2065}'
        | '\u{206a}'..='\u{206f}' | '\u{feff}' | '\u{fff0}'..='\u{fffb}'
        // The last two of the first range are part of many emoji, and say nothing else.
        | '\u{fe00}'..='\u{fe0d}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{115f}' | '\u{1160}' | '\u{3164}' | '\u{ffa0}' | '\u{e0000}'..='\u{e0fff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_text_stays() {
        let text = "a\tb\nπ 漢字 👩‍👩‍👧 e\u{301} \u{200f}";
        assert_eq!(SafeText::new(text).as_str(), text);
        assert_eq!(SafeText::new("a\r\nb").as_str(), "a\nb");
        assert_eq!(
            SafeText::exact("a\tb\n漢 e\u{301}").as_str(),
            "a\tb\n漢 e\u{301}"
        );
        assert_eq!(SafeText::one_line("a\nb\tc").as_str(), "a b c");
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

    #[test]
    fn exact_text_hides_nothing() {
        for text in [
            "r\u{200b}m",
            "a\u{200d}",
            "\u{feff}x",
            "\u{e0041}",
            "\u{3164}",
            "a\u{34f}b",
            "a\u{fe01}",
        ] {
            let safe = SafeText::exact(text);
            assert!(safe.as_str().contains('\u{fffd}'), "{text:?}");
        }
    }
}
