//! The state of a session: what happened so far, and what the agent does now.
//! Time comes from the caller.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use super::{
    AgentCommand, AgentEvent, AgentInfo, CloseReason, Command, MessageId, PermissionAsk,
    PermissionId, PlanEntry, Role, SessionId, SessionOption, StopReason, ToolContent, ToolId,
    ToolPatch, ToolStatus, TurnState, Usage,
};

/// The most text a block keeps.
pub const MAX_TEXT: usize = 1024 * 1024;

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub title: String,
    pub state: ToolState,
    pub input: Vec<(String, String)>,
    pub content: Vec<ToolContent>,
    pub started: Instant,
    pub ended: Option<Instant>,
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
    Idle,
    Working,
    NeedsApproval,
    Cancelling,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub started: Instant,
    pub cancelling: bool,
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
    pub cwd: PathBuf,
    pub session: Option<SessionId>,
    /// A session was asked for.
    asked_session: bool,
    pub title: Option<String>,
    pub blocks: Vec<Block>,
    pub turn: Option<Turn>,
    /// Prompts that wait for the turn to end.
    pub queue: VecDeque<String>,
    /// Permission requests that wait for the user, the oldest first.
    pub asks: VecDeque<Ask>,
    pub options: Vec<SessionOption>,
    pub commands: Vec<AgentCommand>,
    pub usage: Usage,
    /// Lines that arrived so far, to say how many are new.
    pub lines: u64,
    tools: HashMap<ToolId, usize>,
    /// The plan of this turn.
    plan: Option<usize>,
}

impl State {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            phase: Phase::Starting,
            agent: AgentInfo::default(),
            cwd,
            session: None,
            asked_session: false,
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
            plan: None,
        }
    }

    pub fn activity(&self) -> Activity {
        match (&self.phase, &self.turn) {
            (Phase::Closed(_), _) => Activity::Disconnected,
            _ if !self.asks.is_empty() => Activity::NeedsApproval,
            (_, Some(turn)) if turn.cancelling => Activity::Cancelling,
            (_, Some(_)) => Activity::Working,
            _ if self.session.is_none() => Activity::Starting,
            _ => Activity::Idle,
        }
    }

    /// Tools that are waiting or running.
    pub fn active_tools(&self) -> usize {
        let active = |b: &&Block| match &b.kind {
            Kind::Tool(tool) => matches!(tool.state, ToolState::Pending | ToolState::Running),
            _ => false,
        };
        // Only this turn can have them.
        let turn = self.blocks.iter().rev();
        turn.take_while(|b| b.kind != Kind::Prompt)
            .filter(active)
            .count()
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

    /// Whether it is time to ask for a session. True once.
    pub fn needs_session(&mut self) -> bool {
        let needs = self.phase == Phase::Ready && !self.asked_session;
        self.asked_session |= needs;
        needs
    }

    /// The next prompt to send, if the agent is free. It counts as sent.
    pub fn next_prompt(&mut self, now: Instant) -> Option<Command> {
        if self.phase != Phase::Ready || self.turn.is_some() {
            return None;
        }
        let session = self.session.clone()?;
        let text = self.queue.pop_front()?;
        self.push(Kind::Prompt, &text);
        self.plan = None;
        self.turn = Some(Turn {
            started: now,
            cancelling: false,
        });
        Some(Command::Prompt { session, text })
    }

    /// The command to cancel the turn, if there is one.
    pub fn cancel(&mut self) -> Option<Command> {
        let turn = self.turn.as_mut().filter(|t| !t.cancelling)?;
        turn.cancelling = true;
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
        match event {
            AgentEvent::Ready { agent, .. } => {
                self.phase = Phase::Ready;
                self.agent = agent;
            }
            AgentEvent::SessionStarted { session } => self.session = Some(session),
            AgentEvent::Turn {
                state: TurnState::Idle(reason),
                ..
            } => self.turn_ended(&reason, now),
            AgentEvent::Turn { .. } | AgentEvent::Sessions(_) | AgentEvent::Log(_) => {}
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
            AgentEvent::Permission { request, ask, .. } => {
                // The same details go to the tool in the transcript.
                self.tool(ask.tool.clone(), ask.details.clone(), now);
                self.asks.push_back(Ask { request, ask });
            }
            AgentEvent::Options { options, .. } => self.options = options,
            AgentEvent::Commands { commands, .. } => self.commands = commands,
            AgentEvent::Usage { usage, .. } => {
                // The cost may come less often.
                let cost = usage.cost.or(self.usage.cost.take());
                self.usage = Usage { cost, ..usage };
            }
            AgentEvent::Title { title, .. } => self.title = title,
            AgentEvent::Failed { message, .. } => self.notice(Level::Error, &message),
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
                self.phase = Phase::Closed(reason);
            }
        }
    }

    fn turn_ended(&mut self, reason: &StopReason, now: Instant) {
        self.turn = None;
        self.asks.clear();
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
    }

    fn text(&mut self, role: Role, message: Option<MessageId>, text: &str) {
        let kind = match role {
            Role::User => Kind::Prompt,
            Role::Agent => Kind::Answer,
            Role::Thought => Kind::Thought,
        };
        self.lines += newlines(text);
        match self.blocks.last_mut() {
            Some(last) if last.kind == kind && last.message == message => last.append(text),
            _ => {
                // Models like to start with empty lines.
                let text = text.trim_start_matches('\n');
                if text.is_empty() {
                    return;
                }
                let at = self.push(kind, text);
                if let Some(block) = self.blocks.get_mut(at) {
                    block.message = message;
                }
            }
        }
    }

    fn tool(&mut self, id: ToolId, patch: ToolPatch, now: Instant) {
        let at = match self.tools.get(&id) {
            Some(at) => *at,
            None => {
                let tool = Tool {
                    title: String::new(),
                    state: ToolState::Pending,
                    input: Vec::new(),
                    content: Vec::new(),
                    started: now,
                    ended: None,
                };
                let at = self.push(Kind::Tool(tool), "");
                self.tools.insert(id, at);
                at
            }
        };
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
        let changed = state != tool.state || !live_only;
        tool.state = state;
        if let Some(mut content) = patch.content {
            for part in &mut content {
                match part {
                    ToolContent::Text(text) => {
                        self.lines += newlines(text);
                        drop_middle(text, 0);
                    }
                    ToolContent::Diff { old, new, .. } => {
                        drop_middle(new, 0);
                        old.as_mut().map(|old| drop_middle(old, 0));
                    }
                }
            }
            tool.content = content;
            // It has all of the output.
            block.text.clear();
        }
        if changed {
            block.revision += 1;
        }
    }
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

    fn state() -> State {
        let mut state = State::new("/".into());
        let agent = AgentInfo::default();
        let features = crate::model::Features::default();
        state.apply(AgentEvent::Ready { agent, features }, Instant::now());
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
        state.queue.extend(["one".to_string(), "two".to_string()]);
        assert!(state.next_prompt(now).is_some());
        assert_eq!(state.activity(), Activity::Working);
        assert_eq!(state.next_prompt(now), None);
        idle(&mut state, StopReason::Done);
        assert!(state.next_prompt(now).is_some());
        assert!(state.cancel().is_some());
        assert_eq!(state.activity(), Activity::Cancelling);
        assert_eq!(state.cancel(), None, "once");
        idle(&mut state, StopReason::Cancelled);
        assert_eq!(state.activity(), Activity::Idle);
        assert_eq!(state.cancel(), None);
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
        assert_eq!(state.active_tools(), 2);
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
}
