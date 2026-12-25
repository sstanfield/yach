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
    /// It is not text, but drawn around it.
    pub is_frame: bool,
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
            is_frame: false,
        };
        at += len;
        column += width;
        Some(cluster)
    })
}

/// The length of the first cluster in bytes.
fn cluster_len(text: &str) -> usize {
    // Only these become one with others. Letters would be hidden, as one is drawn in two columns.
    let is_picture = |c| matches!(c, '\u{2190}'..='\u{2bff}' | '\u{1f000}'..='\u{1faff}');
    let is_flag = |c| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
    let mut chars = text.char_indices();
    let Some((_, first)) = chars.next() else {
        return 0;
    };
    if first == '\t' {
        // It is drawn as spaces, and a mark would hide that it is one.
        return 1;
    }
    let mut joined = false;
    let mut flag = is_flag(first);
    for (at, c) in chars {
        let belongs = (joined && is_picture(first) && is_picture(c))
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

/// A piece of a row in a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// The bytes that it shows or stands for.
    pub from: usize,
    pub to: usize,
    /// What is drawn there, if it is not the text itself.
    pub frame: Option<String>,
}

/// A row on the screen that shows cells of a table side by side. The cells are not
/// next to each other in the text when they are wrapped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridRow {
    /// Where the line of the text starts that it belongs to.
    pub line: usize,
    /// The first byte that is shown. Later rows always have a later one: a cell that has
    /// ended does not come back.
    pub start: usize,
    /// The byte after what is shown last.
    pub end: usize,
    pub parts: Vec<Part>,
}

impl GridRow {
    /// Where the parts with text start, empty ones too: the cells of the line.
    fn cells(&self) -> impl Iterator<Item = &Part> {
        self.parts.iter().filter(|part| part.frame.is_none())
    }
}

/// What is not shown as it is written, in the order of the text.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cover<'a> {
    /// Bytes that are not shown, from the first to the one after the last.
    pub hidden: &'a [(usize, usize)],
    pub grid: &'a [GridRow],
}

impl<'a> Cover<'a> {
    fn grid_row(&self, start: usize) -> Option<&'a GridRow> {
        let at = self.grid.binary_search_by_key(&start, |row| row.start);
        at.ok().and_then(|at| self.grid.get(at))
    }
}

/// The row that shows this byte.
pub fn row_at(rows: &[Row], at: usize, cover: Cover<'_>) -> usize {
    let last = rows
        .partition_point(|row| row.start <= at)
        .saturating_sub(1);
    let grid_row = |index: usize| rows.get(index).and_then(|row| cover.grid_row(row.start));
    let Some(line) = grid_row(last).map(|row| row.line) else {
        return last;
    };
    // The cells of a line go on in several rows. The first one has all of them.
    let is_same = |index: &usize| grid_row(*index).is_some_and(|row| row.line == line);
    let first = (0..=last).rev().take_while(is_same).last().unwrap_or(last);
    let cells_before = |row: &GridRow| row.cells().take_while(|cell| cell.from <= at).count();
    let Some(cell) = grid_row(first).and_then(|row| cells_before(row).checked_sub(1)) else {
        return first;
    };
    let shows = |index: &usize| {
        let part = grid_row(*index).and_then(|row| row.cells().nth(cell));
        part.is_some_and(|part| part.from <= at && part.from < part.to)
    };
    (first..=last).rev().find(shows).unwrap_or(first)
}

/// The clusters of a row as they are on the screen. Positions are those in the text.
pub fn row_clusters<'a>(
    text: &'a str,
    row: Row,
    cover: Cover<'a>,
) -> impl Iterator<Item = Cluster<'a>> {
    let source = move |from: usize, to: usize| {
        let clusters = shown(text.get(from..to).unwrap_or_default(), from, cover.hidden);
        clusters.map(move |cluster| Cluster {
            at: from + cluster.at,
            ..cluster
        })
    };
    let grid = cover.grid_row(row.start);
    let whole = grid.is_none().then(|| source(row.start, row.end));
    let parts = grid.map_or(&[][..], |grid| &grid.parts);
    let parts = parts.iter().flat_map(move |part| {
        let frame = part.frame.as_deref();
        let text = frame.is_none().then(|| source(part.from, part.to));
        let frame = clusters(frame.unwrap_or_default()).map(|cluster| Cluster {
            at: part.from,
            len: part.to - part.from,
            is_frame: true,
            ..cluster
        });
        text.into_iter().flatten().chain(frame)
    });
    whole.into_iter().flatten().chain(parts)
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
    hidden: &'a [(usize, usize)],
) -> impl Iterator<Item = Cluster<'a>> {
    let mut hidden = hidden
        .get(hidden.partition_point(|(_, end)| *end <= offset)..)
        .unwrap_or_default();
    clusters(row).map(move |cluster| {
        let at = offset + cluster.at;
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
    let grid = layout.cover.grid;
    let mut grid = grid
        .get(grid.partition_point(|row| row.start < from)..)
        .unwrap_or_default()
        .iter()
        .peekable();
    let mut start = from;
    while let Some(rest) = text.get(start..).filter(|rest| !rest.is_empty()) {
        let len = rest.find('\n').unwrap_or(rest.len());
        if grid.peek().is_some_and(|row| row.line == start) {
            while let Some(row) = grid.next_if(|row| row.line == start) {
                rows.push(Row {
                    start: row.start,
                    end: row.end,
                    indent: 0,
                });
            }
            start += len + 1;
            continue;
        }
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

/// Add the rows for one line that starts at offset. First and rest are the empty columns
/// before the first row and before the others.
pub fn wrap_line(
    line: &str,
    offset: usize,
    Layout {
        width, wrap, cover, ..
    }: Layout<'_>,
    (first, rest): (usize, usize),
    rows: &mut Vec<Row>,
) {
    // Most lines fit.
    if first + line.len() <= width && line.is_ascii() && !line.contains('\t') {
        rows.push(Row {
            start: offset,
            end: offset + line.len(),
            indent: first,
        });
        return;
    }
    let (mut start, mut indent) = (0, first);
    // Each row is measured from its start, as it is drawn: tabs count from there.
    while let Some(end) = row_end(
        line.get(start..).unwrap_or_default(),
        offset + start,
        width.saturating_sub(indent),
        wrap,
        cover.hidden,
    ) {
        rows.push(Row {
            start: offset + start,
            end: offset + start + end,
            indent,
        });
        start += end;
        indent = rest;
    }
    if start < line.len() || line.is_empty() {
        rows.push(Row {
            start: offset + start,
            end: offset + line.len(),
            indent,
        });
    }
}

/// Where the first row of this text ends, `None` if all of it fits. Never at 0.
fn row_end(
    text: &str,
    offset: usize,
    width: usize,
    wrap: Wrap,
    hidden: &[(usize, usize)],
) -> Option<usize> {
    let mut column = 0;
    // The place after the last space.
    let mut space = None;
    for cluster in shown(text, offset, hidden) {
        let is_space = wrap == Wrap::Words && cluster.text == " ";
        // A space at the edge is not seen.
        let fits = column + cluster.width <= width || (is_space && column >= width);
        if !fits && cluster.at > 0 {
            return Some(space.unwrap_or(cluster.at));
        }
        column += cluster.width;
        if is_space {
            space = Some(cluster.at + cluster.len);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_joiner_hides_nothing() {
        let all = |text| {
            clusters(text)
                .map(|c| (c.text, c.width))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            all("a\u{200d}b\u{200d}\tc"),
            [("a\u{200d}", 1), ("b\u{200d}", 1), ("\t", 6), ("c", 1)]
        );
        for one in [
            "\u{1f469}\u{200d}\u{1f4bb}",
            "\u{2764}\u{fe0f}\u{200d}\u{1f525}",
            "\u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
            "\u{1f469}\u{1f3fd}\u{200d}\u{2695}\u{fe0f}",
        ] {
            assert_eq!(all(one), [(one, 2)]);
        }
    }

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
                grid: &[],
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
        let widths = shown("*\u{301}*a", 0, &[(0, 1), (3, 4)]).map(|c| c.width);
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
                    let wide: usize = clusters(shown).map(|c| c.width).sum();
                    assert!(wide <= width || one, "{text:?} {width} {shown:?}");
                }
                assert!(text[at..].bytes().all(|b| b == b'\n'), "{text:?}");
            }
        }
    }

    /// A terminal erases nothing where a tab goes over, so none may come through.
    #[test]
    fn a_tab_with_a_mark() {
        for mark in ["\u{301}", "\u{fe0f}", "\u{200d}"] {
            let text = format!("\t{mark}a");
            assert_eq!(
                clusters(&text).next().map(|one| one.text),
                Some("\t"),
                "{mark:?}"
            );
        }
    }
}
