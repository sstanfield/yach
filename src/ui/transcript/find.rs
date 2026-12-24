//! Finding text in the transcript, also in blocks that are folded.

use super::{Kind, Place, Point, State, Transcript, Unit, header};

/// Which one of the places to go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The one closest to the end.
    Last,
    /// The next one up, after the first one the last.
    Up,
    Down,
}

/// A place that was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// The block it is in.
    pub block: usize,
    /// Which one it is, from 1, and how many there are.
    pub number: usize,
    pub count: usize,
    at: Point,
}

impl Transcript {
    /// Go to a place with this text, unfold it and select it. All places are looked
    /// for each time, since the agent may write more.
    pub fn find(
        &mut self,
        state: &State,
        query: &str,
        from: Option<Found>,
        step: Step,
    ) -> Option<Found> {
        let all = self.places(state, query);
        let last = all.len().checked_sub(1)?;
        let index = match (from, step) {
            (Some(from), Step::Up) => {
                let above = all.partition_point(|(start, _)| *start < from.at);
                above.checked_sub(1).unwrap_or(last)
            }
            (Some(from), Step::Down) => {
                let below = all.partition_point(|(start, _)| *start <= from.at);
                if below > last { 0 } else { below }
            }
            _ => last,
        };
        let (start, end) = *all.get(index)?;
        if start.body && self.is_folded(state, start.block) {
            self.folds.insert(start.block, false);
        }
        self.select_range(state, start, end);
        self.show(state, start);
        Some(Found {
            block: start.block,
            number: index + 1,
            count: all.len(),
            at: start,
        })
    }

    /// Scroll to a point if it is not on the screen.
    fn show(&mut self, state: &State, point: Point) {
        let place = if point.body {
            Place::Body(point.at)
        } else {
            Place::Header
        };
        let row = self.row_of(state, point.block, place);
        let top = self.top(state);
        let mut bottom = (point.block, row);
        if bottom >= top {
            // It is far enough down if the first row is not further up than this.
            bottom = self.above(state, bottom, self.height.saturating_sub(1));
            if bottom <= top {
                return;
            }
        }
        let top = self.above(state, (point.block, row), self.height / 3);
        if self.shows_end(state, top) {
            self.show_end();
        } else {
            self.anchor_at(state, top);
        }
    }

    fn select_range(&mut self, state: &State, start: Point, end: Point) {
        let revision = state
            .blocks
            .get(start.block)
            .map_or(0, super::Block::revision);
        self.selection = Some(super::Selection {
            origin: (start, end),
            start,
            end,
            unit: Unit::Character,
            revisions: (revision, revision),
        });
    }

    /// All places in the order of the transcript.
    fn places(&mut self, state: &State, query: &str) -> Vec<(Point, Point)> {
        // As many programs do it: capitals count only if there are some.
        let exact = query.chars().any(char::is_uppercase);
        let query: Vec<char> = query.chars().flat_map(|c| folded(c, exact)).collect();
        let mut out = Vec::new();
        let mut line = Vec::new();
        for block in 0..state.blocks.len() {
            if !self.is_shown(state, block) {
                continue;
            }
            let is_tool = state
                .blocks
                .get(block)
                .is_some_and(|b| matches!(b.kind, Kind::Tool(_)));
            if is_tool
                && let Some(title) = state.blocks.get(block).and_then(|b| header(b, self.look))
            {
                in_text(&title, &[], &query, exact, &mut line, |start, end| {
                    let point = |at| Point {
                        block,
                        body: false,
                        at,
                    };
                    out.push((point(start), point(end)));
                });
            }
            let Some(body) = self.body(state, block) else {
                continue;
            };
            let hidden = &body.marks.hidden;
            in_text(
                &body.text,
                hidden,
                &query,
                exact,
                &mut line,
                |start, end| {
                    let point = |at| Point {
                        block,
                        body: true,
                        at,
                    };
                    out.push((point(start), point(end)));
                },
            );
        }
        out
    }
}

fn folded(c: char, exact: bool) -> impl Iterator<Item = char> {
    let lower = (!exact).then(|| c.to_lowercase());
    let same = exact.then_some(c);
    lower.into_iter().flatten().chain(same)
}

/// Call found with the start and end of each place in the text as it is shown.
/// Places do not overlap. Line is only memory to use again.
fn in_text(
    text: &str,
    mut hidden: &[(usize, usize)],
    query: &[char],
    exact: bool,
    line: &mut Vec<(char, usize, usize)>,
    mut found: impl FnMut(usize, usize),
) {
    let Some((first, _)) = query.split_first() else {
        return;
    };
    let mut start = 0;
    for part in text.split_inclusive('\n') {
        line.clear();
        for (at, c) in part.char_indices() {
            let at = start + at;
            while let Some((_, rest)) = hidden.split_first().filter(|((_, end), _)| *end <= at) {
                hidden = rest;
            }
            if hidden.first().is_none_or(|(from, _)| at < *from) {
                line.extend(folded(c, exact).map(|f| (f, at, at + c.len_utf8())));
            }
        }
        start += part.len();
        let mut rest = line.as_slice();
        while let Some(next) = rest.iter().position(|(c, ..)| c == first) {
            rest = rest.get(next..).unwrap_or_default();
            let place = rest.get(..query.len());
            let place = place.filter(|p| p.iter().map(|(c, ..)| c).eq(query));
            let skip = if let Some([(_, from, _), ..]) = place
                && let Some((_, _, to)) = place.and_then(<[_]>::last)
            {
                found(*from, *to);
                query.len()
            } else {
                1
            };
            rest = rest.get(skip..).unwrap_or_default();
        }
    }
}
