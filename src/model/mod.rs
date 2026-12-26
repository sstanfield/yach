//! What the interface and the agents say to each other. No I/O, and nothing that
//! belongs to one kind of agent.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

pub mod state;

/// The agent's id of a session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub String);

/// The agent's id of a tool call. Unique in its session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ToolId(pub String);

/// The agent's id of a message. Pieces of a message have the same one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageId(pub String);

/// Our id of a permission request, never used twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PermissionId(pub u64);

impl PermissionId {
    /// Another one each time, whichever agent asks: after a restart what the interface knows of
    /// an old request must not fit a new one.
    pub fn new_one() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// What the user wants from the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Leads to `SessionStarted` or `Failed`.
    NewSession { cwd: PathBuf },
    /// As `NewSession`. The history comes first, as the usual events.
    LoadSession { id: SessionId, cwd: PathBuf },
    /// Leads to `Sessions` or `Failed`.
    ListSessions { cwd: Option<PathBuf> },
    /// Remove one that is not open. Leads to `Deleted` or `Failed`.
    DeleteSession { id: SessionId },
    /// Leads to one `Turn` with `Idle`, whatever happens.
    Prompt { session: SessionId, text: String },
    /// Run a command of the user, as a turn without the model. The model reads it with the
    /// next prompt. Ends as `Prompt` does.
    Run { session: SessionId, command: String },
    /// Give the agent another prompt while it works, to take it in at its next step.
    /// Leads to `Steered`, or to the end of the turn if the agent did not get to it.
    Steer {
        session: SessionId,
        id: SteerId,
        text: String,
    },
    /// Open a conversation beside this one, which knows what was said so far and changes
    /// nothing. From then on it is a session with this id, for `Prompt`, `Steer` and
    /// `Cancel`, and lasts until `Close`.
    OpenSide { session: SessionId, side: SessionId },
    /// Nobody looks at this session any more. What runs in it ends. Its history stays.
    Close { session: SessionId },
    /// Stop the turn. Open permission requests are cancelled.
    Cancel { session: SessionId },
    /// End this agent that works for the session, and nothing else.
    StopHelper { session: SessionId, tool: ToolId },
    AnswerPermission {
        request: PermissionId,
        answer: PermissionAnswer,
    },
    /// Leads to `Options` or `Failed`.
    SetOption {
        session: SessionId,
        option: String,
        value: String,
    },
}

/// Something that happened in the agent.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// The first event: the agent takes commands now.
    Ready {
        agent: AgentInfo,
        features: Features,
    },
    SessionStarted {
        session: SessionId,
    },
    Sessions(Vec<SessionSummary>),
    /// This session is not there any more.
    Deleted(SessionId),
    Turn {
        session: SessionId,
        state: TurnState,
    },
    /// A piece of a message.
    Text {
        session: SessionId,
        role: Role,
        message: Option<MessageId>,
        text: String,
    },
    /// A new tool call, or a change to one.
    Tool {
        session: SessionId,
        id: ToolId,
        patch: ToolPatch,
    },
    /// The whole plan, it replaces the one before.
    Plan {
        session: SessionId,
        entries: Vec<PlanEntry>,
    },
    /// The agent waits for `AnswerPermission`.
    Permission {
        session: SessionId,
        request: PermissionId,
        /// In a box, it is much larger than the others.
        ask: Box<PermissionAsk>,
    },
    /// All options, they replace the ones before.
    Options {
        session: SessionId,
        options: Vec<SessionOption>,
    },
    /// All commands, they replace the ones before.
    Commands {
        session: SessionId,
        commands: Vec<AgentCommand>,
    },
    /// The user wants to choose one of these places in the conversation.
    Places {
        session: SessionId,
        places: Vec<Place>,
    },
    Usage {
        session: SessionId,
        usage: Usage,
    },
    /// What became of a prompt from `Steer`.
    Steered {
        session: SessionId,
        id: SteerId,
        fate: Fate,
    },
    /// Something in the conversation of an agent that works for this one, in this tool.
    Helper {
        session: SessionId,
        tool: ToolId,
        event: Box<AgentEvent>,
    },
    /// What the running turn used, shortly before it ends.
    Tokens {
        session: SessionId,
        tokens: Tokens,
    },
    /// The title of the session, `None` clears it.
    Title {
        session: SessionId,
        title: Option<String>,
    },
    /// A command other than a prompt did not work.
    Failed {
        request: Request,
        message: String,
    },
    /// Something the user should know.
    Warning(String),
    /// Something for the log. Has no contents of messages, but it can have what the
    /// agent wrote to stderr.
    Log(String),
    /// The last event: the agent is gone.
    Closed(CloseReason),
}

impl AgentEvent {
    /// The session it belongs to, for those that belong to one.
    pub fn session(&self) -> Option<&SessionId> {
        match self {
            Self::SessionStarted { session }
            | Self::Turn { session, .. }
            | Self::Text { session, .. }
            | Self::Tool { session, .. }
            | Self::Plan { session, .. }
            | Self::Permission { session, .. }
            | Self::Options { session, .. }
            | Self::Commands { session, .. }
            | Self::Places { session, .. }
            | Self::Usage { session, .. }
            | Self::Tokens { session, .. }
            | Self::Steered { session, .. }
            | Self::Helper { session, .. }
            | Self::Title { session, .. } => Some(session),
            Self::Ready { .. }
            | Self::Sessions(_)
            | Self::Deleted(_)
            | Self::Failed { .. }
            | Self::Warning(_)
            | Self::Log(_)
            | Self::Closed(_) => None,
        }
    }
}

/// The commands that can lead to [`AgentEvent::Failed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    NewSession,
    LoadSession,
    ListSessions,
    DeleteSession,
    SetOption,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentInfo {
    pub name: String,
    pub version: Option<String>,
}

/// What the agent can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Features {
    pub load_session: bool,
    pub list_sessions: bool,
    /// It takes `DeleteSession`.
    pub delete_sessions: bool,
    /// It takes `Steer`.
    pub steer: bool,
    /// It takes `OpenSide`.
    pub side: bool,
    /// It takes `Run`.
    pub run: bool,
    /// It takes `StopHelper`.
    pub stop_helper: bool,
    /// Its `Tokens` are those of all requests of a turn, not only of the last one.
    pub all_tokens: bool,
}

/// What an agent does with a prompt that came while it works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// It does not want it now.
    Refused,
    /// It reads it at its next step, or with the next prompt if the turn is cancelled
    /// before that.
    Kept,
    /// The model reads it now.
    Taken,
}

/// Names a prompt that was given to the agent while it works.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SteerId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub cwd: PathBuf,
    pub title: Option<String>,
    /// ISO 8601.
    pub updated: Option<String>,
    /// In bytes, if the agent says so.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnState {
    Running,
    Idle(StopReason),
}

/// Why a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Done,
    MaxTokens,
    MaxRequests,
    Refused,
    Cancelled,
    /// A reason that yach does not know.
    Other(String),
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Agent,
    Thought,
}

/// A tool call, or a change to it. `None` is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolPatch {
    pub title: Option<String>,
    pub kind: Option<ToolKind>,
    pub status: Option<ToolStatus>,
    /// Replaces the content.
    pub content: Option<Vec<ToolContent>>,
    /// Output of a running tool, to be added. The content replaces it.
    pub live_output: Option<String>,
    pub locations: Option<Vec<Location>>,
    /// The arguments: names, and values as text.
    pub input: Option<Vec<(String, String)>>,
    /// What the arguments say that will change, when they are an edit. Those
    /// arguments are not in the input. Input and edits come together: when there is
    /// other input, an empty list takes the place of an old edit.
    pub edits: Option<Vec<Diff>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    /// Another agent does it, with a context of its own.
    Agent,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolContent {
    Text(String),
    Diff(Diff),
}

/// A change to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diff {
    pub path: String,
    /// `None` for a new file.
    pub old: Option<String>,
    pub new: String,
    /// The texts are a part of the file, and nobody knows which lines.
    pub is_part: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub path: String,
    pub line: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    pub text: String,
    pub state: PlanState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanState {
    Pending,
    Running,
    Completed,
}

/// A question to the user: may this tool run? Or something that the agent wants to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionAsk {
    pub tool: ToolId,
    /// What the agent says about the tool call here.
    pub details: ToolPatch,
    pub options: Vec<PermissionOption>,
    /// What the agent wants to know. The options are answers then, and the user can also
    /// write one. `None` for a permission, which takes nothing but its options.
    pub question: Option<String>,
    /// If it is not the agent itself that asks. `tool` is the helper then, and not changed.
    pub from: Option<Asker>,
}

/// A helper with a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asker {
    pub name: String,
    /// The call that needs the answer, in the conversation of the helper. When it ends nobody
    /// waits any more.
    pub call: ToolId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    pub kind: PermissionKind,
}

/// In the order the user sees them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PermissionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    /// yach does not know what it does, only its name tells.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAnswer {
    /// The id of one of the options.
    Option(String),
    /// The user's own words, only for a question.
    Text(String),
    Cancelled,
}

/// A setting of the session, such as the mode or the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOption {
    pub id: String,
    pub name: String,
    /// What it is for: `mode`, `model` and others.
    pub category: Option<String>,
    /// The value of the current choice.
    pub current: String,
    pub choices: Vec<Choice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

/// A slash command of the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    pub name: String,
    pub description: String,
    /// What to type after it.
    pub hint: Option<String>,
}

/// Where a conversation can go back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The prompt for the agent that goes there.
    pub command: String,
    pub name: String,
    pub detail: String,
    /// What the user has asked there, to ask it in another way.
    pub prompt: Option<String>,
}

impl Place {
    /// For who has no lists.
    pub fn list(places: &[Self]) -> String {
        let line = |place: &Self| {
            let (command, detail) = (&place.command, &place.detail);
            format!("- `{command}` ({}): {detail}\n", place.name.trim())
        };
        places.iter().map(line).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Usage {
    /// Tokens in the context.
    pub used: Option<u64>,
    /// Tokens that fit in the context.
    pub size: Option<u64>,
    pub cost: Option<Cost>,
    /// The tokens before the place that `/forget` goes back to, if the user has marked one.
    pub mark: Option<u64>,
}

/// The tokens of all requests to the model in a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tokens {
    pub total: u64,
    /// Those that the model wrote, thoughts too.
    pub written: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cost {
    pub amount: f64,
    pub currency: String,
}

/// Why the agent is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// We stopped it.
    Stopped,
    /// It ended by itself or did not follow the protocol.
    Failed {
        message: String,
        /// The last lines it wrote to stderr.
        stderr: Vec<String>,
    },
}
