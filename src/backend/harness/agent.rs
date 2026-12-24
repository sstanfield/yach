//! A helper for the model: it searches with a context of its own, and only its answer comes
//! back. What it has read does not fill the conversation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::Session;
use super::client::{Client, Failure};
use super::compact::room;
use super::context::Context;
use super::model::Model;
use super::model::chat::Reply;
use super::permission::{Decision, Rules};
use super::session::{Call, Entry};
use super::tools::agent::{self as tool, Pick, Task, short};
use super::tools::work::Work;
use super::tools::{self, Cancel, Job, Known, Output, Place, TICK, ToolError, Tools};
use super::turn::{self, Turns};
use crate::model::{AgentEvent, Role, Tokens, ToolContent, ToolId, ToolPatch, ToolStatus};

const INSTRUCTIONS: &str = include_str!("agent.md");

/// It can only look: nobody sees each of its steps.
pub const TOOLS: [&str; 3] = ["read", "grep", "find"];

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
            tools: self.tools.only(&TOOLS),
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
    name: Option<String>,
    /// It has more than one model.
    has_choice: bool,
    /// The models that it has not taken yet.
    pool: Pool,
    until: Option<Instant>,
    cancel: Cancel,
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

    fn search(&mut self, id: &ToolId, task: &str) -> Result<String, ToolError> {
        let (mut model, mut slot) = self.next_model(id, task)?;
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
        let most = self.client.common.helper_steps;
        for step in 1..=most {
            self.work.step(step);
            if self.until.is_some_and(|until| Instant::now() >= until) {
                return Err(no_answer("the time for this turn is over"));
            }
            if step == most {
                context.add(&Entry::Note(LAST_STEP.into()), true);
            }
            let room = room(&model);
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
                reply => reply.map_err(why)?,
            };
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
            context.add(&turn::entry(&reply, list, &model), model.thoughts);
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
        let call = format!("{} {}", tool.spec().name, intent.title);
        let line = format!("{call}\n");
        self.work.calls(call);
        let patch = ToolPatch {
            live_output: Some(line),
            ..ToolPatch::default()
        };
        self.client.tool_event(id, patch);
        let job = Job {
            cancel: &self.cancel,
            place: &self.place,
            live: &|_| {},
            is_called: &|| false,
        };
        tool.run(&args, &intent, &job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_next() {
        let entry = |url: &str, parallel| {
            let mut model = Model::new("m", url, "x", None).unwrap();
            model.parallel = parallel;
            (model, Arc::<Server>::default())
        };
        let models = vec![
            entry("http://a", 1),
            entry("http://b", 4),
            entry("http://c", 2),
        ];
        let mut pool = Pool {
            models,
            pick: Pick::Free,
        };
        let work = |pool: &Pool, now: [usize; 3]| {
            for ((_, server), now) in pool.models.iter().zip(now) {
                server.working.store(now, Ordering::Relaxed);
            }
        };
        assert_eq!(pool.order(), [0, 1, 2]);
        work(&pool, [1, 2, 0]);
        assert_eq!(pool.order(), [2, 1, 0]);
        pool.pick = Pick::Order;
        assert_eq!(pool.order(), [0, 1, 2]);
        // It waits for this one, though others are free.
        pool.pick = Pick::Turns;
        assert_eq!(pool.order(), [0]);
        pool.models[0].1.set_away(true);
        assert_eq!(pool.order(), [1]);
        // If all are away there is nothing better.
        pool.models[1].1.set_away(true);
        pool.models[2].1.set_away(true);
        assert_eq!(pool.order(), [0]);
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(pool.take(&cancel).is_none());
    }
}
