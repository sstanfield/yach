//! The view of the transcript: wrapping, folding, scrolling and selecting.
//!
//! Only blocks that are or were on the screen are wrapped. The place of the view
//! is a point in a block and not a number of rows, so nothing that happens
//! elsewhere moves the text.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use super::diff::{self, Mark};
use super::line::{Color, Line, Look, Style};
use super::markdown::{Markdown, Marks, Paper};
use super::numbers::{duration, summary};
use super::sanitize::SafeText;
use super::text::{self, Cluster, Layout, Margin, Row, Wrap};
use crate::model::state::{Block, Kind, Level, State, Tool, ToolState};
use crate::model::{Diff, PlanState, ToolContent};

pub mod find;
use find::Step;

/// Columns left of the text.
const GUTTER: usize = 2;

/// A place in what can be selected. The order is the order on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Point {
    pub block: usize,
    /// In the body, not in the header.
    body: bool,
    /// The byte in the header or body.
    at: usize,
}

/// A row of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// The empty row above it.
    Space,
    Header,
    /// The row of the body with this index.
    Body(usize),
}

/// The first row of the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Anchor {
    /// Show the end.
    End,
    /// This block, and the part of it. A body row is given by where it starts, that
    /// is the same place after wrapping again.
    At(usize, Place),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Space,
    Header,
    Body(usize),
}

/// What the mouse or the keyboard selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Character,
    Word,
    Line,
}

#[derive(Debug, Clone, Copy)]
struct Selection {
    /// Where it began. Never moves.
    origin: (Point, Point),
    /// What is selected, end not included.
    start: Point,
    end: Point,
    unit: Unit,
    /// The revisions of the blocks it was made in: when one of them changes the
    /// points have no meaning any more.
    revisions: (u32, u32),
}

/// The text of a block, safe and wrapped.
#[derive(Debug, Default)]
struct Body {
    revision: u32,
    width: usize,
    /// How much of the block's growing text is in it.
    taken: usize,
    text: String,
    marks: Marks,
    markdown: Markdown,
    rows: Vec<Row>,
    /// Newlines in the text.
    lines: usize,
}

impl Body {
    fn update(&mut self, block: &Block, width: usize, is_new: bool, look: Look) {
        let mut wrapped = self.last_line();
        let mut is_current = true;
        if is_new || self.revision != block.revision() || block.text().len() < self.taken {
            self.text.clear();
            self.marks.clear();
            self.markdown = Markdown::default();
            self.taken = 0;
            self.lines = 0;
            self.revision = block.revision();
            compose(block, &mut self.text, &mut self.marks, look);
            self.lines = newlines(&self.text);
            wrapped = 0;
            is_current = false;
        }
        let is_other_width = self.width != width;
        if is_other_width {
            self.width = width;
            wrapped = 0;
            is_current = false;
        }
        let new = block.text().get(self.taken..).unwrap_or_default();
        if new.is_empty() && is_current {
            return;
        }
        let safe = if is_exact(&block.kind) {
            SafeText::exact(new)
        } else {
            SafeText::new(new)
        };
        // Tables depend on the width.
        let mut grown = self.last_line();
        if is_other_width && markdown_style(&block.kind).is_some() {
            self.markdown = Markdown::default();
            grown = 0;
        }
        self.text.push_str(safe.as_str());
        if let Some(base) = markdown_style(&block.kind) {
            let paper = Paper { base, width, look };
            let marked = self
                .markdown
                .mark(&self.text, grown, paper, &mut self.marks);
            wrapped = wrapped.min(marked);
        }
        self.lines += newlines(safe.as_str());
        self.taken = block.text().len();
        // The last line may have grown, those before are done.
        let done = self.rows.partition_point(|row| row.start < wrapped);
        self.rows.truncate(if wrapped == 0 { 0 } else { done });
        let how = if is_exact(&block.kind) {
            Wrap::Anywhere
        } else {
            Wrap::Words
        };
        let layout = Layout {
            width,
            wrap: how,
            cover: self.marks.cover(),
            margins: &self.marks.margins,
        };
        text::wrap(&self.text, wrapped, layout, &mut self.rows);
    }

    /// Where the last line starts.
    fn last_line(&self) -> usize {
        self.text.rfind('\n').map_or(0, |at| at + 1)
    }

    /// What is shown in a row, without its margin.
    fn clusters(&self, row: Row) -> impl Iterator<Item = Cluster<'_>> {
        text::row_clusters(&self.text, row, self.marks.cover())
    }

    /// The row with this byte.
    fn row_at(&self, at: usize) -> usize {
        text::row_at(&self.rows, at, self.marks.cover())
    }

    fn is_hidden(&self, at: usize) -> bool {
        let hidden = &self.marks.hidden;
        let next = hidden.partition_point(|(_, end)| *end <= at);
        hidden.get(next).is_some_and(|(start, _)| *start <= at)
    }

    /// What is in the margin of the row that starts here.
    fn label(&self, start: usize) -> &str {
        let margins = &self.marks.margins;
        let margin = margins.binary_search_by_key(&start, |m| m.line);
        let margin = margin.ok().and_then(|at| margins.get(at));
        margin.map_or("", |m| &m.label)
    }
}

fn newlines(text: &str) -> usize {
    text.bytes().filter(|b| *b == b'\n').count()
}

/// Whether the text is output and not prose.
fn is_exact(kind: &Kind) -> bool {
    matches!(kind, Kind::Tool(_))
}

/// The style of plain text where text is Markdown.
fn markdown_style(kind: &Kind) -> Option<Style> {
    match kind {
        Kind::Answer => Some(Style::PLAIN),
        Kind::Thought => Some(Style::DIM),
        _ => None,
    }
}

/// Write a change with line numbers in the margin, if they are known.
fn compose_diff(diff: &Diff, tool: &Tool, text: &mut String, marks: &mut Marks) {
    let line = |content: &str, style, text: &mut String, marks: &mut Marks| {
        marks.style(text.len(), style);
        text.push_str(SafeText::one_line(content).as_str());
        text.push('\n');
    };
    line(&diff.path, Style::BOLD, text, marks);
    // Agents that send a part of the file say where it is.
    let place = tool.locations.iter().find(|l| l.path == diff.path);
    let first = place.and_then(|l| usize::try_from(l.line?).ok());
    let lines = diff::lines(diff, first.unwrap_or(1).max(1));
    let highest = lines.iter().filter_map(|l| l.number).max();
    let digits = highest.map_or(0, |n| n.to_string().len());
    for part in lines {
        let first = if digits > 0 { digits + 1 } else { 0 };
        marks.margins.push(Margin {
            line: text.len(),
            first,
            rest: first + 2,
            label: part
                .number
                .map_or(String::new(), |n| format!("{n:>digits$}")),
        });
        let content = SafeText::exact(&part.text);
        marks.style(text.len(), diff_style(part.mark));
        text.push_str(content.as_str());
        text.push('\n');
    }
}

pub fn diff_style(mark: Mark) -> Style {
    match mark {
        Mark::Same => Style::PLAIN,
        Mark::Old => Style::color(Color::Red),
        Mark::New => Style::color(Color::Green),
        Mark::Note => Style::DIM,
    }
}

/// Write the part of a block that does not grow.
fn compose(block: &Block, text: &mut String, marks: &mut Marks, look: Look) {
    if let Kind::Tool(tool) = &block.kind {
        compose_tool(tool, text, marks);
        return;
    }
    let mut line = |content: &str, style: Style| {
        marks.style(text.len(), style);
        text.push_str(SafeText::exact(content).as_str());
        if !text.ends_with('\n') {
            text.push('\n');
        }
    };
    match &block.kind {
        Kind::Plan(entries) => {
            for entry in entries {
                let (mark, style) = match entry.state {
                    PlanState::Pending => ("[ ]", Style::PLAIN),
                    PlanState::Running => ("[>]", Style::BOLD),
                    PlanState::Completed => ("[x]", Style::DIM),
                };
                let entry = SafeText::one_line(&entry.text);
                line(&format!("{mark} {entry}"), style);
            }
        }
        Kind::Ended(ended) => {
            let text = summary(ended, look.symbol("·", "-"));
            line(SafeText::one_line(&text).as_str(), Style::DIM);
        }
        Kind::Prompt => marks.style(0, Style::BOLD),
        Kind::Notice(Level::Error) => marks.style(0, Style::color(Color::Red)),
        Kind::Notice(Level::Quiet) => marks.style(0, Style::DIM),
        Kind::Notice(Level::Info) => marks.style(0, Style::color(Color::Yellow)),
        // Markdown, or done above.
        Kind::Answer | Kind::Thought | Kind::Tool(_) => {}
    }
}

fn compose_tool(tool: &Tool, text: &mut String, marks: &mut Marks) {
    let line = |content: &str, style: Style, text: &mut String, marks: &mut Marks| {
        marks.style(text.len(), style);
        text.push_str(SafeText::exact(content).as_str());
        if !text.ends_with('\n') {
            text.push('\n');
        }
    };
    for (name, value) in &tool.input {
        line(&format!("{name}: {value}"), Style::DIM, text, marks);
    }
    for edit in &tool.edits {
        compose_diff(edit, tool, text, marks);
    }
    for content in &tool.content {
        match content {
            ToolContent::Text(content) => line(content, Style::PLAIN, text, marks),
            ToolContent::Diff(diff) => compose_diff(diff, tool, text, marks),
        }
    }
    // For the output that follows.
    marks.style(text.len(), Style::PLAIN);
}

/// The text of the header, for the kinds that have one.
fn header(block: &Block, look: Look) -> Option<String> {
    match &block.kind {
        Kind::Tool(tool) => Some(SafeText::one_line(&tool_title(tool, look)).as_str().into()),
        Kind::Thought => Some("thought".into()),
        _ => None,
    }
}

/// Some agents only send the name of the tool. Then the file says more.
fn tool_title(tool: &Tool, look: Look) -> String {
    let title = if tool.title.is_empty() {
        "tool"
    } else {
        &tool.title
    };
    let file = tool.locations.first().map(|l| l.path.trim_end_matches('/'));
    let name = file.and_then(|path| path.rsplit('/').next());
    match name.filter(|name| !name.is_empty() && !title.contains(name)) {
        Some(name) => format!("{title} {} {name}", look.symbol("·", "-")),
        None => title.into(),
    }
}

/// What a click hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The first line of a block that can be folded.
    Header(usize),
    Text,
    /// The button that jumps to the end.
    ToEnd,
}

/// A block that shows how it is chosen, for the keyboard.
pub type Chosen = Option<usize>;

/// The part of the screen that shows the transcript.
#[derive(Debug)]
pub struct Transcript {
    /// Since when the agent works on what this shows.
    works: Option<Instant>,
    /// The last drawing has a mark that turns.
    moves: bool,
    width: usize,
    height: usize,
    look: Look,
    bodies: HashMap<usize, Body>,
    /// Blocks that are folded or not because the user said so.
    folds: HashMap<usize, bool>,
    hides_thoughts: bool,
    anchor: Anchor,
    /// The end was on the screen: new text keeps it there.
    end_seen: bool,
    /// While selecting the text must not move.
    hold: bool,
    /// The count of lines when the user left the end.
    lines_seen: u64,
    selection: Option<Selection>,
    /// The rows on the screen.
    visible: Vec<(usize, Part)>,
    /// Where the button to the end is: row, first column.
    button: Option<(usize, usize)>,
}

impl Transcript {
    pub fn new(look: Look) -> Self {
        Self {
            works: None,
            moves: false,
            width: 0,
            height: 0,
            look,
            bodies: HashMap::new(),
            folds: HashMap::new(),
            hides_thoughts: false,
            anchor: Anchor::End,
            end_seen: true,
            hold: false,
            lines_seen: 0,
            selection: None,
            visible: Vec::new(),
            button: None,
        }
    }

    // ----- blocks -----

    pub fn hide_thoughts(&mut self, hide: bool) {
        self.hides_thoughts = hide;
        self.selection = None;
    }

    fn is_shown(&self, state: &State, block: usize) -> bool {
        let content = state.blocks.get(block);
        content.is_some_and(|b| !(self.hides_thoughts && b.kind == Kind::Thought))
    }

    /// The first block to stop at with the keyboard: above this one, or from this one
    /// on down. The end of a turn has nothing to fold or copy.
    pub fn stop(&self, state: &State, from: usize, step: Step) -> Option<usize> {
        let is_end = |block: usize| matches!(state.blocks.get(block), Some(b) if matches!(b.kind, Kind::Ended(_)));
        let is_stop = |block: &usize| self.is_shown(state, *block) && !is_end(*block);
        match step {
            Step::Down => (from..state.blocks.len()).find(is_stop),
            Step::Up | Step::Last => (0..from).rev().find(is_stop),
        }
    }

    pub fn is_folded(&self, state: &State, block: usize) -> bool {
        let Some(content) = state.blocks.get(block) else {
            return false;
        };
        let by_default = match &content.kind {
            Kind::Thought => true,
            Kind::Tool(tool) => tool.state != ToolState::Failed && !is_for_user(state, block),
            _ => return false,
        };
        self.folds.get(&block).copied().unwrap_or(by_default)
    }

    fn body(&mut self, state: &State, block: usize) -> Option<&Body> {
        let content = state.blocks.get(block)?;
        let width = self.width.saturating_sub(GUTTER).max(1);
        let is_new = !self.bodies.contains_key(&block);
        let body = self.bodies.entry(block).or_default();
        body.update(content, width, is_new, self.look);
        Some(body)
    }

    /// The rows of a block, with the space above it.
    fn parts(&mut self, state: &State, block: usize) -> (bool, bool, usize) {
        let Some(content) = state.blocks.get(block) else {
            return (false, false, 0);
        };
        let is_tool = |b: &Block| matches!(b.kind, Kind::Tool(_) | Kind::Thought);
        if !self.is_shown(state, block) {
            return (false, false, 0);
        }
        let above = (0..block).rev().find(|above| self.is_shown(state, *above));
        // Folded ones stay together.
        let space = above.is_some_and(|above| {
            let together = is_tool(content) && state.blocks.get(above).is_some_and(is_tool);
            !together || !self.is_folded(state, block) || !self.is_folded(state, above)
        });
        let header = header(content, self.look).is_some();
        let body = if self.is_folded(state, block) {
            0
        } else {
            self.body(state, block).map_or(0, |body| body.rows.len())
        };
        (space, header, body)
    }

    fn row_count(&mut self, state: &State, block: usize) -> usize {
        let (space, header, body) = self.parts(state, block);
        usize::from(space) + usize::from(header) + body
    }

    fn part(&mut self, state: &State, block: usize, mut row: usize) -> Part {
        let (space, header, _) = self.parts(state, block);
        for (there, part) in [(space, Part::Space), (header, Part::Header)] {
            if there && row == 0 {
                return part;
            }
            row -= usize::from(there);
        }
        Part::Body(row)
    }

    fn place(&mut self, state: &State, block: usize, row: usize) -> Place {
        match self.part(state, block, row) {
            Part::Space => Place::Space,
            Part::Header => Place::Header,
            Part::Body(index) => {
                let body = self.body(state, block);
                let start = body.and_then(|b| b.rows.get(index)).map_or(0, |r| r.start);
                Place::Body(start)
            }
        }
    }

    /// The row of a place in its block now.
    fn row_of(&mut self, state: &State, block: usize, place: Place) -> usize {
        let (space, header, body) = self.parts(state, block);
        let above = usize::from(space) + usize::from(header);
        match place {
            Place::Space => 0,
            Place::Header => usize::from(space),
            // It is folded now.
            Place::Body(_) if body == 0 => above.saturating_sub(1),
            Place::Body(at) => above + self.body(state, block).map_or(0, |b| b.row_at(at)),
        }
    }

    // ----- scrolling -----

    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width;
        self.height = height;
    }

    /// Block and row that are count rows above another one, or the first.
    fn above(&mut self, state: &State, mut at: (usize, usize), mut count: usize) -> (usize, usize) {
        while count > at.1 {
            let Some(block) = at.0.checked_sub(1) else {
                return (0, 0);
            };
            count -= at.1 + 1;
            // A block can have no rows, then this goes on.
            let rows = self.row_count(state, block);
            if rows == 0 {
                count += 1;
                at = (block, 0);
            } else {
                at = (block, rows - 1);
            }
        }
        (at.0, at.1 - count)
    }

    /// The first row when the end is shown.
    fn top_at_end(&mut self, state: &State) -> (usize, usize) {
        let end = (state.blocks.len(), 0);
        self.above(state, end, self.height)
    }

    /// The first row of the view.
    fn top(&mut self, state: &State) -> (usize, usize) {
        match self.anchor {
            Anchor::End => self.top_at_end(state),
            Anchor::At(block, place) => (block, self.row_of(state, block, place)),
        }
    }

    /// Whether the end is on the screen when this is the first row.
    fn shows_end(&mut self, state: &State, top: (usize, usize)) -> bool {
        let mut rows = self.row_count(state, top.0).saturating_sub(top.1);
        for block in top.0 + 1..state.blocks.len() {
            if rows > self.height {
                return false;
            }
            rows += self.row_count(state, block);
        }
        rows <= self.height
    }

    fn anchor_at(&mut self, state: &State, (block, row): (usize, usize)) {
        if self.anchor == Anchor::End {
            self.lines_seen = state.lines;
        }
        let place = self.place(state, block, row);
        self.anchor = Anchor::At(block, place);
        self.end_seen = false;
    }

    /// Move the view by rows, down if positive.
    pub fn scroll(&mut self, state: &State, rows: isize) {
        let top = self.top(state);
        if rows < 0 {
            let new = self.above(state, top, rows.unsigned_abs());
            if new != top {
                self.anchor_at(state, new);
            }
            return;
        }
        let mut new = (top.0, top.1 + rows.unsigned_abs());
        while new.0 < state.blocks.len() {
            let count = self.row_count(state, new.0);
            if new.1 < count {
                break;
            }
            new = (new.0 + 1, new.1 - count);
        }
        if new >= self.top_at_end(state) {
            self.show_end();
        } else {
            self.anchor_at(state, new);
        }
    }

    /// Rows to scroll for a page.
    pub fn page(&self) -> isize {
        isize::try_from(self.height.saturating_sub(2).max(1)).unwrap_or(1)
    }

    pub fn show_start(&mut self, state: &State) {
        if self.top(state) != (0, 0) {
            self.anchor_at(state, (0, 0));
        }
    }

    pub fn show_end(&mut self) {
        self.anchor = Anchor::End;
        self.end_seen = true;
    }

    /// Scroll so that the first row of a block is on the screen.
    pub fn reveal(&mut self, state: &State, block: usize) {
        let first = self.visible.iter().find(|(_, part)| *part != Part::Space);
        let last = self.visible.last();
        let is_first =
            |(b, part): &(usize, Part)| *b == block && matches!(part, Part::Header | Part::Body(0));
        if self.visible.iter().any(is_first) {
            return;
        }
        let above = first.is_none_or(|(first, _)| block <= *first);
        let below = last.is_some_and(|(last, _)| block > *last);
        if above || !below {
            self.anchor_at(state, (block, 0));
        } else {
            // Its first rows at the bottom.
            let rows = self.row_count(state, block).min(self.height / 2 + 1);
            let top = self.above(state, (block, rows), self.height);
            self.anchor_at(state, top);
            if self.shows_end(state, top) {
                self.show_end();
            }
        }
    }

    /// The first row of a block on the screen.
    pub fn row_on_screen(&self, block: usize) -> Option<usize> {
        let is_it = |(b, part): &(usize, Part)| *b == block && *part != Part::Space;
        self.visible.iter().position(is_it)
    }

    /// Whether anything is below the view.
    #[cfg(test)]
    pub fn is_at_end(&self) -> bool {
        self.end_seen
    }

    /// Fold or unfold a block. Its first line stays where it is.
    pub fn toggle(&mut self, state: &State, block: usize) {
        if state
            .blocks
            .get(block)
            .is_none_or(|b| header(b, self.look).is_none())
        {
            return;
        }
        let is_header = |v: &(usize, Part)| *v == (block, Part::Header);
        let on_screen = self.visible.iter().position(is_header);
        let folded = self.is_folded(state, block);
        self.folds.insert(block, !folded);
        let header = self.row_of(state, block, Place::Header);
        if let Some(y) = on_screen {
            let top = self.above(state, (block, header), y);
            self.anchor_at(state, top);
        }
    }

    // ----- drawing -----

    /// Since when what this shows is worked on. `None` when all of it is history.
    pub fn set_work(&mut self, since: Option<Instant>) {
        self.works = since;
    }

    /// Whether a mark that turns was drawn.
    pub fn is_moving(&self) -> bool {
        self.moves
    }

    /// The mark of a block that the agent works on now.
    fn turning(&mut self, state: &State, block: usize, now: Instant) -> Option<&'static str> {
        let since = self.works?;
        let is_active = match &state.blocks.get(block)?.kind {
            Kind::Tool(tool) => tool.state == ToolState::Running,
            // It is done when something comes after it.
            Kind::Thought | Kind::Answer => block + 1 == state.blocks.len(),
            Kind::Plan(_) => state.plan_block() == Some(block),
            Kind::Prompt | Kind::Notice(_) | Kind::Ended(_) => false,
        };
        // All of them have the same start, so they turn together.
        is_active.then(|| self.look.turning(now.saturating_duration_since(since)))
    }

    /// The rows to show.
    pub fn draw(&mut self, state: &State, now: Instant, chosen: Chosen) -> Vec<String> {
        self.drop_stale_selection(state);
        let mut top = self.top(state);
        if self.anchor != Anchor::End {
            let shows_end = self.shows_end(state, top);
            if self.end_seen && !shows_end && !self.hold {
                // It was there, and something came.
                self.show_end();
                top = self.top(state);
            } else {
                self.end_seen = shows_end;
            }
        }
        self.visible.clear();
        self.moves = false;
        let mut lines = Vec::with_capacity(self.height);
        let (mut block, mut row) = top;
        while lines.len() < self.height && block < state.blocks.len() {
            if row >= self.row_count(state, block) {
                block += 1;
                row = 0;
                continue;
            }
            let part = self.part(state, block, row);
            self.visible.push((block, part));
            lines.push(self.draw_row(state, now, block, part, chosen == Some(block)));
            row += 1;
        }
        lines.resize_with(self.height, || Line::new(self.width, self.look).finish());
        self.draw_button(state, &mut lines);
        lines
    }

    fn draw_button(&mut self, state: &State, lines: &mut [String]) {
        self.button = None;
        if self.end_seen {
            return;
        }
        let new = state.lines.saturating_sub(self.lines_seen);
        let arrow = self.look.symbol("↓", "v");
        let text = match new {
            0 => format!(" {arrow} more "),
            1 => format!(" {arrow} 1 new line "),
            _ => format!(" {arrow} {new} new lines "),
        };
        let width = text::clusters(&text).map(|c| c.width).sum::<usize>();
        let (Some(last), Some(column)) = (lines.last_mut(), self.width.checked_sub(width)) else {
            return;
        };
        let mut button = Line::new(width, self.look);
        button.text(&text, Style::REVERSE);
        // Columns count from 1.
        last.push_str(&format!("\x1b[{}G{}", column + 1, button.finish()));
        self.button = Some((self.height - 1, column));
    }

    fn draw_row(
        &mut self,
        state: &State,
        now: Instant,
        block: usize,
        part: Part,
        chosen: bool,
    ) -> String {
        let look = self.look;
        let mut line = Line::new(self.width, look);
        let Some(content) = state.blocks.get(block) else {
            return line.finish();
        };
        if part == Part::Space {
            return line.finish();
        }
        let folded = self.is_folded(state, block);
        let is_first = matches!(part, Part::Header | Part::Body(0));
        let turning = self.turning(state, block, now);
        let mark = match (&content.kind, part) {
            _ if chosen && !is_first => look.symbol("▎", "|"),
            (Kind::Tool(_) | Kind::Thought, Part::Header) if folded => look.symbol("▸", "+"),
            (Kind::Tool(_) | Kind::Thought, Part::Header) => look.symbol("▾", "-"),
            (Kind::Prompt, Part::Body(0)) => look.symbol("❯", ">"),
            (Kind::Notice(Level::Info | Level::Error), Part::Body(0)) => "!",
            _ if chosen => look.symbol("▎", "|"),
            (Kind::Answer, Part::Body(0)) => turning.unwrap_or(" "),
            _ => " ",
        };
        // The others have it on the right, or in the text.
        let is_turning =
            turning.is_some() && !chosen && part == Part::Body(0) && content.kind == Kind::Answer;
        self.moves |= is_turning;
        let style = match is_turning {
            true => ACTIVE,
            false => Style::BOLD.reversed(chosen && is_first),
        };
        line.text(mark, style);
        line.text(" ", Style::PLAIN);
        let selected = self.selection.map(|s| (s.start, s.end));
        let is_plan = matches!(content.kind, Kind::Plan(_));
        let is_selected = |body: bool, at: usize| {
            let point = Point { block, body, at };
            selected.is_some_and(|(start, end)| start <= point && point < end)
        };
        match part {
            Part::Space => {}
            Part::Header => {
                let title = header(content, self.look).unwrap_or_default();
                let info = self.info(state, block, folded, now, turning);
                let info_width: usize = text::clusters(&info).map(|c| c.width).sum();
                // The title is cut first, but some of it always stays.
                let keep = line.left().saturating_sub(info_width + 1);
                let has_info = keep >= 8;
                let room = if has_info { keep } else { line.left() };
                let style = match &content.kind {
                    Kind::Tool(_) => Style::PLAIN,
                    _ => Style::DIM,
                };
                let mut used = 0;
                for cluster in text::clusters(&title) {
                    if used + cluster.width > room {
                        break;
                    }
                    used += cluster.width;
                    let style = style.reversed(is_selected(false, cluster.at));
                    line.cluster(cluster.text, cluster.width, style);
                }
                if has_info {
                    line.spaces(room + 1 - used, Style::PLAIN);
                    self.moves |= turning.is_some();
                    let color = match &content.kind {
                        _ if turning.is_some() => ACTIVE,
                        Kind::Tool(tool) => state_style(tool.state),
                        _ => Style::DIM,
                    };
                    line.text(&info, color);
                }
            }
            Part::Body(index) => {
                let Some(body) = self.bodies.get(&block) else {
                    return line.finish();
                };
                let Some(row) = body.rows.get(index).copied() else {
                    return line.finish();
                };
                if row.indent > 0 {
                    let end = line.left().saturating_sub(row.indent);
                    line.text(body.label(row.start), Style::DIM);
                    line.spaces(line.left().saturating_sub(end), Style::PLAIN);
                }
                for cluster in body.clusters(row) {
                    let at = cluster.at;
                    if cluster.width == 0 && body.is_hidden(at) {
                        continue;
                    }
                    let style = if cluster.is_frame {
                        Style::DIM
                    } else {
                        body.marks.style_at(at)
                    };
                    let style = style.reversed(is_selected(true, at));
                    // The step of the plan at work. What is selected and copied stays the same.
                    let step = turning.filter(|_| {
                        let before = body.text.get(..at).unwrap_or_default();
                        let is_mark = before == "[" || before.ends_with("\n[");
                        is_plan && cluster.text == ">" && is_mark
                    });
                    self.moves |= step.is_some();
                    if !line.cluster(step.unwrap_or(cluster.text), cluster.width, style) {
                        break;
                    }
                }
                // Show that the end of the line is selected too.
                if row.start == row.end && is_selected(true, row.start) {
                    line.text(" ", Style::REVERSE);
                }
            }
        }
        line.finish()
    }

    /// State, time and hidden lines of a block.
    fn info(
        &mut self,
        state: &State,
        block: usize,
        folded: bool,
        now: Instant,
        turning: Option<&'static str>,
    ) -> String {
        let look = self.look;
        let mut parts: Vec<String> = turning.map(Into::into).into_iter().collect();
        if let Some(Kind::Tool(tool)) = state.blocks.get(block).map(|b| &b.kind) {
            if turning.is_none() || !look.unicode {
                parts.push(state_mark(tool, look).to_string());
            }
            let end = tool.ended.unwrap_or(now);
            let time = tool.started.map(|t| end.saturating_duration_since(t));
            let time = time.filter(|t| t.as_millis() >= 100);
            if let Some(time) = time.filter(|_| tool.state != ToolState::Pending) {
                parts.push(duration(time, tool.ended.is_some()));
            }
        }
        if folded {
            let hidden = self.body(state, block).map_or(0, |body| {
                // The last line may have no newline.
                body.lines + usize::from(!body.text.is_empty() && !body.text.ends_with('\n'))
            });
            if hidden > 0 {
                parts.push(format!("+{hidden}"));
            }
        }
        parts.join(" ")
    }

    // ----- the mouse -----

    /// What is at a column and row of the view.
    pub fn hit(&self, state: &State, x: usize, y: usize) -> Hit {
        if self
            .button
            .is_some_and(|(row, column)| y == row && x >= column)
        {
            return Hit::ToEnd;
        }
        match self.visible.get(y) {
            Some((block, Part::Header)) if state.blocks.get(*block).is_some() => {
                Hit::Header(*block)
            }
            _ => Hit::Text,
        }
    }

    /// The point at a column and row, and the one after it.
    fn points(&self, state: &State, x: usize, y: usize) -> Option<(Point, Point)> {
        let last = self.visible.len().checked_sub(1)?;
        let (block, part) = *self.visible.get(y.min(last))?;
        let below = y > last;
        let x = if below {
            usize::MAX
        } else {
            x.saturating_sub(GUTTER)
        };
        let same = |point| (point, point);
        // The cluster at this column, or the end of the row.
        let find =
            |mut clusters: &mut dyn Iterator<Item = Cluster<'_>>, indent: usize, end: usize| {
                let mut column = indent;
                let is_there = |cluster: &Cluster<'_>| {
                    column += cluster.width;
                    x < column
                };
                let found = Iterator::find(&mut clusters, is_there);
                found.map_or((end, end), |c| (c.at, c.at + c.len))
            };
        let (body, (from, to)) = match part {
            Part::Space => {
                let body = state
                    .blocks
                    .get(block)
                    .is_some_and(|b| header(b, self.look).is_none());
                return Some(same(Point { block, body, at: 0 }));
            }
            Part::Header => {
                let title = header(state.blocks.get(block)?, self.look).unwrap_or_default();
                (false, find(&mut text::clusters(&title), 0, title.len()))
            }
            Part::Body(index) => {
                let body = self.bodies.get(&block)?;
                let row = *body.rows.get(index)?;
                (true, find(&mut body.clusters(row), row.indent, row.end))
            }
        };
        let point = |at| Point { block, body, at };
        Some((point(from), point(to)))
    }

    /// The word or line around a point.
    fn around(&self, state: &State, points: (Point, Point), unit: Unit) -> (Point, Point) {
        let (point, after) = points;
        let title;
        let text = if point.body {
            self.bodies.get(&point.block).map_or("", |b| &b.text)
        } else {
            title = state
                .blocks
                .get(point.block)
                .and_then(|b| header(b, self.look));
            title.as_deref().unwrap_or_default()
        };
        let (Some(before), Some(rest)) = (text.get(..point.at), text.get(point.at..)) else {
            return points;
        };
        let to = |at| Point { at, ..point };
        match unit {
            Unit::Character => points,
            Unit::Line => {
                let start = before.rfind('\n').map_or(0, |at| at + 1);
                let len = rest.find('\n').unwrap_or(rest.len());
                (to(start), to(point.at + len))
            }
            Unit::Word => {
                // Paths and names of options are words too.
                let is_word = |c: char| c.is_alphanumeric() || "_-./~\u{301}".contains(c);
                if !rest.starts_with(is_word) {
                    return points;
                }
                let start = before.trim_end_matches(is_word).len();
                let end = text.len() - rest.trim_start_matches(is_word).len();
                (to(start), to(end.max(after.at)))
            }
        }
    }

    /// Start to select at a column and row.
    pub fn select(&mut self, state: &State, x: usize, y: usize, unit: Unit) {
        self.selection = None;
        let Some(points) = self.points(state, x, y) else {
            return;
        };
        let origin = self.around(state, points, unit);
        let revision = |block: usize| state.blocks.get(block).map_or(0, Block::revision);
        self.selection = Some(Selection {
            origin,
            start: origin.0,
            end: origin.1,
            unit,
            revisions: (revision(origin.0.block), revision(origin.1.block)),
        });
    }

    /// Select up to a column and row.
    pub fn select_to(&mut self, state: &State, x: usize, y: usize) {
        // Its start may not be there any more.
        self.drop_stale_selection(state);
        let Some(mut selection) = self.selection else {
            return;
        };
        let Some(points) = self.points(state, x, y) else {
            return;
        };
        let (start, end) = self.around(state, points, selection.unit);
        selection.start = selection.origin.0.min(start);
        selection.end = selection.origin.1.max(end);
        let revision = |block: usize| state.blocks.get(block).map_or(0, Block::revision);
        selection.revisions = (
            revision(selection.start.block),
            revision(selection.end.block),
        );
        self.selection = Some(selection);
    }

    /// Keep the text where it is while the user selects.
    pub fn set_hold(&mut self, state: &State, hold: bool) {
        if hold && self.anchor == Anchor::End {
            let top = self.top(state);
            if top.0 < state.blocks.len() {
                self.anchor_at(state, top);
                self.end_seen = true;
            }
        }
        self.hold = hold;
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    #[cfg(test)]
    pub fn has_selection(&self) -> bool {
        self.selection.is_some_and(|s| s.start < s.end)
    }

    fn drop_stale_selection(&mut self, state: &State) {
        if let Some(s) = self.selection {
            let is =
                |block, revision| state.blocks.get(block).map(Block::revision) == Some(revision);
            if !is(s.start.block, s.revisions.0) || !is(s.end.block, s.revisions.1) {
                self.selection = None;
            }
        }
    }

    /// The selected text as it was before wrapping. What is folded is left out.
    pub fn selected_text(&mut self, state: &State) -> Option<String> {
        self.drop_stale_selection(state);
        let Selection { start, end, .. } = self.selection.filter(|s| s.start < s.end)?;
        let mut out = String::new();
        for block in start.block..=end.block {
            if !self.is_shown(state, block) {
                continue;
            }
            let (space, _, _) = self.parts(state, block);
            let folded = self.is_folded(state, block);
            let title = state.blocks.get(block).and_then(|b| header(b, self.look));
            if block > start.block && space && !out.is_empty() {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
            }
            let parts = [(false, title.as_deref()), (true, None)];
            for (body, title) in parts {
                let text = match title {
                    Some(title) => title,
                    None if body && !folded => self.body(state, block).map_or("", |b| &b.text),
                    None => continue,
                };
                let whole = |at| Point { block, body, at };
                let from = start.max(whole(0));
                let to = end.min(whole(text.len()));
                // The points are in this part, or all of it is selected.
                let from = if from == start && from.block == block && from.body == body {
                    from.at
                } else if start > whole(text.len()) {
                    continue;
                } else {
                    0
                };
                let to = if to == end && to.block == block && to.body == body {
                    to.at
                } else if end < whole(0) {
                    continue;
                } else {
                    text.len()
                };
                let Some(piece) = text.get(from..to) else {
                    continue;
                };
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(piece);
            }
        }
        // The newline of the last block is not part of what was marked.
        if end.block > start.block || end.body != start.body {
            out.truncate(out.trim_end_matches('\n').len());
        }
        (!out.is_empty()).then_some(out)
    }

    /// All text of a block, also when it is folded.
    pub fn block_text(&mut self, state: &State, block: usize) -> Option<String> {
        let title = match &state.blocks.get(block)?.kind {
            Kind::Tool(tool) => Some(tool.title.clone()),
            _ => None,
        };
        let title = title.map(|t| SafeText::one_line(&t).as_str().to_string() + "\n");
        let body = self.body(state, block)?;
        let text = title.unwrap_or_default() + body.text.trim_end_matches('\n');
        Some(text).filter(|text| !text.is_empty())
    }

    /// Forget wrapped text that is not on the screen, if there is much of it.
    pub fn tidy(&mut self) {
        const KEEP: usize = 16 * 1024 * 1024;
        let size: usize = self.bodies.values().map(|b| b.text.len()).sum();
        if size > KEEP {
            let seen: HashSet<usize> = self.visible.iter().map(|(block, _)| *block).collect();
            self.bodies.retain(|block, _| seen.contains(block));
        }
    }
}

/// The style of a mark that turns.
const ACTIVE: Style = Style::color(Color::Cyan);

fn state_mark(tool: &Tool, look: Look) -> &'static str {
    match tool.state {
        ToolState::Pending => look.symbol("○", "waiting"),
        ToolState::Running => look.symbol("◐", "running"),
        ToolState::Completed => look.symbol("✓", "ok"),
        ToolState::Failed => look.symbol("✗", "failed"),
        ToolState::Interrupted => look.symbol("⊘", "stopped"),
    }
}

fn state_style(state: ToolState) -> Style {
    match state {
        ToolState::Pending | ToolState::Interrupted => Style::color(Color::Yellow),
        ToolState::Running => Style::color(Color::Cyan),
        ToolState::Completed => Style::color(Color::Green),
        ToolState::Failed => Style::color(Color::Red),
    }
}

/// A command that the user ran: they want to see what it says.
fn is_for_user(state: &State, block: usize) -> bool {
    let before = block.checked_sub(1).and_then(|at| state.blocks.get(at));
    state.features.run
        && before.is_some_and(|b| b.kind == Kind::Prompt && b.text().starts_with('!'))
}

#[cfg(test)]
mod tests;
