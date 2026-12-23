//! How text takes up space on the screen.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Columns between tab stops.
const TAB: usize = 8;

/// Something that is drawn as one: a character with its marks, or an emoji of
/// several characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cluster<'a> {
    pub text: &'a str,
    /// Where it starts, in bytes.
    pub at: usize,
    /// Its bytes in the source, those of text can be others.
    pub len: usize,
    pub width: usize,
}

/// The clusters of a line, which starts at column 0 (for tabs).
///
/// This is simpler than the rules of Unicode, and good enough to not cut what
/// belongs together.
pub fn clusters(line: &str) -> impl Iterator<Item = Cluster<'_>> {
    let mut at = 0;
    let mut column = 0;
    std::iter::from_fn(move || {
        let rest = line.get(at..).filter(|rest| !rest.is_empty())?;
        let len = cluster_len(rest);
        let text = rest.get(..len)?;
        let width = match text {
            "\t" => TAB - column % TAB,
            _ if len == 1 => 1,
            // No terminal uses more for one.
            _ => text.width().min(2),
        };
        let cluster = Cluster {
            text,
            at,
            len,
            width,
        };
        at += len;
        column += width;
        Some(cluster)
    })
}

/// The length of the first cluster in bytes.
fn cluster_len(text: &str) -> usize {
    let is_flag = |c| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
    let mut chars = text.char_indices();
    let Some((_, first)) = chars.next() else {
        return 0;
    };
    let mut joined = false;
    let mut flag = is_flag(first);
    for (at, c) in chars {
        let belongs = joined
            || c == '\u{200d}'
            || (flag && is_flag(c))
            // Marks, variation selectors and skin tones.
            || (c != '\n' && c != '\t' && c.width() == Some(0))
            || ('\u{1f3fb}'..='\u{1f3ff}').contains(&c);
        if !belongs {
            return at;
        }
        flag = false;
        joined = c == '\u{200d}';
    }
    text.len()
}

/// A row on the screen: bytes start to end of the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub start: usize,
    pub end: usize,
    /// Empty columns before it, or those of a label.
    pub indent: usize,
}

/// Columns left of a line that are not part of the text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Margin {
    /// Where the line starts, in bytes.
    pub line: usize,
    /// For the first row of the line.
    pub first: usize,
    /// For the other rows.
    pub rest: usize,
    /// Shown in the first row.
    pub label: String,
}

/// Something else that is shown for one cluster, such as the padding of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glyph {
    /// The byte where the cluster starts.
    pub at: usize,
    pub width: usize,
    pub text: String,
}

/// What is not shown as it is written, in the order of the text.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cover<'a> {
    /// Bytes that are not shown, from the first to the one after the last.
    pub hidden: &'a [(usize, usize)],
    pub glyphs: &'a [Glyph],
}

/// How to wrap a text. Lists are in the order of the text.
#[derive(Debug, Clone, Copy)]
pub struct Layout<'a> {
    pub width: usize,
    pub wrap: Wrap,
    pub cover: Cover<'a>,
    pub margins: &'a [Margin],
}

/// The clusters of a row with their width on the screen: nothing for hidden ones.
/// Offset is where the row starts in the text.
pub fn shown<'a>(
    row: &'a str,
    offset: usize,
    cover: Cover<'a>,
) -> impl Iterator<Item = Cluster<'a>> {
    let glyphs = cover.glyphs;
    let first = glyphs.partition_point(|g| g.at < offset);
    let mut glyphs = glyphs.get(first..).unwrap_or_default().iter().peekable();
    let mut hidden = cover
        .hidden
        .get(cover.hidden.partition_point(|(_, end)| *end <= offset)..)
        .unwrap_or_default();
    clusters(row).map(move |cluster| {
        let at = offset + cluster.at;
        if let Some(glyph) = glyphs.next_if(|g| g.at == at) {
            return Cluster {
                text: &glyph.text,
                width: glyph.width,
                ..cluster
            };
        }
        while let Some((_, rest)) = hidden.split_first().filter(|((_, end), _)| *end <= at) {
            hidden = rest;
        }
        // A mark with something on top is not only a mark.
        let is_hidden = hidden
            .first()
            .is_some_and(|(start, end)| *start <= at && at + cluster.len <= *end);
        Cluster {
            width: if is_hidden { 0 } else { cluster.width },
            ..cluster
        }
    })
}

/// Where rows may end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrap {
    /// After a space, if there is one.
    Words,
    Anywhere,
}

/// Add the rows for the lines of text from the byte from on, which is the start of
/// a line. A newline at the very end does not start another row.
pub fn wrap(text: &str, from: usize, layout: Layout<'_>, rows: &mut Vec<Row>) {
    let layout = Layout {
        width: layout.width.max(1),
        ..layout
    };
    let mut margins = layout
        .margins
        .iter()
        .skip_while(|m| m.line < from)
        .peekable();
    let mut start = from;
    while let Some(rest) = text.get(start..).filter(|rest| !rest.is_empty()) {
        let len = rest.find('\n').unwrap_or(rest.len());
        let margin = margins.next_if(|m| m.line == start);
        // Some of the text always fits.
        let indent = |of: fn(&Margin) -> usize| margin.map_or(0, of).min(layout.width / 2);
        let indents = (indent(|m| m.first), indent(|m| m.rest));
        wrap_line(
            rest.get(..len).unwrap_or(rest),
            start,
            layout,
            indents,
            rows,
        );
        start += len + 1;
    }
}

fn wrap_line(
    line: &str,
    offset: usize,
    Layout {
        width, wrap, cover, ..
    }: Layout<'_>,
    (first, rest): (usize, usize),
    rows: &mut Vec<Row>,
) {
    let glyphs = cover.glyphs;
    let next = glyphs.get(glyphs.partition_point(|g| g.at < offset));
    let is_plain = next.is_none_or(|g| g.at >= offset + line.len());
    // Most lines fit.
    if is_plain && first + line.len() <= width && line.is_ascii() && !line.contains('\t') {
        rows.push(Row {
            start: offset,
            end: offset + line.len(),
            indent: first,
        });
        return;
    }
    // Tabs count from the start of the line, so all is measured once.
    let (mut start, mut column, mut indent) = (0, 0, first);
    // The place after the last space of this row, and the columns up to there.
    let mut space: Option<(usize, usize)> = None;
    for cluster in shown(line, offset, cover) {
        let end = cluster.at + cluster.len;
        if wrap == Wrap::Words && cluster.text == " " && indent + column >= width {
            // A space at the edge is not seen.
            column += 1;
            space = Some((end, column));
            continue;
        }
        // Again when what moved to the next row fills that one too.
        while indent + column + cluster.width > width && cluster.at > start {
            let (at, used) = match space.take() {
                Some(space) if wrap == Wrap::Words => space,
                _ => (cluster.at, column),
            };
            rows.push(Row {
                start: offset + start,
                end: offset + at,
                indent,
            });
            start = at;
            column -= used;
            indent = rest;
        }
        column += cluster.width;
        if cluster.width > 0 && line.get(cluster.at..end) != Some(cluster.text) {
            // The columns of a table stay in one row.
            space = None;
        } else if cluster.text == " " {
            space = Some((end, column));
        }
    }
    if start < line.len() || line.is_empty() {
        rows.push(Row {
            start: offset + start,
            end: offset + line.len(),
            indent,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(width: usize, wrap: Wrap) -> Layout<'static> {
        Layout {
            width,
            wrap,
            cover: Cover::default(),
            margins: &[],
        }
    }

    #[test]
    fn margins_and_hidden_marks() {
        let text = "x\n- **ab** cd ef";
        let margin = Margin {
            line: 2,
            rest: 2,
            ..Margin::default()
        };
        let layout = Layout {
            cover: Cover {
                hidden: &[(4, 6), (8, 10)],
                glyphs: &[],
            },
            margins: &[margin],
            ..layout(7, Wrap::Words)
        };
        let mut found = Vec::new();
        wrap(text, 0, layout, &mut found);
        let found: Vec<_> = found
            .iter()
            .map(|r| (r.indent, &text[r.start..r.end]))
            .collect();
        assert_eq!(found, [(0, "x"), (0, "- **ab** cd "), (2, "ef")]);
        // A star with a mark on it is shown.
        let widths = shown(
            "*\u{301}*a",
            0,
            Cover {
                hidden: &[(0, 1), (3, 4)],
                glyphs: &[],
            },
        )
        .map(|c| c.width);
        assert!(widths.eq([1, 0, 1]));
    }

    fn rows(text: &str, width: usize, how: Wrap) -> Vec<&str> {
        let mut rows = Vec::new();
        wrap(text, 0, layout(width, how), &mut rows);
        rows.iter().map(|r| &text[r.start..r.end]).collect()
    }

    #[test]
    fn what_belongs_together() {
        let all = |text| {
            clusters(text)
                .map(|c| (c.text, c.width))
                .collect::<Vec<_>>()
        };
        assert_eq!(all("ae\u{301}漢"), [("a", 1), ("e\u{301}", 1), ("漢", 2)]);
        assert_eq!(all("👩\u{200d}👩\u{200d}👧x")[0].1, 2);
        assert_eq!(all("👩\u{200d}👩\u{200d}👧x").len(), 2);
        assert_eq!(all("👍🏽!").len(), 2);
        assert_eq!(all("🇩🇪🇫🇷").len(), 2);
        assert_eq!(all("a\tb"), [("a", 1), ("\t", 7), ("b", 1)]);
    }

    #[test]
    fn words() {
        let words = |text, width| rows(text, width, Wrap::Words);
        assert_eq!(words("hello big world", 9), ["hello big ", "world"]);
        assert_eq!(words("hello big world", 8), ["hello ", "big ", "world"]);
        assert_eq!(words("hello", 5), ["hello"]);
        assert_eq!(words("hello ", 5), ["hello "]);
        assert_eq!(words("abcdefgh ij", 3), ["abc", "def", "gh ", "ij"]);
        assert_eq!(words("a\n\nb\n", 5), ["a", "", "b"]);
        assert_eq!(words("漢字漢字", 5), ["漢字", "漢字"]);
        assert_eq!(rows("hello big", 7, Wrap::Anywhere), ["hello b", "ig"]);
    }

    /// Every byte is in one row in order, and nothing is too wide.
    #[test]
    fn nothing_is_lost() {
        let parts = [
            "a",
            " ",
            "漢",
            "e\u{301}",
            "word",
            "\n",
            "\t",
            "👩\u{200d}👧",
            "  ",
        ];
        let mut seed = 7_usize;
        for _ in 0..3000 {
            let mut text = String::new();
            for _ in 0..seed % 40 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                text.push_str(parts[(seed >> 33) % parts.len()]);
            }
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let width = 1 + (seed >> 40) % 12;
            for how in [Wrap::Words, Wrap::Anywhere] {
                let mut found = Vec::new();
                wrap(&text, 0, layout(width, how), &mut found);
                let mut at = 0;
                for row in &found {
                    assert!(row.start == at || text.as_bytes()[at] == b'\n', "{text:?}");
                    at = row.end;
                    let shown = text[row.start..row.end].trim_end_matches(' ');
                    let one = clusters(shown).count() <= 1;
                    let tabs = shown.contains('\t');
                    let wide: usize = clusters(shown).map(|c| c.width).sum();
                    assert!(wide <= width || one || tabs, "{text:?} {width} {shown:?}");
                }
                assert!(text[at..].bytes().all(|b| b == b'\n'), "{text:?}");
            }
        }
    }
}
