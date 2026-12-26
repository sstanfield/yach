//! What is on the screen, and what keys and the mouse do. Knows only the model,
//! never which agent is running.

use std::io;
use std::time::{Duration, Instant};

use sl_console::event::{Event, Key, KeyCode, KeyMod, MouseButton, MouseEvent};

use crate::model::state::{Activity, Ask, Block, Kind, Offer, State, ToolState};
use crate::model::{PermissionAnswer, PermissionId, ToolKind};

pub mod clipboard;
pub mod diff;
pub mod editor;
mod line;
mod markdown;
pub mod numbers;
mod permission;
pub mod picker;
pub mod sanitize;
mod status;
pub mod terminal;
mod text;
mod transcript;

use editor::{Completions, Drawing, EditorBox};
use line::{Color, Line, Look, Style};
use permission::Panel;
use picker::Picker;
pub use status::Field;
use status::Places;
use terminal::{Input, Item};
use transcript::find::{Found, Step};
use transcript::{Hit, Transcript, Unit};

/// The smallest window that shows more than a message.
const MIN_SIZE: (usize, usize) = (20, 5);

/// Rows of the transcript that stay when the prompt is long.
const MIN_TRANSCRIPT: usize = 3;

/// With fewer columns the bar above a subagent says only what is most important.
const NARROW: usize = 60;

/// The most rows for prompts that wait.
const MOST_WAITING: usize = 3;

/// How long a message is shown.
const MESSAGE_TIME: Duration = Duration::from_secs(3);

/// Clicks this close together are one double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// How fast the view moves when text is selected past its edge.
const DRAG_SCROLL: Duration = Duration::from_millis(40);

/// Rows for a notch of the wheel.
const WHEEL: isize = 3;

const BROWSE_HINT: &str = "Up/Down block, Enter fold, y copy, v select, Esc back";
const FIND_HINT: &str = "n up, N down, Enter fold, y copy, Esc back";
const PICK_HINT: &str = "Up/Down and Enter choose, Esc goes back";
const DELETE_HINT: &str = "Up/Down and Enter choose, Ctrl-D deletes, Esc goes back";
const WRITE_HINT: &str = "Enter sends the answer, Esc goes back";
const CARET_HINT: &str = "arrows move, Space marks the start, Enter copies, Esc back";

/// What the user wants, for the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// The prompt is complete.
    Submit(String),
    /// Delete the text in the editor.
    ClearPrompt,
    /// Stop the turn.
    Cancel,
    /// Stop the turn and send what waits.
    SendNow,
    /// The keys went from one old prompt to another one.
    Recalled {
        from: String,
        to: String,
    },
    Answer(PermissionAnswer),
    /// The item with this index of the list.
    Picked(usize),
    /// Delete what this item stands for. The list is still there.
    Delete(usize),
    /// Start the agent again.
    Restart,
    Copy(String),
    /// Let the user change the option of the agent with this category.
    Choose(&'static str),
    /// Put this into the editor if it is empty.
    Type(&'static str),
    /// Let the user choose an agent to watch, or a task.
    Agents,
    Tasks,
    /// End the conversation on the side.
    CloseSide,
    /// Stop only its answer.
    CancelSide,
    /// The terminal has the kitty keyboard protocol.
    UseKitty,
    /// Go on with the text in the user's own editor.
    Edit,
    /// Draw everything again.
    Redraw,
    Quit,
}

/// What happens only when the key is pressed twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Twice {
    Quit,
    Stop,
    SendNow,
}

/// A mouse button that is down.
#[derive(Debug)]
struct Press {
    /// Where it was pressed.
    from: (usize, usize),
    /// Where it is now.
    at: (usize, usize),
    moved: bool,
    unit: Unit,
    /// Rows to scroll while it is past an edge.
    scroll: isize,
}

/// What can take the place of the session on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Watched {
    /// The tool in this block, or the agent that works in it.
    Block(usize),
    /// The conversation on the side, as long as there is one.
    Side,
}

/// The mode to walk through the transcript with the keyboard.
#[derive(Debug)]
struct Browse {
    block: usize,
    /// The cursor to select text, in columns and rows of the view.
    caret: Option<(usize, usize)>,
    marking: bool,
    /// What the user looks for, and the place where they are.
    find: Option<(String, Found)>,
}

pub struct Ui {
    look: Look,
    size: (usize, usize),
    /// The transcript on the screen: of the session, or of what the user watches.
    view: Transcript,
    /// What the user watches, and the view of the session meanwhile.
    watched: Option<(Watched, Transcript)>,
    /// Rows above the transcript, for the bar that says what this is.
    top: usize,
    panel: Panel,
    /// The question that the user writes an answer to, in the editor.
    writing: Option<PermissionId>,
    /// What was in the editor before that, for afterwards.
    draft: Option<(PermissionId, String)>,
    /// An answer that was begun, while the user looks at the choices again.
    begun: Option<(PermissionId, String)>,
    picker: Option<Picker>,
    /// Since when it is on the screen.
    picker_since: Option<Instant>,
    /// The transcript that the view belongs to.
    epoch: u32,
    /// The same of what is watched apart.
    watched_epoch: u32,
    commands: Vec<&'static str>,
    browse: Option<Browse>,
    /// The status line shows the numbers for the context.
    numbers: bool,
    hides_thoughts: bool,
    press: Option<Press>,
    /// The last click: when, where and how many.
    clicks: Option<(Instant, (usize, usize), usize)>,
    message: Option<(String, Instant)>,
    /// The last key that was not for reading a permission request.
    last_key: Option<Instant>,
    /// What the last key does if it is pressed again soon.
    twice: Option<(Twice, Instant)>,
    /// The bytes of a paste that has not ended.
    paste: Option<Vec<u8>>,
    /// The terminal marks pasted text.
    marks_paste: bool,
    /// The paste that comes in began in the editor.
    pastes_text: bool,
    /// The rows of the transcript. A line follows if there is room.
    view_rows: usize,
    /// The first row of the editor or the panel.
    input_row: usize,
    /// What can be clicked in the status line.
    places: Places,
    /// How many rows the editor may not use.
    reserved: usize,
    /// The rows as they are on the screen, empty when that is not known.
    shown: Vec<String>,
    shown_editor: (usize, String),
    shown_cursor: Option<(usize, usize)>,
}

impl Ui {
    pub fn new(look: Look) -> Self {
        Self {
            look,
            size: (0, 0),
            view: Transcript::new(look),
            watched: None,
            top: 0,
            panel: Panel::default(),
            writing: None,
            draft: None,
            begun: None,
            picker: None,
            picker_since: None,
            epoch: 0,
            watched_epoch: 0,
            commands: Vec::new(),
            browse: None,
            numbers: false,
            hides_thoughts: false,
            press: None,
            clicks: None,
            message: None,
            last_key: None,
            twice: None,
            paste: None,
            marks_paste: false,
            pastes_text: false,
            view_rows: 0,
            input_row: 0,
            places: Places::new(),
            reserved: 0,
            shown: Vec::new(),
            shown_editor: (0, String::new()),
            shown_cursor: None,
        }
    }

    pub fn say(&mut self, message: impl Into<String>, now: Instant) {
        self.message = Some((message.into(), now));
    }

    /// What was said last is not true any more.
    pub fn unsay(&mut self) {
        self.message = None;
    }

    /// Let the user choose from a list, or change the list that is shown.
    pub fn pick(&mut self, picker: Picker) {
        self.picker = Some(picker);
        self.picker_since = None;
        self.browse = None;
        self.view.clear_selection();
    }

    pub fn stop_picking(&mut self) {
        self.picker = None;
    }

    /// What the user has typed to search in the list, and the item that is chosen now.
    pub fn picking(&self) -> Option<(String, Option<usize>)> {
        let picker = self.picker.as_ref()?;
        Some((picker.filter().into(), picker.choice()))
    }

    pub fn is_picking(&self) -> bool {
        self.picker.is_some()
    }

    /// Whether the keys move in the transcript.
    pub fn is_browsing(&self) -> bool {
        self.browse.is_some()
    }

    /// The commands of yach, to complete them.
    pub fn set_commands(&mut self, names: Vec<&'static str>) {
        self.commands = names;
    }

    /// Browse the places with this text, from the last one on. False if there is
    /// none.
    pub fn find(&mut self, text: &str, state: &State) -> bool {
        self.follow(state);
        let state = self.seen(state);
        let found = self.view.find(state, text, None, Step::Last);
        let Some(found) = found else {
            return false;
        };
        self.browse = Some(Browse {
            block: found.block,
            caret: None,
            marking: false,
            find: Some((text.into(), found)),
        });
        // An older one would hide how many there are.
        self.message = None;
        true
    }

    /// Start over when the transcript is another one.
    fn follow(&mut self, state: &State) {
        if self.epoch != state.epoch {
            self.epoch = state.epoch;
            self.watched = None;
            self.view = self.new_view();
        } else if state.side.is_some() != self.is_aside() {
            self.turn_to(state, state.side.as_ref().map(|_| Watched::Side));
        } else if self.watched_state(state).is_none() {
            // Too much else has happened since, so it was dropped.
            self.watch(state, None);
        } else if self.watched.is_some()
            && let Some(one) = self.watched_state(state)
            && one.epoch != self.watched_epoch
        {
            // The helper has started, and its conversation is not the tool.
            self.watched_epoch = one.epoch;
            self.view = self.new_view();
        }
    }

    fn new_view(&mut self) -> Transcript {
        self.browse = None;
        self.press = None;
        let mut view = Transcript::new(self.look);
        view.hide_thoughts(self.hides_thoughts);
        view.resize(self.size.0, self.view_rows);
        view
    }

    /// Show the tool in this block alone, or the session again.
    pub fn watch(&mut self, state: &State, block: Option<usize>) {
        self.turn_to(state, block.map(Watched::Block));
    }

    fn turn_to(&mut self, state: &State, what: Option<Watched>) {
        if self.watched.as_ref().map(|(what, _)| *what) == what {
            return;
        }
        if let Some((_, main)) = self.watched.take() {
            self.view = main;
            self.browse = None;
            self.press = None;
        }
        if let Some(what) = what {
            let mut view = self.new_view();
            self.watched_epoch = match what {
                Watched::Block(block) => state.apart(block).map_or(0, |one| one.epoch),
                Watched::Side => 0,
            };
            if let Watched::Block(block) = what
                && let Some([one]) = state.apart(block).map(|apart| &apart.blocks[..])
                && matches!(one.kind, Kind::Tool(_))
            {
                // Its output is all there is to see.
                let seen = self.seen_of(state, block);
                if view.is_folded(seen, 0) {
                    view.toggle(seen, 0);
                }
                view.show_end();
            }
            let main = std::mem::replace(&mut self.view, view);
            self.watched = Some((what, main));
        }
    }

    /// The block of what the user watches.
    pub fn watching(&self) -> Option<usize> {
        match self.watched {
            Some((Watched::Block(block), _)) => Some(block),
            _ => None,
        }
    }

    /// The screen shows the conversation on the side, and what the user types goes there.
    fn is_aside(&self) -> bool {
        matches!(self.watched, Some((Watched::Side, _)))
    }

    fn seen_of<'a>(&self, state: &'a State, block: usize) -> &'a State {
        state.apart(block).unwrap_or(state)
    }

    fn watched_state<'a>(&self, state: &'a State) -> Option<&'a State> {
        match self.watched {
            Some((Watched::Block(block), _)) => state.apart(block),
            Some((Watched::Side, _)) => state.side.as_deref(),
            None => Some(state),
        }
    }

    /// What the transcript on the screen shows.
    fn seen<'a>(&self, state: &'a State) -> &'a State {
        self.watched_state(state).unwrap_or(state)
    }

    /// Since when what the transcript shows is worked on, if it is.
    fn works_since(&self, state: &State) -> Option<Instant> {
        let turn = state.turn.as_ref().map(|turn| turn.started);
        match self.watched {
            None => turn,
            Some((Watched::Side, _)) => Some(state.side.as_ref()?.turn.as_ref()?.started),
            // The conversation of a helper has no turns of its own.
            Some((Watched::Block(block), _)) => match &state.blocks.get(block)?.kind {
                Kind::Tool(tool) if tool.state == ToolState::Running => turn,
                _ => None,
            },
        }
    }

    fn watched_kind(&self, state: &State) -> Option<&'static str> {
        if self.is_aside() {
            return Some("side question");
        }
        match &state.blocks.get(self.watching()?)?.kind {
            Kind::Tool(tool) if tool.kind == Some(ToolKind::Agent) => Some("subagent"),
            _ => Some("task"),
        }
    }

    /// Show the end of the session, where a new prompt goes.
    pub fn show_main(&mut self, state: &State) {
        self.watch(state, None);
        self.view.show_end();
    }

    /// Says that this is not the session, but something that works for it.
    fn bar(&self, state: &State, now: Instant) -> Option<String> {
        let since = |start: Instant, end: Instant| {
            let time = end.saturating_duration_since(start);
            format!(" {}", numbers::duration(time, false))
        };
        let turning = self.works_since(state).map(|start| {
            let mark = self.look.turning(now.saturating_duration_since(start));
            format!("{mark} ")
        });
        let turning = turning.unwrap_or_default();
        let (title, does, back) = if self.is_aside() {
            let turn = state.side.as_ref().and_then(|side| side.turn.as_ref());
            let does = turn.map(|turn| format!("{turning}works{}", since(turn.started, now)));
            let title = "main goes on and does not see this";
            (title, does.unwrap_or_default(), ["close", "close this"])
        } else {
            let block = state.blocks.get(self.watching()?)?;
            let Kind::Tool(tool) = &block.kind else {
                return None;
            };
            let does = match tool.state {
                ToolState::Pending => "waits",
                ToolState::Running => "works",
                ToolState::Completed => "done",
                ToolState::Failed => "failed",
                ToolState::Interrupted => "stopped",
            };
            let end = tool.ended.unwrap_or(now);
            let time = tool.started.map(|start| since(start, end));
            let mut does = format!("{turning}{does}{}", time.unwrap_or_default());
            if let Some(quiet) = tool.quiet(now) {
                let quiet = numbers::duration(quiet, false);
                does.push_str(&format!(", nothing new for {quiet}"));
            }
            if tool.ended.is_none()
                && tool.kind == Some(ToolKind::Agent)
                && state.features.stop_helper
            {
                does.push_str("  /stop: end it");
            }
            (tool.title.as_str(), does, ["main", "back to main"])
        };
        let width = self.size.0;
        let style = Style {
            bold: true,
            reverse: true,
            ..Style::color(Color::Cyan)
        };
        let what = match self.is_aside() {
            true => "BTW".into(),
            false => self.watched_kind(state)?.to_uppercase(),
        };
        let [short, long] = back;
        let back = match width {
            ..NARROW => format!("  Esc: {short}"),
            _ => format!("  {does}  Esc: {long} "),
        };
        let count = |text: &str| text::clusters(text).map(|c| c.width).sum::<usize>();
        // The way back has to be there, the title may be cut off.
        let mut left = Line::new(width.saturating_sub(count(&back)), self.look);
        left.text(&format!(" {what}  "), style);
        left.text(sanitize::SafeText::one_line(title).as_str(), style);
        let rest = left.free();
        left.fill(rest, style);
        let mut right = Line::new(count(&back).min(width), self.look);
        right.text(&back, style);
        Some(left.finish() + &right.finish())
    }

    pub fn hides_thoughts(&self) -> bool {
        self.hides_thoughts
    }

    pub fn hide_thoughts(&mut self, hide: bool) {
        self.hides_thoughts = hide;
        self.view.hide_thoughts(hide);
        if let Some((_, main)) = &mut self.watched {
            main.hide_thoughts(hide);
        }
    }

    /// The fields of the status line in full, to choose one with the keyboard.
    pub fn fields(state: &State) -> Vec<(Field, &'static str, String)> {
        status::list(state)
    }

    /// Show more about a field of the status line, or let the user change it.
    pub fn use_field(&mut self, field: Field, state: &State) -> Option<Action> {
        self.follow(state);
        match field {
            Field::Context => self.numbers = !self.numbers,
            Field::Setting(category) => return Some(Action::Choose(category)),
            Field::Directory => return Some(Action::Copy(state.cwd.display().to_string())),
            Field::Plan => {
                let is_plan = |block: &Block| matches!(block.kind, Kind::Plan(_));
                let block = state.blocks.iter().rposition(is_plan);
                // That would close the conversation on the side.
                if let Some(block) = block.filter(|_| !self.is_aside()) {
                    self.watch(state, None);
                    self.view.reveal(state, block);
                }
            }
            // Only typed: what is taken out is up to a second look.
            Field::Mark => return Some(Action::Type("/forget")),
            Field::Agents => return Some(Action::Agents),
            Field::Tasks => return Some(Action::Tasks),
        }
        None
    }

    /// The question that has the panel.
    fn asked<'a>(&self, state: &'a State) -> Option<&'a Ask> {
        let first = state.asks.front();
        first.filter(|ask| self.writing != Some(ask.request))
    }

    /// The keys go to the editor.
    fn has_editor(&self, state: &State) -> bool {
        self.asked(state).is_none() && self.browse.is_none() && self.picker.is_none()
    }

    /// What is in the editor is an answer to a question, and no prompt.
    pub fn has_answer(&self) -> bool {
        self.draft.is_some()
    }

    /// The question that the editor has an answer to.
    fn answered<'a>(&self, state: &'a State) -> Option<&'a str> {
        let first = state.asks.front();
        let ask = first.filter(|ask| self.writing == Some(ask.request))?;
        ask.ask.question.as_deref()
    }

    /// The editor is for a prompt, or for an answer to a question, and neither may end up in
    /// the other. When that changes, this is what belongs into the editor now.
    pub fn exchange(&mut self, state: &State, text: impl Fn() -> String) -> Option<String> {
        let is_writing = self.answered(state).is_some();
        let is_open = |of: PermissionId| state.asks.iter().any(|ask| ask.request == of);
        if self.draft.is_none()
            && let Some((_, begun)) = self.begun.take_if(|(of, _)| !is_open(*of))
        {
            // The question went away while the user looked at the choices.
            return Some(joined([text(), begun]));
        }
        match (self.writing.filter(|_| is_writing), self.draft.take()) {
            (None, None) => None,
            (Some(question), None) => {
                self.draft = Some((question, text()));
                let begun = self.begun.take().filter(|(of, _)| *of == question);
                Some(begun.map(|(_, text)| text).unwrap_or_default())
            }
            (Some(_), draft) => {
                self.draft = draft;
                None
            }
            (None, Some((question, draft))) => {
                let text = text();
                if is_open(question) {
                    self.begun = Some((question, text));
                    return Some(draft);
                }
                // The question may be gone before its answer was sent. That is not lost.
                Some(joined([draft, text]))
            }
        }
    }

    /// Nothing on the screen can be trusted.
    pub fn redraw(&mut self) {
        self.shown.clear();
    }

    /// When to draw again without an event.
    pub fn next_tick(&self, state: &State, now: Instant) -> Option<Duration> {
        let message = self.message.as_ref().map(|(_, since)| {
            // A little later, so that it is over then.
            (*since + MESSAGE_TIME + Duration::from_millis(1)).saturating_duration_since(now)
        });
        let works = state.turn.is_some() || state.addressed().turn.is_some();
        // While all of it waits for the user nothing turns, only the time goes on.
        let waits = state.activity() == Activity::NeedsApproval && state.side.is_none();
        let step = match waits && !self.view.is_moving() {
            true => Duration::from_secs(1),
            false => line::STEP,
        };
        let clock = works.then_some(step);
        let scroll = self.press.as_ref().filter(|press| press.scroll != 0);
        let scroll = scroll.map(|_| DRAG_SCROLL);
        [message, clock, scroll].into_iter().flatten().min()
    }

    // ----- drawing -----

    /// The bytes that bring the screen up to date. Empty if it is.
    pub fn frame(
        &mut self,
        size: (usize, usize),
        state: &State,
        editor: &mut EditorBox<'_>,
        now: Instant,
    ) -> io::Result<String> {
        self.follow(state);
        let seen = self.seen(state);
        let mut out = String::new();
        if self.size != size {
            self.size = size;
            self.redraw();
            // The place of the pointer means something else now.
            self.press = None;
            self.view.set_hold(seen, false);
        }
        let (width, height) = size;
        if self.shown.len() != height {
            self.shown = vec![String::new(); height];
            self.shown_editor = (0, String::new());
            self.shown_cursor = None;
            out.push_str("\x1b[0m\x1b[2J");
        }
        if width < MIN_SIZE.0 || height < MIN_SIZE.1 {
            let mut rows = vec![Line::new(width, self.look).finish(); height];
            if let Some(first) = rows.first_mut() {
                let mut line = Line::new(width, self.look);
                line.text("window too small", Style::BOLD);
                *first = line.finish();
            }
            self.put_rows(&mut out, 0, rows);
            // Nobody can answer what they do not see.
            self.panel.hide();
            return Ok(frame(out, None));
        }

        // The transcript keeps some rows, the rest is for the editor or panel.
        let mut most = (height - 2 - MIN_TRANSCRIPT).max(1);
        self.reserved = height - most;
        let (panel, drawing) = match (self.asked(state), &mut self.picker) {
            (Some(ask), _) => {
                let waiting = state.asks.len();
                // It may take more than the editor: nobody can answer what they
                // cannot see.
                most = most.max(Panel::least(ask)).min(height - 1);
                let size = (width, most);
                let rows = self.panel.draw(ask, waiting, now, size, self.look);
                (rows, None)
            }
            (None, Some(picker)) => {
                // The title and something to choose.
                most = most.max(2);
                self.picker_since.get_or_insert(now);
                (picker.draw((width, most), self.look), None)
            }
            (None, None) => (Vec::new(), Some(editor.draw(self.reserved)?)),
        };
        let input_rows = drawing.as_ref().map_or(panel.len(), |d| d.rows).min(most);
        self.input_row = height - 1 - input_rows;
        // A line between what was said and what is typed, if that leaves enough.
        let has_rule = self.input_row > MIN_TRANSCRIPT;
        self.view_rows = self.input_row - usize::from(has_rule);
        let waiting = self.waiting(state, width);
        self.view_rows -= waiting.len();
        let bar = self.bar(state, now).filter(|_| self.view_rows > 1);
        self.top = usize::from(bar.is_some());
        self.view_rows -= self.top;
        self.view.resize(width, self.view_rows);

        self.view.set_work(self.works_since(state));

        if self.press.is_none() {
            // What was found stays in view.
            let holds = |b: &Browse| b.find.is_some() || b.caret.is_some();
            let holds = self.browse.as_ref().is_some_and(holds);
            self.view.set_hold(seen, holds);
        }
        if let Some((x, y)) = self.browse.as_mut().and_then(|b| b.caret.as_mut()) {
            // A question can take rows.
            *x = (*x).min(width - 1);
            *y = (*y).min(self.view_rows.saturating_sub(1));
        }
        let chosen = self.browse.as_ref().map(|browse| browse.block);
        if let Some(press) = self.press.as_ref().filter(|press| press.scroll != 0) {
            let (rows, at) = (press.scroll, press.at);
            self.view.scroll(seen, rows);
            self.view.set_hold(seen, true);
            // The points are those of the rows that are shown.
            self.view.draw(seen, now, chosen);
            self.view.select_to(seen, at.0, at.1);
        }
        let rows = self.view.draw(seen, now, chosen);
        self.view.tidy();
        self.put_rows(&mut out, 0, bar.into_iter().collect());
        self.put_rows(&mut out, self.top, rows);
        self.put_rows(&mut out, self.top + self.view_rows, waiting);
        if has_rule {
            let mut rule = Line::new(width, self.look);
            let line = self.look.symbol("─", "-");
            if self.watched.is_some() && drawing.is_some() {
                let style = Style::color(Color::Cyan);
                let goes = match self.is_aside() && self.answered(state).is_none() {
                    true => "what you type stays here",
                    false => "what you type goes to main",
                };
                rule.text(&format!("{} {goes} ", line.repeat(2)), style);
                rule.text(&line.repeat(width), style);
            } else {
                rule.text(&line.repeat(width), Style::DIM);
            }
            self.put_rows(&mut out, self.input_row - 1, vec![rule.finish()]);
        }

        let cursor = match &drawing {
            Some(drawing) => {
                self.put_editor(&mut out, drawing);
                Some((
                    self.input_row + drawing.cursor_row,
                    drawing.cursor_column.min(width - 1),
                ))
            }
            None => {
                self.put_rows(&mut out, self.input_row, panel);
                None
            }
        };
        let cursor = match &self.browse {
            Some(browse) => browse.caret.map(|(x, y)| (y + self.top, x)),
            None => cursor,
        };

        if self
            .message
            .as_ref()
            .is_some_and(|(_, since)| now.saturating_duration_since(*since) > MESSAGE_TIME)
        {
            self.message = None;
        }
        let hint = self
            .browse
            .as_ref()
            .map(|browse| match (browse.caret, &browse.find) {
                (Some(_), _) => CARET_HINT.to_string(),
                (None, Some((_, found))) => {
                    format!("{} of {}, {FIND_HINT}", found.number, found.count)
                }
                (None, None) => BROWSE_HINT.to_string(),
            });
        let list = self.picker.as_ref().filter(|_| self.asked(state).is_none());
        let list = list.map(|picker| match picker.can_delete {
            true => DELETE_HINT,
            false => PICK_HINT,
        });
        let writes = self.answered(state).is_some();
        let hint = hint.or_else(|| writes.then(|| WRITE_HINT.to_string()));
        let hint = hint.or_else(|| list.map(String::from));
        let message = self.message.as_ref().map(|(text, _)| text.as_str());
        let (status, places) = status::draw(
            state,
            now,
            message.or(hint.as_deref()),
            self.watched_kind(state),
            self.numbers,
            width,
            self.look,
        );
        self.places = places;
        self.put_rows(&mut out, height - 1, vec![status]);

        if out.is_empty() && cursor == self.shown_cursor {
            return Ok(out);
        }
        self.shown_cursor = cursor;
        Ok(frame(out, cursor))
    }

    /// What the editor answers, and the prompts that the agent has not taken in, as far as
    /// there is room.
    fn waiting(&self, state: &State, width: usize) -> Vec<String> {
        let to = state.addressed();
        let count = to.queue.len();
        let room = self.view_rows.saturating_sub(MIN_TRANSCRIPT);
        let question = self.answered(state).filter(|_| room > 0);
        let question = question.map(|text| {
            let mut line = Line::new(width, self.look);
            let text = format!("? {}", sanitize::SafeText::one_line(text));
            line.text(&text, Style::color(Color::Yellow));
            line.finish()
        });
        let room = room - usize::from(question.is_some());
        let room = room.min(MOST_WAITING).min(count);
        // The last row says how many are left out.
        let shown = if room < count {
            room.saturating_sub(1)
        } else {
            room
        };
        let row = |text: &str| {
            let mut line = Line::new(width, self.look);
            line.text(text, Style::DIM);
            line.finish()
        };
        let mark = self.look.symbol("❯", ">");
        let one = |queued: &crate::model::state::Queued| {
            let what = match queued.offer {
                Offer::Kept(_) if to.turn.is_none() => "read with the next prompt",
                Offer::Made(_) | Offer::Kept(_) => "for the next step",
                Offer::None | Offer::Refused => "queued",
            };
            row(&format!(
                "{mark} ({what}) {}",
                sanitize::SafeText::one_line(&queued.text)
            ))
        };
        let mut rows: Vec<String> = to.queue.iter().take(shown).map(one).collect();
        if shown < room {
            rows.push(row(&format!("  and {} more", count - shown)));
        }
        // Next to the editor.
        rows.extend(question);
        rows
    }

    /// Write the rows that changed, from this one on.
    fn put_rows(&mut self, out: &mut String, first: usize, rows: Vec<String>) {
        for (y, row) in rows.into_iter().enumerate() {
            let y = first + y;
            if let Some(shown) = self.shown.get_mut(y)
                && *shown != row
            {
                out.push_str(&format!("\x1b[{};1H{row}", y + 1));
                *shown = row;
            }
        }
    }

    fn put_editor(&mut self, out: &mut String, drawing: &Drawing) {
        let rows = self.input_row..self.input_row + drawing.rows;
        // Rows of the editor are marked with something no other row has.
        const EDITOR: &str = "\0";
        let is_there = |shown: &[String]| {
            let mut all = shown.get(rows.clone()).into_iter().flatten();
            all.all(|row| row == EDITOR)
        };
        let same = self.shown_editor.0 == self.input_row
            && self.shown_editor.1 == drawing.text
            && is_there(&self.shown);
        if same {
            return;
        }
        // It wraps by itself, and clears everything below it.
        out.push_str(&format!(
            "\x1b[{};1H\x1b[?7h{}\x1b[0m\x1b[?7l",
            self.input_row + 1,
            drawing.text
        ));
        self.shown_editor = (self.input_row, drawing.text.clone());
        for (y, shown) in self.shown.iter_mut().enumerate().skip(self.input_row) {
            let of_editor = rows.contains(&y);
            *shown = if of_editor { EDITOR } else { "" }.to_string();
        }
    }

    // ----- input -----

    /// Handle input. Calls act for everything that the event loop has to do; the
    /// editor may be another one after that.
    pub fn input(input: Input) -> impl Iterator<Item = (One, bool)> {
        let mut items = input.0.into_iter().peekable();
        std::iter::from_fn(move || {
            let item = items.next()?;
            let more = matches!(items.peek(), Some(next) if matches!(next.event, Event::Key(_)));
            Some((One(item), more))
        })
    }

    /// Handle one event. More is true if keys came together with it.
    pub fn event(
        &mut self,
        One(item): One,
        more: bool,
        state: &State,
        editor: &mut EditorBox<'_>,
        now: Instant,
    ) -> io::Result<Option<Action>> {
        self.follow(state);
        let Item { event, raw } = item;
        if let Some(paste) = &mut self.paste {
            if event != Event::PasteEnd {
                paste.extend(&raw);
                // The mark can come in pieces over a slow line, and is no event then.
                let Some(len) = paste.strip_suffix(b"\x1b[201~").map(<[u8]>::len) else {
                    return Ok(None);
                };
                paste.truncate(len);
            }
            let paste = self.paste.take().unwrap_or_default();
            // A question that came meanwhile does not get it, and takes nothing away.
            if self.pastes_text || self.has_editor(state) {
                editor.paste(&pasted(&paste))?;
            } else if !paste.is_empty() {
                self.say("what you pasted was not used, there is no prompt here", now);
            }
            return Ok(None);
        }
        Ok(match event {
            Event::Key(key) => {
                let key = terminal::normal_key(key, &raw);
                self.key(key, more, state, editor, now)?
            }
            Event::Mouse(mouse) => self.mouse(mouse, state, editor, now)?,
            Event::PasteStart => {
                self.marks_paste = true;
                self.pastes_text = self.has_editor(state);
                self.paste = Some(Vec::new());
                None
            }
            Event::Unsupported(raw) if terminal::is_kitty_answer(&raw) => Some(Action::UseKitty),
            Event::PasteEnd | Event::Unsupported(_) => None,
        })
    }

    fn key(
        &mut self,
        key: Key,
        more: bool,
        state: &State,
        editor: &mut EditorBox<'_>,
        now: Instant,
    ) -> io::Result<Option<Action>> {
        const CTRL: Option<KeyMod> = Some(KeyMod::Ctrl);
        let twice = self.twice.take();
        match (key.code, key.mods) {
            (KeyCode::Char('c'), CTRL) => return Ok(self.interrupt(twice, state, editor, now)),
            (KeyCode::Char('l'), CTRL) => return Ok(Some(Action::Redraw)),
            (KeyCode::Char('o'), CTRL) => {
                self.browse = match self.browse {
                    Some(_) => None,
                    None => self.start_browse(state),
                };
                self.view.clear_selection();
                return Ok(None);
            }
            (KeyCode::PageUp | KeyCode::PageDown, _)
                if self.asked(state).is_none()
                    && self.browse.is_none()
                    && self.picker.is_some() =>
            {
                if let Some(picker) = &mut self.picker {
                    let page = picker.page();
                    let is_up = key.code == KeyCode::PageUp;
                    picker.move_by(if is_up { -page } else { page });
                }
            }
            (KeyCode::PageUp, _) => self.view.scroll(self.seen(state), -self.view.page()),
            (KeyCode::PageDown, _) => self.view.scroll(self.seen(state), self.view.page()),
            (KeyCode::Home, CTRL) => self.view.show_start(self.seen(state)),
            (KeyCode::End, CTRL) => self.view.show_end(),
            _ if self.browse.is_some() => return Ok(self.browse_key(key, state, now)),
            (KeyCode::Esc, None) if self.answered(state).is_some() && !editor.needs_escape() => {
                self.writing = None;
            }
            // Before the one that stops the agent.
            (KeyCode::Esc, None)
                if self.watched.is_some()
                    && self.asked(state).is_none()
                    && self.picker.is_none()
                    && !editor.needs_escape() =>
            {
                return Ok(self.go_back(state));
            }
            // The one for a list closes it, the one for vi is for the editor.
            (KeyCode::Esc, None)
                if matches!(
                    state.activity(),
                    Activity::Working | Activity::NeedsApproval
                ) && (self.asked(state).is_some()
                    || (self.picker.is_none() && !editor.needs_escape())) =>
            {
                self.last_key = Some(now);
                let again =
                    self.again(twice, Twice::Stop, "press Esc again to stop the agent", now);
                return Ok(again.then_some(Action::Cancel));
            }
            _ if self.asked(state).is_some() => return Ok(self.panel_key(key, more, state, now)),
            _ if self.picker.is_some() => {
                // A question can take its place at any time.
                self.last_key = Some(now);
                return Ok(self.picker_key(key));
            }
            (KeyCode::Char('g'), CTRL) if !editor.is_searching() => {
                return Ok(Some(Action::Edit));
            }
            (KeyCode::Char('d'), CTRL) if editor.is_empty() => return Ok(Some(Action::Quit)),
            // Without marks for a paste, keys that come right after are one.
            (KeyCode::Char('\n'), None) if more && !self.marks_paste => editor.new_line()?,
            (KeyCode::Char('\n'), None) if editor.text().trim().is_empty() && self.is_aside() => {}
            (KeyCode::Char('\n'), None) if editor.text().trim().is_empty() => {
                if state.activity() == Activity::Disconnected {
                    return Ok(Some(Action::Restart));
                }
                if state.activity() == Activity::Working && !state.queue.is_empty() {
                    let text = "press Enter again to stop the agent and send what waits";
                    let again = self.again(twice, Twice::SendNow, text, now);
                    return Ok(again.then_some(Action::SendNow));
                }
            }
            _ => {
                self.last_key = Some(now);
                let completions = Completions {
                    own: &self.commands,
                    agent: &state.commands,
                    cwd: &state.cwd,
                };
                let from = editor.text();
                if editor.key(key, completions)? {
                    self.view.show_end();
                    let text = editor.text();
                    return Ok(Some(match self.answered(state) {
                        Some(_) => Action::Answer(PermissionAnswer::Text(text)),
                        None => Action::Submit(text),
                    }));
                }
                let to = editor.text();
                let is_history = match (key.code, key.mods) {
                    (KeyCode::Up | KeyCode::Down, _) | (KeyCode::Char('p' | 'n'), CTRL) => true,
                    // Of vi. When typed they add a letter.
                    (KeyCode::Char('j' | 'k'), None) => to.len() != from.len() + 1,
                    _ => false,
                };
                // What waits for the session is not for here, and not for an answer.
                let is_other = self.is_aside() || self.answered(state).is_some();
                if is_history && from != to && !is_other {
                    return Ok(Some(Action::Recalled { from, to }));
                }
            }
        }
        Ok(None)
    }

    /// Ctrl-C: the first of these that makes sense.
    fn interrupt(
        &mut self,
        twice: Option<(Twice, Instant)>,
        state: &State,
        editor: &EditorBox<'_>,
        now: Instant,
    ) -> Option<Action> {
        if self.is_aside() && self.asked(state).is_none() {
            // Never the agent, which is not on the screen.
            return if state.addressed().activity() == Activity::Working {
                Some(Action::CancelSide)
            } else if self.browse.take().is_some() || self.picker.take().is_some() {
                None
            } else if editor.is_empty() {
                Some(Action::CloseSide)
            } else {
                Some(Action::ClearPrompt)
            };
        }
        if matches!(
            state.activity(),
            Activity::Working | Activity::NeedsApproval
        ) {
            return Some(Action::Cancel);
        }
        if self.browse.take().is_some() || self.picker.take().is_some() {
            return None;
        }
        if !editor.is_empty() {
            return Some(Action::ClearPrompt);
        }
        let again = self.again(twice, Twice::Quit, "press Ctrl-C again to quit", now);
        again.then_some(Action::Quit)
    }

    /// From what the user watches to the session.
    fn go_back(&mut self, state: &State) -> Option<Action> {
        if self.is_aside() {
            return Some(Action::CloseSide);
        }
        self.watch(state, None);
        None
    }

    /// Whether this was the last key too, a moment ago. If not, tell the user.
    fn again(
        &mut self,
        last: Option<(Twice, Instant)>,
        what: Twice,
        text: &str,
        now: Instant,
    ) -> bool {
        let is_again = last.is_some_and(|(last, since)| {
            last == what && now.saturating_duration_since(since) < MESSAGE_TIME
        });
        if is_again {
            self.message = None;
        } else {
            self.twice = Some((what, now));
            self.say(text, now);
        }
        is_again
    }

    fn picker_key(&mut self, key: Key) -> Option<Action> {
        let picker = self.picker.as_mut()?;
        match (key.code, key.mods) {
            (KeyCode::Up, None) => picker.move_by(-1),
            (KeyCode::Down, None) => picker.move_by(1),
            (KeyCode::Esc, None) => self.picker = None,
            (KeyCode::Backspace, None) => picker.delete(),
            // Letters are for the search. Many keyboards have no Delete.
            (KeyCode::Char('d'), Some(KeyMod::Ctrl)) | (KeyCode::Delete, None)
                if picker.can_delete =>
            {
                return picker.choice().map(Action::Delete);
            }
            (KeyCode::Char('\n'), None) => {
                let choice = picker.choice()?;
                self.picker = None;
                return Some(Action::Picked(choice));
            }
            (KeyCode::Char(c), None) if !c.is_control() => picker.typed(c),
            _ => {}
        }
        None
    }

    fn panel_key(&mut self, key: Key, more: bool, state: &State, now: Instant) -> Option<Action> {
        match (key.code, key.mods) {
            (KeyCode::Up, None) => self.panel.scroll(-1),
            (KeyCode::Down, None) => self.panel.scroll(1),
            (KeyCode::Char(c), None) => {
                let ask = state.asks.front()?;
                let last = self.last_key.replace(now);
                let number = c.to_digit(10).and_then(|n| usize::try_from(n).ok());
                let option = number.and_then(|n| n.checked_sub(1));
                // With others right after it, it is the start of a text.
                if let Some(option) = option.filter(|o| !more && *o < permission::answers(ask))
                    && self.panel.may_answer_by_key(ask, last, now)
                {
                    return self.choose(option, state, now);
                }
                self.say("to answer, wait a moment and press one number", now);
            }
            _ => {}
        }
        None
    }

    /// Answer the oldest permission request with one of its options.
    fn choose(&mut self, index: usize, state: &State, now: Instant) -> Option<Action> {
        let ask = state.asks.front()?;
        if !self.panel.may_answer(ask, now) {
            return None;
        }
        if !self.panel.shows(index) {
            self.say("make the window larger to see all answers", now);
            return None;
        }
        let Some(option) = ask.ask.options.get(index) else {
            // The one after them: the user's own words.
            self.writing = ask.ask.question.is_some().then_some(ask.request);
            self.picker = None;
            return None;
        };
        // What was begun in other words is not needed.
        self.begun = None;
        let answer = PermissionAnswer::Option(option.id.clone());
        Some(Action::Answer(answer))
    }

    fn start_browse(&self, state: &State) -> Option<Browse> {
        let state = self.seen(state);
        Some(Browse {
            block: self.view.stop(state, state.blocks.len(), Step::Up)?,
            caret: None,
            marking: false,
            find: None,
        })
    }

    fn browse_key(&mut self, key: Key, state: &State, now: Instant) -> Option<Action> {
        let state = self.seen(state);
        let browse = self.browse.as_mut()?;
        if key.mods.is_some() {
            return None;
        }
        if let Some((x, y)) = &mut browse.caret {
            let bottom = self.view_rows.saturating_sub(1);
            match key.code {
                KeyCode::Left => *x = x.saturating_sub(1),
                KeyCode::Right => *x = (*x + 1).min(self.size.0.saturating_sub(1)),
                KeyCode::Home => *x = 0,
                KeyCode::End => *x = self.size.0.saturating_sub(1),
                KeyCode::Up if *y == 0 => self.view.scroll(state, -1),
                KeyCode::Up => *y -= 1,
                KeyCode::Down if *y >= bottom => self.view.scroll(state, 1),
                KeyCode::Down => *y += 1,
                KeyCode::Char(' ' | 'v') => {
                    browse.marking = true;
                    self.view.select(state, *x, *y, Unit::Character);
                }
                KeyCode::Char('\n' | 'y') => {
                    let text = self.view.selected_text(state);
                    if text.is_some() {
                        self.browse = None;
                    } else {
                        self.say("nothing is selected, Space marks the start", now);
                    }
                    return text.map(Action::Copy);
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    browse.caret = None;
                    browse.marking = false;
                    self.view.clear_selection();
                    return None;
                }
                _ => {}
            }
            if browse.marking
                && let Some((x, y)) = browse.caret
            {
                // After scrolling other rows are there.
                self.view.draw(state, now, Some(browse.block));
                self.view.select_to(state, x, y);
            }
            return None;
        }
        let at = browse.block;
        let go = |from, step| self.view.stop(state, from, step).unwrap_or(at);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => browse.block = go(at, Step::Up),
            KeyCode::Down | KeyCode::Char('j') => browse.block = go(at + 1, Step::Down),
            KeyCode::Home | KeyCode::Char('g') => browse.block = go(0, Step::Down),
            KeyCode::End | KeyCode::Char('G') => browse.block = go(state.blocks.len(), Step::Up),
            KeyCode::Char('\n' | ' ') => {
                self.view.toggle(state, browse.block);
                return None;
            }
            KeyCode::Char(c @ ('n' | 'N')) => {
                let (text, from) = browse.find.as_mut()?;
                let step = if c == 'n' { Step::Up } else { Step::Down };
                if let Some(found) = self.view.find(state, text, Some(*from), step) {
                    *from = found;
                    browse.block = found.block;
                }
                return None;
            }
            KeyCode::Char('y') => {
                let text = self.view.block_text(state, browse.block);
                self.browse = None;
                return text.map(Action::Copy);
            }
            KeyCode::Char('v') => {
                let row = self.view.row_on_screen(browse.block).unwrap_or(0);
                browse.caret = Some((2, row));
                return None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                if browse.find.is_some() {
                    self.view.clear_selection();
                }
                self.browse = None;
                return None;
            }
            _ => return None,
        }
        let block = browse.block;
        self.view.reveal(state, block);
        None
    }

    fn mouse(
        &mut self,
        event: MouseEvent,
        state: &State,
        editor: &mut EditorBox<'_>,
        now: Instant,
    ) -> io::Result<Option<Action>> {
        // They count from 1.
        let cell = |x: u16, y: u16| {
            (
                usize::from(x).saturating_sub(1),
                usize::from(y).saturating_sub(1),
            )
        };
        let asks = self.asked(state).is_some();
        let input_row = self.input_row;
        let on_list = !asks && self.picker.is_some();
        let on_panel = |y: usize| (asks || on_list) && y >= input_row;
        match event {
            MouseEvent::Press(button @ (MouseButton::WheelUp | MouseButton::WheelDown), x, y) => {
                let up = button == MouseButton::WheelUp;
                let rows = if up { -WHEEL } else { WHEEL };
                if on_panel(cell(x, y).1) {
                    match &mut self.picker {
                        Some(picker) if on_list => picker.move_by(if up { -1 } else { 1 }),
                        _ => self.panel.scroll(rows),
                    }
                } else {
                    self.view.scroll(self.seen(state), rows);
                }
            }
            MouseEvent::Press(MouseButton::Left, x, y) => {
                let (x, y) = cell(x, y);
                if y + 1 >= self.size.1 {
                    let place = self.places.iter().find(|(columns, _)| columns.contains(&x));
                    // Nothing may cover a question or take its place.
                    let place = place.filter(|(_, field)| !asks || *field == Field::Context);
                    let field = place.map(|(_, field)| *field);
                    return Ok(field.and_then(|field| self.use_field(field, state)));
                }
                if let Some(picker) = self.picker.as_ref().filter(|_| on_list && on_panel(y)) {
                    // The second click of two was for what was here before.
                    let time = |since| now.saturating_duration_since(since);
                    if self
                        .picker_since
                        .is_none_or(|since| time(since) < DOUBLE_CLICK)
                    {
                        return Ok(None);
                    }
                    let item = picker.item_at(y - self.input_row);
                    if item.is_some() {
                        self.picker = None;
                    }
                    return Ok(item.map(Action::Picked));
                }
                if on_panel(y) {
                    let option = self.panel.option_at(y - self.input_row);
                    return Ok(option.and_then(|option| self.choose(option, state, now)));
                }
                if y >= self.input_row {
                    editor.click(self.reserved, y - self.input_row, x)?;
                    return Ok(None);
                }
                if y < self.top {
                    return Ok(self.go_back(state));
                }
                if y >= self.top + self.view_rows {
                    return Ok(None);
                }
                self.press_text(state, (x, y - self.top), now);
            }
            MouseEvent::Hold(x, y) => {
                let (x, y) = cell(x, y);
                let at = (x, y.saturating_sub(self.top));
                let bottom = self.view_rows;
                let state = self.seen(state);
                if let Some(press) = &mut self.press
                    && (press.moved || press.from != at)
                {
                    if !press.moved && press.unit == Unit::Character {
                        let (x, y) = press.from;
                        self.view.select(state, x, y, Unit::Character);
                    }
                    press.moved = true;
                    press.at = at;
                    press.scroll = match at.1 {
                        0 => -1,
                        y if y >= bottom => 1,
                        _ => 0,
                    };
                    self.view
                        .select_to(state, at.0, at.1.min(bottom.saturating_sub(1)));
                }
            }
            MouseEvent::Release(..) => return Ok(self.release(state)),
            MouseEvent::Press(..) => {}
        }
        Ok(None)
    }

    fn press_text(&mut self, state: &State, at: (usize, usize), now: Instant) {
        let state = self.seen(state);
        let count = match self.clicks {
            Some((when, place, count))
                if place == at && now.saturating_duration_since(when) < DOUBLE_CLICK =>
            {
                count % 3 + 1
            }
            _ => 1,
        };
        self.clicks = Some((now, at, count));
        // Clicks on a header fold it, however fast.
        let is_text = self.view.hit(state, at.0, at.1) == Hit::Text;
        let unit = match count {
            2 if is_text => Unit::Word,
            3 if is_text => Unit::Line,
            _ => Unit::Character,
        };
        self.view.set_hold(state, true);
        if unit != Unit::Character {
            self.view.select(state, at.0, at.1, unit);
        }
        self.press = Some(Press {
            from: at,
            at,
            moved: false,
            unit,
            scroll: 0,
        });
    }

    fn release(&mut self, state: &State) -> Option<Action> {
        let state = self.seen(state);
        let press = self.press.take()?;
        self.view.set_hold(state, false);
        if press.moved || press.unit != Unit::Character {
            return self.view.selected_text(state).map(Action::Copy);
        }
        self.view.clear_selection();
        match self.view.hit(state, press.from.0, press.from.1) {
            Hit::Header(block) => self.view.toggle(state, block),
            Hit::ToEnd => self.view.show_end(),
            Hit::Text => {}
        }
        None
    }
}

/// One event of an [`Input`].
pub struct One(Item);

/// A complete frame: nothing is seen before it is all there.
fn frame(rows: String, cursor: Option<(usize, usize)>) -> String {
    let cursor = match cursor {
        Some((row, column)) => format!("\x1b[{};{}H\x1b[?25h", row + 1, column + 1),
        None => String::new(),
    };
    format!("\x1b[?2026h\x1b[?25l\x1b[?7l{rows}{cursor}\x1b[?2026l")
}

/// Pasted bytes as text for the prompt. Terminals send a carriage return for a new
/// line.
pub fn pasted(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    sanitize::SafeText::new(&text).as_str().to_string()
}

/// Texts of the user below each other.
fn joined(parts: [String; 2]) -> String {
    let parts = parts.into_iter().filter(|text| !text.is_empty());
    parts.collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        AgentEvent, PermissionAsk, PermissionKind, PermissionOption, SessionId, ToolContent,
        ToolId, ToolKind, ToolPatch, ToolStatus,
    };

    /// A prompt that waits and an answer never become one text, unless the question goes
    /// away: then both are left.
    #[test]
    fn a_prompt_and_an_answer() {
        let mut ui = Ui::new(Look {
            color: false,
            unicode: true,
        });
        let mut state = State::new("/".into());
        let question = PermissionId(1);
        let has = |ui: &mut Ui, state: &State, text: &str| ui.exchange(state, || text.into());
        let ask = || Ask {
            request: question,
            ask: PermissionAsk {
                question: Some("Which?".into()),
                from: None,
                tool: ToolId("t".into()),
                details: ToolPatch::default(),
                options: Vec::new(),
            },
        };
        state.asks.push_back(ask());
        assert_eq!(has(&mut ui, &state, "prompt"), None);
        ui.writing = Some(question);
        assert_eq!(has(&mut ui, &state, "prompt").as_deref(), Some(""));
        assert_eq!(has(&mut ui, &state, "ans"), None);
        // Back to the choices, and again.
        ui.writing = None;
        assert_eq!(has(&mut ui, &state, "ans").as_deref(), Some("prompt"));
        ui.writing = Some(question);
        assert_eq!(has(&mut ui, &state, "prompt").as_deref(), Some("ans"));
        state.asks.clear();
        let both = Some("prompt\nans");
        assert_eq!(has(&mut ui, &state, "ans").as_deref(), both);
        assert_eq!(has(&mut ui, &state, "prompt\nans"), None);
    }

    const LOOK: Look = Look {
        color: false,
        unicode: true,
    };

    /// The editor asks the terminal for its size. Without one, run this test again in tmux and
    /// leave the work to that. Also false if there should be no tmux.
    fn is_in_terminal(name: &str) -> bool {
        const INSIDE: &str = "YACH_TEST_IN_TERMINAL";
        if std::env::var_os(INSIDE).is_some() {
            return true;
        }
        if std::env::var_os("YACH_NO_TMUX").is_some() {
            return false;
        }
        let server = format!("yach-unit-{}-{name}", std::process::id());
        let report = std::env::temp_dir().join(&server);
        let program = std::env::current_exe().unwrap();
        let command = format!(
            "{INSIDE}=1 '{}' --exact ui::tests::{name} --nocapture >'{r}.new' 2>&1; \
             echo \"ended with $?\" >>'{r}.new'; mv '{r}.new' '{r}'",
            program.display(),
            r = report.display(),
        );
        let started = std::process::Command::new("tmux")
            .args(["-L", &server, "-f", "/dev/null", "new-session", "-d"])
            .args(["-x", "80", "-y", "30", "sh", "-c", &command])
            .status();
        assert!(started.is_ok_and(|status| status.success()), "no tmux");
        let end = Instant::now() + Duration::from_secs(60);
        while !report.exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        // It would go on if the test hangs.
        let _ = std::process::Command::new("tmux")
            .args(["-L", &server, "kill-server"])
            .stderr(std::process::Stdio::null())
            .status();
        let text = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        let is_good = text.contains("1 passed") && text.contains("ended with 0");
        assert!(is_good, "in tmux: {text}");
        false
    }

    /// A session, its editor and the interface, without drawing it.
    struct Test<'a> {
        ui: Ui,
        state: State,
        editor: EditorBox<'a>,
        start: Instant,
    }

    impl<'a> Test<'a> {
        fn new(parts: &'a mut editor::Parts) -> Self {
            let mut test = Self {
                ui: Ui::new(LOOK),
                state: State::new("/".into()),
                editor: EditorBox::new(parts, "> ").unwrap(),
                start: Instant::now(),
            };
            test.frame((60, 20), 0);
            test
        }

        fn frame(&mut self, size: (usize, usize), at: u64) -> String {
            let now = self.start + Duration::from_millis(at);
            let drawn = self.ui.frame(size, &self.state, &mut self.editor, now);
            drawn.unwrap()
        }

        fn key(&mut self, bytes: &[u8], more: bool, at: u64) -> Option<Action> {
            let mut rest = bytes[1..].iter().map(|b| Ok(*b));
            let event = sl_console::event::parse_event(bytes[0], &mut rest).unwrap();
            let raw = bytes.to_vec();
            let now = self.start + Duration::from_millis(at);
            let item = One(Item { event, raw });
            let done = self
                .ui
                .event(item, more, &self.state, &mut self.editor, now);
            done.unwrap()
        }

        fn ask(&mut self) {
            let option = |id: &str, kind| PermissionOption {
                id: id.into(),
                name: id.into(),
                kind,
            };
            self.state.asks.push_back(Ask {
                request: PermissionId::new_one(),
                ask: PermissionAsk {
                    question: None,
                    from: None,
                    tool: ToolId("t".into()),
                    details: ToolPatch::default(),
                    options: vec![
                        option("yes", PermissionKind::AllowOnce),
                        option("no", PermissionKind::RejectOnce),
                    ],
                },
            });
        }
    }

    /// What is typed or pasted elsewhere, or not seen, is no answer.
    #[test]
    fn what_is_no_answer() {
        if !is_in_terminal("what_is_no_answer") {
            return;
        }
        let mut parts = editor::Parts::new(false);
        let mut t = Test::new(&mut parts);
        let item = picker::Item {
            name: "gpt 5.1".into(),
            detail: String::new(),
        };
        t.ui.pick(Picker::new("Model", vec![item], 0));
        t.key(b"g", false, 400);
        t.ask();
        t.frame((60, 20), 405);
        assert_eq!(t.key(b"1", false, 750), None);
        // The start of a text that comes at once.
        assert_eq!(t.key(b"1", true, 5000), None);
        // The window is too small to show the question, and it is as new after that.
        t.frame((15, 4), 10_000);
        assert_eq!(t.key(b"1", false, 12_000), None);
        t.frame((60, 20), 20_000);
        assert_eq!(t.key(b"1", false, 20_100), None);
        let answer = Action::Answer(PermissionAnswer::Option("yes".into()));
        assert_eq!(t.key(b"1", false, 22_000), Some(answer));
        assert_ne!(PermissionId::new_one(), PermissionId::new_one());
    }

    #[test]
    fn lines_that_are_put_together() {
        if !is_in_terminal("lines_that_are_put_together") {
            return;
        }
        let mut parts = editor::Parts::new(false);
        let mut t = Test::new(&mut parts);
        for key in [b"a", b"\r", b"b"] {
            t.key(key, true, 1);
        }
        assert_eq!(t.editor.text(), "a\nb");
        t.editor.append("c\nd").unwrap();
        assert_eq!(t.editor.text(), "a\nb\nc\nd");
    }

    /// In the normal mode of vi the cursor cannot stay after the end of a line.
    #[test]
    fn clicks_and_texts_in_normal_mode() {
        if !is_in_terminal("clicks_and_texts_in_normal_mode") {
            return;
        }
        let mut parts = editor::Parts::new(true);
        let mut t = Test::new(&mut parts);
        t.editor.paste("abcd\nefgh\nij").unwrap();
        let escape = One(Item {
            event: Event::Key(Key::new(KeyCode::Esc)),
            raw: b"\x1b".to_vec(),
        });
        let now = t.start;
        t.ui.event(escape, false, &t.state, &mut t.editor, now)
            .unwrap();
        for (at, place) in [((0, 50), 0), ((1, 5), 1), ((2, 50), 2), ((0, 4), 0)] {
            t.editor.click(4, at.0, at.1).unwrap();
            assert_eq!(t.editor.draw(4).unwrap().cursor_row, place);
        }
        t.editor.append("queued").unwrap();
        assert_eq!(t.editor.text(), "abcd\nefgh\nij\nqueued");
    }

    /// Requirement S2, and what was typed or pasted for a prompt is not lost.
    #[test]
    fn a_question_during_a_paste() {
        if !is_in_terminal("a_question_during_a_paste") {
            return;
        }
        let mut parts = editor::Parts::new(false);
        let mut t = Test::new(&mut parts);
        t.key(b"\x1b[200~", false, 1);
        t.key(b"1", false, 1);
        t.ask();
        t.frame((60, 20), 2);
        assert_eq!(t.key(b"\x1b[201~", false, 5000), None);
        assert_eq!(t.editor.text(), "1");
        // This one began at the question.
        for key in [&b"\x1b[200~"[..], b"2", b"\x1b[201~"] {
            assert_eq!(t.key(key, false, 6000), None);
        }
        assert_eq!(t.editor.text(), "1");
        assert!(t.frame((60, 20), 6001).contains("was not used"));
    }

    /// The mark at the end of a paste comes in pieces over a slow line.
    #[test]
    fn a_paste_in_pieces() {
        if !is_in_terminal("a_paste_in_pieces") {
            return;
        }
        let mut parts = editor::Parts::new(false);
        let mut t = Test::new(&mut parts);
        t.key(b"\x1b[200~", false, 1);
        t.key(b"a", false, 1);
        let escape = One(Item {
            event: Event::Key(Key::new(KeyCode::Esc)),
            raw: b"\x1b".to_vec(),
        });
        let now = t.start;
        t.ui.event(escape, true, &t.state, &mut t.editor, now)
            .unwrap();
        for key in [b"[", b"2", b"0", b"1", b"~", b"b"] {
            t.key(key, false, 2);
        }
        assert_eq!(t.editor.text(), "ab");
    }

    /// A click finds its place with few drawings, also in a long text.
    #[test]
    fn clicks_in_a_long_text() {
        if !is_in_terminal("clicks_in_a_long_text") {
            return;
        }
        // Shorter than the box: a second drawing says where the cursor is.
        let line = |n: usize| format!("{n:02} 漢\tx{n:0100}\n");
        let text: String = (0..12).map(line).collect();
        for vi in [false, true] {
            let mut parts = editor::Parts::new(vi);
            let mut editor = EditorBox::with(&mut parts, "> ", &text).unwrap();
            let drawn = editor.draw(4).unwrap();
            for row in (0..drawn.rows).rev() {
                for column in [0, 2, 5, 6, 9, 30, 79, 200] {
                    editor.click(4, row, column).unwrap();
                    let there = editor.draw(4).unwrap();
                    assert_eq!(there.cursor_row, row, "{column}");
                    assert!(there.cursor_column <= column.max(3), "{column}");
                }
            }
        }
        // Longer: the rows move, so a letter says where it was.
        for lines in [60, 5_000] {
            let text: String = (0..lines).map(|n| format!("row {n:05} of it\n")).collect();
            let mut parts = editor::Parts::new(false);
            let mut editor = EditorBox::with(&mut parts, "> ", &text).unwrap();
            let start = Instant::now();
            // The rows 0 to 24 are shown, with the last line in the last one.
            let mut last = lines - 1;
            for (row, column) in [(24, 9), (20, 6), (24, 200), (0, 2)] {
                let shown = editor.draw(4).unwrap();
                assert_eq!((shown.rows, shown.cursor_row), (25, 24));
                editor.click(4, row, column).unwrap();
                last = last - 24 + row;
                let begin = (column - 2).min(15);
                let expected = format!("row {last:05} of it");
                editor.paste("#").unwrap();
                let (before, after) = expected.split_at(begin);
                let all = editor.text();
                assert_eq!(all.lines().nth(last), Some(&*format!("{before}#{after}")));
                let key = Key::new(KeyCode::Backspace);
                let from = editor::Completions {
                    own: &[],
                    agent: &[],
                    cwd: std::path::Path::new("/"),
                };
                editor.key(key, from).unwrap();
            }
            // One drawing for each line would take minutes, also on a fast machine.
            assert!(start.elapsed() < Duration::from_secs(20), "{lines}");
        }
    }

    /// An answer that was begun is not lost when its question goes away while the choices are
    /// shown.
    #[test]
    fn an_answer_that_was_begun() {
        let start = |ui: &mut Ui| {
            let mut state = State::new("/".into());
            let question = PermissionId(1);
            state.asks.push_back(Ask {
                request: question,
                ask: PermissionAsk {
                    question: Some("Which?".into()),
                    from: None,
                    tool: ToolId("t".into()),
                    details: ToolPatch::default(),
                    options: Vec::new(),
                },
            });
            ui.writing = Some(question);
            let now = ui.exchange(&state, || "prompt".into());
            assert_eq!(now.as_deref(), Some(""));
            // Esc.
            ui.writing = None;
            let now = ui.exchange(&state, || "long answer".into());
            assert_eq!(now.as_deref(), Some("prompt"));
            state.asks.clear();
            state
        };
        let mut ui = Ui::new(LOOK);
        let state = start(&mut ui);
        let now = ui.exchange(&state, || "prompt".into());
        assert_eq!(now.as_deref(), Some("prompt\nlong answer"));
        assert_eq!(ui.exchange(&state, || "x".into()), None);
        // Unless the user has taken one of the choices.
        let mut ui = Ui::new(LOOK);
        let state = start(&mut ui);
        ui.begun = None;
        assert_eq!(ui.exchange(&state, || "prompt".into()), None);
    }

    /// A helper without a conversation of its own is only what it said, also if it has failed.
    #[test]
    fn a_failed_helper_is_shown() {
        for status in [ToolStatus::Completed, ToolStatus::Failed] {
            let mut ui = Ui::new(LOOK);
            let mut state = State::new("/".into());
            let now = Instant::now();
            let patch = ToolPatch {
                title: Some("look".into()),
                kind: Some(ToolKind::Agent),
                status: Some(status),
                content: Some(vec![ToolContent::Text("why it ended".into())]),
                ..ToolPatch::default()
            };
            let helper = AgentEvent::Tool {
                session: SessionId("s".into()),
                id: ToolId("h".into()),
                patch,
            };
            state.apply(helper, now);
            assert!(state.watch(0));
            ui.watch(&state, Some(0));
            ui.view.resize(60, 10);
            let rows = ui.view.draw(ui.seen(&state), now, None).join("\n");
            assert!(rows.contains("why it ended"), "{status:?}: {rows}");
        }
    }
}
