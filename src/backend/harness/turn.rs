//! A session: it takes prompts, asks the model, runs what it calls, and goes on until the
//! model has nothing more to call.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::agent::{Helpers, that_can_start};
use super::client::{Client, Failure};
use super::compact::{self, Reason};
use super::context::{self, Context, LOST};
use super::image;
use super::mcp;
use super::model::Model;
use super::model::chat::{RawCall, Reply};
use super::models;
use super::permission::{self, Decision, Mode, Rules};
use super::places;
use super::repair;
use super::rewind::{History, Told};
use super::session::{self, Call, Entry, Extra, Journal};
use super::skills;
use super::tools::{
    self, Cancel, Intent, Job, Known, Need, Output, Place, TICK, ToolError, Tools, agent, ask,
    handover, plan, shell,
};
use super::{Answered, Basis, Common, Prompt, Session};
use crate::clock::today;
use crate::model::{
    AgentEvent, Fate, PermissionAnswer, PermissionAsk, PlanEntry, Role, SessionId, SteerId,
    StopReason, Tokens, ToolId, ToolKind, ToolPatch, ToolStatus, TurnState, Usage,
};

/// How long to wait for MCP servers without a word about it.
const SERVER_PATIENCE: Duration = Duration::from_secs(2);

/// Tokens of their tools from which the user should know about it.
const MANY_TOKENS: usize = 5000;

/// The same call with the same result: so many of the last ones, then the model is told,
/// and at the second number the turn ends.
const LAST_CALLS: usize = 10;
const SAME_TOLD: usize = 4;
const SAME_END: usize = 7;

/// It also ends when so many calls in a row were only a few different ones, each with the
/// same result: one that goes round in a circle does not look at what it is told.
const CIRCLE: usize = 30;

/// Larger circles: so many calls, and all of them the same again and again.
const LONGEST_CIRCLE: usize = 40;
const ROUNDS: usize = 3;
const CIRCLE_CALLS: usize = 4;

/// How often in a row the model is told that its answer was cut off.
const MAX_CUT: u32 = 2;

const CUT: &str = "[yach: your answer reached the limit of tokens before anything in it was \
                   complete, so nothing happened. Do it in smaller steps.]";
pub const CUT_CALL: &str = "Not run: your answer reached the limit of tokens, this call may not be \
                            complete. Do it in smaller steps.";
const IN_TEXT: &str = "[yach: you wrote a tool call as text, nothing ran. Call the tool itself.]";
const LOOP: &str = "[yach: this call gave the same result several times. Do something else, or \
                    the turn ends.]";

pub const PLAN: &str = "[yach: the user wants a plan first. Look at what you need, change nothing, and \
                    end with the plan.]";
/// The same if somebody else can build it.
pub const PLAN_FOR_OTHERS: &str = "[yach: the user wants a plan first. Look at what you need and change \
                               nothing. When the plan is complete give it to the tool hand_over. If \
                               you need to know something from the user first, ask.]";
/// Nobody is asked, so the work would end here if the model does not use the tool.
const HAND_OVER: &str = "[yach: if the plan is complete, give it to the tool hand_over now. If \
                         not, just say what is missing.]";
pub const PLAN_ENDS: &str = "[yach: files can be changed again.]";

pub const NO_SHELL: &str = "[yach: the user has turned the tool shell off. Do what you can with \
                            the other tools, and say which commands the user should run.]";
/// Only in the mode `auto`, where nobody waits for an answer. So often in a row at most.
const MAX_REMINDERS: u32 = 3;
const OPEN_STEPS: &str = "[yach: your plan still has open steps. Go on with them. If one cannot be \
                          done, or is not needed, change the plan and say why.]";
const QUESTION: &str = "[yach: the user is away and does not answer. If the work is done, say so and \
                        ask nothing. If not, decide yourself, note what you assumed, and go on.]";

pub const SHELL_AGAIN: &str = "[yach: the tool shell is there again.]";

/// The first words of a conversation on the side. The question follows.
pub const ASIDE: &str = "[yach: this is a side conversation now. The one before it goes on \
                         without you: another one does what was asked there, so do not go on with \
                         it. The user has a question by the way. Answer only that, and briefly. \
                         From here on you can only look: read, grep and find work, no other tool \
                         does.]";
const LOOKS: [&str; 3] = ["read", "grep", "find"];
const ONLY_LOOKS: &str = "Not run: in this side conversation only read, grep and find work, and \
                          only where no question is needed. Answer with what you know, and say what \
                          is missing.";
/// Who works with a file gets the instructions of its directories.
pub const FILES: [&str; 3] = ["read", "write", "edit"];
const NOT_ONCE: &str = "Nothing was done: use /once PROMPT or /once /skill NAME. It is taken out of the \
                        context when it is done.";
/// What `yach --version` prints. An editor has no other way to show it.
const BUILD: &str = concat!("yach ", env!("YACH_VERSION_LONG"));
const NOT_ASIDE: &str = "Not here: this command is for the main conversation.";

pub const JOBS_GONE: &str = "[yach: the program was started again. The jobs that ran in the background \
                         are not known any more. They have ended, unless the program crashed: \
                         then some may still run.]";

pub struct Turns {
    pub id: SessionId,
    pub session: Arc<Session>,
    pub common: Arc<Common>,
    pub client: Client,
    pub helpers: Helpers,
    pub place: Place,
    pub context: Context,
    pub journal: Journal,
    pub history: History,
    /// The bytes of the messages before the open mark.
    pub marked: Option<usize>,
    pub rules: Rules,
    pub next_tool: u64,
    /// The model knows that nothing may be changed.
    pub told_to_plan: bool,
    /// The user has said something or run a command.
    pub has_title: bool,
    /// Files with instructions that the model does not get.
    pub skipped: HashSet<PathBuf>,
    /// A model, and the size that its server did not take.
    pub refused: Option<(String, u64)>,
    /// The last one that the model wrote, and whether that was in this turn.
    pub plan: Vec<PlanEntry>,
    pub has_planned: bool,
    /// The user has agreed to build it now. Whether the builder sees only the plan.
    pub agreed: Option<bool>,
    /// The plan that is built.
    pub handed: Option<String>,
    /// This turn builds it. Later it can be done, or something else is.
    pub is_building: bool,
    /// When this turn has to be over.
    pub until: Option<Instant>,
    pub tools: Tools,
    /// The model thinks that it has the shell.
    pub knows_shell: bool,
    /// MCP servers that nobody has asked yet how it went.
    pub starting: Vec<(mcp::Entry, Receiver<Listed>)>,
    /// Those that are there, and what to say about them.
    pub servers: Vec<String>,
    /// A conversation on the side: it only looks, asks nothing, and is not kept.
    pub is_side: bool,
    /// Entries that wait until they can follow a prompt or the results of all calls.
    pub pending: Vec<Entry>,
}

/// The tools of a server.
pub type Listed = Result<Vec<mcp::Described>, mcp::Failure>;

/// A command that a session does itself, with what follows it.
pub enum Own<'a> {
    Project(&'a str),
    Compact(&'a str),
    Mark(&'a str),
    Forget(&'a str),
    Once(&'a str),
    Rewind(&'a str),
    Back(&'a str),
    Shell(&'a str),
    Jobs(&'a str),
    Mcp,
    Skills,
    Skill(&'a str),
    Version,
}

/// The command in a prompt, if it is one. In the transcript it is the user's.
pub fn own_command(prompt: &str) -> Option<Own<'_>> {
    let prompt = prompt.strip_prefix('/')?.trim_end();
    let (name, rest) = prompt.split_once(' ').unwrap_or((prompt, ""));
    let rest = rest.trim();
    // What follows is a prompt, so it may have several lines.
    let first = prompt.split_whitespace().next().unwrap_or_default();
    let after = prompt.strip_prefix(first).unwrap_or_default().trim();
    match first {
        super::SKILL => return Some(Own::Skill(after)),
        super::ONCE => return Some(Own::Once(after)),
        _ => {}
    }
    // The colon belongs to what follows, and that may have several lines.
    if let Some(rest) = prompt.strip_prefix(super::FORGET)
        && rest.starts_with([' ', ':'])
        && let Some((target, _)) = rest.split_once(':')
        && !target.contains('\n')
    {
        return Some(Own::Forget(rest.trim_start()));
    }
    match name {
        _ if rest.contains('\n') => None,
        super::PROJECT => Some(Own::Project(rest)),
        super::COMPACT => Some(Own::Compact(rest)),
        super::MARK => Some(Own::Mark(rest)),
        super::FORGET => Some(Own::Forget(rest)),
        super::REWIND => Some(Own::Rewind(rest)),
        super::BACK => Some(Own::Back(rest)),
        super::SHELL => Some(Own::Shell(rest)),
        super::JOBS => Some(Own::Jobs(rest)),
        super::MCP if rest.is_empty() => Some(Own::Mcp),
        super::SKILLS if rest.is_empty() => Some(Own::Skills),
        super::VERSION if rest.is_empty() => Some(Own::Version),
        _ => None,
    }
}

impl Turns {
    pub fn send(&self, event: AgentEvent) {
        self.client.send(event);
    }

    /// The model gets this, and the session keeps it.
    pub fn record(&mut self, entry: &Entry, keep_thoughts: bool) {
        self.context.add(entry, keep_thoughts);
        self.history.add(Arc::new(entry.clone()), keep_thoughts);
        if let Err(why) = self.journal.add(entry) {
            self.send(AgentEvent::Warning(why));
        }
    }

    /// What a conversation on the side starts with.
    pub fn publish(&self) {
        if !self.is_side {
            let basis = Basis {
                context: self.context.fork(),
                place: self.place.apart(),
                rules: self.rules.clone(),
                tools: self.tools.clone(),
                has_worked: self.client.has_worked,
            };
            self.session.lock().basis = Some(Arc::new(basis));
        }
    }

    fn user(&mut self, text: String) {
        // A session keeps its title when it goes back to the start.
        if !self.context.has_prompt() && !self.history.has_prompt() {
            self.title(&text);
        }
        self.record(&Entry::Prompt(text), true);
    }

    pub fn tell_shell(&mut self) {
        let has_shell = self.tools.has_shell;
        if has_shell != self.knows_shell {
            self.knows_shell = has_shell;
            self.note(if has_shell { SHELL_AGAIN } else { NO_SHELL });
        }
    }

    /// Tell the model when it may change files and run commands, if that is news.
    fn tell_mode(&mut self) {
        self.tell_shell();
        let is_plan = self.session.settings().mode == Mode::Plan;
        if is_plan != self.told_to_plan {
            self.told_to_plan = is_plan;
            if is_plan {
                self.handed = None;
                self.note(self.plan_note());
            } else {
                self.note(PLAN_ENDS);
            }
        }
        let day = today();
        if day != self.journal.day() {
            // Not in the instructions: they stay the same, for the server.
            let text = format!("[yach: today is {day} now.]");
            if !self.context.has(&text) {
                self.note(&text);
            }
        }
        self.tell_news(0);
    }

    pub fn plan_note(&self) -> &'static str {
        match self.common.builds() {
            Some(_) => PLAN_FOR_OTHERS,
            None => PLAN,
        }
    }

    /// What happened in the background. It follows the results of all calls.
    fn tell_news(&mut self, used: usize) {
        self.collect(used);
        let news = self.place.jobs.news();
        self.pending.extend(news.into_iter().map(Entry::Note));
    }

    fn note(&mut self, text: &str) {
        self.record(&Entry::Note(text.into()), true);
    }

    fn title(&mut self, prompt: &str) {
        self.has_title = true;
        self.send(AgentEvent::Title {
            session: self.id.clone(),
            title: Some(session::title(prompt)),
        });
    }

    /// Take in what was said before, and show it. The rest is what the user should know.
    pub fn replay(&mut self, entries: Vec<Entry>, keep_thoughts: bool) -> Vec<String> {
        let mut warnings = Vec::new();
        // Also what is turned off now.
        let everything = self.tools.everything();
        let mut tools = HashMap::new();
        // Of jobs: the calls, the last number, and whether the model thinks they run.
        let (mut jobs, mut started, mut runs) = (HashSet::new(), 0, false);
        // Helpers in the background, by their call: the task, and where they are shown.
        let mut helpers: HashMap<String, (String, ToolId)> = HashMap::new();
        let mut tasks = HashMap::new();
        let mut told = Told::new(&self.place);
        // After each entry. The context is made at the end: with many ways back it would be made
        // again for each of them.
        let mut plans: Vec<Arc<Vec<PlanEntry>>> = Vec::new();
        // What the server has counted, and whether the context was changed after that.
        let (mut used, mut is_changed) = (None, false);
        for entry in entries.into_iter().map(Arc::new) {
            match &*entry {
                Entry::Prompt(text) if !self.history.has_prompt() => self.title(text),
                Entry::Ran { command, .. } if !self.has_title => {
                    self.title(&format!("!{command}"));
                }
                _ => {}
            }
            // As it was when the answer came.
            let known = match &*entry {
                Entry::Answer { model, .. } => self.common.models.find(model),
                _ => None,
            };
            let known = known.and_then(|at| self.common.models.get(at));
            let keeps = known.map_or(keep_thoughts, |model| model.thoughts);
            if let Entry::Back { to, .. } = &*entry {
                let plan = to
                    .checked_sub(1)
                    .and_then(|at| plans.get(at.min(plans.len().checked_sub(1)?)));
                told.plan = plan.map_or_else(Vec::new, |plan| plan.to_vec());
            }
            self.history.add(Arc::clone(&entry), keeps);
            told.add(&entry, &everything);
            if self.plan != told.plan {
                self.set_plan(told.plan.clone());
            }
            plans.push(match plans.last() {
                Some(last) if **last == told.plan => Arc::clone(last),
                _ => Arc::new(told.plan.clone()),
            });
            match Arc::unwrap_or_clone(entry) {
                Entry::Prompt(text) => self.text(Role::User, text),
                // The user has not seen it then either.
                Entry::Note(text) if text == JOBS_GONE => runs = false,
                Entry::Note(_) => {}
                // The result of the call has its name.
                Entry::Image(_) | Entry::Unseen | Entry::Mark { .. } | Entry::Lost => {}
                Entry::Back { title, note, .. } => {
                    (used, is_changed) = (None, true);
                    let id = self.aside(&title);
                    self.ended(&id, note, false);
                }
                Entry::Cleared { .. } => {
                    (used, is_changed) = (None, true);
                    let id = self.aside(compact::CLEARED);
                    self.ended(&id, String::new(), false);
                }
                Entry::Summary { text, .. } => {
                    (used, is_changed) = (None, true);
                    let id = self.aside(match text.starts_with(compact::HANDED) {
                        true => compact::ONLY_PLAN,
                        false => compact::SUMMARY,
                    });
                    self.ended(&id, text, false);
                }
                Entry::Ran {
                    command,
                    text,
                    failed,
                } => {
                    self.text(Role::User, format!("!{command}"));
                    let id = self.show_run(&command);
                    self.ended(&id, text, failed);
                }
                Entry::Project { dir, added } => {
                    self.place.others.retain(|other| *other != dir);
                    if added {
                        self.place.others.push(dir);
                    }
                }
                Entry::Answer {
                    text,
                    thoughts,
                    calls,
                    used: now,
                    ..
                } => {
                    used = now.or(used);
                    self.text(Role::Thought, thoughts);
                    self.text(Role::Agent, text);
                    for call in calls {
                        let id = self.tool_id();
                        let known = everything.known(&call.name, &call.arguments);
                        if call.name == agent::NAME {
                            tasks.insert(call.id.clone(), agent::task_in(&call.arguments));
                        }
                        if is_background(&known) {
                            jobs.insert(call.id.clone());
                        }
                        self.tool_event(&id, self.announced(&call.name, &call.arguments, &known));
                        if let Some(plan) = handover::plan_in(&call.name, &call.arguments) {
                            self.text(Role::Agent, plan);
                        }
                        tools.insert(call.id, id);
                    }
                }
                Entry::Helper {
                    id, text, failed, ..
                } => {
                    if let Some((_, id)) = helpers.remove(&id) {
                        self.ended(&id, text, failed);
                    }
                }
                Entry::Result { id, text, .. } if text.starts_with(agent::STARTED) => {
                    started = agent::number_in(&text).unwrap_or(0).max(started);
                    if let (Some(task), Some(tool)) = (tasks.remove(&id), tools.remove(&id)) {
                        helpers.insert(id, (task, tool));
                    }
                }
                Entry::Result { id, text, failed } => {
                    if jobs.remove(&id) && !failed {
                        started = agent::number_in(&text).unwrap_or(0).max(started + 1);
                        runs = true;
                    }
                    if let Some(id) = tools.remove(&id) {
                        self.ended(&id, text, failed);
                    }
                }
            }
        }
        self.go_to(self.history.len());
        for (id, (task, tool)) in helpers {
            self.ended(&tool, agent::GONE.into(), true);
            self.pending.push(Entry::Helper {
                id,
                task,
                text: agent::GONE.into(),
                failed: true,
            });
        }
        self.place.jobs.skip(started);
        if runs {
            self.pending.push(Entry::Note(JOBS_GONE.into()));
        }
        // What is turned off stays off. To turn it on is up to the user each time, as with
        // the mode.
        self.set_shell(self.tools.has_shell && self.knows_shell);
        self.find_marked();
        for id in self.context.open().to_vec() {
            let entry = Entry::Result {
                id: id.clone(),
                text: LOST.into(),
                failed: true,
            };
            self.record(&entry, keep_thoughts);
            if let Some(id) = tools.remove(&id) {
                self.ended(&id, LOST.into(), true);
            }
        }
        // Their results were in a line that nobody can read.
        for id in tools.into_values() {
            self.ended(&id, LOST.into(), true);
        }
        let model = self.common.models.get(self.session.settings().model);
        // Without a count there may still be a mark to show.
        let used =
            used.or_else(|| (is_changed || self.marked.is_some()).then(|| self.context.size()));
        self.usage(used, model.and_then(|model| model.context));
        for dir in std::mem::take(&mut self.place.others) {
            // As it is now: it may have become a link, or be gone.
            if dir.canonicalize().is_ok_and(|real| real == dir) {
                if !self.place.configured.contains(&dir) {
                    warnings.push(format!("this session works in {} too", dir.display()));
                }
                self.place.others.push(dir);
            } else {
                warnings.push(format!("the project {} is gone", dir.display()));
            }
        }
        warnings
    }

    /// A message of its own.
    fn text(&mut self, role: Role, text: String) {
        self.client.next_message += 1;
        if !text.is_empty() {
            self.send(AgentEvent::Text {
                session: self.id.clone(),
                role,
                message: Some(self.client.message()),
                text,
            });
        }
    }

    pub fn tool_id(&mut self) -> ToolId {
        self.next_tool += 1;
        ToolId(format!("t{}", self.next_tool))
    }

    /// Work until the session is closed.
    pub fn run(mut self) {
        while let Some(prompt) = self.session.next_prompt() {
            let Prompt {
                before,
                text,
                is_run,
                cancel,
            } = prompt;
            self.send(AgentEvent::Turn {
                session: self.id.clone(),
                state: TurnState::Running,
            });
            let mut tokens = Tokens::default();
            let has_kept = !before.is_empty();
            self.take(before);
            let mut command = own_command(&text).filter(|_| !is_run);
            // What is left of it is a prompt or a skill, and it goes back to here in the end.
            let mut once = None;
            if let Some(Own::Once(rest)) = command
                && !self.is_side
            {
                let inner = own_command(rest);
                if !rest.is_empty() && matches!(inner, None | Some(Own::Skill(_))) {
                    once = Some((rest, self.history.len()));
                    command = inner;
                }
            }
            // A skill is a prompt with more behind it, unless there is no such skill.
            let skill = match command {
                Some(Own::Skill(rest)) if !self.is_side => Some(self.skill(rest)),
                _ => None,
            };
            if !is_run
                && !matches!(
                    command,
                    Some(
                        Own::Project(_)
                            | Own::Shell(_)
                            | Own::Jobs(_)
                            | Own::Skills
                            | Own::Version
                            | Own::Mark(_)
                            | Own::Rewind(_)
                            | Own::Back(_)
                    )
                )
            {
                self.wait_for_servers(&cancel);
            }
            // The prompts that wait for an answer can be gone, or are not the last ones.
            let goes_back = matches!(
                command,
                Some(Own::Forget(_) | Own::Rewind(_) | Own::Back(_))
            );
            let done = if is_run {
                Some(self.run_for_user(&text, &cancel))
            } else if let Some(command) = command.filter(|_| !matches!(skill, Some(Ok(_)))) {
                let (said, reason) = match command {
                    _ if self.is_side => (NOT_ASIDE.into(), StopReason::Done),
                    Own::Project(rest) => (self.project(rest), StopReason::Done),
                    Own::Mcp => (self.about_servers(), StopReason::Done),
                    Own::Skills => (self.about_skills(), StopReason::Done),
                    Own::Version => (BUILD.into(), StopReason::Done),
                    Own::Skill(_) => {
                        let why = skill.and_then(Result::err).unwrap_or_default();
                        (format!("Nothing was done: {why}."), StopReason::Done)
                    }
                    Own::Shell(what) => (self.shell(what), StopReason::Done),
                    Own::Jobs(what) => (self.jobs(what), StopReason::Done),
                    Own::Mark(rest) => (self.mark(rest), StopReason::Done),
                    Own::Rewind(rest) => (self.rewind(rest), StopReason::Done),
                    Own::Forget(rest) => self.forget_part(rest, &cancel, &mut tokens),
                    Own::Back(rest) => (self.undo_back(rest), StopReason::Done),
                    Own::Once(_) => (NOT_ONCE.into(), StopReason::Done),
                    Own::Compact(focus) => self.compact_now(focus, &cancel, &mut tokens),
                };
                self.text(Role::Agent, said);
                Some(reason)
            } else {
                self.user(once.map_or(text.as_str(), |(rest, _)| rest).into());
                if let Some(Ok(skill)) = skill {
                    self.note(&skill);
                }
                None
            };
            // The user has seen something in this session, so it can be opened again.
            if done.is_some()
                && let Err(why) = self.journal.keep()
            {
                self.send(AgentEvent::Warning(why));
            }
            let is_command = done.is_some();
            // A command needs no model, but prompts that were kept wait for an answer.
            let is_all = !has_kept || goes_back || cancel.is_cancelled();
            let reason =
                if let Some(reason) = done.filter(|reason| is_all || *reason != StopReason::Done) {
                    self.session.end_turn(false);
                    reason
                } else {
                    self.wait_for_servers(&cancel);
                    self.tell_mode();
                    self.flush();
                    loop {
                        let reason = self.turn(&cancel, &mut tokens);
                        // After a good end none runs. But the next turn has another cancel.
                        self.stop_helpers();
                        self.is_building = false;
                        // Their answers are not lost if this was the last turn.
                        self.flush();
                        let more = std::mem::take(&mut self.helpers.tokens);
                        tokens.total += more.total;
                        tokens.written += more.written;
                        // Prompts that came with the last answer go on in the same turn.
                        let goes_on = reason == StopReason::Done && !cancel.is_cancelled();
                        if self.session.end_turn(goes_on) {
                            break reason;
                        }
                        self.take_steers();
                        self.tell_mode();
                        self.flush();
                    }
                };
            if let Some((_, start)) = once.filter(|_| !is_command) {
                self.end_once(start, &reason);
            }
            self.publish();
            if reason != StopReason::Cancelled {
                // Nothing goes on by itself: they are the next prompt.
                for (id, _) in self.session.take_steers() {
                    self.steered(id, Fate::Refused);
                }
            }
            if tokens.total > 0 {
                self.send(AgentEvent::Tokens {
                    session: self.id.clone(),
                    tokens,
                });
            }
            self.send(AgentEvent::Turn {
                session: self.id.clone(),
                state: TurnState::Idle(reason),
            });
        }
    }

    /// The skill that the user wants, for the model. The error is for the user.
    fn skill(&self, rest: &str) -> Result<String, String> {
        let name = rest.split_whitespace().next();
        let name = name.ok_or("use /skill NAME, and after it what to do. /skills lists them")?;
        let projects = std::iter::once(&self.place.cwd).chain(&self.place.others);
        let mut dirs = Vec::new();
        for project in projects.clone() {
            dirs.extend(context::skill_dirs(project));
        }
        dirs.extend_from_slice(&self.common.user.skills);
        let why_not = |path: &Path| {
            // The user's own may be links to anywhere.
            let mut own = self.common.user.skills.iter();
            if own.any(|dir| path.starts_with(dir)) {
                return None;
            }
            let has_it =
                |dir: &&PathBuf| context::skill_dirs(dir).iter().any(|d| path.starts_with(d));
            let project = projects.clone().find(has_it).unwrap_or(&self.place.cwd);
            context::skill_leads_out(path, project, &self.place)
        };
        let path = skills::named(name, &dirs, &why_not)?;
        let text = skills::text(&path)?;
        Ok(format!(
            "[yach: with /skill the user has chosen the skill {name}, from {}. Do what it says, \
             now. What follows its name is for it. Paths in it start at its directory.]\n\n{}",
            path.display(),
            text.trim()
        ))
    }

    fn show_run(&mut self, command: &str) -> ToolId {
        let id = self.tool_id();
        let mut intent = Intent::new(command.into(), Need::Nothing);
        if command.contains('\n') {
            // The title has only one line.
            intent.input.push(("command".into(), command.into()));
        }
        let patch = ToolPatch {
            status: Some(ToolStatus::Running),
            ..details(ToolKind::Execute, &intent)
        };
        self.tool_event(&id, patch);
        id
    }

    /// A command that the user has typed. The model is not asked, it reads this with the next
    /// prompt.
    fn run_for_user(&mut self, command: &str, cancel: &Cancel) -> StopReason {
        let command = command.trim();
        if self.is_side || command.is_empty() {
            let text = if self.is_side {
                NOT_ASIDE
            } else {
                "Nothing was run: the command comes after the !, as in !git status."
            };
            self.text(Role::Agent, text.into());
            return StopReason::Done;
        }
        if !self.has_title {
            self.title(&format!("!{command}"));
        }
        let id = self.show_run(command);
        let live = |text| {
            let patch = ToolPatch {
                live_output: Some(text),
                ..ToolPatch::default()
            };
            self.tool_event(&id, patch);
        };
        let job = Job {
            cancel,
            place: &self.place,
            live: &live,
            is_called: &|| false,
        };
        let (mut text, failed) = match shell::run_for_user(command, &job) {
            Ok(output) => (output.text, output.is_stopped),
            Err(ToolError(why)) => (why, true),
        };
        let model = self.common.models.get(self.session.settings().model);
        let room = model.map_or(usize::MAX, |model| compact::room(&model).result());
        tools::limit(&mut text, room);
        self.ended(&id, text.clone(), failed);
        self.record(
            &Entry::Ran {
                command: command.into(),
                text,
                failed,
            },
            true,
        );
        match cancel.is_cancelled() {
            true => StopReason::Cancelled,
            false => StopReason::Done,
        }
    }

    /// The model works with this file. The directories that it is in can have instructions
    /// that it does not have yet. At most so many bytes of all.
    fn meet(&mut self, path: &Path, most: usize, cancel: &Cancel) {
        let is_known = |heading: &str| {
            let waits =
                |entry: &Entry| matches!(entry, Entry::Note(text) if text.contains(heading));
            self.context.has(heading) || self.pending.iter().any(waits)
        };
        let (notes, warnings) = met(
            path,
            most,
            &self.place,
            &mut self.skipped,
            &is_known,
            cancel,
        );
        for text in warnings {
            self.send(AgentEvent::Warning(text));
        }
        self.pending.extend(notes.into_iter().map(Entry::Note));
    }

    /// The answer to `/compact`.
    fn compact_now(
        &mut self,
        focus: &str,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> (String, StopReason) {
        let model = match self.model(cancel) {
            Ok(model) => model,
            Err(why) => return (String::new(), why.into()),
        };
        // Without a title there are only notes, and nothing was said.
        let compacted = match self.has_title {
            true => self.compact(&model, Reason::User(focus), cancel, tokens),
            false => Ok(false),
        };
        match compacted {
            Ok(true) => (String::new(), StopReason::Done),
            Ok(false) => {
                let size = self.context.size();
                let text = format!(
                    "Nothing was left out: the conversation has only about {size} tokens, and \
                     the last ones always stay."
                );
                (text, StopReason::Done)
            }
            Err(why) => (String::new(), why.into()),
        }
    }

    // ----- MCP servers -----

    /// All at once, each in a thread of its own.
    pub fn start_servers(&mut self, entries: Vec<mcp::Entry>) {
        for entry in entries {
            let (sender, listed) = mpsc::channel();
            let servers = Arc::clone(&self.common.servers);
            let (one, place) = (entry.clone(), self.place.apart());
            thread::spawn(move || {
                // Nobody has to cancel it: it has a limit, and ends when the servers do.
                let _ = sender.send(servers.list(&one, &place, &Cancel::default()));
            });
            self.starting.push((entry, listed));
        }
    }

    /// The tools are at the start of a request, so all of them have to be known before the
    /// first one.
    fn wait_for_servers(&mut self, cancel: &Cancel) {
        if self.starting.is_empty() {
            return;
        }
        let start = Instant::now();
        let mut has_told = false;
        let mut size = 0;
        while let Some((entry, listed)) = self.starting.first() {
            let listed = match listed.recv_timeout(TICK) {
                Ok(listed) => listed,
                Err(RecvTimeoutError::Disconnected) => Err(mcp::Failure::Cancelled),
                Err(RecvTimeoutError::Timeout) => {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if !has_told && start.elapsed() > SERVER_PATIENCE {
                        has_told = true;
                        let text = format!("waiting for the MCP server {:?}", entry.name);
                        self.send(AgentEvent::Warning(text));
                    }
                    continue;
                }
            };
            let (entry, _) = self.starting.remove(0);
            let name = &entry.name;
            match listed {
                Ok(described) => {
                    let all = described.len();
                    let (tools, warnings) =
                        tools::mcp::tools(&entry, described, &self.common.servers);
                    for text in warnings {
                        self.send(AgentEvent::Warning(text));
                    }
                    let mut names = Vec::new();
                    for tool in tools {
                        let (one, bytes) = (tool.name().to_string(), tool.size());
                        if self.tools.add(tool) {
                            size += bytes;
                            names.push(one);
                        } else {
                            self.send(AgentEvent::Warning(format!(
                                "the tool {one:?} of the MCP server {name:?} is not used: another \
                                 tool has the same name for the model"
                            )));
                        }
                    }
                    let (count, names) = (names.len(), names.join(", "));
                    self.servers
                        .push(format!("- {name}, {count} of {all} tools: {names}"));
                }
                Err(why) => {
                    let why = why.to_string();
                    self.servers.push(format!("- {name}: not used, {why}"));
                    let text = format!("the MCP server {name:?} is not used: {why}");
                    self.send(AgentEvent::Warning(text));
                }
            }
        }
        if size / 4 > MANY_TOKENS {
            self.send(AgentEvent::Warning(format!(
                "the tools of the MCP servers take about {} tokens of every request. \"tools\" of \
                 a server in the configuration says which ones to use",
                size / 4
            )));
        }
        self.context.set_tools(self.tools.declared());
    }

    fn about_servers(&self) -> String {
        if self.servers.is_empty() {
            return "There is no MCP server. \"mcpServers\" in the configuration has them.".into();
        }
        self.servers.join("\n")
    }

    /// The answer to `/skills`, from what is there now.
    fn about_skills(&self) -> String {
        // Of a project that was just added it learns with the next prompt.
        let is_waiting = |line: &str| {
            self.pending
                .iter()
                .any(|e| matches!(e, Entry::Note(text) if text.contains(line)))
        };
        let is_known = |line: &str| self.context.has(line) || is_waiting(line);
        let of = |what, dir: &Path| {
            let why_not = |file: &Path| context::skill_leads_out(file, dir, &self.place);
            skills::describe(what, &context::skill_dirs(dir), &why_not, is_known)
        };
        let mut all = vec![of("Of this project", &self.place.cwd)];
        for dir in &self.place.others {
            all.push(of("Of a project that was added", dir));
        }
        all.push(skills::describe(
            "Yours, for all projects",
            &self.common.user.skills,
            &|_| None,
            is_known,
        ));
        all.retain(|text| !text.is_empty());
        if all.is_empty() {
            all.push("There are no skills.\n".into());
        }
        all.push(
            "yach looks in .agents/skills of the project and of the directories above it in the \
             same repository, in ~/.agents/skills and in ~/.claude/skills. A skill is a directory \
             in there with a file SKILL.md."
                .into(),
        );
        all.join("\n")
    }

    // ----- the shell -----

    /// The answer to `/shell`.
    fn shell(&mut self, what: &str) -> String {
        let is = match (what, self.tools.has_shell) {
            ("on" | "off", now) if now == (what == "on") => "The shell is already",
            ("on" | "off", _) => {
                self.set_shell(what == "on");
                // At once: when the session is opened again it stays like that.
                self.tell_shell();
                "The shell is now"
            }
            ("", _) => "The shell is",
            _ => return "Nothing was changed: use /shell, /shell on or /shell off.".into(),
        };
        if self.tools.has_shell {
            format!("{is} on: the model can run any command that you or the mode allow.")
        } else {
            let jobs = match self.place.jobs.running() {
                0 => "",
                _ => " What runs in the background goes on, /jobs can stop it.",
            };
            // Of the configuration. yach does not know what they do.
            let others = match self.tools.has_others() || !self.starting.is_empty() {
                true => " Your own tools and the MCP servers stay, and can run programs.",
                false => "",
            };
            format!(
                "{is} off: the model has only tools whose paths yach checks, and no commands of \
                 its own.{others}{jobs}"
            )
        }
    }

    /// The answer to `/jobs`.
    fn jobs(&self, what: &str) -> String {
        let jobs = &self.place.jobs;
        let number = what.strip_prefix("stop ").map(|id| id.trim().parse());
        match (what, number) {
            ("", _) => jobs.to_string(),
            (_, Some(Ok(id))) => jobs.stop(id).unwrap_or_else(|why| why),
            _ => "Nothing was stopped: use /jobs or /jobs stop NUMBER.".into(),
        }
    }

    fn set_shell(&mut self, is_on: bool) {
        if self.tools.has_shell != is_on {
            self.tools.has_shell = is_on;
            self.context.set_tools(self.tools.declared());
        }
    }

    // ----- projects -----

    /// The answer to `/project`.
    fn project(&mut self, command: &str) -> String {
        let (what, dir) = command.split_once(' ').unwrap_or((command, ""));
        let done = match (what, dir.trim()) {
            ("", _) => Ok(self.projects()),
            ("add", dir @ ("" | "/")) | ("remove", dir @ "") => {
                Err(format!("{dir:?} is no directory to {what}"))
            }
            ("add", dir) => {
                places::given(dir, &self.place.cwd).and_then(|dir| self.add_project(&dir))
            }
            ("remove", dir) => self.remove_project(dir),
            _ => Err("use /project, /project add DIR or /project remove DIR".into()),
        };
        done.unwrap_or_else(|why| format!("Nothing was changed: {why}."))
    }

    fn projects(&self) -> String {
        let mut out = format!("- {}, where commands start", self.place.cwd.display());
        if self.place.is_home {
            out.push_str(". It has your home directory, so its files need a yes");
        }
        for dir in &self.place.others {
            out.push_str(&format!("\n- {}", dir.display()));
        }
        out
    }

    /// Work in this directory too. It has no links in its path.
    fn add_project(&mut self, dir: &Path) -> Result<String, String> {
        if places::has_home(dir) {
            let dir = dir.display();
            return Err(format!(
                "{dir} has your home directory, that would allow everything"
            ));
        }
        if self.place.projects().any(|known| dir.starts_with(known)) {
            return Err(format!("{} is in a project already", dir.display()));
        }
        self.place.others.push(dir.into());
        let (texts, warnings) = context::of_project(dir, &self.place);
        for text in warnings {
            self.send(AgentEvent::Warning(text));
        }
        let dir = dir.to_path_buf();
        let note = format!(
            "[yach: the user added the project {}. You may work in it as in the first one. \
             Commands still start in {}.]\n{texts}",
            dir.display(),
            self.place.cwd.display(),
        );
        let said = format!(
            "Added {}. /project remove takes it away again.",
            dir.display()
        );
        self.pending.extend([
            Entry::Project { dir, added: true },
            Entry::Note(note.trim_end().into()),
        ]);
        self.flush();
        Ok(said)
    }

    fn remove_project(&mut self, given: &str) -> Result<String, String> {
        // One that is gone can be removed too.
        let real = places::given(given, &self.place.cwd).unwrap_or_else(|_| given.into());
        let others = &mut self.place.others;
        let Some(at) = others.iter().position(|dir| *dir == real) else {
            return Err(if real == self.place.cwd {
                "the first project stays".into()
            } else {
                format!("{given} was not added")
            });
        };
        let dir = others.remove(at);
        let note = format!(
            "[yach: {} is no project any more. Its files need a yes of the user again.]",
            dir.display()
        );
        let said = format!(
            "Removed {} from this session. No file was deleted, and the model still knows what \
             it has read there.",
            dir.display()
        );
        self.pending
            .extend([Entry::Project { dir, added: false }, Entry::Note(note)]);
        self.flush();
        Ok(said)
    }

    /// Write what waits, where it fits: not between a call and its result.
    pub fn flush(&mut self) {
        if self.context.open().is_empty() {
            for entry in std::mem::take(&mut self.pending) {
                self.record(&entry, true);
            }
        }
    }

    pub fn take_steers(&mut self) {
        let steers = self.session.take_steers();
        self.take(steers);
    }

    fn take(&mut self, steers: Vec<(SteerId, String)>) {
        for (id, text) in steers {
            self.user(text);
            self.steered(id, Fate::Taken);
        }
    }

    fn steered(&self, id: SteerId, fate: Fate) {
        self.send(AgentEvent::Steered {
            session: self.id.clone(),
            id,
            fate,
        });
    }

    fn turn(&mut self, cancel: &Cancel, tokens: &mut Tokens) -> StopReason {
        self.has_planned = false;
        self.is_building = false;
        // The user has stopped the last turn before the plan was built.
        if self.agreed.take().is_some() {
            self.handed = None;
        }
        // The server may have more room by now.
        self.refused = None;
        let (mut has_worked, mut reminders) = (false, 0);
        let mut last = VecDeque::new();
        let (mut cut, mut told_in_text) = (0, false);
        // In the mode auto, and in the others.
        let (mut alone, mut watched) = (0, 0);
        let start = Instant::now();
        loop {
            let settings = self.session.settings();
            let (limit, steps) = match settings.mode {
                Mode::Auto => (self.common.auto_steps, &mut alone),
                Mode::Plan | Mode::Ask | Mode::Edit => (Some(self.common.max_steps), &mut watched),
            };
            let time = self
                .common
                .auto_time
                .filter(|_| settings.mode == Mode::Auto);
            self.until = time.map(|time| start + time);
            if self.until.is_some_and(|until| Instant::now() >= until) {
                return StopReason::Other("the time for a turn in the mode auto is over".into());
            }
            if limit.is_some_and(|limit| *steps >= limit) {
                return StopReason::MaxRequests;
            }
            *steps += 1;
            let model = match self.model(cancel) {
                Ok(model) => model,
                Err(why) => return why.into(),
            };
            let model = &model;
            self.publish();
            let reply = match self.next_answer(model, cancel, tokens) {
                Ok(reply) => reply,
                Err(why) => return why.into(),
            };
            if let Some(count) = reply.count {
                tokens.total += count.read + count.written;
                tokens.written += count.written;
                // The answer is not in the context yet.
                let mark = self
                    .marked
                    .map(|bytes| self.context.start(count.read, bytes));
                self.tell_usage(Some(count.read + count.written), model.context, mark);
            }
            if reply.calls.is_empty() {
                self.record(&entry(&reply, Vec::new(), model), model.thoughts);
                if reply.is_cut() {
                    cut += 1;
                    if !reply.text.is_empty() || cut > MAX_CUT {
                        return StopReason::MaxTokens;
                    }
                    self.note(CUT);
                } else if !told_in_text && repair::is_call_in_text(&reply.text, &self.tools.names())
                {
                    told_in_text = true;
                    self.note(IN_TEXT);
                } else if reply.finish.as_deref() == Some("content_filter") {
                    return StopReason::Refused;
                } else {
                    // Their answers are why it has started them.
                    if self.wait_for_helpers(cancel) {
                        continue;
                    }
                    if cancel.is_cancelled() {
                        return StopReason::Cancelled;
                    }
                    if reply.text.is_empty() {
                        self.send(AgentEvent::Warning("the model gave an empty answer".into()));
                    }
                    let reminder = match reminders {
                        0 => self.has_to_hand_over(has_worked).then_some(HAND_OVER),
                        _ => None,
                    };
                    let reminder = reminder.or_else(|| self.reminder(&reply.text, has_worked));
                    let Some(reminder) = reminder.filter(|_| reminders < MAX_REMINDERS) else {
                        return StopReason::Done;
                    };
                    reminders += 1;
                    self.note(reminder);
                }
                continue;
            }
            cut = 0;
            (has_worked, reminders) = (true, 0);
            self.calls(&reply, model, cancel, &mut last);
            if cancel.is_cancelled() {
                return StopReason::Cancelled;
            }
            if let Some(only_plan) = self.agreed.take() {
                self.build(only_plan);
                last.clear();
            }
            if repeats(&last) {
                return StopReason::Other("the model repeats the same call".into());
            }
            if self.session.has_steers() {
                self.take_steers();
                self.tell_mode();
                self.flush();
            }
        }
    }

    /// Why the work is not done yet although the model has ended it. Only for `auto`: in the
    /// other modes the user is there to say so.
    fn reminder(&self, text: &str, has_worked: bool) -> Option<&'static str> {
        if self.session.settings().mode != Mode::Auto || self.session.has_steers() {
            return None;
        }
        // A plan from before may be about something else.
        if self.has_planned && plan::open(&self.plan) > 0 {
            return Some(OPEN_STEPS);
        }
        // An answer such as "How can I help?" is fine.
        let end = text.trim_end_matches(|c: char| c.is_whitespace() || "*_\"')".contains(c));
        (has_worked && end.ends_with(['?', '\u{ff1f}'])).then_some(QUESTION)
    }

    /// The model has looked around and ended without the tool, though nobody will be asked.
    fn has_to_hand_over(&self, has_worked: bool) -> bool {
        let is_plan = self.session.settings().mode == Mode::Plan;
        let can = self.common.builds().is_some() && self.common.hands_over;
        is_plan && can && has_worked && !self.is_side && !self.session.has_steers()
    }

    /// The plan is ready: ask the user whether it is built now.
    fn hand_over(
        &mut self,
        id: &ToolId,
        args: &Value,
        intent: &Intent,
        cancel: &Cancel,
    ) -> Result<Output, ToolError> {
        let mut next = self.session.settings();
        let builds = self.common.builds().filter(|_| next.mode == Mode::Plan);
        let builds = builds.ok_or_else(|| {
            let text = "This is only for the plan mode, and that is over. Do the work yourself.";
            ToolError(text.into())
        })?;
        if self.agreed.is_some() {
            return Err(ToolError("The user has agreed to a plan already.".into()));
        }
        next.enter(builds, &self.common);
        let model = self.common.models.get(next.model);
        let fits = model
            .as_ref()
            .is_none_or(|model| !self.context.is_full(compact::room(model)));
        let plan = handover::plan(args).to_string();
        self.text(Role::Agent, plan.clone());
        let only_plan = if self.common.hands_over {
            !fits
        } else {
            let name = model.map(|model| model.name.clone()).unwrap_or_default();
            let mode = builds.name();
            let question = PermissionAsk {
                tool: id.clone(),
                details: details(ToolKind::Other, intent),
                options: handover::options(fits),
                question: Some(format!("Build this with {name}, in the mode {mode}?")),
                from: None,
            };
            let answer = match self.ask_user(question, cancel) {
                Answered::By(answer) => answer,
                Answered::Nobody => PermissionAnswer::Cancelled,
            };
            if cancel.is_cancelled() {
                return Err(ToolError("No answer: the user stopped the turn.".into()));
            }
            match handover::answer(answer) {
                Ok(only_plan) => only_plan,
                Err(text) => return Ok(Output::text(text)),
            }
        };
        self.agreed = Some(only_plan);
        self.handed = Some(plan);
        Ok(Output::text(handover::AGREED.into()))
    }

    /// Change to the mode that builds, and to its model. All calls have their results.
    fn build(&mut self, only_plan: bool) {
        let mut state = self.session.lock();
        // The user may have changed it while the question was open.
        if let Some(mode) = self
            .common
            .builds()
            .filter(|_| state.chosen.mode == Mode::Plan)
        {
            state.chosen.enter(mode, &self.common);
            self.send(super::options(&self.common, &self.id, &state.chosen));
        }
        let model = self.common.models.get(state.chosen.model);
        drop(state);
        self.is_building = true;
        self.tell_mode();
        match model {
            Some(model) if only_plan => self.leave_only_plan(&model),
            _ => self.note(&format!("[yach: {}]", compact::BUILD)),
        }
    }

    pub fn set_plan(&mut self, plan: Vec<PlanEntry>) {
        self.plan = plan;
        self.has_planned = true;
        self.send(AgentEvent::Plan {
            session: self.id.clone(),
            entries: self.plan.clone(),
        });
    }

    pub fn usage(&self, used: Option<u64>, size: Option<u64>) {
        let now = used.unwrap_or_else(|| self.context.size());
        let mark = self.marked.map(|bytes| self.context.start(now, bytes));
        self.tell_usage(used, size, mark);
    }

    fn tell_usage(&self, used: Option<u64>, size: Option<u64>, mark: Option<u64>) {
        self.send(AgentEvent::Usage {
            session: self.id.clone(),
            usage: Usage {
                used,
                size,
                cost: None,
                mark,
            },
        });
    }

    // ----- the model -----

    /// The one that the user has chosen, and as much as it should think.
    pub fn model(&self, cancel: &Cancel) -> Result<Model, Failure> {
        let chosen = self.session.settings();
        let mut model = self.ready(chosen.model, cancel)?;
        model.refused = self.refused_by(&model);
        Ok(model.with_effort(chosen.effort.as_deref()))
    }

    /// The size that this model has refused.
    pub fn refused_by(&self, model: &Model) -> Option<u64> {
        let refused = self.refused.as_ref();
        refused
            .filter(|(name, _)| *name == model.name)
            .map(|(_, size)| *size)
    }

    /// A model that can be asked: its server may have to say first what it has.
    pub fn ready(&self, index: usize, cancel: &Cancel) -> Result<Model, Failure> {
        let models = &self.common.models;
        let known = || models.get(index);
        let mut model = known().ok_or_else(|| Failure::Final("there is no model".into()))?;
        if model.id.is_empty() {
            // The server may be there now, or have only one.
            let list = models::list(&model, || cancel.is_cancelled());
            let list = list.ok_or(Failure::Cancelled)?;
            let list = list.map_err(|why| {
                let hint = "Or write \"model\" into the configuration";
                Failure::Final(format!("no model is chosen, and {why}. {hint}"))
            })?;
            models.learn(&model, &list);
            let options = super::options(&self.common, &self.id, &self.session.settings());
            self.send(options);
            model = known().ok_or(Failure::Cancelled)?;
            if model.id.is_empty() {
                let (server, count) = (model.target.authority(), list.len());
                return Err(Failure::Final(match count {
                    0 => format!("{server} has no models"),
                    _ => format!(
                        "{server} has {count} models, take one with /model or name it with \"model\" in the configuration"
                    ),
                }));
            }
        }
        Ok(Model::clone(&model))
    }

    /// The next answer to all that was said, with room for it.
    fn next_answer(
        &mut self,
        model: &Model,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> Result<Reply, Failure> {
        if self.context.is_full(compact::room(model)) {
            self.compact(model, Reason::Full, cancel, tokens)?;
        }
        let failure = match self.ask(model, &self.context.request(model), cancel) {
            Ok(reply) => return Ok(reply),
            Err(failure) => failure,
        };
        let is_image = self.context.has_new_images() && self.client.may_be_the_image(&failure);
        match failure {
            Failure::TooLong(why) => {
                compact::learn(&mut self.refused, model, self.context.size());
                // Once: if that does not help nothing will.
                if !self.compact(model, Reason::Refused, cancel, tokens)? {
                    return Err(Failure::TooLong(why));
                }
                self.ask(model, &self.context.request(model), cancel)
            }
            Failure::Final(why) | Failure::Later(why, _) if is_image => {
                // It would refuse them in every request from now on.
                self.send(AgentEvent::Warning(format!(
                    "{why}. That may be because of the image, trying without it"
                )));
                self.record(&Entry::Unseen, true);
                self.ask(model, &self.context.request(model), cancel)
            }
            other => Err(other),
        }
    }

    pub fn ask(&mut self, model: &Model, body: &[u8], cancel: &Cancel) -> Result<Reply, Failure> {
        let answer = self.client.ask(model, body, cancel);
        if let Some(text) = self.client.partial.take() {
            // The user has seen this part, so the model should know it too.
            let reply = Reply {
                text,
                ..Reply::default()
            };
            self.record(&entry(&reply, Vec::new(), model), false);
        }
        answer
    }

    // ----- tools -----

    pub fn tool_event(&self, id: &ToolId, patch: ToolPatch) {
        self.client.tool_event(id, patch);
    }

    pub fn ended(&self, id: &ToolId, text: String, failed: bool) {
        self.client.ended(id, text, failed);
    }

    /// How a call is shown first.
    fn announced(
        &self,
        name: &str,
        arguments: &str,
        known: &Result<Known, ToolError>,
    ) -> ToolPatch {
        announced(name, arguments, known, &self.place)
    }

    /// Run the calls of an answer, one after another. Each one gets a result.
    fn calls(&mut self, reply: &Reply, model: &Model, cancel: &Cancel, last: &mut VecDeque<u64>) {
        self.place.model.clone_from(&model.id);
        let mut calls = Vec::new();
        for raw in &reply.calls {
            let RawCall {
                id,
                name,
                arguments,
            } = raw;
            let known = if reply.is_cut() {
                Err(ToolError(CUT_CALL.into()))
            } else {
                let known = self.tools.known(name, arguments);
                known.and_then(|known| match known.0.spec().name.as_str() {
                    // It has all of them only to have the same start as the main one.
                    name if self.is_side && !LOOKS.contains(&name) => {
                        Err(ToolError(ONLY_LOOKS.into()))
                    }
                    _ => Ok(known),
                })
            };
            let tool = self.tool_id();
            // All of them are shown before the first one runs.
            self.tool_event(&tool, self.announced(name, arguments, &known));
            let (name, arguments) = as_kept(raw, &known);
            let call = Call {
                id: self.context.call_id(id),
                name,
                arguments,
            };
            calls.push((call, tool, known));
        }
        let list = calls.iter().map(|(call, ..)| call.clone()).collect();
        self.record(&entry(reply, list, model), model.thoughts);
        self.publish();
        self.helpers.round += 1;
        // Helpers work while the other calls run.
        let mut waiting = Vec::new();
        let mut others = Vec::new();
        let room = compact::room(model);
        let mut used = 0;
        for (call, id, known) in calls {
            let Some(task) = self.task_of(&known) else {
                others.push((call, id, known));
                continue;
            };
            let is_background = task.is_background;
            let started = self.helper_models(&task, model, cancel).and_then(|all| {
                // Whether the model can go on while it works.
                let count = all.len();
                let may_go_on = that_can_start(model, all.clone(), true).len() == count;
                let all = that_can_start(model, all, task.is_background);
                if all.is_empty() {
                    return Ok(None);
                }
                let one = self.start_helper(&id, &call.id, task, (all, model), cancel)?;
                Ok(Some((one, may_go_on)))
            });
            match started {
                // In its turn, the model waits for it.
                Ok(None) => others.push((call, id, known)),
                Ok(Some((one, _))) if is_background => {
                    let text = agent::started(one.work.id);
                    self.helpers.keep(one);
                    self.result(call, text, false, last);
                }
                Ok(Some((one, may_go_on))) => waiting.push((call, one, may_go_on)),
                Err(ToolError(why)) => {
                    self.ended(&id, why.clone(), true);
                    self.result(call, why, true, last);
                }
            }
        }
        // Helpers have done their work: something of each answer is kept.
        let for_helpers = (room.least() * waiting.len()).min(room.result());
        for (call, id, known) in others {
            let plan = plan_of(&known);
            let all = used + self.waiting() + for_helpers;
            let Some(most) = room.next_result(all) else {
                self.ended(&id, NO_ROOM.into(), true);
                self.result(call, NO_ROOM.into(), true, last);
                continue;
            };
            self.place.room = most;
            self.place.is_shared = most < room.result().min(tools::read::MOST);
            self.place.sees = model.images.then(|| {
                let waiting = self.pending.iter().map(|entry| match entry {
                    Entry::Image(image) => image.url().len(),
                    _ => 0,
                });
                let used = self.context.image_bytes() + waiting.sum::<usize>();
                image::MAX_ALL.saturating_sub(used)
            });
            let (failed, mut text) = match self.call(&id, known, model, cancel) {
                Ok(Output {
                    text,
                    is_stopped,
                    images,
                }) => {
                    self.pending.extend(images.into_iter().map(Entry::Image));
                    (is_stopped, text)
                }
                Err(ToolError(text)) => (true, text),
            };
            tools::limit(&mut text, self.place.room);
            used += text.len();
            self.ended(&id, text.clone(), failed);
            if let Some(plan) = plan.filter(|_| !failed) {
                self.set_plan(plan);
            }
            self.result(call, text, failed, last);
        }
        for (call, one, may_go_on) in waiting {
            let (failed, mut text) = match self.helped_or_called(one, may_go_on) {
                Ok(said) => said,
                Err(one) => {
                    let text = agent::goes_on(one.work.id);
                    self.helpers.keep(one);
                    (false, text)
                }
            };
            let all = used + self.waiting();
            tools::limit(&mut text, room.next_result(all).unwrap_or(room.least()));
            used += text.len();
            self.result(call, text, failed, last);
        }
        self.tell_news(used);
        self.flush();
    }

    /// The bytes that come after the results of an answer.
    pub fn waiting(&self) -> usize {
        let size = |entry: &Entry| match entry {
            Entry::Note(text) | Entry::Helper { text, .. } => text.len(),
            Entry::Image(_) => context::IMAGE,
            _ => 0,
        };
        self.pending.iter().map(size).sum()
    }

    /// Keep the result of a call.
    fn result(&mut self, call: Call, mut text: String, failed: bool, last: &mut VecDeque<u64>) {
        watch(last, &call, &mut text);
        let id = call.id;
        self.record(&Entry::Result { id, text, failed }, true);
    }

    /// Show a question and wait for its answer.
    fn ask_user(&self, ask: PermissionAsk, cancel: &Cancel) -> Answered {
        self.session.ask(&self.client, ask, cancel)
    }

    /// What the model wants to know from the user.
    fn question(
        &self,
        id: &ToolId,
        args: &Value,
        intent: &Intent,
        cancel: &Cancel,
    ) -> Result<Output, ToolError> {
        if self.session.is_nobody_there() {
            return Ok(Output::text(ask::NOBODY.into()));
        }
        let question = PermissionAsk {
            tool: id.clone(),
            details: details(ToolKind::Other, intent),
            options: ask::options(args),
            question: Some(ask::question(args)),
            from: None,
        };
        let answer = self.ask_user(question, cancel);
        if cancel.is_cancelled() {
            return Err(ToolError("No answer: the user stopped the turn.".into()));
        }
        Ok(Output::text(match answer {
            Answered::By(answer) => ask::result(args, answer),
            Answered::Nobody => ask::NOBODY.into(),
        }))
    }

    /// Ask if needed, and run it.
    fn call(
        &mut self,
        id: &ToolId,
        known: Result<Known, ToolError>,
        model: &Model,
        cancel: &Cancel,
    ) -> Result<Output, ToolError> {
        let (tool, args) = known?;
        if cancel.is_cancelled() {
            return Err(ToolError(STOPPED.into()));
        }
        // Only now: the calls before it may have changed what it does.
        let intent = tool.plan(&args, &self.place)?;
        let details = details(tool.spec().kind, &intent);
        // The mode as it is now, the user may have changed it a moment ago.
        match self.rules.decide(self.session.settings().mode, &intent) {
            Decision::Run => self.tool_event(id, details),
            Decision::Refuse(why) => return Err(ToolError(why.into())),
            Decision::Ask if self.is_side => return Err(ToolError(ONLY_LOOKS.into())),
            Decision::Ask => {
                let question = PermissionAsk {
                    tool: id.clone(),
                    details,
                    options: permission::options(&intent),
                    question: None,
                    from: None,
                };
                let (session, client) = (&self.session, &self.client);
                let answer = permit(session, client, &self.rules, &intent, question, cancel)?;
                match (answer.as_deref(), &intent.dir) {
                    (Some(permission::DIR), Some(dir)) => self.place.readable.push(dir.clone()),
                    (Some(permission::PROJECT), Some(dir)) => {
                        if let Err(why) = self.add_project(dir) {
                            self.send(AgentEvent::Warning(why));
                        }
                    }
                    _ => {}
                }
            }
        }
        if tool.spec().name == handover::NAME {
            return self.hand_over(id, &args, &intent, cancel);
        }
        if tool.spec().name == ask::NAME {
            // The user works now, not the tool.
            return self.question(id, &args, &intent, cancel);
        }
        self.tool_event(
            id,
            ToolPatch {
                status: Some(ToolStatus::Running),
                ..ToolPatch::default()
            },
        );
        if tool.spec().name == agent::NAME {
            let known = Ok((tool, args));
            let task = self.task_of(&known).map(|task| agent::Task {
                is_background: false,
                ..task
            });
            let task = task.ok_or_else(|| ToolError("The task is empty.".into()))?;
            let own = self.helper_models(&task, model, cancel)?;
            let one = self.start_helper(id, "", task, (own, model), cancel)?;
            return match self.helped(&one) {
                (false, text) => Ok(Output::text(text)),
                (true, text) => Err(ToolError(text)),
            };
        }
        // As it is now, also if the user changed it while the question was open.
        self.place.sandboxed = self.session.settings().sandbox;
        let live = |text| {
            self.tool_event(
                id,
                ToolPatch {
                    live_output: Some(text),
                    ..ToolPatch::default()
                },
            );
        };
        let job = Job {
            cancel,
            place: &self.place,
            live: &live,
            is_called: &|| self.session.has_steers(),
        };
        let output = tool.run(&args, &intent, &job)?;
        if FILES.contains(&tool.spec().name.as_str()) {
            self.meet(&intent.path, compact::room(model).result() / 2, cancel);
        }
        Ok(output)
    }
}

/// The instructions of the directories of this file that the model does not have yet, and what
/// the user should know.
pub fn met(
    path: &Path,
    most: usize,
    place: &Place,
    skipped: &mut HashSet<PathBuf>,
    is_known: &dyn Fn(&str) -> bool,
    cancel: &Cancel,
) -> (Vec<String>, Vec<String>) {
    let (mut notes, mut warnings) = (Vec::new(), Vec::new());
    let Some((project, files)) = context::below(path, place) else {
        return (notes, warnings);
    };
    let mut texts = Vec::new();
    for file in files {
        if skipped.contains(&file) || is_known(&context::heading(&file)) {
            continue;
        }
        let job = Job {
            cancel,
            place,
            live: &|_| {},
            is_called: &|| false,
        };
        // Of a dependency that was fetched: it is about work on that, not on this.
        let mut text = None;
        if !tools::search::is_ignored(&file, &job) {
            text = context::of_file(&file, &project, place, &mut warnings);
        }
        match text {
            Some(text) => texts.push((file, text)),
            None => drop(skipped.insert(file)),
        }
    }
    // What a short one does not need is for the others.
    let mut sizes: Vec<_> = texts.iter().map(|(_, text)| text.len()).collect();
    sizes.sort_unstable();
    let (mut left, mut most) = (most, 0);
    for (at, size) in sizes.iter().enumerate() {
        most = left / (sizes.len() - at);
        left -= most.min(*size);
    }
    for (file, mut text) in texts {
        if text.len() > most {
            text.truncate(text.floor_char_boundary(most));
            text.push_str("\n[The rest does not fit here. Read it in the file.]");
        }
        let dir = file.parent().unwrap_or(&project).display();
        let note = format!(
            "[yach: you work with files in {dir}, which has instructions of its own. If something \
             that you did there does not fit them, change it.]\n{text}"
        );
        notes.push(note.trim_end().into());
    }
    (notes, warnings)
}

const STOPPED: &str = "Not run: the user stopped the turn.";

const REFUSED: &str = "The user did not allow this. It did not run.";

const AWAY: &str = "Not allowed: this needs a yes, and the user is away. Go on without it, and say \
                    at the end what is missing.";

const NO_ANSWER: &str = "Not allowed: this needs a yes, and nobody answered in time. It did not run. \
                         Go on without it, and say at the end what is missing.";

/// Whether the error of a call says that it did nothing. The whole texts, since a command can
/// begin its output with nearly the same. More can follow, when calls repeat.
pub fn did_not_run(text: &str) -> bool {
    let all = [
        STOPPED, REFUSED, AWAY, NO_ANSWER, CUT_CALL, NO_ROOM, ONLY_LOOKS,
    ];
    all.iter().any(|one| text.starts_with(one))
}

/// Ask the user whether this may run. The id of the answer, the error is for the model.
pub fn permit(
    session: &Session,
    client: &Client,
    rules: &Rules,
    intent: &Intent,
    ask: PermissionAsk,
    cancel: &Cancel,
) -> Result<Option<String>, ToolError> {
    if session.is_nobody_there() {
        return Err(ToolError(AWAY.into()));
    }
    let answer = session.ask(client, ask, cancel);
    if cancel.is_cancelled() {
        return Err(ToolError(STOPPED.into()));
    }
    let Answered::By(answer) = answer else {
        return Err(ToolError(NO_ANSWER.into()));
    };
    let answer = match answer {
        PermissionAnswer::Option(option) => Some(option),
        PermissionAnswer::Text(_) | PermissionAnswer::Cancelled => None,
    };
    if !rules.answer(answer.as_deref(), intent) {
        return Err(ToolError(REFUSED.into()));
    }
    Ok(answer)
}

/// How a call is shown first.
pub fn announced(
    name: &str,
    arguments: &str,
    known: &Result<Known, ToolError>,
    place: &Place,
) -> ToolPatch {
    let patch = match known {
        Ok((tool, args)) => details(tool.spec().kind, &tool.view(args, place)),
        Err(_) => ToolPatch {
            title: Some(name.into()),
            kind: Some(ToolKind::Other),
            input: Some(vec![("arguments".into(), arguments.into())]),
            ..ToolPatch::default()
        },
    };
    ToolPatch {
        status: Some(ToolStatus::Pending),
        ..patch
    }
}

/// The plan, if this call has one.
fn plan_of(known: &Result<Known, ToolError>) -> Option<Vec<PlanEntry>> {
    let (tool, args) = known.as_ref().ok()?;
    (tool.spec().name == plan::NAME).then(|| plan::entries(args))
}

fn is_background(known: &Result<Known, ToolError>) -> bool {
    let known = known.as_ref();
    known.is_ok_and(|(tool, args)| tool.spec().name == "shell" && shell::is_background(args))
}

/// What a session keeps of an answer.
pub fn entry(reply: &Reply, calls: Vec<Call>, model: &Model) -> Entry {
    Entry::Answer {
        text: reply.text.clone(),
        thoughts: reply.thoughts.clone(),
        field: reply.thoughts_field.map(str::to_string),
        calls,
        model: model.name.clone(),
        used: reply.count.map(|count| count.read + count.written),
        // Half a call would be refused.
        extra: (!reply.extra.is_empty() && !reply.is_cut()).then(|| Extra {
            home: model.home(),
            items: reply.extra.clone(),
        }),
    }
}

fn same(last: &VecDeque<u64>, call: &u64) -> usize {
    let last = last.iter().rev().take(LAST_CALLS);
    last.filter(|other| *other == call).count()
}

/// For calls that did not run.
pub const NO_ROOM: &str = "Not run: the results before this one take all the room of an answer. Call it again \
                       after you have read them.";

/// Remember a call with its result. If it was the same too often the model is told.
pub fn watch(last: &mut VecDeque<u64>, call: &Call, text: &mut String) {
    let mut hasher = DefaultHasher::new();
    (&call.name, &call.arguments, &*text).hash(&mut hasher);
    let hash = hasher.finish();
    last.push_back(hash);
    if last.len() > LONGEST_CIRCLE * ROUNDS {
        last.pop_front();
    }
    // Two rounds of a circle, before the third one ends the turn.
    if same(last, &hash) >= SAME_TOLD || is_circle(last, ROUNDS - 1) {
        text.push_str(&format!("\n{LOOP}"));
    }
}

/// It does not listen to that.
pub fn repeats(last: &VecDeque<u64>) -> bool {
    is_circle(last, ROUNDS) || last.iter().any(|call| same(last, call) >= SAME_END)
}

fn is_circle(last: &VecDeque<u64>, rounds: usize) -> bool {
    let least = CIRCLE * rounds / ROUNDS;
    let different: HashSet<_> = last.iter().rev().take(least).collect();
    let is_small = last.len() >= least && different.len() <= CIRCLE_CALLS;
    let is_round = |length: usize| {
        let all = (length * rounds).max(least);
        let before = last.iter().rev().skip(length);
        last.len() >= all
            && last
                .iter()
                .rev()
                .zip(before)
                .take(all - length)
                .all(|(a, b)| a == b)
    };
    is_small || (1..=LONGEST_CIRCLE).any(is_round)
}

/// The name and the arguments of a call as they are kept. What needed no repair stays as the
/// model wrote it, with its fields in the same order: the server knows only that.
pub fn as_kept(raw: &RawCall, known: &Result<Known, ToolError>) -> (String, String) {
    match known {
        Ok((tool, args)) => {
            let is_same = serde_json::from_str::<Value>(&raw.arguments).is_ok_and(|v| v == *args);
            let arguments = match is_same {
                true => raw.arguments.clone(),
                false => args.to_string(),
            };
            (tool.spec().name.to_string(), arguments)
        }
        Err(_) => (valid_name(&raw.name), valid(&raw.arguments)),
    }
}

/// A name that no tool has, in a form that servers accept: some refuse every request after it.
fn valid_name(name: &str) -> String {
    let is_valid = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
    let name = name.chars().take(64);
    let name: String = name.map(|c| if is_valid(c) { c } else { '_' }).collect();
    match name.is_empty() {
        true => "unknown".into(),
        false => name,
    }
}

/// Arguments that could not be used, in a form that servers accept.
fn valid(arguments: &str) -> String {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value) if value.is_object() => arguments.into(),
        _ => "{}".into(),
    }
}

pub fn details(kind: ToolKind, intent: &Intent) -> ToolPatch {
    ToolPatch {
        title: Some(intent.title.clone()),
        kind: Some(kind),
        locations: Some(intent.locations.clone()),
        input: Some(intent.input.clone()),
        edits: Some(intent.edits.clone()),
        ..ToolPatch::default()
    }
}
