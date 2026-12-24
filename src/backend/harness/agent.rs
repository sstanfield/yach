//! A helper for the model: it searches with a context of its own, and only its answer comes
//! back. What it has read does not fill the conversation.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Instant;

use super::Session;
use super::client::{Client, Failure};
use super::compact::room;
use super::context::Context;
use super::model::Model;
use super::permission::{Decision, Rules};
use super::session::{Call, Entry};
use super::tools::agent::{Task, short};
use super::tools::{self, Cancel, Job, Known, Output, Place, TICK, ToolError, Tools};
use super::turn::{self, Turns};
use crate::model::{AgentEvent, Role, Tokens, ToolContent, ToolId, ToolPatch, ToolStatus};

const INSTRUCTIONS: &str = include_str!("agent.md");

/// It can only look: nobody sees each of its steps.
pub const TOOLS: [&str; 3] = ["read", "grep", "find"];

const MAX_STEPS: usize = 40;

const LAST_STEP: &str = "[yach: this is your last step. Call no tool, answer with what you know, \
                         and say what is missing.]";

/// The most that work or wait, so that a confused model does not start hundreds.
const MOST: usize = 16;

/// Those of a session.
#[derive(Default)]
pub struct Helpers {
    /// How many work now with each server. The others wait.
    working: Vec<(Model, Arc<AtomicUsize>)>,
    /// Those in the background.
    running: Vec<Running>,
    /// Ends all of this turn.
    cancel: Option<Cancel>,
    /// What they have used, until it is counted for the turn.
    pub tokens: Tokens,
}

struct Running {
    /// The id of the call.
    call: String,
    task: String,
    tool: ToolId,
    answer: Receiver<Answer>,
}

/// What a helper has to say, and whether that is only why it could not.
pub struct Answer {
    text: String,
    failed: bool,
    tokens: Tokens,
}

impl Helpers {
    /// What those in the background do, a line for each.
    pub fn tasks(&self) -> String {
        let lines = self.running.iter().map(|one| format!("- {}", one.task));
        lines.collect::<Vec<_>>().join("\n")
    }

    fn working_with(&mut self, model: &Model) -> Arc<AtomicUsize> {
        let known = self
            .working
            .iter()
            .find(|(one, _)| one.has_server_of(model));
        if let Some((_, count)) = known {
            return Arc::clone(count);
        }
        let count = Arc::<AtomicUsize>::default();
        self.working.push((model.clone(), Arc::clone(&count)));
        count
    }
}

/// A place among those that work. It is free again however the work ends.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    /// Wait for one. `None` if it is cancelled.
    fn wait(working: &Arc<AtomicUsize>, most: usize, cancel: &Cancel) -> Option<Self> {
        let one_more = |now| (now < most).then_some(now + 1);
        while !cancel.is_cancelled() {
            let taken = working.try_update(Ordering::Relaxed, Ordering::Relaxed, one_more);
            if taken.is_ok() {
                return Some(Self(Arc::clone(working)));
            }
            thread::sleep(TICK);
        }
        None
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether the model can go on while a helper works. Not if both need a server that does
/// one thing at a time.
pub fn is_apart(own: &Model, model: &Model) -> bool {
    own.parallel > 1 || !own.has_server_of(model)
}

impl Turns {
    /// The model for a task.
    pub fn helper_model(
        &self,
        task: &Task,
        model: &Model,
        cancel: &Cancel,
    ) -> Result<Model, ToolError> {
        let Some(name) = &task.helper else {
            return Ok(model.clone());
        };
        let entry = self.common.helpers.iter().find(|one| one.name == *name);
        let index = entry.and_then(|one| self.common.models.find(&one.model));
        let index = index.ok_or_else(|| no_answer(&format!("there is no {name:?}")))?;
        self.ready(index, cancel).map_err(why)
    }

    /// Start one. If the model does not want to wait there is no answer here, it comes later.
    pub fn start_helper(
        &mut self,
        tool: &ToolId,
        call: &str,
        task: Task,
        (own, model): (Model, &Model),
        cancel: &Cancel,
    ) -> Result<Option<Receiver<Answer>>, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError(STOPPED.into()));
        }
        if self.helpers.running.len() >= MOST {
            let text = format!("Not started: {MOST} helpers have not ended yet.");
            return Err(ToolError(text));
        }
        // The answer has to fit for the one who asked.
        let most = room(model).result();
        let is_known = own.has_server_of(model) && self.client.has_worked;
        let (working, at_once) = (self.helpers.working_with(&own), own.parallel);
        let whole = self.helpers.cancel.get_or_insert_with(|| cancel.part());
        let helper = Helper {
            client: self.client.apart(tool.clone(), is_known),
            place: self.place.apart(),
            tools: self.tools.only(&TOOLS),
            rules: self.rules.clone(),
            session: Arc::clone(&self.session),
            model: own,
            until: self.until,
            cancel: whole.clone(),
            tokens: Tokens::default(),
        };
        let (sender, answer) = mpsc::channel();
        let (id, text) = (tool.clone(), task.text.clone());
        thread::spawn(move || {
            let _ = sender.send(helper.work(&id, &text, &working, at_once, most));
        });
        if !task.is_background {
            return Ok(Some(answer));
        }
        self.helpers.running.push(Running {
            call: call.into(),
            task: short(&task.text),
            tool: tool.clone(),
            answer,
        });
        Ok(None)
    }

    /// Wait for an answer. Whether it failed, and the text.
    pub fn helped(&mut self, tool: &ToolId, answer: &Receiver<Answer>) -> (bool, String) {
        // It looks at the cancel itself, so this does not take long then.
        self.said(tool, answer.recv().ok())
    }

    fn said(&mut self, tool: &ToolId, answer: Option<Answer>) -> (bool, String) {
        let Some(answer) = answer else {
            let ToolError(text) = no_answer("an error in yach has ended it");
            self.ended(tool, text.clone(), true);
            return (true, text);
        };
        self.helpers.tokens.total += answer.tokens.total;
        self.helpers.tokens.written += answer.tokens.written;
        (answer.failed, answer.text)
    }

    /// Take the answers that have come from the background.
    pub fn collect(&mut self) {
        for one in std::mem::take(&mut self.helpers.running) {
            let answer = match one.answer.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.helpers.running.push(one);
                    continue;
                }
                answer => answer.ok(),
            };
            let (failed, text) = self.said(&one.tool, answer);
            self.pending.push(Entry::Helper {
                id: one.call,
                task: one.task,
                text,
                failed,
            });
        }
    }

    /// The model has nothing else to do. Whether it has something new to read now: the
    /// answers of all, or words of the user.
    pub fn wait_for_helpers(&mut self, cancel: &Cancel) -> bool {
        if self.helpers.running.is_empty() {
            return false;
        }
        while !self.helpers.running.is_empty() && !self.session.has_steers() {
            if cancel.is_cancelled() {
                return false;
            }
            thread::sleep(TICK);
            self.collect();
        }
        self.flush();
        self.take_steers();
        true
    }

    /// The turn is over, and they belong to it.
    pub fn stop_helpers(&mut self) {
        if let Some(cancel) = self.helpers.cancel.take() {
            cancel.cancel();
        }
        while !self.helpers.running.is_empty() {
            self.collect();
            thread::sleep(TICK / 5);
        }
    }
}

const STOPPED: &str = "Not done: the turn was stopped.";

fn no_answer(why: &str) -> ToolError {
    ToolError(format!("The helper has no answer: {why}."))
}

fn why(failure: Failure) -> ToolError {
    match failure {
        Failure::Cancelled => ToolError(STOPPED.into()),
        Failure::TooLong(why) | Failure::Later(why, _) | Failure::Final(why) => no_answer(&why),
    }
}

fn with_status(status: ToolStatus) -> ToolPatch {
    ToolPatch {
        status: Some(status),
        ..ToolPatch::default()
    }
}

/// One at work, in a thread of its own.
struct Helper {
    client: Client,
    /// Its own: the model has not read what the helper reads, so it may not change that yet.
    place: Place,
    tools: Tools,
    /// What the user had allowed when it started.
    rules: Rules,
    session: Arc<Session>,
    model: Model,
    until: Option<Instant>,
    cancel: Cancel,
    tokens: Tokens,
}

impl Helper {
    fn work(
        mut self,
        id: &ToolId,
        task: &str,
        working: &Arc<AtomicUsize>,
        at_once: usize,
        most: usize,
    ) -> Answer {
        let result = match Slot::wait(working, at_once, &self.cancel) {
            None => Err(ToolError(STOPPED.into())),
            Some(_slot) => {
                self.client.tool_event(id, with_status(ToolStatus::Running));
                self.search(id, task)
            }
        };
        let (failed, mut text) = match result {
            Ok(text) => (false, text),
            Err(ToolError(text)) => {
                self.client.apart_event(AgentEvent::Warning(text.clone()));
                (true, text)
            }
        };
        tools::limit(&mut text, most);
        // The user sees it now, also if the model waits for others.
        self.client.ended(id, text.clone(), failed);
        Answer {
            text,
            failed,
            tokens: self.tokens,
        }
    }

    fn search(&mut self, id: &ToolId, task: &str) -> Result<String, ToolError> {
        let model = self.model.clone();
        let model = &model;
        let mut system = format!(
            "{INSTRUCTIONS}\nThe project is in {}.\n",
            self.place.cwd.display()
        );
        for dir in &self.place.others {
            system.push_str(&format!("Another one is in {}.\n", dir.display()));
        }
        let mut context = Context::new(system, self.tools.declared());
        context.add(&Entry::Prompt(task.into()), true);
        self.client.tell(Role::User, task.into());
        let mut last = VecDeque::new();
        for step in 1..=MAX_STEPS {
            if self.until.is_some_and(|until| Instant::now() >= until) {
                return Err(no_answer("the time for this turn is over"));
            }
            if step == MAX_STEPS {
                context.add(&Entry::Note(LAST_STEP.into()), true);
            }
            let room = room(model);
            if context.is_full(room) {
                let keep = context.clear_some(room);
                let keep = keep.unwrap_or_else(|| context.clear_read());
                context.add(&Entry::Cleared { keep }, true);
                let text = "it has forgotten old results, to make room";
                self.client.apart_event(AgentEvent::Warning(text.into()));
                if !context.fits(room) {
                    return Err(no_answer("its context is full. Give it a smaller task"));
                }
            }
            let body = context.request(model);
            let reply = self.client.ask(model, &body, &self.cancel).map_err(why)?;
            if let Some(count) = reply.count {
                self.tokens.total += count.read + count.written;
                self.tokens.written += count.written;
            }
            if reply.calls.is_empty() {
                let text = reply.text.trim();
                return match (text.is_empty(), reply.is_cut()) {
                    (true, _) => Err(no_answer("it said nothing")),
                    (_, true) => Ok(format!("{text}\n[The end is cut off.]")),
                    _ => Ok(text.into()),
                };
            }
            let mut calls = Vec::new();
            for raw in &reply.calls {
                let known = match reply.is_cut() {
                    true => Err(ToolError(turn::CUT_CALL.into())),
                    false => self.tools.known(&raw.name, &raw.arguments),
                };
                let (name, arguments) = turn::as_kept(raw, &known);
                let id = context.call_id(&raw.id);
                let mut shown = turn::announced(&name, &arguments, &known, &self.place);
                if let (Some(title), Ok(_)) = (&mut shown.title, &known) {
                    // To find a file and to read it look the same without it.
                    *title = format!("{name} {title}");
                }
                self.shown(&id, shown);
                calls.push((
                    Call {
                        id,
                        name,
                        arguments,
                    },
                    known,
                ));
            }
            let list = calls.iter().map(|(call, _)| call.clone()).collect();
            context.add(&turn::entry(&reply, list, model), model.thoughts);
            let mut used = 0;
            for (call, known) in calls {
                let most = room.next_result(used);
                self.place.room = most.unwrap_or(room.least());
                self.place.is_shared = self.place.room < room.result().min(tools::read::MOST);
                self.shown(&call.id, with_status(ToolStatus::Running));
                let known = match most {
                    Some(_) => known,
                    None => Err(ToolError(turn::NO_ROOM.into())),
                };
                let (failed, mut text) = match self.look(id, known) {
                    Ok(Output { text, .. }) => (false, text),
                    Err(ToolError(text)) => (true, text),
                };
                tools::limit(&mut text, self.place.room);
                used += text.len();
                let status = match failed {
                    true => ToolStatus::Failed,
                    false => ToolStatus::Completed,
                };
                let content = Some(vec![ToolContent::Text(text.clone())]);
                self.shown(
                    &call.id,
                    ToolPatch {
                        content,
                        ..with_status(status)
                    },
                );
                turn::watch(&mut last, &call, &mut text);
                let id = call.id;
                context.add(&Entry::Result { id, text, failed }, true);
            }
            if turn::repeats(&last) {
                return Err(no_answer("it repeats the same call"));
            }
        }
        Err(no_answer("it did not come to an end"))
    }

    /// A call, for the user who watches.
    fn shown(&self, call: &str, patch: ToolPatch) {
        self.client.apart_event(AgentEvent::Tool {
            session: self.client.id.clone(),
            id: ToolId(call.into()),
            patch,
        });
    }

    /// Do what needs no question.
    fn look(&mut self, id: &ToolId, known: Result<Known, ToolError>) -> Result<Output, ToolError> {
        let (tool, args) = known?;
        let settings = self.session.settings();
        self.place.sandboxed = settings.sandbox;
        let intent = tool.plan(&args, &self.place)?;
        if self.rules.decide(settings.mode, &intent) != Decision::Run {
            let text = "Not allowed for you: the user would have to say yes. Go on without it, and \
                        say in your answer that it is missing.";
            return Err(ToolError(text.into()));
        }
        // The user sees what it does.
        let line = format!("{} {}\n", tool.spec().name, intent.title);
        let patch = ToolPatch {
            live_output: Some(line),
            ..ToolPatch::default()
        };
        self.client.tool_event(id, patch);
        let job = Job {
            cancel: &self.cancel,
            place: &self.place,
            live: &|_| {},
        };
        tool.run(&args, &intent, &job)
    }
}
