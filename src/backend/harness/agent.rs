//! A helper for the model: it searches with a context of its own, and only its answer comes
//! back. What it has read does not fill the conversation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::Session;
use super::client::{Client, Failure};
use super::compact::{self, room};
use super::context::Context;
use super::copy;
use super::model::Model;
use super::model::chat::Reply;
use super::permission::{self, Decision, Mode, Rules};
use super::session::{Call, Entry};
use super::tools::agent::{self as tool, Pick, Task, short};
use super::tools::work::Work;
use super::tools::{
    self, Cancel, Intent, Job, Jobs, Known, Need, Output, Place, TICK, ToolError, Tools,
};
use super::turn::{self, Turns};
use super::writer::{Next, Writer};
use crate::model::{
    AgentEvent, Asker, PermissionAsk, Role, Tokens, ToolContent, ToolId, ToolKind, ToolPatch,
    ToolStatus,
};

const INSTRUCTIONS: &str = include_str!("agent.md");

/// What one has that does not write. It can only look, and make files in `$TMPDIR`: what it
/// has to say can be too long for an answer.
pub const TOOLS: [&str; 5] = ["read", "write", "edit", "grep", "find"];

const ONLY_TEMP: &str = "Not allowed for you: you can write only to $TMPDIR. Say in your answer what \
                         should be changed.";

const LAST_STEP: &str = "[yach: this is your last step. Call no tool, answer with what you know, \
                         and say what is missing.]";

/// The most that work or wait, so that a confused model does not start hundreds.
const MOST: usize = 16;

/// So long the others are asked first after a server had no answer.
const AWAY: Duration = Duration::from_secs(60);

/// Those of a session.
#[derive(Default)]
pub struct Helpers {
    /// Those that some have worked with.
    servers: Vec<(Model, Arc<Server>)>,
    /// How many tasks each helper has had, by name.
    turns: HashMap<String, usize>,
    /// Those in the background.
    running: Vec<Running>,
    /// Counts the answers of the model.
    pub round: usize,
    /// Tasks that did not start because they look like another one. The second time they do.
    doubted: HashSet<String>,
    /// Ends all of this turn.
    cancel: Option<Cancel>,
    /// What they have used, until it is counted for the turn.
    pub tokens: Tokens,
}

/// One that has started.
pub struct Running {
    /// The id of the call.
    call: String,
    task: String,
    tool: ToolId,
    answer: Receiver<Answer>,
    pub work: Arc<Work>,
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
        let line = |one: &Running| format!("- job {}: {}", one.work.id, one.task);
        self.running.iter().map(line).collect::<Vec<_>>().join("\n")
    }

    /// The model does not wait for it any more. The answer comes later.
    pub fn keep(&mut self, one: Running) {
        one.work.goes_to_background();
        self.running.push(one);
    }

    fn server_of(&mut self, model: &Model) -> Arc<Server> {
        let mut known = self.servers.iter();
        if let Some((_, server)) = known.find(|(one, _)| one.has_server_of(model)) {
            return Arc::clone(server);
        }
        let server = Arc::<Server>::default();
        self.servers.push((model.clone(), Arc::clone(&server)));
        server
    }
}

/// What helpers know of a server.
#[derive(Default)]
struct Server {
    /// How many work with it now. The others wait.
    working: AtomicUsize,
    /// It has answered once. Then it will come back.
    has_worked: AtomicBool,
    /// When it had no answer.
    failed: Mutex<Option<Instant>>,
}

impl Server {
    fn is_away(&self) -> bool {
        let failed = *self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        failed.is_some_and(|at| at.elapsed() < AWAY)
    }

    fn set_away(&self, is_away: bool) {
        let at = is_away.then(Instant::now);
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }
}

/// The models that a helper can still take.
struct Pool {
    models: Vec<(Model, Arc<Server>)>,
    pick: Pick,
}

impl Pool {
    /// Wait for a place with one of them. `None` if it is cancelled.
    fn take(&mut self, cancel: &Cancel) -> Option<(Model, Slot)> {
        while !cancel.is_cancelled() {
            for at in self.order() {
                let (model, server) = &self.models[at];
                if let Some(slot) = Slot::take(server, model.parallel) {
                    let (model, _) = self.models.remove(at);
                    return Some((model, slot));
                }
            }
            thread::sleep(TICK);
        }
        None
    }

    /// Whom to try now, the best one first.
    fn order(&self) -> Vec<usize> {
        let all = 0..self.models.len();
        let is_here = |at: &usize| !self.models[*at].1.is_away();
        let mut order: Vec<usize> = all.clone().filter(is_here).collect();
        if order.is_empty() {
            order = all.collect();
        }
        match self.pick {
            Pick::Order => {}
            Pick::Turns => order.truncate(1),
            Pick::Free => {
                // Parts of what each one can do, without fractions.
                let load = |at: usize| {
                    let (model, server) = &self.models[at];
                    let working = server.working.load(Ordering::Relaxed);
                    working * 1000 / model.parallel.max(1)
                };
                order.sort_by_cached_key(|at| load(*at));
            }
        }
        order
    }
}

/// A place among those that work with a server. It is free again however the work ends.
struct Slot(Arc<Server>);

impl Slot {
    fn take(server: &Arc<Server>, most: usize) -> Option<Self> {
        let one_more = |now| (now < most).then_some(now + 1);
        let working = &server.working;
        let taken = working.try_update(Ordering::Relaxed, Ordering::Relaxed, one_more);
        taken.is_ok().then(|| Self(Arc::clone(server)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.working.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Those that can start while the model goes on, or waits for them all together. One that needs
/// the server of the model, and that does one thing at a time, has to be waited for alone.
pub fn that_can_start(own: &Model, mut models: Vec<Model>, is_background: bool) -> Vec<Model> {
    if is_background || models.len() == 1 {
        models.retain(|model| own.parallel > 1 || !own.has_server_of(model));
    }
    models
}

impl Turns {
    /// The task, if a call has one that a helper can start with.
    pub fn task_of(&self, known: &Result<Known, ToolError>) -> Option<Task> {
        let mut task = tool::of(known)?;
        if task.helper.is_none() {
            let default = self.common.helpers.iter().find(|one| one.is_default);
            task.helper = default.map(|one| one.name.clone());
        }
        Some(task)
    }

    /// The models for a task, at least one.
    pub fn helper_models(
        &self,
        task: &Task,
        model: &Model,
        cancel: &Cancel,
    ) -> Result<Vec<Model>, ToolError> {
        let Some(name) = &task.helper else {
            return Ok(vec![model.clone()]);
        };
        let entry = self.common.helpers.iter().find(|one| one.name == *name);
        let entry = entry.ok_or_else(|| no_answer(&format!("there is no {name:?}")))?;
        let effort = entry.effort.as_deref();
        if entry.models.is_empty() {
            let Some(effort) = effort else {
                return Ok(vec![model.clone()]);
            };
            // Without the effort of the user in it.
            let own = self.session.settings().model;
            let own = self.ready(own, cancel).map_err(why)?;
            return Ok(vec![own.with_effort(Some(effort))]);
        }
        let mut models = Vec::new();
        let mut failed = no_answer("it has no model");
        for name in &entry.models {
            let Some(index) = self.common.models.find(name) else {
                failed = no_answer(&format!("there is no model {name:?}"));
                continue;
            };
            match self.ready(index, cancel) {
                Ok(model) => models.push(model.with_effort(effort)),
                Err(Failure::Cancelled) => return Err(why(Failure::Cancelled)),
                Err(failure) => failed = why(failure),
            }
        }
        match models.is_empty() {
            true => Err(failed),
            false => Ok(models),
        }
    }

    /// Whether another one does this already. The error is for the model.
    fn is_new(&mut self, task: &Task) -> Result<(), ToolError> {
        let same = self.place.jobs.same(task, self.helpers.round);
        let Some((id, is_sure)) = same else {
            return Ok(());
        };
        if !is_sure && !self.helpers.doubted.insert(task.text.clone()) {
            return Ok(());
        }
        Err(ToolError(tool::is_done_already(id, is_sure)))
    }

    /// Start one. Nobody waits for it here.
    pub fn start_helper(
        &mut self,
        tool: &ToolId,
        call: &str,
        task: Task,
        (models, model): (Vec<Model>, &Model),
        cancel: &Cancel,
    ) -> Result<Running, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError(STOPPED.into()));
        }
        if self.helpers.running.len() >= MOST {
            let text = format!("Not started: {MOST} helpers have not ended yet.");
            return Err(ToolError(text));
        }
        self.is_new(&task)?;
        // The answer has to fit for the one who asked.
        let most = room(model).result();
        let own = self.helpers.server_of(model);
        own.has_worked
            .fetch_or(self.client.has_worked, Ordering::Relaxed);
        let name = task.helper.clone();
        let entry = self
            .common
            .helpers
            .iter()
            .find(|one| Some(&one.name) == name.as_ref());
        let pick = entry.map(|one| one.pick).unwrap_or_default();
        let writes = entry.is_some_and(|one| one.writes);
        if writes {
            let no = |why: &str| Err(ToolError(format!("Not started: {why}")));
            if self.session.settings().mode == Mode::Plan {
                return no("the user wants a plan first, and this helper changes files.");
            }
            if self.place.is_home {
                return no("this helper writes in a copy, and your home directory is no project.");
            }
        }
        let servers = models.into_iter().map(|model| {
            let server = self.helpers.server_of(&model);
            (model, server)
        });
        let mut models: Vec<_> = servers.collect();
        if pick != Pick::Order {
            let turns = self.helpers.turns.entry(name.clone().unwrap_or_default());
            let turn = turns.or_default();
            let first = *turn % models.len().max(1);
            models.rotate_left(first);
            *turn += 1;
        }
        let has_choice = models.len() > 1;
        let whole = self.helpers.cancel.get_or_insert_with(|| cancel.part());
        let own_cancel = whole.part();
        let work = self
            .place
            .jobs
            .begin(&task, self.helpers.round, own_cancel.clone());
        self.session.add_helper(tool, &work);
        let helper = Helper {
            client: self.client.apart(tool.clone(), &work),
            place: self.place.apart(),
            tools: match writes {
                true => self.tools.for_writer(),
                false => self.tools.only(&TOOLS),
            },
            project: writes.then(|| self.place.apart()),
            writer: None,
            day: self.journal.day().into(),
            id: tool.clone(),
            rules: self.rules.clone(),
            session: Arc::clone(&self.session),
            name,
            has_choice,
            pool: Pool { models, pick },
            until: self.until,
            cancel: own_cancel,
            work: Arc::clone(&work),
            tokens: Tokens::default(),
        };
        let (sender, answer) = mpsc::channel();
        let (id, text) = (tool.clone(), task.text.clone());
        let end = End(Arc::clone(&work));
        thread::spawn(move || {
            // After the answer is there, and also after a panic.
            let _end = end;
            let _ = sender.send(helper.work(&id, &text, most));
        });
        Ok(Running {
            call: call.into(),
            task: short(&task.text),
            tool: tool.clone(),
            answer,
            work,
        })
    }

    /// Wait for one that the model waits for. It gets it back if the model should go on
    /// before that: the user has said something, or another helper has its answer.
    pub fn helped_or_called(
        &mut self,
        one: Running,
        may_go_on: bool,
    ) -> Result<(bool, String), Running> {
        if !may_go_on {
            return Ok(self.helped(&one));
        }
        loop {
            match one.answer.recv_timeout(TICK) {
                Err(RecvTimeoutError::Timeout) => {}
                answer => return Ok(self.said(&one.tool, answer.ok())),
            }
            if self.session.has_steers() || self.place.jobs.has_answers() {
                return Err(one);
            }
        }
    }

    /// Wait for an answer. Whether it failed, and the text.
    pub fn helped(&mut self, one: &Running) -> (bool, String) {
        // It looks at the cancel itself, so this does not take long then.
        self.said(&one.tool, one.answer.recv().ok())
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

    /// Take the answers that have come from the background. The model has to read all of them at
    /// once, together with so many bytes of results.
    pub fn collect(&mut self, used: usize) {
        let mut answers = Vec::new();
        for one in std::mem::take(&mut self.helpers.running) {
            let answer = match one.answer.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.helpers.running.push(one);
                    continue;
                }
                answer => answer.ok(),
            };
            answers.push((one, answer));
        }
        let model = self.common.models.get(self.session.settings().model);
        let room = model.map(|model| {
            let mut model = Model::clone(&model);
            model.refused = self.refused_by(&model);
            room(&model)
        });
        let all = room.map_or(usize::MAX, |room| room.result().saturating_mul(2));
        let each = all.saturating_sub(used + self.waiting()) / answers.len().max(1);
        let most = room.map_or(each, |room| each.clamp(room.least(), room.result()));
        for (one, answer) in answers {
            let (failed, mut text) = self.said(&one.tool, answer);
            tools::limit(&mut text, most);
            one.work.is_told();
            self.pending.push(Entry::Helper {
                id: one.call,
                task: one.task,
                text,
                failed,
            });
        }
    }

    /// The model has nothing else to do. Whether it has something new to read now: an answer,
    /// or words of the user.
    pub fn wait_for_helpers(&mut self, cancel: &Cancel) -> bool {
        if self.helpers.running.is_empty() {
            return false;
        }
        let all = self.helpers.running.len();
        while self.helpers.running.len() == all && !self.session.has_steers() {
            if cancel.is_cancelled() {
                return false;
            }
            thread::sleep(TICK);
            self.collect(0);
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
            self.collect(0);
            thread::sleep(TICK / 5);
        }
        self.helpers.doubted.clear();
    }
}

/// Says that a helper has ended, however that was.
struct End(Arc<Work>);

impl Drop for End {
    fn drop(&mut self) {
        self.0.end();
    }
}

pub const STOPPED: &str = "Not done: the turn was stopped.";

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
pub struct Helper {
    pub client: Client,
    /// Its own: the model has not read what the helper reads, so it may not change that yet.
    pub place: Place,
    tools: Tools,
    /// What the user has allowed in the session.
    pub rules: Rules,
    pub session: Arc<Session>,
    /// It writes, but has no copy yet.
    project: Option<Place>,
    pub writer: Option<Writer>,
    /// As the session says it.
    day: String,
    /// The tool that shows it.
    pub id: ToolId,
    name: Option<String>,
    /// It has more than one model.
    has_choice: bool,
    /// The models that it has not taken yet.
    pool: Pool,
    until: Option<Instant>,
    pub cancel: Cancel,
    /// What others see of it.
    work: Arc<Work>,
    tokens: Tokens,
}

impl Helper {
    fn work(mut self, id: &ToolId, task: &str, most: usize) -> Answer {
        let result = self.search(id, task);
        let result = match (result, self.work.stopped()) {
            (Err(_), Some(why)) => Err(ToolError(why.into())),
            (result, _) => result,
        };
        let (failed, mut text) = match result {
            Ok(text) => (false, text),
            Err(ToolError(text)) => {
                self.client.apart_event(AgentEvent::Warning(text.clone()));
                (true, text)
            }
        };
        if let Some(mut writer) = self.writer.take() {
            // Its commands in the background could still write.
            self.place.jobs = Jobs::default();
            if failed {
                text = writer.for_others(&text);
                let kept = match self.cancel.is_cancelled() {
                    // The user waits.
                    true => copy::not_long(|| writer.give_up()),
                    false => writer.give_up(),
                };
                if let Some(kept) = kept {
                    text.push_str(&format!("\n\n[yach: {kept}]"));
                }
            }
            // The copy goes away here.
        }
        tools::limit(&mut text, most);
        // The user sees it now, also if the model waits for others.
        self.client.ended(id, text.clone(), failed);
        Answer {
            text,
            failed,
            tokens: self.tokens,
        }
    }

    /// Wait for a place with one of the models that are left, and take it.
    fn next_model(&mut self, id: &ToolId, task: &str) -> Result<(Model, Slot), ToolError> {
        self.work.has_place(false);
        let taken = self.pool.take(&self.cancel);
        let (model, slot) = taken.ok_or_else(|| ToolError(STOPPED.into()))?;
        self.work.has_place(true);
        let title = |model| tool::title(self.name.as_deref(), Some(model), task);
        self.client.tool_event(
            id,
            ToolPatch {
                title: self.has_choice.then(|| title(&model.name)),
                ..with_status(ToolStatus::Running)
            },
        );
        self.client.has_worked = slot.0.has_worked.load(Ordering::Relaxed);
        Ok((model, slot))
    }

    /// The next answer. As long as there are others a server is asked only once.
    fn ask(&mut self, model: &Model, slot: &Slot, body: &[u8]) -> Result<Reply, Failure> {
        let reply = match self.pool.models.is_empty() {
            true => self.client.ask(model, body, &self.cancel),
            false => self.client.ask_once(model, body, &self.cancel),
        };
        match &reply {
            Ok(_) => {
                self.client.has_worked = true;
                slot.0.has_worked.store(true, Ordering::Relaxed);
                slot.0.set_away(false);
            }
            Err(Failure::Later(..) | Failure::Final(_)) => slot.0.set_away(true),
            Err(Failure::Cancelled | Failure::TooLong(_)) => {}
        }
        reply
    }

    /// Its context is full. As in a session: first without old results, then with a summary.
    fn make_room(
        &mut self,
        context: &mut Context,
        model: &Model,
        slot: &Slot,
    ) -> Result<(), ToolError> {
        let room = room(model);
        let entry = match (context.clear_some(room), context.keep(room, true)) {
            (Some(keep), _) => Entry::Cleared { keep },
            (None, None) => Entry::Cleared {
                keep: context.clear_read(),
            },
            (None, Some(keep)) => {
                let text =
                    compact::summary(context, model, compact::QUESTION.trim_end(), room, |body| {
                        let reply = self.ask(model, slot, body)?;
                        if let Some(count) = reply.count {
                            self.tokens.total += count.read + count.written;
                            self.tokens.written += count.written;
                        }
                        Ok(reply)
                    });
                match text {
                    Err(Failure::Cancelled) => return Err(ToolError(STOPPED.into())),
                    Ok(Some(text)) => Entry::Summary {
                        text: compact::instead(&text, context, keep, room, &self.place.jobs),
                        keep,
                    },
                    // It can still go on with its own words.
                    Ok(None) | Err(_) => Entry::Cleared {
                        keep: context.clear_read(),
                    },
                }
            }
        };
        let text = match entry {
            Entry::Summary { .. } => "it goes on with a summary of what it did, to make room",
            _ => "it has forgotten old results, to make room",
        };
        context.add(&entry, true);
        // To replace a file it has to be read again.
        self.place.seen.forget();
        self.client.apart_event(AgentEvent::Warning(text.into()));
        Ok(())
    }

    fn search(&mut self, id: &ToolId, task: &str) -> Result<String, ToolError> {
        // Before it waits for a model: it starts from the files as they are now.
        let system = match self.project.take() {
            Some(project) => {
                let name = self.name.clone().unwrap_or_default();
                let user = &self.client.common.user;
                let started = copy::until_cancelled(&self.cancel, || {
                    Writer::start(name, project, (user, &self.day))
                });
                let (writer, place, system) = started?;
                (self.writer, self.place) = (Some(writer), place);
                system
            }
            None => self.instructions(),
        };
        let (mut model, mut slot) = self.next_model(id, task)?;
        let mut context = Context::new(system, self.tools.declared());
        let given = self.writer.as_ref().map(|writer| writer.for_helper(task));
        context.add(&Entry::Prompt(given.unwrap_or_else(|| task.into())), true);
        self.client.tell(Role::User, task.into());
        let mut last = VecDeque::new();
        let most = self.client.common.helper_steps;
        let (mut step, mut is_last) = (1, false);
        while step <= most {
            self.work.step(step);
            if self.until.is_some_and(|until| Instant::now() >= until) {
                return Err(no_answer("the time for this turn is over"));
            }
            if step == most && !std::mem::replace(&mut is_last, true) {
                context.add(&Entry::Note(LAST_STEP.into()), true);
            }
            let room = room(&model);
            if context.is_full(room) {
                self.make_room(&mut context, &model, &slot)?;
                if !context.fits(room) {
                    return Err(no_answer("its context is full. Give it a smaller task"));
                }
            }
            let body = context.request(&model);
            let reply = match self.ask(&model, &slot, &body) {
                Err(Failure::Later(why, _) | Failure::Final(why))
                    if !self.pool.models.is_empty() =>
                {
                    let text = format!("{why}. Another model goes on");
                    self.client.apart_event(AgentEvent::Warning(text));
                    // The place is for others while this one waits.
                    drop(slot);
                    (model, slot) = self.next_model(id, task)?;
                    continue;
                }
                Err(Failure::TooLong(_))
                    if model.refused.is_none_or(|was| context.size() < was) =>
                {
                    // The window is smaller than we were told, or nobody told us.
                    let size = context.size();
                    model.refused = Some(match model.context {
                        Some(_) => size,
                        None => size / 4 * 3,
                    });
                    continue;
                }
                reply => reply.map_err(why)?,
            };
            // Only now: a server that did not answer costs none.
            step += 1;
            if let Some(count) = reply.count {
                self.tokens.total += count.read + count.written;
                self.tokens.written += count.written;
            }
            if reply.calls.is_empty() {
                let text = reply.text.trim();
                let said = match (text.is_empty(), reply.is_cut()) {
                    (true, _) => return Err(no_answer("it said nothing")),
                    (_, true) => format!("{text}\n[The end is cut off.]"),
                    _ => text.into(),
                };
                self.work.is_busy(true);
                let delivered = self.deliver(&said);
                self.work.is_busy(false);
                match delivered? {
                    Next::Done(text) => return Ok(text),
                    Next::Again(todo) => {
                        context.add(&turn::entry(&reply, Vec::new(), &model), model.thoughts);
                        self.client.tell(Role::User, todo.clone());
                        context.add(&Entry::Prompt(todo), true);
                        continue;
                    }
                }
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
            context.add(&turn::entry(&reply, list, &model), model.thoughts);
            self.place.model.clone_from(&model.id);
            let (mut used, mut notes) = (0, Vec::new());
            for (call, known) in calls {
                let most = room.next_result(used);
                self.place.room = most.unwrap_or(room.least());
                self.place.is_shared = self.place.room < room.result().min(tools::read::MOST);
                self.shown(&call.id, with_status(ToolStatus::Running));
                let known = match most {
                    Some(_) => known,
                    None => Err(ToolError(turn::NO_ROOM.into())),
                };
                self.work.is_busy(true);
                let called = self.call(&call.id, known);
                self.work.is_busy(false);
                let (failed, mut text) = match called {
                    Ok((output, path)) => {
                        if let Some(path) = path {
                            notes.extend(self.meet(&path, &context, &notes, room.result() / 2));
                        }
                        (output.is_stopped, output.text)
                    }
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
            notes.extend(self.place.jobs.news());
            for note in notes {
                context.add(&Entry::Note(note), true);
            }
            if turn::repeats(&last) {
                return Err(no_answer("it repeats the same call"));
            }
        }
        Err(no_answer(&format!(
            "it did not come to an end in {most} steps"
        )))
    }

    /// A call, for the user who watches.
    fn shown(&self, call: &str, patch: ToolPatch) {
        self.client.apart_event(AgentEvent::Tool {
            session: self.client.id.clone(),
            id: ToolId(call.into()),
            patch,
        });
    }

    fn instructions(&self) -> String {
        let mut system = format!(
            "{INSTRUCTIONS}\nThe project is in {}.\n",
            self.place.cwd.display()
        );
        for dir in &self.place.others {
            system.push_str(&format!("Another one is in {}.\n", dir.display()));
        }
        system
    }

    /// What it has to know in the directories of a file, if it changes something.
    fn meet(
        &mut self,
        path: &Path,
        context: &Context,
        notes: &[String],
        most: usize,
    ) -> Vec<String> {
        let Some(writer) = &mut self.writer else {
            return Vec::new();
        };
        let is_known =
            |heading: &str| context.has(heading) || notes.iter().any(|note| note.contains(heading));
        let skipped = &mut writer.skipped;
        turn::met(path, most, &self.place, skipped, &is_known, &self.cancel).0
    }

    /// Whether it may do this. One that writes can ask the user, but not for changes outside of
    /// its copy: they would not be seen with the others.
    fn may(&self, call: &str, intent: &Intent, kind: ToolKind) -> Result<(), ToolError> {
        let mode = self.session.settings().mode;
        let Some(writer) = &self.writer else {
            return match (&intent.need, self.rules.decide(mode, intent)) {
                (Need::Nothing | Need::ReadOutside(_), Decision::Run) => Ok(()),
                (Need::Write | Need::WriteOutside(_), _) => Err(ToolError(ONLY_TEMP.into())),
                _ => {
                    let text = "Not allowed for you: the user would have to say yes. Go on without \
                                it, and say in your answer that it is missing.";
                    Err(ToolError(text.into()))
                }
            };
        };
        let decision = self.rules.decide(mode, intent);
        match (&intent.need, decision) {
            (_, Decision::Refuse(why)) => Err(ToolError(why.into())),
            (Need::WriteOutside(why), _) => Err(ToolError(format!(
                "Not allowed for you: {why}. You can change only files of the project. Say in your \
                 answer what should be changed."
            ))),
            // The user is asked when it comes into the project.
            (Need::Write, _) | (_, Decision::Run) => Ok(()),
            (_, Decision::Ask) => {
                let ask = PermissionAsk {
                    tool: self.id.clone(),
                    details: turn::details(kind, intent),
                    options: permission::options(intent),
                    question: None,
                    from: Some(Asker {
                        name: writer.name.clone(),
                        call: ToolId(call.into()),
                    }),
                };
                let (session, client) = (&self.session, &self.client);
                turn::permit(session, client, &self.rules, intent, ask, &self.cancel).map(drop)
            }
        }
    }

    /// Do it if it is allowed. The path if it was about a file.
    fn call(
        &mut self,
        call: &str,
        known: Result<Known, ToolError>,
    ) -> Result<(Output, Option<PathBuf>), ToolError> {
        let (tool, args) = known?;
        if self.cancel.is_cancelled() {
            return Err(ToolError(STOPPED.into()));
        }
        let intent = tool.plan(&args, &self.place)?;
        let spec = tool.spec();
        // The user sees what it does.
        let title = format!("{} {}", spec.name, intent.title);
        let shown = ToolPatch {
            title: Some(title.clone()),
            ..turn::details(spec.kind, &intent)
        };
        self.shown(call, shown);
        self.may(call, &intent, spec.kind)?;
        let line = format!("{title}\n");
        self.work.calls(title);
        let patch = ToolPatch {
            live_output: Some(line),
            ..ToolPatch::default()
        };
        self.client.tool_event(&self.id, patch);
        self.place.sandboxed = self.session.settings().sandbox;
        let live = |text| {
            let patch = ToolPatch {
                live_output: Some(text),
                ..ToolPatch::default()
            };
            self.shown(call, patch);
        };
        let job = Job {
            cancel: &self.cancel,
            place: &self.place,
            live: &live,
            is_called: &|| false,
        };
        let output = tool.run(&args, &intent, &job)?;
        let is_file = turn::FILES.contains(&spec.name.as_str());
        Ok((output, is_file.then_some(intent.path)))
    }
}
