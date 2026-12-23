//! Tables with columns that are aligned and wrap.
//!
//! The text stays as it is here too: this only says which parts of it are next to each
//! other on the screen, and what is drawn between them.

use super::{LineMarks, Marks, Paper, Style};
use crate::ui::text::{self, GridRow, Layout, Part, Wrap, shown};

/// The least columns for cells that are wrapped.
const NARROWEST: usize = 6;

/// A cell: bytes of the line, without the lines around it.
struct Cell {
    from: usize,
    to: usize,
    /// Its text without spaces around it.
    text: (usize, usize),
    /// Columns of that text.
    width: usize,
    /// Columns of its longest word.
    word: usize,
}

struct TableRow<'a> {
    /// Where it starts in the text.
    at: usize,
    line: &'a str,
    /// Where the lines between cells are.
    pipes: Vec<usize>,
    cells: Vec<Cell>,
}

/// Mark lines that all start with |. False, and nothing is marked, if they are not a
/// table or the window is too narrow.
pub fn mark(text: &str, at: usize, paper: Paper, marks: &mut Marks) -> bool {
    let mut rows = Vec::new();
    let mut start = at;
    for line in text.split_inclusive('\n') {
        rows.push(row(line.strip_suffix('\n').unwrap_or(line), start));
        start += line.len();
    }
    // The second line makes it a table. Tabs have no width of their own.
    let is_table = rows.get(1).is_some_and(is_ruler) && !text.contains('\t');
    if !is_table {
        return false;
    }
    for (index, row) in rows.iter_mut().enumerate() {
        let is_head = index == 0;
        let bold = if is_head { Style::BOLD } else { Style::PLAIN };
        style(row, index == 1, paper, paper.base.and(bold), marks);
    }
    let Some(widths) = columns(&rows, paper.width) else {
        marks.cut(at);
        return false;
    };
    let to_the_right: Vec<bool> = rows.get(1).map_or(Vec::new(), |ruler| {
        let cells = ruler.cells.iter();
        cells.map(|cell| is_right(ruler, cell)).collect()
    });
    let grid = Grid {
        widths: &widths,
        to_the_right: &to_the_right,
        paper,
    };
    for (index, row) in rows.iter().enumerate() {
        if index == 1 {
            marks.grid.push(grid.ruler(row));
        } else {
            grid.row(row, marks);
        }
    }
    true
}

/// How wide the columns are, if there is enough room.
fn columns(rows: &[TableRow<'_>], width: usize) -> Option<Vec<usize>> {
    let count = rows.iter().map(|row| row.cells.len()).max()?;
    // A line and two spaces for each, and the line at the end.
    let room = width.checked_sub(3 * count + 1)?;
    let mut widest = vec![1; count];
    let mut words = vec![1; count];
    for row in rows {
        let columns = widest.iter_mut().zip(&mut words);
        for ((width, word), cell) in columns.zip(&row.cells) {
            *width = cell.width.max(*width);
            *word = cell.word.max(*word);
        }
    }
    if widest.iter().sum::<usize>() <= room {
        return Some(widest);
    }
    // Words stay whole if they can, only the longest ones are broken.
    let limited = |limit: usize| words.iter().map(move |word| *word.min(&limit));
    let fits = |limit: usize| limited(limit).sum::<usize>() <= room;
    if !fits(NARROWEST) {
        return None;
    }
    // No word can use more than there is.
    let (mut limit, mut too_many) = (NARROWEST, room + 1);
    while too_many.saturating_sub(limit) > 1 {
        let middle = limit.midpoint(too_many);
        if fits(middle) {
            limit = middle;
        } else {
            too_many = middle;
        }
    }
    let mut widths: Vec<usize> = limited(limit).collect();
    // The rest is for those that have the most to say.
    let mut left = room - widths.iter().sum::<usize>();
    let missing = |widths: &[usize]| -> Vec<usize> {
        let both = widest.iter().zip(widths);
        both.map(|(most, width)| most - width).collect()
    };
    let parts = missing(&widths);
    let all = parts.iter().sum::<usize>().max(1);
    let share = left;
    for (width, part) in widths.iter_mut().zip(&parts) {
        // Less than all of the part, since not everything fits.
        let more = share.saturating_mul(*part) / all;
        *width += more;
        left -= more;
    }
    let parts = missing(&widths);
    for (width, part) in widths.iter_mut().zip(parts) {
        let more = left.min(part).min(1);
        *width += more;
        left -= more;
    }
    Some(widths)
}

/// Put what is hidden from this byte on into the order of the text.
fn sort_hidden(marks: &mut Marks, from: usize) {
    let first = marks.hidden.iter().rposition(|(at, _)| *at < from);
    let first = first.map_or(0, |last| last + 1);
    if let Some(ours) = marks.hidden.get_mut(first..) {
        ours.sort_unstable();
    }
}

fn row(line: &str, at: usize) -> TableRow<'_> {
    let mut pipes = Vec::new();
    let mut is_escaped = false;
    for (index, byte) in line.bytes().enumerate() {
        if byte == b'|' && !is_escaped {
            pipes.push(index);
        }
        is_escaped = byte == b'\\' && !is_escaped;
    }
    let mut cells = Vec::new();
    for (index, pipe) in pipes.iter().enumerate() {
        let from = pipe + 1;
        let to = pipes.get(index + 1).copied().unwrap_or(line.len());
        let raw = line.get(from..to).unwrap_or_default();
        let is_after_the_last = index + 1 == pipes.len();
        if is_after_the_last && raw.trim_matches(' ').is_empty() {
            break;
        }
        let start = from + raw.len() - raw.trim_start_matches(' ').len();
        let end = start + raw.trim_matches(' ').len();
        cells.push(Cell {
            from,
            to,
            text: (start, end),
            width: 0,
            word: 0,
        });
    }
    TableRow {
        at,
        line,
        pipes,
        cells,
    }
}

/// Whether this is the line below the head.
fn is_ruler(row: &TableRow<'_>) -> bool {
    let is_rule = |cell: &Cell| {
        let text = row.line.get(cell.text.0..cell.text.1).unwrap_or_default();
        let dashes = text.strip_prefix(':').unwrap_or(text);
        let dashes = dashes.strip_suffix(':').unwrap_or(dashes);
        !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
    };
    !row.cells.is_empty() && row.cells.iter().all(is_rule)
}

fn is_right(ruler: &TableRow<'_>, cell: &Cell) -> bool {
    let text = ruler.line.get(cell.text.0..cell.text.1);
    text.is_some_and(|text| text.ends_with(':') && !text.starts_with(':'))
}

/// Set the styles of a line, and measure its cells.
fn style(row: &mut TableRow<'_>, is_ruler: bool, paper: Paper, base: Style, marks: &mut Marks) {
    let mut line = LineMarks {
        line: row.line,
        at: row.at,
        color: paper.look.color,
        marks,
    };
    line.marks.style(row.at, Style::DIM);
    if is_ruler {
        return;
    }
    for cell in &mut row.cells {
        let (from, to) = cell.text;
        line.marks.style(row.at + from, base);
        line.inline(from, to, base);
        line.marks.style(row.at + to, Style::DIM);
        let text = row.line.get(from..to).unwrap_or_default();
        for (index, _) in text.match_indices("\\|") {
            line.hide(from + index, from + index + 1);
        }
        sort_hidden(line.marks, row.at + from);
        let mut word = 0;
        for cluster in shown(text, row.at + from, &line.marks.hidden) {
            cell.width += cluster.width;
            word = if cluster.text == " " {
                0
            } else {
                word + cluster.width
            };
            cell.word = cell.word.max(word);
        }
    }
}

struct Grid<'a> {
    widths: &'a [usize],
    to_the_right: &'a [bool],
    paper: Paper,
}

/// Something drawn for these bytes.
fn frame(from: usize, to: usize, text: String) -> Part {
    Part {
        from,
        to,
        frame: Some(text),
    }
}

impl Grid<'_> {
    /// The bytes of a line between cells: none if it is not written there.
    fn pipe(row: &TableRow<'_>, index: usize) -> (usize, usize) {
        let end = row.at + row.line.len();
        let pipe = row.pipes.get(index).map(|pipe| row.at + pipe);
        pipe.map_or((end, end), |pipe| (pipe, pipe + 1))
    }

    fn ruler(&self, row: &TableRow<'_>) -> GridRow {
        let look = self.paper.look;
        let end = row.at + row.line.len();
        let mut parts = Vec::new();
        for (index, width) in self.widths.iter().enumerate() {
            let (from, to) = Self::pipe(row, index);
            let (from, mark) = if index == 0 {
                (row.at, look.symbol("├", "|"))
            } else {
                (from, look.symbol("┼", "|"))
            };
            parts.push(frame(from, to, mark.into()));
            let cell = row.cells.get(index);
            let (from, to) = cell.map_or((end, end), |c| (row.at + c.from, row.at + c.to));
            parts.push(frame(from, to, look.symbol("─", "-").repeat(width + 2)));
        }
        let (from, to) = Self::pipe(row, self.widths.len());
        parts.push(frame(from, to, look.symbol("┤", "|").into()));
        GridRow {
            line: row.at,
            start: row.at,
            end,
            parts,
        }
    }

    fn row(&self, row: &TableRow<'_>, marks: &mut Marks) {
        let mut cells = Vec::new();
        for (cell, width) in row.cells.iter().zip(self.widths) {
            let (from, to) = cell.text;
            let layout = Layout {
                width: *width,
                wrap: Wrap::Words,
                cover: marks.cover(),
                margins: &[],
            };
            let mut pieces = Vec::new();
            let text = row.line.get(from..to).unwrap_or_default();
            text::wrap_line(text, row.at + from, layout, (0, 0), &mut pieces);
            cells.push(pieces);
        }
        let height = cells.iter().map(Vec::len).max().unwrap_or(0).max(1);
        for index in 0..height {
            let grid_row = self.screen_row(row, &cells, index, marks);
            marks.grid.push(grid_row);
        }
    }

    /// One of the rows on the screen for a line of the table.
    fn screen_row(
        &self,
        row: &TableRow<'_>,
        cells: &[Vec<text::Row>],
        index: usize,
        marks: &Marks,
    ) -> GridRow {
        let line = self.paper.look.symbol("│", "|");
        let line_end = row.at + row.line.len();
        let start = if index == 0 {
            row.at
        } else {
            let pieces = cells.iter().filter_map(|pieces| pieces.get(index));
            pieces.map(|piece| piece.start).min().unwrap_or(line_end)
        };
        // The line on the left stands for what is before the first cell.
        let first = if index == 0 {
            Self::pipe(row, 0).1
        } else {
            start
        };
        let mut parts = vec![frame(start, first, line.into())];
        let mut end = line_end;
        for (column, width) in self.widths.iter().enumerate() {
            let pieces = cells.get(column).map_or(&[][..], Vec::as_slice);
            // Nothing is left of a cell that has ended.
            let cell_end = pieces.last().map_or(line_end, |piece| piece.end);
            let (from, mut to) = pieces
                .get(index)
                .map_or((cell_end, cell_end), |piece| (piece.start, piece.end));
            let is_whole = index + 1 >= pieces.len();
            let source = |from: usize, to: usize| {
                let text = row.line.get(from - row.at..to - row.at);
                text.unwrap_or_default()
            };
            // The space where it was wrapped may be outside of the column.
            to = from + source(from, to).trim_end_matches(' ').len();
            let clusters = shown(source(from, to), from, &marks.hidden);
            let used: usize = clusters.map(|c| c.width).sum();
            let pad = width.saturating_sub(used);
            let is_right = self.to_the_right.get(column) == Some(&true);
            let (left, right) = if is_right { (pad, 0) } else { (0, pad) };
            parts.push(frame(from, from, " ".repeat(left + 1)));
            if column < cells.len() {
                parts.push(Part {
                    from,
                    to,
                    frame: None,
                });
            }
            parts.push(frame(to, to, " ".repeat(right + 1)));
            let is_last = column + 1 == self.widths.len();
            if is_last && !is_whole {
                end = to;
                parts.push(frame(to, to, line.into()));
            } else {
                let (from, to) = Self::pipe(row, column + 1);
                parts.push(frame(from, to, line.into()));
            }
        }
        GridRow {
            line: row.at,
            start,
            end,
            parts,
        }
    }
}
