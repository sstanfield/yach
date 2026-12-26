//! The state of a session: what happened so far, and what the agent does now.
//! Time comes from the caller.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{
    AgentCommand, AgentEvent, AgentInfo, CloseReason, Command, Cost, Diff, Fate, Features,
    Location, MessageId, PermissionAsk, PermissionId, PlanEntry, Request, Role, SessionId,
    SessionOption, SteerId, StopReason, Tokens, ToolContent, ToolId, ToolKind, ToolPatch,
    ToolStatus, TurnState, Usage,
};

/// The most text a block keeps.
pub const MAX_TEXT: usize = 1024 * 1024;

/// How long an agent may take to stop its work before the user hears about it.
pub const CANCEL_LIMIT: Duration = Duration::from_secs(10);

/// One piece of the transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub kind: Kind,
    /// Text that grows at its end: the message, or the live output of a tool.
    text: String,
    /// Changes when anything but the end of the text did.
    revision: u32,
    /// How much of the text was dropped.
    dropped: usize,
    message: Option<MessageId>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Prompt,
    Answer,
    Thought,
    Tool(Tool),
    Plan(Vec<PlanEntry>),
    Notice(Level),
    /// The end of a turn.
    Ended(Ended),
}

/// A prompt that the agent has not taken in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub text: String,
    pub offer: Offer,
    /// The user wants it back, but the agent may have it. What it says decides.
    is_withdrawn: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// Only yach knows of it.
    None,
    /// The agent has it and will take it in at its next step. There is no way to get
    /// it back.
    Made(SteerId),
    /// The agent has it and keeps it, also when the turn is cancelled: then it is read
    /// with the next prompt.
    Kept(SteerId),
    /// The agent did not want it now. It waits for the end of the turn.
    Refused,
}

impl Queued {
    /// It cannot be taken back.
    fn is_with_agent(&self) -> bool {
        matches!(self.offer, Offer::Made(_) | Offer::Kept(_))
    }
}

impl From<String> for Queued {
    fn from(text: String) -> Self {
        Self {
            text,
            offer: Offer::None,
            is_withdrawn: false,
        }
    }
}

/// What a turn took.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    pub time: Duration,
    /// How many tools ran.
    pub tools: usize,
    pub tokens: Option<Tokens>,
    /// What the session costs more than before.
    pub cost: Option<Cost>,
    /// The context before the turn.
    pub before: Option<u64>,
    /// The context now.
    pub used: Option<u64>,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Good to know, but nothing to look at.
    Quiet,
    Info,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub title: String,
    pub state: ToolState,
    pub input: Vec<(String, String)>,
    pub content: Vec<ToolContent>,
    /// The changes that its arguments ask for.
    pub edits: Vec<Diff>,
    pub kind: Option<ToolKind>,
    pub locations: Vec<Location>,
    /// `None` when it ran before the session was loaded.
    pub started: Option<Instant>,
    pub ended: Option<Instant>,
    /// The last time that something came of it, while it works.
    pub heard: Option<Instant>,
}

impl Tool {
    /// How long nothing has come of it, if that is long.
    pub fn quiet(&self, now: Instant) -> Option<Duration> {
        let quiet = now.saturating_duration_since(self.heard?);
        (self.state == ToolState::Running && quiet >= QUIET).then_some(quiet)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Pending,
    Running,
    Completed,
    Failed,
    /// The turn ended before it did.
    Interrupted,
}

impl Block {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            text: String::new(),
            revision: 0,
            dropped: 0,
            message: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn revision(&self) -> u32 {
        self.revision
    }

    fn append(&mut self, text: &str) {
        self.text.push_str(text);
        // Not each time: it moves half of the text.
        if self.text.len() > MAX_TEXT + MAX_TEXT / 4 {
            self.dropped += drop_middle(&mut self.text, self.dropped);
            self.revision += 1;
        }
    }
}

/// Shorten a text to [`MAX_TEXT`] and say so in the middle. Returns how many bytes
/// went, before is how many went earlier.
fn drop_middle(text: &mut String, before: usize) -> usize {
    if text.len() <= MAX_TEXT {
        return 0;
    }
    let head = text.floor_char_boundary(MAX_TEXT / 2);
    let tail = text.ceil_char_boundary(text.len() - MAX_TEXT / 2);
    let gone = tail - head;
    let note = format!("\n[{} KiB left out]\n", (before + gone) / 1024);
    text.replace_range(head..tail, &note);
    gone
}

/// So long nothing may come of a tool before the user is told.
const QUIET: Duration = Duration::from_secs(60);

/// So many conversations of helpers are kept. Of others there is the answer.
const MOST_APART: usize = 50;

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Starting,
    Ready,
    Closed(CloseReason),
}

/// What the agent is doing, for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Starting,
    /// The agent runs, but starting or loading a session did not work.
    NoSession,
    Idle,
    Working,
    NeedsApproval,
    Cancelling,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub started: Instant,
    /// Since when the agent is asked to stop.
    pub cancelling: Option<Instant>,
    /// The user was told that it does not stop.
    told: bool,
    tools: usize,
    /// It was cancelled to send what waits.
    sends_next: bool,
    /// Its first block.
    first: usize,
    /// Prompts that the agent had kept and reads with this one.
    kept: usize,
    tokens: Option<Tokens>,
    /// The usage when it started.
    before: Usage,
}

/// A session to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    New,
    /// Also the title, if it is known: agents may not send it again.
    Load(SessionId, PathBuf, Option<String>),
    /// The one we had, in a new agent.
    Resume,
}

/// A session that the agent is starting or loading. What it sends about it is
/// collected here, so that nothing is lost if that fails.
#[derive(Debug)]
struct Opening {
    id: Option<SessionId>,
    /// The transcript we have goes on.
    keep: bool,
    state: Box<State>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub request: PermissionId,
    pub ask: PermissionAsk,
}

#[derive(Debug)]
pub struct State {
    pub phase: Phase,
    pub agent: AgentInfo,
    pub features: Features,
    pub cwd: PathBuf,
    pub session: Option<SessionId>,
    /// The session before the agent failed to load it again.
    lost: Option<SessionId>,
    /// To do when the agent is ready.
    wanted: Option<Open>,
    /// Prompts for a session that was left before the agent took them. For the editor.
    pub left_prompts: Vec<String>,
    /// What was tried last while there was no session. It is what the user wants, also after
    /// it has failed.
    tried: Option<Open>,
    opening: Option<Opening>,
    /// Another transcript took the place of the old one when this changes.
    pub epoch: u32,
    /// Prompts sent since yach runs.
    pub turns: usize,
    /// Files the agent said it changed since yach runs.
    pub changed: BTreeSet<String>,
    /// What arrives is history.
    replay: bool,
    pub title: Option<String>,
    pub blocks: Vec<Block>,
    pub turn: Option<Turn>,
    /// Prompts that wait for the turn to end.
    pub queue: VecDeque<Queued>,
    /// Permission requests that wait for the user, the oldest first.
    pub asks: VecDeque<Ask>,
    pub options: Vec<SessionOption>,
    pub commands: Vec<AgentCommand>,
    pub usage: Usage,
    /// Lines that arrived so far, to say how many are new.
    pub lines: u64,
    tools: HashMap<ToolId, usize>,
    /// What can be watched apart from the rest, by the block of its tool: the conversation
    /// of a helper, or only the tool.
    apart: BTreeMap<usize, Self>,
    /// A conversation beside this one. It is on the screen as long as it is there.
    pub side: Option<Box<Self>>,
    /// Those that were closed. They can still have something to say.
    left: HashSet<SessionId>,
    /// The plan of this turn.
    plan: Option<usize>,
    /// The end of the last turn, and the usage before that turn.
    ended: Option<(usize, Usage)>,
    next_steer: u64,
}

impl State {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            phase: Phase::Starting,
            agent: AgentInfo::default(),
            features: Features::default(),
            cwd,
            session: None,
            lost: None,
            wanted: Some(Open::New),
            left_prompts: Vec::new(),
            tried: None,
            opening: None,
            epoch: 0,
            turns: 0,
            changed: BTreeSet::new(),
            replay: false,
            title: None,
            blocks: Vec::new(),
            turn: None,
            queue: VecDeque::new(),
            asks: VecDeque::new(),
            options: Vec::new(),
            commands: Vec::new(),
            usage: Usage::default(),
            lines: 0,
            tools: HashMap::new(),
            apart: BTreeMap::new(),
            side: None,
            left: HashSet::new(),
            plan: None,
            ended: None,
            next_steer: 0,
        }
    }

    pub fn activity(&self) -> Activity {
        match (&self.phase, &self.turn) {
            (Phase::Closed(_), _) => Activity::Disconnected,
            _ if !self.asks.is_empty() => Activity::NeedsApproval,
            (_, Some(turn)) if turn.cancelling.is_some() => Activity::Cancelling,
            (_, Some(_)) => Activity::Working,
            (Phase::Starting, _) => Activity::Starting,
            _ if self.opening.is_some() || self.wanted.is_some() => Activity::Starting,
            _ if self.session.is_none() => Activity::NoSession,
            _ => Activity::Idle,
        }
    }

    /// Tools that are waiting or running.
    pub fn active_tools(&self) -> impl Iterator<Item = (usize, &Tool)> {
        // Only this turn can have them. A prompt can also be in the middle of it.
        let is_prompt = |b: &Block| b.kind == Kind::Prompt;
        let first = match &self.turn {
            Some(turn) => turn.first,
            None => self.blocks.iter().rposition(is_prompt).unwrap_or(0),
        };
        let turn = self.blocks.get(first..).unwrap_or_default();
        turn.iter()
            .enumerate()
            .filter_map(move |(at, block)| match &block.kind {
                Kind::Tool(tool) => {
                    let is_active = matches!(tool.state, ToolState::Pending | ToolState::Running);
                    is_active.then_some((first + at, tool))
                }
                _ => None,
            })
    }

    /// Where a prompt goes: the conversation on the side, if there is one.
    pub fn addressed(&self) -> &Self {
        self.side.as_deref().unwrap_or(self)
    }

    /// Open a conversation on the side. `None` without a session.
    pub fn open_side(&mut self) -> Option<Command> {
        let session = self.session.clone()?;
        // One after another, so their number is new.
        let id = SessionId(format!("{}/side-{}", session.0, self.left.len() + 1));
        let mut side = Self::new(self.cwd.clone());
        side.phase = Phase::Ready;
        side.features = self.features;
        side.wanted = None;
        side.session = Some(id.clone());
        self.side = Some(Box::new(side));
        Some(Command::OpenSide { session, side: id })
    }

    /// Forget it, with what waits for it.
    pub fn close_side(&mut self) -> Option<Command> {
        let side = self.side.take()?.session?;
        self.left.insert(side.clone());
        Some(Command::Close { session: side })
    }

    /// Agents that work for this one now, and their blocks.
    pub fn helpers(&self) -> impl Iterator<Item = (usize, &Tool)> {
        let is_one =
            |tool: &Tool| tool.kind == Some(ToolKind::Agent) && tool.state == ToolState::Running;
        self.active_tools().filter(move |(_, tool)| is_one(tool))
    }

    /// End the agent of this block, if it works.
    pub fn stop_helper(&self, block: usize) -> Option<Command> {
        let mut active = self.active_helpers();
        active.find(|(at, _)| *at == block)?;
        let (tool, _) = self.tools.iter().find(|(_, at)| **at == block)?;
        Some(Command::StopHelper {
            session: self.session.clone()?,
            tool: tool.clone(),
        })
    }

    /// Those that work or wait.
    pub fn active_helpers(&self) -> impl Iterator<Item = (usize, &Tool)> {
        let is_one = |tool: &Tool| tool.kind == Some(ToolKind::Agent);
        self.active_tools().filter(move |(_, tool)| is_one(tool))
    }

    /// All agents that have worked for this one, also those that have ended.
    pub fn all_helpers(&self) -> impl DoubleEndedIterator<Item = (usize, &Tool)> {
        let all = self.blocks.iter().enumerate();
        all.filter_map(|(at, block)| match &block.kind {
            Kind::Tool(tool) if tool.kind == Some(ToolKind::Agent) => Some((at, tool)),
            _ => None,
        })
    }

    /// What there is to watch of a tool, after `watch`.
    pub fn apart(&self, block: usize) -> Option<&Self> {
        self.apart.get(&block)
    }

    /// Get ready to show this tool alone. False if it is none.
    pub fn watch(&mut self, block: usize) -> bool {
        if self.apart.contains_key(&block) {
            return true;
        }
        let Some(content) = self.blocks.get(block) else {
            return false;
        };
        if !matches!(content.kind, Kind::Tool(_)) {
            return false;
        }
        // A command, or a helper of which only the answer was kept.
        let mut alone = Self::new(self.cwd.clone());
        alone.blocks.push(content.clone());
        let id = self.tools.iter().find(|(_, at)| **at == block);
        alone.tools.extend(id.map(|(id, _)| (id.clone(), 0)));
        self.set_apart(block, alone);
        true
    }

    fn set_apart(&mut self, block: usize, mut state: Self) {
        // Another text in the place of one that may be on the screen.
        state.epoch = self.apart.get(&block).map_or(0, |old| old.epoch + 1);
        if self.apart.len() >= MOST_APART {
            // The oldest one that has ended.
            let active: Vec<usize> = self.active_tools().map(|(at, _)| at).collect();
            let old = self.apart.keys().find(|at| !active.contains(at)).copied();
            old.map(|at| self.apart.remove(&at));
        }
        self.apart.insert(block, state);
    }

    /// The block of the plan that the agent follows now.
    pub fn plan_block(&self) -> Option<usize> {
        self.plan
    }

    /// Finished and all steps of the plan.
    pub fn plan(&self) -> Option<(usize, usize)> {
        let Kind::Plan(entries) = &self.blocks.get(self.plan?)?.kind else {
            return None;
        };
        let done = |e: &&PlanEntry| e.state == super::PlanState::Completed;
        (!entries.is_empty()).then(|| (entries.iter().filter(done).count(), entries.len()))
    }

    /// The current choice of the first option of a category.
    pub fn option(&self, category: &str) -> Option<&str> {
        let is_it = |o: &&SessionOption| o.category.as_deref() == Some(category);
        let option = self.options.iter().find(is_it)?;
        let choice = option.choices.iter().find(|c| c.value == option.current);
        Some(choice.map_or(&option.current, |c| &c.name))
    }

    fn push(&mut self, kind: Kind, text: &str) -> usize {
        let mut block = Block::new(kind);
        block.append(text);
        self.lines += 1 + newlines(text);
        self.blocks.push(block);
        self.blocks.len() - 1
    }

    pub fn notice(&mut self, level: Level, text: &str) {
        self.push(Kind::Notice(level), text);
    }

    /// Start or load a session when the agent is ready.
    pub fn want(&mut self, open: Open) {
        self.wanted = Some(open);
    }

    /// The command for the session that is wanted, if the agent is ready for it.
    pub fn next_session(&mut self) -> Option<Command> {
        if self.phase != Phase::Ready || self.turn.is_some() || self.opening.is_some() {
            return None;
        }
        let mut title = None;
        let mut open = self.wanted.take()?;
        if open == Open::Resume && self.session_id().is_none() {
            open = self.tried.take().unwrap_or(open);
        }
        if open != Open::Resume {
            self.tried = Some(open.clone());
        }
        let (id, cwd, keep) = match open {
            Open::New => (None, self.cwd.clone(), false),
            Open::Load(id, cwd, known) => {
                title = known;
                (Some(id), cwd, false)
            }
            Open::Resume => {
                // Nothing was said in it yet: then agents may not have kept it.
                let is_empty = |b: &Block| matches!(b.kind, Kind::Notice(_));
                let is_used = !self.blocks.iter().all(is_empty);
                let id = self.session_id().filter(|_| is_used).cloned();
                if id.is_some() && !self.features.load_session {
                    self.notice(
                        Level::Info,
                        "this agent cannot load sessions, it does not know what was said before",
                    );
                }
                let id = id.filter(|_| self.features.load_session);
                (id, self.cwd.clone(), true)
            }
        };
        let mut state = Box::new(Self::new(cwd.clone()));
        state.replay = true;
        state.title = title;
        self.opening = Some(Opening {
            id: id.clone(),
            keep,
            state,
        });
        Some(match id {
            Some(id) => Command::LoadSession { id, cwd },
            None => Command::NewSession { cwd },
        })
    }

    /// The agent did not take the command for a session.
    pub fn not_opened(&mut self, why: &str) {
        let failed = AgentEvent::Failed {
            request: Request::LoadSession,
            message: why.into(),
        };
        // It has no session, and no time matters here.
        self.record(failed, Instant::now());
    }

    /// Whether prompts cannot be sent before the user does something.
    pub fn is_without_session(&self) -> bool {
        self.activity() == Activity::NoSession
    }

    /// Another one is to be opened as soon as the agent can.
    pub fn wants_session(&self) -> bool {
        self.wanted.is_some()
    }

    /// The session that the user can come back to.
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session.as_ref().or(self.lost.as_ref())
    }

    /// Another agent runs from now on. It goes on with the same session.
    pub fn restarted(&mut self, now: Instant) {
        if self.turn.is_some() {
            let why = "the agent was restarted".into();
            self.turn_ended(&StopReason::Error(why), now);
        }
        self.forget_offers();
        self.asks.clear();
        self.opening = None;
        self.close_side();
        self.phase = Phase::Starting;
        if let Some(open) = self.wanted.take().filter(|open| *open != Open::Resume) {
            self.tried = Some(open);
        }
        self.wanted = Some(Open::Resume);
    }

    /// Whether the user should hear that the agent does not stop its work. Once for
    /// a turn.
    pub fn ignores_cancel(&mut self, now: Instant) -> bool {
        let Some(turn) = &mut self.turn else {
            return false;
        };
        let since = turn.cancelling.filter(|_| !turn.told);
        let is_late = since.is_some_and(|t| now.saturating_duration_since(t) >= CANCEL_LIMIT);
        turn.told |= is_late;
        is_late
    }

    /// The prompt that [`State::next_prompt`] gave could not be sent.
    pub fn not_sent(&mut self, text: String) {
        let kept = self.turn.take().map_or(0, |turn| turn.kept);
        self.turns = self.turns.saturating_sub(1 + kept);
        self.blocks.pop_if(|b| b.kind == Kind::Prompt);
        self.queue.push_front(text.into());
        // Nor those before it.
        for _ in 0..kept {
            if let Some(block) = self.blocks.pop_if(|b| b.kind == Kind::Prompt) {
                self.queue.push_front(block.text.into());
            }
        }
    }

    /// The session is there: what was collected takes the place of what we had.
    fn opened(&mut self, session: SessionId, now: Instant) {
        self.session = Some(session);
        self.lost = None;
        self.tried = None;
        let Some(Opening { keep, state, .. }) = self.opening.take() else {
            return;
        };
        let mut new = *state;
        new.interrupt_tools(now);
        self.cwd = new.cwd;
        self.options = new.options;
        self.commands = new.commands;
        self.plan = None;
        self.ended = None;
        self.tools.clear();
        if keep {
            // It has the history already.
            self.title = new.title.or(self.title.take());
            if new.usage != Usage::default() {
                self.usage = new.usage;
            }
            return;
        }
        // The agent kept those for the session that we left.
        let is_kept = |q: &Queued| matches!(q.offer, Offer::Kept(_));
        let (kept, rest) = self.queue.drain(..).partition(is_kept);
        self.queue = rest;
        let kept: VecDeque<Queued> = kept;
        self.left_prompts
            .extend(kept.into_iter().map(|queued| queued.text));
        self.title = new.title;
        self.usage = new.usage;
        // Without a transcript there are only messages about the start.
        if self
            .blocks
            .iter()
            .all(|b| matches!(b.kind, Kind::Notice(_)))
            && self.epoch == 0
        {
            self.lines += new.lines;
            self.blocks.append(&mut new.blocks);
        } else {
            self.lines = new.lines;
            self.blocks = new.blocks;
            self.apart = new.apart;
        }
        self.epoch += 1;
    }

    /// The next prompt to send, if the agent is free. It counts as sent.
    pub fn next_prompt(&mut self, now: Instant) -> Option<Command> {
        let is_free = self.turn.is_none() && self.opening.is_none() && self.wanted.is_none();
        if self.phase != Phase::Ready || !is_free {
            return None;
        }
        let session = self.session.clone()?;
        // One that the agent has does not start a turn.
        let at = self.queue.iter().position(|q| !q.is_with_agent())?;
        let text = self.queue.remove(at)?.text;
        let kept = self.kept_are_taken();
        self.push(Kind::Prompt, &text);
        self.plan = None;
        self.turns += 1;
        self.turn = Some(Turn {
            started: now,
            cancelling: None,
            told: false,
            tools: 0,
            sends_next: false,
            first: self.blocks.len(),
            kept,
            tokens: None,
            before: self.usage.clone(),
        });
        let command = self.own_run(&text).map(str::to_string);
        Some(match command {
            Some(command) => Command::Run { session, command },
            None => Command::Prompt { session, text },
        })
    }

    /// The command in a prompt that the user wants to run without the model.
    fn own_run<'a>(&self, text: &'a str) -> Option<&'a str> {
        text.strip_prefix('!').filter(|_| self.features.run)
    }

    /// The next prompt for the agent to take in while it works. It counts as offered.
    pub fn next_steer(&mut self) -> Option<Command> {
        let is_working = self.turn.as_ref().is_some_and(|t| t.cancelling.is_none());
        if !is_working || !self.features.steer {
            return None;
        }
        let session = self.session.clone()?;
        let mut rest = self.queue.iter_mut();
        let next = rest.find(|q| !q.is_with_agent())?;
        // A command of the agent is only one at the start of a turn. What was typed
        // after something that has to wait must not overtake it.
        let is_run = self.features.run && next.text.starts_with('!');
        if next.offer == Offer::Refused || next.text.starts_with('/') || is_run {
            return None;
        }
        let id = SteerId(self.next_steer);
        self.next_steer += 1;
        next.offer = Offer::Made(id);
        let text = next.text.clone();
        Some(Command::Steer { session, id, text })
    }

    /// What became of a prompt that the agent got while it works.
    fn steered(&mut self, id: SteerId, fate: Fate) {
        let is_it = |q: &Queued| q.offer == Offer::Made(id) || q.offer == Offer::Kept(id);
        let Some(at) = self.queue.iter().position(is_it) else {
            return;
        };
        let offer = match fate {
            Fate::Refused => Offer::Refused,
            Fate::Kept => Offer::Kept(id),
            Fate::Taken => {
                if let Some(queued) = self.queue.remove(at) {
                    self.taken(&queued.text);
                }
                return;
            }
        };
        if let Some(queued) = self.queue.get_mut(at) {
            queued.offer = offer;
        }
        self.withdraw();
    }

    /// What the user wanted back and the agent does not have.
    fn withdraw(&mut self) {
        let is_back = |q: &Queued| q.is_withdrawn && !q.is_with_agent();
        let (back, rest) = self.queue.drain(..).partition(is_back);
        self.queue = rest;
        let back: VecDeque<Queued> = back;
        self.left_prompts
            .extend(back.into_iter().map(|queued| queued.text));
    }

    /// The agent did not get this one.
    pub fn not_steered(&mut self, id: SteerId) {
        self.steered(id, Fate::Refused);
    }

    /// A prompt that did not start a turn is part of the transcript now.
    fn taken(&mut self, text: &str) {
        self.push(Kind::Prompt, text);
        self.turns += 1;
    }

    /// The agent has read all that it kept. How many there were.
    fn kept_are_taken(&mut self) -> usize {
        let is_kept = |q: &Queued| matches!(q.offer, Offer::Kept(_));
        let (kept, rest) = self.queue.drain(..).partition(is_kept);
        self.queue = rest;
        let kept: VecDeque<Queued> = kept;
        kept.iter().for_each(|queued| self.taken(&queued.text));
        kept.len()
    }

    /// Everything that waits, for the editor. What the agent keeps would be read twice. What it
    /// may have comes later, in `left_prompts`, if it did not take it.
    pub fn give_back(&mut self) -> Vec<String> {
        let (with_agent, rest) = self.queue.drain(..).partition(Queued::is_with_agent);
        self.queue = with_agent;
        for queued in &mut self.queue {
            queued.is_withdrawn = true;
        }
        if let Some(turn) = &mut self.turn {
            turn.sends_next = false;
        }
        let rest: VecDeque<Queued> = rest;
        rest.into_iter().map(|queued| queued.text).collect()
    }

    /// The agent that had them is gone.
    fn forget_offers(&mut self) {
        let offers = self.queue.iter_mut().map(|q| &mut q.offer);
        offers.for_each(|offer| *offer = Offer::None);
        self.withdraw();
    }

    /// Cancel the turn to send what waits.
    pub fn send_now(&mut self, now: Instant) -> Option<Command> {
        let command = self.cancel(now)?;
        if let Some(turn) = &mut self.turn {
            turn.sends_next = true;
        }
        Some(command)
    }

    /// Take the last prompt with this text out of the queue, if the agent does not
    /// have it. Returns its place.
    pub fn recall(&mut self, text: &str) -> Option<usize> {
        let is_it = |q: &Queued| q.text == text && !q.is_with_agent();
        let at = self.queue.iter().rposition(is_it)?;
        self.queue.remove(at);
        Some(at)
    }

    /// The command to cancel the turn, or else a question that is open without one.
    pub fn cancel(&mut self, now: Instant) -> Option<Command> {
        if self.turn.is_none() {
            return self.answer(super::PermissionAnswer::Cancelled);
        }
        let turn = self.turn.as_mut().filter(|t| t.cancelling.is_none())?;
        turn.cancelling = Some(now);
        self.asks.clear();
        self.session
            .clone()
            .map(|session| Command::Cancel { session })
    }

    /// The command to answer the oldest permission request.
    pub fn answer(&mut self, answer: super::PermissionAnswer) -> Option<Command> {
        let request = self.asks.pop_front()?.request;
        Some(Command::AnswerPermission { request, answer })
    }

    pub fn apply(&mut self, event: AgentEvent, now: Instant) {
        if let AgentEvent::SessionStarted { session } = event {
            self.opened(session, now);
            return;
        }
        if let Some(id) = event.session() {
            if let Some(side) = &mut self.side
                && side.session.as_ref() == Some(id)
            {
                side.record(event, now);
                return;
            }
            if self.left.contains(id) {
                return;
            }
            let is_ours = self.session.as_ref() == Some(id);
            if let Some(opening) = &mut self.opening
                && (opening.id.as_ref() == Some(id) || (opening.id.is_none() && !is_ours))
            {
                opening.state.record(event, now);
                return;
            }
            // Late words of a session that we left, or work for another one.
            if !is_ours && self.session.is_some() {
                return;
            }
        }
        self.record(event, now);
    }

    fn record(&mut self, event: AgentEvent, now: Instant) {
        match event {
            AgentEvent::Ready { agent, features } => {
                self.phase = Phase::Ready;
                self.agent = agent;
                self.features = features;
            }
            AgentEvent::SessionStarted { .. } => {}
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            } => self.turn_ended(&reason, now),
            AgentEvent::Turn { .. }
            | AgentEvent::Sessions(_)
            | AgentEvent::Deleted(_)
            | AgentEvent::Places { .. }
            | AgentEvent::Log(_) => {}
            AgentEvent::Text {
                role,
                message,
                text,
                ..
            } => self.text(role, message, &text),
            AgentEvent::Tool { id, patch, .. } => self.tool(id, patch, now),
            AgentEvent::Plan { entries, .. } => {
                self.lines += entries.len() as u64;
                match self.plan.and_then(|at| self.blocks.get_mut(at)) {
                    Some(block) => {
                        block.kind = Kind::Plan(entries);
                        block.revision += 1;
                    }
                    None => self.plan = Some(self.push(Kind::Plan(entries), "")),
                }
            }
            AgentEvent::Permission {
                request, mut ask, ..
            } => {
                // The same number for the same thing, whatever the agent puts first.
                ask.options.sort_by_key(|option| option.kind);
                // The same details go to the tool in the transcript.
                if ask.from.is_none() {
                    self.tool(ask.tool.clone(), ask.details.clone(), now);
                }
                // What the question does not say is as it was said before.
                if ask.from.is_none()
                    && let Some(at) = self.tools.get(&ask.tool)
                    && let Some(Kind::Tool(tool)) = self.blocks.get(*at).map(|b| &b.kind)
                {
                    complete(&mut ask.details, tool);
                }
                // It was sent before the agent knew of the cancel, which answers it too.
                if self.turn.as_ref().is_none_or(|t| t.cancelling.is_none()) {
                    self.asks.push_back(Ask { request, ask: *ask });
                }
            }
            AgentEvent::Options { options, .. } => self.options = options,
            AgentEvent::Commands { commands, .. } => self.commands = commands,
            AgentEvent::Usage { usage, .. } => {
                // The cost may come less often.
                let cost = usage.cost.or(self.usage.cost.take());
                self.usage = Usage { cost, ..usage };
                self.update_ended();
            }
            AgentEvent::Tokens { tokens, .. } => {
                if let Some(turn) = &mut self.turn {
                    turn.tokens = Some(tokens);
                }
            }
            AgentEvent::Steered { id, fate, .. } => self.steered(id, fate),
            AgentEvent::Helper { tool, event, .. } => {
                if let AgentEvent::Tool { id, patch, .. } = &*event
                    && let Some(ToolStatus::Completed | ToolStatus::Failed) = patch.status
                {
                    let is_it = |ask: &PermissionAsk| {
                        let from = ask.from.as_ref();
                        ask.tool == tool && from.is_some_and(|from| from.call == *id)
                    };
                    self.asks.retain(|ask| !is_it(&ask.ask));
                }
                if let Some(at) = self.tools.get(&tool).copied() {
                    // Somebody may have watched the tool before the helper started.
                    let is_tool = |state: &Self| state.tools.get(&tool) == Some(&0);
                    if self.apart.get(&at).is_none_or(is_tool) {
                        self.set_apart(at, Self::new(self.cwd.clone()));
                    }
                    if let Some(helper) = self.apart.get_mut(&at) {
                        helper.record(*event, now);
                    }
                    if let Some(Kind::Tool(tool)) = self.blocks.get_mut(at).map(|b| &mut b.kind) {
                        // Also thoughts, which the tool does not show.
                        tool.heard = Some(now);
                    }
                }
            }
            AgentEvent::Title { title, .. } => self.title = title,
            AgentEvent::Failed { request, message } => {
                let what = match request {
                    Request::NewSession => "cannot start a session",
                    Request::LoadSession => "cannot load the session",
                    Request::ListSessions => "cannot list the sessions",
                    Request::DeleteSession => "cannot delete the session",
                    Request::SetOption => "cannot change the setting",
                };
                if matches!(request, Request::NewSession | Request::LoadSession)
                    && let Some(opening) = self.opening.take()
                    && opening.keep
                {
                    // This agent does not know the session we had.
                    self.lost = self.session.take().or(self.lost.take());
                }
                let is_lost = request == Request::LoadSession && self.session.is_none();
                let help = if is_lost {
                    ". /new starts an empty one"
                } else {
                    ""
                };
                self.notice(Level::Error, &format!("{what}: {message}{help}"));
            }
            AgentEvent::Warning(text) => self.notice(Level::Info, &text),
            AgentEvent::Closed(reason) => {
                if let CloseReason::Failed { message, stderr } = &reason {
                    let mut text = message.clone();
                    for line in stderr {
                        text.push('\n');
                        text.push_str(line);
                    }
                    self.notice(Level::Error, &text);
                }
                self.asks.clear();
                self.opening = None;
                self.close_side();
                self.forget_offers();
                self.phase = Phase::Closed(reason);
            }
        }
    }

    fn turn_ended(&mut self, reason: &StopReason, now: Instant) {
        let turn = self.turn.take();
        if !matches!(reason, StopReason::Cancelled | StopReason::Error(_)) {
            self.kept_are_taken();
        }
        // What the agent did not get to, or did not want then.
        for queued in &mut self.queue {
            if !matches!(queued.offer, Offer::Kept(_)) {
                queued.offer = Offer::None;
            }
        }
        self.withdraw();
        // It reads what it kept only with another prompt. If there is none it is better
        // that it reads the last one twice than that nothing happens.
        let sends_next = turn.as_ref().is_some_and(|turn| turn.sends_next);
        if sends_next
            && self.queue.iter().all(Queued::is_with_agent)
            && let Some(last) = self.queue.back_mut()
        {
            last.offer = Offer::None;
        }
        self.asks.clear();
        self.interrupt_tools(now);
        match reason {
            StopReason::Done => {}
            StopReason::Cancelled => self.notice(Level::Info, "cancelled"),
            StopReason::MaxTokens => {
                self.notice(Level::Error, "cut off, the token limit was reached");
            }
            StopReason::MaxRequests => {
                self.notice(Level::Error, "stopped, the limit of requests was reached");
            }
            StopReason::Refused => self.notice(Level::Error, "the agent refused to go on"),
            StopReason::Other(why) => self.notice(Level::Info, &format!("stopped: {why}")),
            StopReason::Error(why) => self.notice(Level::Error, why),
        }
        let Some(turn) = turn else {
            return;
        };
        // Some agents only count the last request to the model. Then the total is the
        // size of the context, and that is not what a turn with tools used. They also
        // send the numbers of the turn before when there are no new ones.
        let is_context = |t: &Tokens| Some(t.total) == self.usage.used;
        let is_old = turn.before.used == self.usage.used;
        let is_sum =
            |t: &Tokens| self.features.all_tokens || !is_context(t) || (turn.tools == 0 && !is_old);
        let ended = Ended {
            time: now.saturating_duration_since(turn.started),
            tools: turn.tools,
            tokens: turn.tokens.filter(is_sum),
            cost: None,
            before: None,
            used: None,
            size: None,
        };
        let at = self.push(Kind::Ended(ended), "");
        self.ended = Some((at, turn.before));
        self.update_ended();
    }

    /// Agents also send the usage after the end of a turn.
    fn update_ended(&mut self) {
        let Some((at, before)) = self.ended.as_ref().filter(|_| self.turn.is_none()) else {
            return;
        };
        let Some(block) = self.blocks.get_mut(*at) else {
            return;
        };
        let Kind::Ended(ended) = &mut block.kind else {
            return;
        };
        let spent = before.cost.as_ref().map_or(0.0, |c| c.amount);
        ended.cost = self.usage.cost.as_ref().and_then(|cost| {
            let amount = cost.amount - spent;
            (amount > 0.0).then(|| Cost {
                amount,
                currency: cost.currency.clone(),
            })
        });
        ended.before = before.used;
        ended.used = self.usage.used;
        ended.size = self.usage.size;
        block.revision += 1;
    }

    /// Tools that did not end never will.
    fn interrupt_tools(&mut self, now: Instant) {
        for at in self.tools.values() {
            if let Some(block) = self.blocks.get_mut(*at)
                && let Kind::Tool(tool) = &mut block.kind
                && matches!(tool.state, ToolState::Pending | ToolState::Running)
            {
                tool.state = ToolState::Interrupted;
                tool.ended = Some(now);
                block.revision += 1;
            }
        }
        // Later updates for old tools still find them by a new block.
        self.tools.clear();
        for apart in self.apart.values_mut() {
            apart.interrupt_tools(now);
        }
    }

    fn text(&mut self, role: Role, message: Option<MessageId>, text: &str) {
        let kind = match role {
            Role::User => Kind::Prompt,
            Role::Agent => Kind::Answer,
            Role::Thought => Kind::Thought,
        };
        match self.blocks.last_mut() {
            Some(last) if last.kind == kind && last.message == message => {
                self.lines += newlines(text);
                last.append(text);
            }
            _ => {
                // Models like to start with empty lines.
                let text = text.trim_start_matches('\n');
                if text.is_empty() {
                    return;
                }
                if self.replay && role == Role::User {
                    // Each turn has its own.
                    self.plan = None;
                }
                let at = self.push(kind, text);
                if let Some(block) = self.blocks.get_mut(at) {
                    block.message = message;
                }
            }
        }
    }

    fn tool(&mut self, id: ToolId, patch: ToolPatch, now: Instant) {
        if matches!(
            patch.status,
            Some(ToolStatus::Completed | ToolStatus::Failed)
        ) {
            // It has ended, so nobody waits for an answer: the agent may have a time limit.
            self.asks.retain(|ask| ask.ask.tool != id);
        }
        let at = match self.tools.get(&id) {
            Some(at) => *at,
            None => {
                let tool = Tool {
                    title: String::new(),
                    state: ToolState::Pending,
                    input: Vec::new(),
                    content: Vec::new(),
                    edits: Vec::new(),
                    kind: None,
                    locations: Vec::new(),
                    started: (!self.replay).then_some(now),
                    ended: None,
                    heard: None,
                };
                if let Some(turn) = &mut self.turn {
                    turn.tools += 1;
                }
                let at = self.push(Kind::Tool(tool), "");
                self.tools.insert(id.clone(), at);
                at
            }
        };
        if let Some(apart) = self.apart.get_mut(&at)
            // A helper can have a call with the same id. It starts with its task.
            && apart.tools.get(&id) == Some(&0)
        {
            apart.tool(id, patch.clone(), now);
        }
        let Some(block) = self.blocks.get_mut(at) else {
            return;
        };
        if let Some(text) = &patch.live_output {
            self.lines += newlines(text);
            block.append(text);
        }
        let Kind::Tool(tool) = &mut block.kind else {
            return;
        };
        let live_only = ToolPatch {
            live_output: None,
            status: None,
            ..patch.clone()
        } == ToolPatch::default();
        if let Some(title) = patch.title {
            tool.title = title;
        }
        if let Some(input) = patch.input {
            tool.input = input;
        }
        if let Some(mut edits) = patch.edits {
            edits.iter_mut().for_each(shorten);
            tool.edits = edits;
        }
        // A question about a tool can know less about it than the call.
        let kind = patch.kind.filter(|kind| *kind != ToolKind::Other);
        tool.kind = kind.or(tool.kind).or(patch.kind);
        if let Some(locations) = patch.locations {
            tool.locations = locations;
        }
        let state = match patch.status {
            Some(ToolStatus::Pending) => ToolState::Pending,
            Some(ToolStatus::Running) => ToolState::Running,
            Some(ToolStatus::Completed) => ToolState::Completed,
            Some(ToolStatus::Failed) => ToolState::Failed,
            None => tool.state,
        };
        if matches!(state, ToolState::Completed | ToolState::Failed) {
            tool.ended = tool.ended.or(Some(now));
        }
        tool.heard = tool.started.is_some().then_some(now);
        if tool.state == ToolState::Pending && state == ToolState::Running {
            // It may have waited for an answer of the user.
            tool.started = tool.started.map(|_| now);
        }
        let changed = state != tool.state || !live_only;
        tool.state = state;
        if let Some(mut content) = patch.content {
            for part in &mut content {
                match part {
                    ToolContent::Text(text) => {
                        self.lines += newlines(text);
                        drop_middle(text, 0);
                    }
                    ToolContent::Diff(diff) => shorten(diff),
                }
            }
            tool.content = content;
            // It has all of the output.
            block.text.clear();
        }
        if tool.state == ToolState::Completed {
            self.changed.extend(changed_files(tool));
        }
        if changed {
            block.revision += 1;
        }
    }
}

fn shorten(diff: &mut Diff) {
    drop_middle(&mut diff.new, 0);
    if let Some(old) = &mut diff.old {
        drop_middle(old, 0);
    }
}

/// The files that a tool changed, as far as the agent says so.
fn changed_files(tool: &Tool) -> impl Iterator<Item = String> + '_ {
    let changes = matches!(
        tool.kind,
        Some(ToolKind::Edit | ToolKind::Delete | ToolKind::Move)
    );
    let named = tool.locations.iter().filter(move |_| changes);
    let diffs = tool.content.iter().filter_map(|content| match content {
        ToolContent::Diff(diff) => Some(diff.path.clone()),
        ToolContent::Text(_) => None,
    });
    named.map(|location| location.path.clone()).chain(diffs)
}

/// Agents may say only once what a tool does. The user has to see it in the question.
fn complete(details: &mut ToolPatch, tool: &Tool) {
    let title = Some(&tool.title).filter(|title| !title.is_empty());
    details.title = details.title.take().or_else(|| title.cloned());
    if details.input.is_none() && details.edits.is_none() {
        details.input = Some(tool.input.clone());
        details.edits = Some(tool.edits.clone());
    }
    details.content.get_or_insert_with(|| tool.content.clone());
    details
        .locations
        .get_or_insert_with(|| tool.locations.clone());
}

fn newlines(text: &str) -> u64 {
    text.bytes().filter(|b| *b == b'\n').count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid() -> SessionId {
        SessionId("s".into())
    }

    /// A command of the user waits for its turn, and is not for an agent that has no `Run`.
    #[test]
    fn commands_of_the_user() {
        let mut state = state();
        let now = Instant::now();
        state.queue.push_back("go".to_string().into());
        assert!(matches!(
            state.next_prompt(now),
            Some(Command::Prompt { .. })
        ));
        state.queue.push_back("!ls -l".to_string().into());
        state.queue.push_back("later".to_string().into());
        assert_eq!(state.next_steer(), None);
        let end = |state: &mut State| {
            state.apply(
                AgentEvent::Turn {
                    session: sid(),
                    state: TurnState::Idle(StopReason::Done),
                },
                now,
            );
        };
        end(&mut state);
        let next = state.next_prompt(now);
        assert!(matches!(next, Some(Command::Run { command, .. }) if command == "ls -l"));
        end(&mut state);
        assert!(matches!(
            state.next_prompt(now),
            Some(Command::Prompt { .. })
        ));
        end(&mut state);
        state.features.run = false;
        state.queue.push_back("!ls".to_string().into());
        let next = state.next_prompt(now);
        assert!(matches!(next, Some(Command::Prompt { text, .. }) if text == "!ls"));
    }

    fn state() -> State {
        let mut state = State::new("/".into());
        let agent = AgentInfo::default();
        let features = Features {
            load_session: true,
            list_sessions: true,
            delete_sessions: true,
            steer: true,
            stop_helper: true,
            side: true,
            run: true,
            all_tokens: false,
        };
        state.apply(AgentEvent::Ready { agent, features }, Instant::now());
        assert!(state.next_session().is_some());
        state.apply(
            AgentEvent::SessionStarted { session: sid() },
            Instant::now(),
        );
        state
    }

    fn say(state: &mut State, role: Role, message: &str, text: &str) {
        let event = AgentEvent::Text {
            session: sid(),
            role,
            message: Some(MessageId(message.into())),
            text: text.into(),
        };
        state.apply(event, Instant::now());
    }

    fn tool(state: &mut State, id: &str, patch: ToolPatch) {
        let event = AgentEvent::Tool {
            session: sid(),
            id: ToolId(id.into()),
            patch,
        };
        state.apply(event, Instant::now());
    }

    fn idle(state: &mut State, reason: StopReason) {
        let event = AgentEvent::Turn {
            session: sid(),
            state: TurnState::Idle(reason),
        };
        state.apply(event, Instant::now());
    }

    fn started(state: &mut State, id: &str) {
        let session = SessionId(id.into());
        state.apply(AgentEvent::SessionStarted { session }, Instant::now());
    }

    fn say_in(state: &mut State, session: &str, text: &str) {
        let event = AgentEvent::Text {
            session: SessionId(session.into()),
            role: Role::Agent,
            message: Some(MessageId(text.into())),
            text: text.into(),
        };
        state.apply(event, Instant::now());
    }

    fn texts(state: &State) -> Vec<&str> {
        state.blocks.iter().map(Block::text).collect()
    }

    #[test]
    fn loading_takes_the_place_only_when_it_works() {
        let mut state = state();
        say_in(&mut state, "s", "ours");
        let load = |state: &mut State| {
            state.want(Open::Load(
                SessionId("old".into()),
                "/old".into(),
                Some("title".into()),
            ));
            let command = state.next_session();
            assert!(matches!(command, Some(Command::LoadSession { .. })));
            assert_eq!(state.activity(), Activity::Starting);
            say_in(state, "old", "history");
            state.queue.push_back("later".to_string().into());
            assert_eq!(state.next_prompt(Instant::now()), None, "not yet");
        };
        load(&mut state);
        say_in(&mut state, "s", "late");
        assert_eq!(texts(&state), ["ours", "late"]);
        let failed = AgentEvent::Failed {
            request: Request::LoadSession,
            message: "no".into(),
        };
        state.apply(failed, Instant::now());
        assert_eq!(state.session, Some(sid()), "the old one still works");
        assert_eq!(state.activity(), Activity::Idle);
        assert_eq!(state.blocks.len(), 3);

        let epoch = state.epoch;
        load(&mut state);
        started(&mut state, "old");
        assert_eq!(texts(&state), ["history"]);
        assert_eq!(state.cwd, PathBuf::from("/old"));
        assert_eq!(state.title.as_deref(), Some("title"));
        assert_ne!(state.epoch, epoch);
        say_in(&mut state, "s", "too late");
        assert_eq!(texts(&state), ["history"]);
        assert!(state.next_prompt(Instant::now()).is_some());
    }

    #[test]
    fn a_restart_keeps_the_transcript() {
        let now = Instant::now();
        let mut state = state();
        state.queue.push_back("a".to_string().into());
        assert!(state.next_prompt(now).is_some());
        say_in(&mut state, "s", "ours");
        state.restarted(now);
        assert_eq!(state.turn, None);
        let before = state.blocks.len();
        let ready = |state: &mut State, load_session| {
            let agent = AgentInfo::default();
            let features = Features {
                load_session,
                ..Features::default()
            };
            state.apply(AgentEvent::Ready { agent, features }, now);
            state.next_session()
        };
        let command = ready(&mut state, true);
        assert!(matches!(command, Some(Command::LoadSession { id, .. }) if id == sid()));
        say_in(&mut state, "s", "ours, from its history");
        started(&mut state, "s");
        assert_eq!(state.blocks.len(), before);

        // It does not know the session: nothing is lost, and the id is kept.
        state.restarted(now);
        assert!(ready(&mut state, true).is_some());
        state.not_opened("gone");
        assert_eq!(state.activity(), Activity::NoSession);
        assert_eq!(state.session_id(), Some(&sid()));
        assert_eq!(state.blocks.len(), before + 1);

        // It cannot load: a new session, and the user is told.
        state.restarted(now);
        let command = ready(&mut state, false);
        assert!(matches!(command, Some(Command::NewSession { .. })));
        started(&mut state, "s2");
        assert_eq!(state.blocks.len(), before + 2);
    }

    #[test]
    fn an_agent_that_does_not_stop() {
        let now = Instant::now();
        let mut state = state();
        state.queue.push_back("a".to_string().into());
        assert!(state.next_prompt(now).is_some());
        assert!(!state.ignores_cancel(now + CANCEL_LIMIT * 2));
        assert!(state.cancel(now).is_some());
        assert!(!state.ignores_cancel(now + CANCEL_LIMIT / 2));
        assert!(state.ignores_cancel(now + CANCEL_LIMIT));
        assert!(!state.ignores_cancel(now + CANCEL_LIMIT * 2), "once");
    }

    #[test]
    fn a_prompt_that_was_not_sent_comes_back() {
        let now = Instant::now();
        let mut state = state();
        state.queue.extend(["a", "b"].map(|t| t.to_string().into()));
        assert!(state.next_prompt(now).is_some());
        state.not_sent("a".into());
        assert!(state.queue.iter().map(|q| &q.text).eq(["a", "b"]));
        assert_eq!((state.blocks.len(), state.turns), (0, 0));
        assert_eq!(state.activity(), Activity::Idle);
    }

    #[test]
    fn allowing_once_comes_first() {
        let mut state = state();
        let option = |kind| crate::model::PermissionOption {
            id: format!("{kind:?}"),
            name: String::new(),
            kind,
        };
        use crate::model::PermissionKind::*;
        let options = [Unknown, RejectAlways, AllowAlways, RejectOnce, AllowOnce];
        let ask = PermissionAsk {
            question: None,
            from: None,
            tool: ToolId("t".into()),
            details: ToolPatch::default(),
            options: options.map(option).into(),
        };
        let event = AgentEvent::Permission {
            session: sid(),
            request: PermissionId(1),
            ask: ask.into(),
        };
        state.apply(event, Instant::now());
        let kinds = state.asks[0].ask.options.iter().map(|o| o.kind);
        assert!(kinds.eq([AllowOnce, AllowAlways, RejectOnce, RejectAlways, Unknown]));
    }

    #[test]
    fn a_question_goes_with_its_tool() {
        let mut state = state();
        for (n, id) in ["a", "b"].iter().enumerate() {
            let ask = PermissionAsk {
                question: None,
                from: None,
                tool: ToolId((*id).into()),
                details: ToolPatch::default(),
                options: Vec::new(),
            };
            let event = AgentEvent::Permission {
                session: sid(),
                request: PermissionId(n as u64),
                ask: ask.into(),
            };
            state.apply(event, Instant::now());
        }
        let status = |status| ToolPatch {
            status: Some(status),
            ..ToolPatch::default()
        };
        tool(&mut state, "a", status(ToolStatus::Running));
        assert_eq!(state.asks.len(), 2);
        tool(&mut state, "a", status(ToolStatus::Failed));
        assert_eq!(state.asks.len(), 1);
        assert_eq!(state.asks[0].ask.tool, ToolId("b".into()));
    }

    #[test]
    fn files_that_changed() {
        let mut state = state();
        let patch = |kind, status, path: &str| ToolPatch {
            kind: Some(kind),
            status: Some(status),
            locations: Some(vec![Location {
                path: path.into(),
                line: None,
            }]),
            ..ToolPatch::default()
        };
        let done = ToolStatus::Completed;
        tool(&mut state, "1", patch(ToolKind::Edit, done, "edited"));
        // As goose does it: the question does not know the kind.
        let call = ToolPatch {
            kind: Some(ToolKind::Edit),
            ..ToolPatch::default()
        };
        tool(&mut state, "5", call);
        tool(&mut state, "5", patch(ToolKind::Other, done, "asked"));
        tool(&mut state, "2", patch(ToolKind::Read, done, "read"));
        tool(
            &mut state,
            "3",
            patch(ToolKind::Edit, ToolStatus::Failed, "failed"),
        );
        let diff = ToolContent::Diff(Diff {
            path: "diff".into(),
            old: None,
            new: "x".into(),
            is_part: false,
        });
        let content = ToolPatch {
            content: Some(vec![diff]),
            status: Some(done),
            ..ToolPatch::default()
        };
        tool(&mut state, "4", content);
        assert!(state.changed.iter().eq(["asked", "diff", "edited"]));
    }

    #[test]
    fn messages_are_joined() {
        let mut state = state();
        for (role, message, text) in [
            (Role::Thought, "1", "\n"),
            (Role::Thought, "1", "\nhm"),
            (Role::Agent, "1", "a"),
            (Role::Agent, "1", "\nb"),
            (Role::Agent, "2", "c"),
        ] {
            say(&mut state, role, message, text);
        }
        let texts: Vec<_> = state.blocks.iter().map(Block::text).collect();
        assert_eq!(texts, ["hm", "a\nb", "c"]);
        // Growing is no other revision.
        assert!(state.blocks.iter().all(|b| b.revision() == 0));
    }

    #[test]
    fn prompts_wait_for_their_turn() {
        let mut state = state();
        let now = Instant::now();
        state
            .queue
            .extend(["one", "two"].map(|t| t.to_string().into()));
        assert!(state.next_prompt(now).is_some());
        assert_eq!(state.activity(), Activity::Working);
        assert_eq!(state.next_prompt(now), None);
        idle(&mut state, StopReason::Done);
        assert!(state.next_prompt(now).is_some());
        assert!(state.cancel(now).is_some());
        assert_eq!(state.activity(), Activity::Cancelling);
        assert_eq!(state.cancel(now), None, "once");
        idle(&mut state, StopReason::Cancelled);
        assert_eq!(state.activity(), Activity::Idle);
        assert_eq!(state.cancel(now), None);
    }

    #[test]
    fn tools_change_in_place() {
        let mut state = state();
        let running = |live: &str| ToolPatch {
            status: Some(ToolStatus::Running),
            live_output: Some(live.into()),
            ..ToolPatch::default()
        };
        tool(&mut state, "a", running("1\n"));
        tool(&mut state, "b", ToolPatch::default());
        let revision = state.blocks[0].revision();
        tool(&mut state, "a", running("2\n"));
        assert_eq!(state.blocks.len(), 2);
        assert_eq!(state.blocks[0].text(), "1\n2\n");
        assert_eq!(state.blocks[0].revision(), revision, "it only grew");
        assert_eq!(state.active_tools().count(), 2);
        let done = ToolPatch {
            status: Some(ToolStatus::Completed),
            content: Some(vec![ToolContent::Text("1\n2".into())]),
            ..ToolPatch::default()
        };
        tool(&mut state, "a", done);
        assert_eq!(state.blocks[0].text(), "");
        assert_ne!(state.blocks[0].revision(), revision);
        idle(&mut state, StopReason::Cancelled);
        let states = state.blocks.iter().filter_map(|b| match &b.kind {
            Kind::Tool(tool) => Some(tool.state),
            _ => None,
        });
        let expected = [ToolState::Completed, ToolState::Interrupted];
        assert_eq!(states.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn huge_text_loses_its_middle() {
        let mut state = state();
        say(&mut state, Role::Agent, "1", "start");
        let piece = "漢字\n".repeat(10_000);
        for _ in 0..100 {
            say(&mut state, Role::Agent, "1", &piece);
        }
        say(&mut state, Role::Agent, "1", "end");
        let block = &state.blocks[0];
        assert!(block.text().len() <= MAX_TEXT + MAX_TEXT / 4 + 100);
        assert!(block.text().starts_with("start漢") && block.text().ends_with("字\nend"));
        assert_eq!(block.text().matches("left out]").count(), 1);
        assert!(block.revision() > 0);
    }
    fn usage(state: &mut State, used: u64, cost: Option<f64>, now: Instant) {
        let session = state.session.clone().unwrap();
        let cost = cost.map(|amount| Cost {
            amount,
            currency: "USD".into(),
        });
        let usage = Usage {
            used: Some(used),
            size: Some(1000),
            cost,
            mark: None,
        };
        state.apply(AgentEvent::Usage { session, usage }, now);
    }

    /// Run a turn that takes two seconds, and return what is said about it.
    fn turn(state: &mut State, tools: usize, used: u64, total: u64) -> Ended {
        let now = Instant::now();
        let session = state.session.clone().unwrap();
        state.queue.push_back("x".to_string().into());
        state.next_prompt(now).unwrap();
        for n in 0..tools {
            let id = ToolId(format!("{}-{n}", state.turns));
            let event = |patch| AgentEvent::Tool {
                session: session.clone(),
                id: id.clone(),
                patch,
            };
            // More about the same one does not count again.
            state.apply(event(ToolPatch::default()), now);
            state.apply(event(ToolPatch::default()), now);
        }
        usage(state, used, None, now);
        let tokens = Tokens { total, written: 5 };
        state.apply(
            AgentEvent::Tokens {
                session: session.clone(),
                tokens,
            },
            now,
        );
        let end = AgentEvent::Turn {
            session,
            state: TurnState::Idle(StopReason::Done),
        };
        state.apply(end, now + Duration::from_secs(2));
        last_end(state)
    }

    fn last_end(state: &State) -> Ended {
        match &state.blocks.last().unwrap().kind {
            Kind::Ended(ended) => ended.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_end_of_a_turn_says_what_it_took() {
        let mut state = state();
        let end = turn(&mut state, 2, 100, 250);
        assert_eq!((end.time, end.tools), (Duration::from_secs(2), 2));
        assert_eq!(end.tokens.map(|t| t.total), Some(250));
        assert_eq!((end.before, end.used), (None, Some(100)));
        // The usage can come after the end, also with a cost.
        usage(&mut state, 120, Some(0.5), Instant::now());
        let end = last_end(&state);
        assert_eq!(end.used, Some(120));
        assert_eq!(end.cost.map(|c| c.amount), Some(0.5));
        // Only what this turn added.
        turn(&mut state, 0, 150, 150);
        usage(&mut state, 150, Some(0.75), Instant::now());
        let end = last_end(&state);
        assert_eq!(end.before, Some(120));
        assert_eq!(end.cost.map(|c| c.amount), Some(0.25));
    }

    /// As goose does it: the total is that of the last request.
    #[test]
    fn a_context_is_not_what_a_turn_used() {
        let mut state = state();
        assert!(turn(&mut state, 0, 100, 100).tokens.is_some());
        assert_eq!(turn(&mut state, 1, 200, 200).tokens, None);
        // The numbers of the turn before.
        assert_eq!(turn(&mut state, 0, 200, 200).tokens, None);
        // One that counts all of them.
        state.features.all_tokens = true;
        assert!(turn(&mut state, 1, 300, 300).tokens.is_some());
    }
    fn queued(state: &State) -> Vec<(&str, Offer)> {
        let queue = state.queue.iter();
        queue.map(|q| (q.text.as_str(), q.offer)).collect()
    }

    #[test]
    fn prompts_for_an_agent_that_works() {
        let now = Instant::now();
        let mut state = state();
        let add = |state: &mut State, texts: &[&str]| {
            let texts = texts.iter().map(|t| t.to_string().into());
            state.queue.extend(texts);
        };
        add(&mut state, &["a", "b", "c", "/compact", "d"]);
        assert_eq!(state.next_steer(), None, "nothing runs");
        state.next_prompt(now).unwrap();
        tool(&mut state, "t", ToolPatch::default());
        let ids: Vec<SteerId> = std::iter::from_fn(|| match state.next_steer()? {
            Command::Steer { id, .. } => Some(id),
            other => panic!("{other:?}"),
        })
        .collect();
        // Nothing overtakes the command.
        assert_eq!(ids.len(), 2);
        state.steered(ids[0], Fate::Taken);
        assert_eq!(texts(&state), ["a", "", "b"]);
        assert_eq!(state.active_tools().count(), 1, "the one before the prompt");
        state.steered(ids[1], Fate::Refused);
        assert_eq!(state.next_steer(), None);
        let all = [
            ("c", Offer::Refused),
            ("/compact", Offer::None),
            ("d", Offer::None),
        ];
        assert_eq!(queued(&state), all);
        // The user takes one back.
        assert_eq!(state.recall("d"), Some(2));
        assert_eq!(state.recall("d"), None);
        idle(&mut state, StopReason::Done);
        assert_eq!(queued(&state)[0], ("c", Offer::None));
    }

    /// What the agent has cannot be taken back, but is sent again if it did not get to
    /// it.
    #[test]
    fn an_offered_prompt_that_nobody_took() {
        let mut state = state();
        state.queue.extend(["a", "b"].map(|t| t.to_string().into()));
        state.next_prompt(Instant::now()).unwrap();
        assert!(state.next_steer().is_some());
        assert_eq!(state.recall("b"), None);
        idle(&mut state, StopReason::Done);
        let next = state.next_prompt(Instant::now());
        assert!(matches!(next, Some(Command::Prompt { text, .. }) if text == "b"));
    }
    /// As opencode does it: a cancel does not make it forget them.
    #[test]
    fn prompts_that_the_agent_keeps() {
        let now = Instant::now();
        let keep = |state: &mut State, texts: &[&str]| {
            let texts = texts.iter().map(|t| t.to_string().into());
            state.queue.extend(texts);
            state.next_prompt(now).unwrap();
            while let Some(Command::Steer { id, .. }) = state.next_steer() {
                state.steered(id, Fate::Kept);
            }
        };
        // Withdrawn before it said whether it keeps it: only one of both has it.
        for (fate, back) in [(Fate::Kept, vec![]), (Fate::Refused, vec!["b"])] {
            let mut state = state();
            state.queue.extend(["a", "b"].map(|t| t.to_string().into()));
            state.next_prompt(now).unwrap();
            let Some(Command::Steer { id, .. }) = state.next_steer() else {
                panic!("b is offered");
            };
            state.cancel(now).unwrap();
            assert!(state.give_back().is_empty());
            state.steered(id, fate);
            idle(&mut state, StopReason::Cancelled);
            assert_eq!(state.left_prompts, back);
            assert_eq!(state.queue.len(), 1 - back.len());
        }
        // Nothing was said about it.
        let mut state0 = state();
        state0
            .queue
            .extend(["a", "b"].map(|t| t.to_string().into()));
        state0.next_prompt(now).unwrap();
        assert!(state0.next_steer().is_some());
        state0.cancel(now).unwrap();
        assert!(state0.give_back().is_empty());
        idle(&mut state0, StopReason::Cancelled);
        assert_eq!(state0.left_prompts, ["b"]);
        assert_eq!(state0.next_prompt(now), None);
        // Read before the end, even if it did not say so.
        let mut state1 = state();
        keep(&mut state1, &["a", "b"]);
        idle(&mut state1, StopReason::Done);
        assert_eq!(queued(&state1), []);
        assert!(texts(&state1).contains(&"b"));
        // Cancelled: not for the editor, and read with the next one.
        let mut state2 = state();
        keep(&mut state2, &["a", "b"]);
        state2.cancel(now).unwrap();
        assert!(state2.give_back().is_empty());
        idle(&mut state2, StopReason::Cancelled);
        assert_eq!(state2.next_prompt(now), None, "it does not start a turn");
        state2.queue.push_back("c".to_string().into());
        assert!(state2.next_prompt(now).is_some());
        assert!(texts(&state2).ends_with(&["b", "c"]));
        // Then the agent is started again: it does not go by itself.
        let mut state5 = state();
        keep(&mut state5, &["a", "b"]);
        state5.cancel(now).unwrap();
        assert!(state5.give_back().is_empty());
        idle(&mut state5, StopReason::Cancelled);
        state5.restarted(now);
        assert_eq!(
            (state5.left_prompts, state5.queue.len()),
            (vec!["b".into()], 0)
        );
        // To be sent now, and then not.
        let mut state6 = state();
        keep(&mut state6, &["a", "b"]);
        state6.send_now(now).unwrap();
        assert!(state6.give_back().is_empty());
        idle(&mut state6, StopReason::Cancelled);
        assert_eq!(state6.next_prompt(now), None);
        // To send it now it has to be sent again.
        let mut state3 = state();
        keep(&mut state3, &["a", "b", "c"]);
        state3.send_now(now).unwrap();
        idle(&mut state3, StopReason::Cancelled);
        let next = state3.next_prompt(now);
        assert!(matches!(next, Some(Command::Prompt { text, .. }) if text == "c"));
        assert!(texts(&state3).ends_with(&["b", "c"]));
        // A new agent has nothing.
        let mut state4 = state();
        keep(&mut state4, &["a", "b"]);
        idle(&mut state4, StopReason::Error("gone".into()));
        let reason = CloseReason::Failed {
            message: String::new(),
            stderr: Vec::new(),
        };
        state4.apply(AgentEvent::Closed(reason), now);
        assert_eq!(state4.give_back(), ["b"]);
    }

    fn call(state: &mut State, id: &str, kind: ToolKind, status: ToolStatus) {
        let patch = ToolPatch {
            kind: Some(kind),
            status: Some(status),
            live_output: Some("out\n".into()),
            ..ToolPatch::default()
        };
        let (session, id) = (sid(), ToolId(id.into()));
        let event = AgentEvent::Tool { session, id, patch };
        state.apply(event, Instant::now());
    }

    fn inside(state: &mut State, tool: &str, event: AgentEvent) {
        let event = AgentEvent::Helper {
            session: sid(),
            tool: ToolId(tool.into()),
            event: Box::new(event),
        };
        state.apply(event, Instant::now());
    }

    /// The conversation of a helper is apart from ours, also with ids that are the same.
    #[test]
    fn helpers_apart() {
        let mut state = state();
        state.queue.push_back("go".to_string().into());
        assert!(state.next_prompt(Instant::now()).is_some());
        call(&mut state, "a", ToolKind::Agent, ToolStatus::Running);
        let blocks = state.blocks.len();
        let said = |role, text: &str| AgentEvent::Text {
            session: sid(),
            role,
            message: None,
            text: text.into(),
        };
        inside(&mut state, "a", said(Role::User, "task"));
        let patch = ToolPatch {
            status: Some(ToolStatus::Running),
            ..ToolPatch::default()
        };
        let (session, id) = (sid(), ToolId("a".into()));
        inside(&mut state, "a", AgentEvent::Tool { session, id, patch });
        inside(&mut state, "unknown", said(Role::User, "lost"));
        call(&mut state, "a", ToolKind::Agent, ToolStatus::Running);
        assert_eq!(state.blocks.len(), blocks);
        let at = blocks - 1;
        let helper = state.apart(at).unwrap();
        assert_eq!((helper.blocks.len(), helper.blocks[1].text()), (2, ""));

        // One without a conversation is only the tool, and goes on.
        call(&mut state, "b", ToolKind::Execute, ToolStatus::Running);
        assert!(state.watch(at + 1) && !state.watch(0) && !state.watch(99));
        call(&mut state, "b", ToolKind::Execute, ToolStatus::Running);
        assert_eq!(state.apart(at + 1).unwrap().blocks[0].text(), "out\nout\n");

        // What does not end before the turn never will.
        idle(&mut state, StopReason::Cancelled);
        for (at, block) in [(at, 1), (at + 1, 0)] {
            let block = &state.apart(at).unwrap().blocks[block];
            let is_over = |t: &Tool| t.state == ToolState::Interrupted;
            assert!(matches!(&block.kind, Kind::Tool(tool) if is_over(tool)));
        }
    }

    /// They do not take more and more memory, and one that works is never dropped.
    #[test]
    fn old_helpers_are_dropped() {
        let mut state = state();
        state.queue.push_back("go".to_string().into());
        assert!(state.next_prompt(Instant::now()).is_some());
        let task = || AgentEvent::Warning("x".into());
        call(&mut state, "first", ToolKind::Agent, ToolStatus::Running);
        inside(&mut state, "first", task());
        let first = state.blocks.len() - 1;
        for n in 0..MOST_APART + 5 {
            let id = n.to_string();
            call(&mut state, &id, ToolKind::Agent, ToolStatus::Running);
            inside(&mut state, &id, task());
            call(&mut state, &id, ToolKind::Agent, ToolStatus::Completed);
        }
        assert_eq!(state.apart.len(), MOST_APART);
        assert!(state.apart(first).is_some() && state.apart(first + 1).is_none());
        // What is left of it is its answer.
        assert!(state.watch(first + 1));
    }

    /// Each conversation gets what belongs to it, also when one was just closed.
    #[test]
    fn a_side_conversation() {
        let mut state = State::new("/".into());
        assert_eq!(state.open_side(), None, "no session");
        let mut state = self::state();
        let now = Instant::now();
        let mut ids = Vec::new();
        for _ in 0..2 {
            let Some(Command::OpenSide { session, side }) = state.open_side() else {
                panic!("it has a session");
            };
            assert_eq!(session, sid());
            let to = state.side.as_mut().unwrap();
            to.queue.push_back("why".to_string().into());
            let sent = to.next_prompt(now);
            assert!(matches!(sent, Some(Command::Prompt { session, .. }) if session == side));
            let blocks = state.blocks.len();
            for id in ids.iter().chain([&side]) {
                let event = AgentEvent::Text {
                    session: SessionId::clone(id),
                    role: Role::Agent,
                    message: None,
                    text: "so".into(),
                };
                state.apply(event, now);
            }
            assert_eq!(state.blocks.len(), blocks);
            assert_eq!(state.addressed().blocks.len(), 2, "only its own answer");
            let closed = state.close_side();
            assert_eq!(
                closed,
                Some(Command::Close {
                    session: side.clone()
                })
            );
            ids.push(side);
        }
        assert_ne!(ids[0], ids[1]);
        // Not either while another session starts, which has no id yet.
        state.want(Open::New);
        assert!(state.next_session().is_some());
        let session = ids[1].clone();
        let late = AgentEvent::Text {
            session,
            role: Role::Agent,
            message: None,
            text: "late".into(),
        };
        state.apply(late, now);
        state.apply(AgentEvent::SessionStarted { session: sid() }, now);
        assert!(state.blocks.iter().all(|block| block.text() != "late"));
        // An agent that is gone takes it along.
        state.open_side();
        state.apply(AgentEvent::Closed(CloseReason::Stopped), now);
        assert!(state.side.is_none());
    }

    fn question(id: &str, request: u64, options: usize) -> AgentEvent {
        let option = |n: usize| crate::model::PermissionOption {
            id: n.to_string(),
            name: n.to_string(),
            kind: crate::model::PermissionKind::AllowOnce,
        };
        let ask = PermissionAsk {
            question: None,
            from: None,
            tool: ToolId(id.into()),
            details: ToolPatch::default(),
            options: (0..options).map(option).collect(),
        };
        AgentEvent::Permission {
            session: sid(),
            request: PermissionId(request),
            ask: Box::new(ask),
        }
    }

    /// A helper asks: its tool keeps its name, and the question goes when nobody waits for it.
    #[test]
    fn a_question_of_a_helper() {
        let now = Instant::now();
        let mut state = state();
        let tool = |id: &str, patch: ToolPatch| AgentEvent::Tool {
            session: sid(),
            id: ToolId(id.into()),
            patch,
        };
        let title = |text: &str| ToolPatch {
            title: Some(text.into()),
            ..ToolPatch::default()
        };
        let ended = || ToolPatch {
            status: Some(ToolStatus::Completed),
            ..ToolPatch::default()
        };
        state.apply(tool("h", title("Helper")), now);
        for request in 1..=2 {
            let AgentEvent::Permission { mut ask, .. } = question("h", request, 1) else {
                unreachable!()
            };
            ask.details = title("rm x");
            ask.from = Some(crate::model::Asker {
                name: "builder".into(),
                call: ToolId(format!("c{request}")),
            });
            let (session, request) = (sid(), PermissionId(request));
            state.apply(
                AgentEvent::Permission {
                    session,
                    request,
                    ask,
                },
                now,
            );
        }
        let Kind::Tool(shown) = &state.blocks[0].kind else {
            panic!("no tool")
        };
        assert_eq!(shown.title, "Helper");
        assert_eq!(state.asks.len(), 2);
        let in_helper = AgentEvent::Helper {
            session: sid(),
            tool: ToolId("h".into()),
            event: Box::new(tool("c1", ended())),
        };
        // A call of the main model with the same id is another one.
        state.apply(tool("c1", ended()), now);
        assert_eq!(state.asks.len(), 2);
        state.apply(in_helper, now);
        assert_eq!(state.asks.len(), 1);
        assert_eq!(state.asks[0].request, PermissionId(2));
        state.apply(tool("h", ended()), now);
        assert!(state.asks.is_empty());
    }

    /// The panel has the keyboard, so there has to be a way out.
    #[test]
    fn a_question_can_always_be_cancelled() {
        let now = Instant::now();
        let mut state = state();
        state.apply(question("t", 1, 0), now);
        let expected = Command::AnswerPermission {
            request: PermissionId(1),
            answer: crate::model::PermissionAnswer::Cancelled,
        };
        assert_eq!(state.cancel(now), Some(expected));
        assert!(state.asks.is_empty());
        assert_eq!(state.cancel(now), None);
        // The agent has cancelled one that crosses a cancel.
        state.queue.push_back("a".to_string().into());
        state.next_prompt(now).unwrap();
        state.cancel(now).unwrap();
        state.apply(question("t", 2, 1), now);
        assert!(state.asks.is_empty());
    }

    /// Requirement S3: an agent may say only once what a tool does.
    #[test]
    fn a_question_has_what_is_known_of_the_tool() {
        let mut state = state();
        let command = vec![("command".to_string(), "rm -rf x".to_string())];
        let patch = ToolPatch {
            title: Some("shell".into()),
            input: Some(command.clone()),
            ..ToolPatch::default()
        };
        tool(&mut state, "t", patch);
        state.apply(question("t", 1, 1), Instant::now());
        let details = &state.asks[0].ask.details;
        assert_eq!(details.title.as_deref(), Some("shell"));
        assert_eq!(details.input.as_ref(), Some(&command));
    }

    /// `--resume X` means X, also when it did not work at first.
    #[test]
    fn the_session_that_was_wanted() {
        let now = Instant::now();
        let ready = |state: &mut State| {
            let features = Features {
                load_session: true,
                ..Features::default()
            };
            let agent = AgentInfo::default();
            state.apply(AgentEvent::Ready { agent, features }, now);
        };
        let is_x = |command: Option<Command>| matches!(command, Some(Command::LoadSession { id, .. }) if id.0 == "x");
        let mut state = State::new("/".into());
        state.want(Open::Load(SessionId("x".into()), "/".into(), None));
        // Before it was asked for, while it was loaded, and after it failed.
        state.restarted(now);
        ready(&mut state);
        assert!(is_x(state.next_session()));
        state.restarted(now);
        ready(&mut state);
        assert!(is_x(state.next_session()));
        let message = "not signed in".into();
        let request = Request::LoadSession;
        state.apply(AgentEvent::Failed { request, message }, now);
        state.want(Open::Resume);
        assert!(is_x(state.next_session()));
        started(&mut state, "x");
        // Nothing was said, so there may be nothing to load.
        state.restarted(now);
        ready(&mut state);
        assert!(matches!(
            state.next_session(),
            Some(Command::NewSession { .. })
        ));
    }

    #[test]
    fn each_turn_of_the_history_has_its_plan() {
        let now = Instant::now();
        let mut state = state();
        state.want(Open::Load(SessionId("old".into()), "/".into(), None));
        state.next_session().unwrap();
        for n in ["1", "2"] {
            let session = SessionId("old".into());
            let entry = PlanEntry {
                text: n.into(),
                state: crate::model::PlanState::Pending,
            };
            let text = AgentEvent::Text {
                session: session.clone(),
                role: Role::User,
                message: Some(MessageId(n.into())),
                text: n.into(),
            };
            state.apply(text, now);
            let entries = vec![entry];
            state.apply(AgentEvent::Plan { session, entries }, now);
        }
        started(&mut state, "old");
        let is_plan = |b: &Block| matches!(b.kind, Kind::Plan(_));
        let plans: Vec<bool> = state.blocks.iter().map(is_plan).collect();
        assert_eq!(plans, [false, true, false, true]);
    }

    #[test]
    fn lines_count_once() {
        let mut state = state();
        let before = state.lines;
        say(&mut state, Role::Agent, "1", "a\nb\nc");
        assert_eq!(state.lines - before, 3);
        say(&mut state, Role::Agent, "1", "d\ne");
        assert_eq!(state.lines - before, 4);
    }

    /// One that waited for its turn is only a tool until then.
    #[test]
    fn a_helper_that_was_watched_early() {
        let mut state = state();
        state.queue.push_back("go".to_string().into());
        state.next_prompt(Instant::now()).unwrap();
        call(&mut state, "a", ToolKind::Agent, ToolStatus::Pending);
        let at = state.blocks.len() - 1;
        assert!(state.watch(at));
        let epoch = state.apart(at).unwrap().epoch;
        call(&mut state, "a", ToolKind::Agent, ToolStatus::Running);
        let task = AgentEvent::Text {
            session: sid(),
            role: Role::User,
            message: None,
            text: "task".into(),
        };
        inside(&mut state, "a", task);
        let helper = state.apart(at).unwrap();
        assert_eq!(texts(helper), ["task"]);
        assert_ne!(helper.epoch, epoch, "it is another transcript");
    }

    /// What a tool took is not how long the user thought about it.
    #[test]
    fn time_of_a_tool() {
        let mut state = state();
        let start = Instant::now();
        let mut at = |status, seconds| {
            let patch = ToolPatch {
                status: Some(status),
                ..ToolPatch::default()
            };
            let now = start + Duration::from_secs(seconds);
            state.tool(ToolId("t".into()), patch, now);
        };
        at(ToolStatus::Pending, 0);
        at(ToolStatus::Running, 60);
        at(ToolStatus::Running, 61);
        at(ToolStatus::Completed, 62);
        let Some(Kind::Tool(tool)) = state.blocks.last().map(|block| &block.kind) else {
            panic!("a tool");
        };
        let took = tool.ended.unwrap() - tool.started.unwrap();
        assert_eq!(took, Duration::from_secs(2));
    }

    /// Neither of them has reached the agent.
    #[test]
    fn what_was_not_sent_comes_back() {
        let now = Instant::now();
        let mut state = state();
        state
            .queue
            .extend(["a", "b"].map(|text| text.to_string().into()));
        state.next_prompt(now).unwrap();
        let Some(Command::Steer { id, .. }) = state.next_steer() else {
            panic!("b is offered");
        };
        state.steered(id, Fate::Kept);
        state.cancel(now).unwrap();
        idle(&mut state, StopReason::Cancelled);
        state.queue.push_back("c".to_string().into());
        state.next_prompt(now).unwrap();
        state.not_sent("c".into());
        assert_eq!(state.give_back(), ["b", "c"]);
        assert!(!texts(&state).contains(&"b"));
        // One that the agent keeps does not go into another session, and is not lost.
        let kept = Queued {
            offer: Offer::Kept(SteerId(9)),
            ..Queued::from("d".to_string())
        };
        state.queue.push_back(kept);
        state.wanted = Some(Open::New);
        state.next_session().unwrap();
        let session = SessionId("other".into());
        state.apply(AgentEvent::SessionStarted { session }, now);
        assert_eq!(state.left_prompts, ["d"]);
        assert!(state.queue.is_empty());
    }
}
