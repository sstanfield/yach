//! Styles for the part of Markdown that agents write most: headings, emphasis,
//! lists, quotes and code.
//!
//! The text itself stays as it is, so that copying gives the source. This only
//! says how parts of it look, and which marks are not shown. When in doubt a
//! character is text: better a star too much than one missing in a command.

use super::line::{Color, Style};
use super::text::Margin;

/// How a text looks. All positions are bytes of the text, in order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Marks {
    /// The style from a byte on.
    pub styles: Vec<(usize, Style)>,
    /// Marks that are not shown.
    pub hidden: Vec<(usize, usize)>,
    pub margins: Vec<Margin>,
}

impl Marks {
    pub fn clear(&mut self) {
        self.cut(0);
    }

    /// Forget everything from this byte on.
    pub fn cut(&mut self, from: usize) {
        self.styles
            .truncate(self.styles.partition_point(|(at, _)| *at < from));
        self.hidden
            .truncate(self.hidden.partition_point(|(at, _)| *at < from));
        self.margins
            .truncate(self.margins.partition_point(|m| m.line < from));
    }

    pub fn style(&mut self, at: usize, style: Style) {
        if self.styles.last().is_none_or(|(_, last)| *last != style) {
            self.styles.push((at, style));
        }
    }

    pub fn style_at(&self, at: usize) -> Style {
        let after = self.styles.partition_point(|(from, _)| *from <= at);
        let style = after.checked_sub(1).and_then(|i| self.styles.get(i));
        style.map_or(Style::PLAIN, |(_, style)| *style)
    }
}

/// The start of a code block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fence {
    mark: char,
    count: usize,
}

/// Reads a text that grows.
#[derive(Debug, Default)]
pub struct Markdown {
    /// The code block that the last line is in.
    open: Option<Fence>,
}

const CODE: Style = Style::color(Color::Cyan);

/// The longest line with emphasis. Nobody writes longer ones.
const LONGEST: usize = 16 * 1024;

impl Markdown {
    /// Mark the lines from this byte on, the start of a line. The last one may get
    /// more text, then it is marked again.
    pub fn mark(&mut self, text: &str, from: usize, base: Style, color: bool, marks: &mut Marks) {
        marks.cut(from);
        let mut at = from;
        for line in text.get(from..).unwrap_or_default().split_inclusive('\n') {
            let content = line.strip_suffix('\n').unwrap_or(line);
            let mut line_marks = LineMarks {
                line: content,
                at,
                color,
                marks,
            };
            let open = line_marks.line(self.open, base);
            if line.ends_with('\n') {
                self.open = open;
            }
            at += line.len();
        }
    }
}

/// Marks one line.
struct LineMarks<'a> {
    line: &'a str,
    /// Where it starts in the text.
    at: usize,
    /// Without color, code keeps its marks.
    color: bool,
    marks: &'a mut Marks,
}

impl LineMarks<'_> {
    /// Returns the code block that the next line is in.
    fn line(&mut self, open: Option<Fence>, base: Style) -> Option<Fence> {
        let content = self.line.trim_start_matches(' ');
        let indent = self.line.len() - content.len();
        let mark = content.chars().next().unwrap_or(' ');
        let count = content.chars().take_while(|c| *c == mark).count();
        let rest = content.trim_start_matches(mark);
        if let Some(fence) = open {
            let ends = mark == fence.mark && count >= fence.count && rest.trim().is_empty();
            let style = if ends { Style::DIM } else { CODE };
            self.marks.style(self.at, style);
            return open.filter(|_| !ends);
        }
        match mark {
            '`' | '~' if count >= 3 && !(mark == '`' && rest.contains('`')) => {
                self.marks.style(self.at, Style::DIM);
                return Some(Fence { mark, count });
            }
            '#' if count <= 6 && rest.starts_with(' ') => {
                self.marks.style(self.at, base.and(Style::BOLD));
                self.inline(indent + count, self.line.len(), base.and(Style::BOLD));
            }
            '>' => {
                self.margin(indent + 2);
                self.marks.style(self.at, base.and(Style::DIM));
                self.inline(indent + 1, self.line.len(), base.and(Style::DIM));
            }
            // A table is aligned with its marks.
            '|' => self.marks.style(self.at, base),
            _ => {
                let bullet = bullet_len(content);
                if bullet > 0 {
                    self.margin(indent + bullet);
                    self.marks.style(self.at, base.and(Style::BOLD));
                }
                self.marks.style(self.at + indent + bullet, base);
                self.inline(indent + bullet, self.line.len(), base);
            }
        }
        None
    }

    fn margin(&mut self, rest: usize) {
        self.marks.margins.push(Margin {
            line: self.at,
            first: 0,
            rest,
            label: String::new(),
        });
    }

    fn hide(&mut self, from: usize, to: usize) {
        self.marks.hidden.push((self.at + from, self.at + to));
    }

    /// Code and emphasis between two bytes of the line. The style there is set.
    fn inline(&mut self, from: usize, to: usize, style: Style) {
        if self.line.len() > LONGEST {
            return;
        }
        let bytes = self.line.as_bytes();
        let run = |at: usize| {
            let mark = bytes.get(at);
            let same = bytes.get(at..to).unwrap_or_default().iter();
            same.take_while(|b| Some(*b) == mark).count()
        };
        // Marks without an end are not looked for again, that would take very long
        // in a line full of them.
        let mut missing: Vec<(u8, usize)> = Vec::new();
        let mut at = from;
        while at < to {
            let mark = bytes.get(at).copied().unwrap_or_default();
            match mark {
                b'\\' => {
                    // The next one is text. It may be longer than a byte, those
                    // are not marks.
                    at += 2;
                    continue;
                }
                b'`' | b'*' | b'_' => {}
                _ => {
                    at += 1;
                    continue;
                }
            }
            let count = run(at);
            let inside = at + count;
            // Two of them are part of names like __init__.
            let most = if mark == b'_' { 1 } else { 3 };
            let may_open = count <= most
                && !missing.contains(&(mark, count))
                && (mark == b'`' || self.opens(at, inside));
            if !may_open {
                at = inside;
                continue;
            }
            // Its end is a run of the same length.
            let mut end = inside;
            let end = loop {
                let Some(next) = bytes
                    .get(end..to)
                    .and_then(|rest| rest.iter().position(|b| *b == mark))
                else {
                    break None;
                };
                let start = end + next;
                let length = run(start);
                end = start + length;
                if length == count && (mark == b'`' || self.closes(start, end)) {
                    break Some(start);
                }
            };
            let Some(end) = end else {
                missing.push((mark, count));
                at = inside;
                continue;
            };
            let after = end + count;
            // An underscore is often part of a name, so it is always shown.
            if mark == b'*' || (mark == b'`' && self.color) {
                self.hide(at, inside);
            }
            if mark == b'`' {
                self.marks.style(self.at + at, style.and(CODE));
            } else {
                let inner = match count {
                    1 => Style::ITALIC,
                    2 => Style::BOLD,
                    _ => Style::BOLD.and(Style::ITALIC),
                };
                self.marks.style(self.at + at, style.and(inner));
                self.inline(inside, end, style.and(inner));
            }
            if mark == b'*' || (mark == b'`' && self.color) {
                self.hide(end, after);
            }
            self.marks.style(self.at + after, style);
            at = after;
        }
    }

    /// Whether emphasis can start here: after a space or a bracket, and before
    /// something that is not a pattern or a path.
    fn opens(&self, at: usize, inside: usize) -> bool {
        let before = self.line.get(..at).and_then(|s| s.chars().next_back());
        let next = self.line.get(inside..).and_then(|s| s.chars().next());
        before.is_none_or(|c| c.is_whitespace() || !c.is_ascii() || "([{\"'-:*_".contains(c))
            && next.is_some_and(|c| {
                c.is_alphanumeric()
                    || !(c.is_ascii() || c.is_whitespace())
                    || "`\"'([{<$_*#@+-~".contains(c)
            })
    }

    /// Whether emphasis can end here: after something, and not in a word or path.
    fn closes(&self, start: usize, after: usize) -> bool {
        let before = self.line.get(..start).and_then(|s| s.chars().next_back());
        let next = self.line.get(after..).and_then(|s| s.chars().next());
        before.is_some_and(|c| !c.is_whitespace())
            && next.is_none_or(|c| {
                c.is_whitespace() || !c.is_ascii() || ".,;:!?)]}\"'*_-`".contains(c)
            })
    }
}

/// The length of "- " or "1. " and the spaces after it, 0 if there is none.
fn bullet_len(content: &str) -> usize {
    let digits = content.len()
        - content
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
    let marks: &[char] = if digits == 0 {
        &['-', '*', '+']
    } else {
        &['.', ')']
    };
    let after = content.get(digits..).and_then(|c| c.strip_prefix(marks));
    let Some(after) = after.filter(|a| a.starts_with(' ') && digits <= 9) else {
        return 0;
    };
    let text = after.trim_start_matches(' ');
    // Many spaces are not a wide margin.
    digits + 1 + (after.len() - text.len()).min(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(text: &str) -> Marks {
        let mut marks = Marks::default();
        Markdown::default().mark(text, 0, Style::PLAIN, true, &mut marks);
        marks
    }

    /// The text as it is shown, with a letter for each style that differs from
    /// plain text.
    fn shown(text: &str) -> String {
        let marks = marks(text);
        let mut out = String::new();
        let mut last = String::new();
        for (at, c) in text.char_indices() {
            if marks
                .hidden
                .iter()
                .any(|(from, to)| (*from..*to).contains(&at))
            {
                continue;
            }
            let style = marks.style_at(at);
            let mut name = String::new();
            for (is, letter) in [
                (style.bold, 'b'),
                (style.italic, 'i'),
                (style.dim, 'd'),
                (style.color == Some(Color::Cyan), 'c'),
            ] {
                if is {
                    name.push(letter);
                }
            }
            if name != last {
                out.push_str(&format!("<{name}>"));
                last = name;
            }
            out.push(c);
        }
        out
    }

    #[test]
    fn what_is_styled() {
        for (text, expected) in [
            ("a **b** c", "a <b>b<> c"),
            ("a *b* c", "a <i>b<> c"),
            ("***a***.", "<bi>a<>."),
            ("**a *b* c**", "<b>a <bi>b<b> c"),
            ("**`a` b**", "<bc>a<b> b"),
            ("a `b*c*` d", "a <c>b*c*<> d"),
            ("``a`b``", "<c>a`b"),
            ("_a_ b", "<i>_a_<> b"),
            ("## a *b*", "<b>## a <bi>b"),
            ("- a\n  12) b", "<b>- <>a\n<b>  12) <>b"),
            ("> a", "<d>> a"),
            ("**重要**です", "<b>重要<>です"),
            (
                "```rust\n**a**\n``\n```\nb",
                "<d>```rust\n<c>**a**\n``\n<d>```\n<>b",
            ),
            ("~~~\n```\n~~~~ \n*b*", "<d>~~~\n<c>```\n<d>~~~~ \n<i>b"),
        ] {
            assert_eq!(shown(text), expected, "{text:?}");
        }
    }

    #[test]
    fn what_is_text() {
        for text in [
            "2 * 3 * 4 and 2*3*4",
            "a*b*c",
            "*.rs, *.toml and src/**/*.rs",
            "*.rs,*.toml",
            "f(*args, **kwargs)",
            "*a = *b",
            "snake_case_name and __init__.py",
            "**not closed",
            "not opened**",
            "** a **",
            r"\*a\* and \`b\`",
            "`open",
            "| *a* | `b` |",
            "#hashtag",
            "-1 and 1.5",
            "+",
            "[a](http://b/c_d_e)",
        ] {
            assert_eq!(shown(text), text, "{text:?}");
            assert_eq!(marks(text).hidden, []);
        }
    }

    /// However it arrives, it looks the same.
    #[test]
    fn piece_by_piece() {
        let text = "# A\n\n- **b** and `c`\n\n```\nx **y**\n```\n> 漢 *d*\n1. e\n";
        let mut state = Markdown::default();
        let mut pieces = Marks::default();
        for (at, c) in text.char_indices() {
            let from = text[..at].rfind('\n').map_or(0, |at| at + 1);
            let end = at + c.len_utf8();
            state.mark(&text[..end], from, Style::PLAIN, true, &mut pieces);
        }
        assert_eq!(pieces, marks(text));
    }

    #[test]
    fn code_keeps_its_marks_without_color() {
        let mut marks = Marks::default();
        Markdown::default().mark("`a` **b**", 0, Style::PLAIN, false, &mut marks);
        assert_eq!(marks.hidden, [(4, 6), (7, 9)]);
    }

    #[test]
    fn hostile_lines_are_fast() {
        let start = std::time::Instant::now();
        for piece in ["*a ", "**a ", "`a ``b ", "*a **b ***c _d ", "**a* ", "\\"] {
            let line = piece.repeat(LONGEST / piece.len()) + "\n";
            marks(&line.repeat(50));
        }
        marks(&"*a* ".repeat(1_000_000));
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }
}
