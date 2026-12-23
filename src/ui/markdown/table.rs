//! Tables with columns that are aligned.
//!
//! The text stays as it is here too. A space or a line between two cells is only
//! shown wider, and spaces that are too many are hidden.

use super::{Glyph, LAST_COLUMN, LineMarks, Margin, Marks, Paper, Style, shown};

/// A cell: bytes of the line, without the lines around it.
struct Cell {
    from: usize,
    to: usize,
    /// Its text without spaces around it.
    text: (usize, usize),
    /// Columns of that text.
    width: usize,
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
/// table or do not fit.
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
    let count = rows.iter().map(|row| row.cells.len()).max().unwrap_or(0);
    let mut widths = vec![1; count];
    for (_, row) in rows.iter().enumerate().filter(|(index, _)| *index != 1) {
        for (width, cell) in widths.iter_mut().zip(&row.cells) {
            *width = cell.width.max(*width);
        }
    }
    let Some(last) = last_column(&widths, paper.width) else {
        marks.cut(at);
        return false;
    };
    let to_the_right: Vec<bool> = rows.get(1).map_or(Vec::new(), |ruler| {
        let cells = ruler.cells.iter();
        cells.map(|cell| is_right(ruler, cell)).collect()
    });
    for (index, row) in rows.iter().enumerate() {
        let layout = Columns {
            widths: &widths,
            to_the_right: &to_the_right,
            last,
            paper,
        };
        layout.row(row, index == 1, marks);
    }
    // Those in cells came first.
    sort_hidden(marks, at);
    true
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
        let clusters = shown(text, row.at + from, line.marks.cover());
        cell.width = clusters.map(|c| c.width).sum();
    }
}

/// The last column of a table that fits.
#[derive(Clone, Copy)]
enum Last {
    /// As wide as its text.
    Fits,
    /// It starts at this column and wraps there.
    Wraps(usize),
}

fn last_column(widths: &[usize], width: usize) -> Option<Last> {
    let (last, others) = widths.split_last()?;
    // A line, a space, the text and a space for each.
    let start = others.iter().map(|w| w + 3).sum::<usize>() + 2;
    if start + last + 2 <= width {
        return Some(Last::Fits);
    }
    // The margin of a line is never more than half of the width.
    let wraps = !others.is_empty() && start <= width / 2 && width - start >= LAST_COLUMN;
    wraps.then_some(Last::Wraps(start))
}

struct Columns<'a> {
    widths: &'a [usize],
    to_the_right: &'a [bool],
    last: Last,
    paper: Paper,
}

impl Columns<'_> {
    fn row(&self, row: &TableRow<'_>, is_ruler: bool, marks: &mut Marks) {
        let look = self.paper.look;
        let line = if is_ruler {
            look.symbol("─", "-")
        } else {
            " "
        };
        let hide = |marks: &mut Marks, from: usize, to: usize| {
            if from < to {
                marks.hidden.push((row.at + from, row.at + to));
            }
        };
        // Spaces around the table are not part of it.
        let first = row.pipes.first().copied().unwrap_or(0);
        hide(marks, 0, first);
        // What is shown left of the next line between cells.
        let mut before = String::new();
        for (index, pipe) in row.pipes.iter().enumerate() {
            let pipe_mark = match (is_ruler, index, row.cells.get(index)) {
                (false, ..) => look.symbol("│", "|"),
                (true, 0, _) => look.symbol("├", "|"),
                (true, _, None) => look.symbol("┤", "|"),
                (true, ..) => look.symbol("┼", "|"),
            };
            let mut shown_here = std::mem::take(&mut before) + pipe_mark;
            if let Some(cell) = row.cells.get(index) {
                let width = self.widths.get(index).copied().unwrap_or(1);
                let wraps_at = match self.last {
                    Last::Wraps(start) if index + 1 == self.widths.len() => Some(start),
                    _ => None,
                };
                if is_ruler {
                    let width = wraps_at.map_or(width + 2, |start| self.paper.width - start + 1);
                    shown_here.push_str(&line.repeat(width));
                    hide(marks, cell.from, cell.to);
                } else {
                    let pad = width.saturating_sub(cell.width);
                    let is_right = self.to_the_right.get(index) == Some(&true);
                    let (left, right) = if is_right { (pad, 0) } else { (0, pad) };
                    let left = if wraps_at.is_some() { 0 } else { left };
                    shown_here.push_str(&line.repeat(1 + left));
                    hide(marks, cell.from, cell.text.0);
                    hide(marks, cell.text.1, cell.to);
                    before = line.repeat(1 + right);
                    if let Some(start) = wraps_at {
                        marks.margins.push(Margin {
                            line: row.at,
                            first: 0,
                            rest: start,
                            label: String::new(),
                        });
                    }
                }
                if wraps_at.is_some() {
                    // Nothing comes after it.
                    let end = row.pipes.get(index + 1).copied();
                    hide(marks, end.unwrap_or(row.line.len()), row.line.len());
                    self.glyph(row.at + pipe, shown_here, marks);
                    return;
                }
            } else {
                hide(marks, pipe + 1, row.line.len());
            }
            self.glyph(row.at + pipe, shown_here, marks);
        }
    }

    fn glyph(&self, at: usize, text: String, marks: &mut Marks) {
        let width = text.chars().count();
        marks.glyphs.push(Glyph { at, width, text });
    }
}
