//! What goes on while the model does something else: commands, which belong to the session
//! and end with it, and helpers, which belong to the turn. The model knows both by a number.

use std::fmt;
use std::io::Read as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::agent::Task;
use super::shell::{self, Kept, LAST_OUTPUT, TERM};
use super::work::Work;
use super::{Cancel, Intent, Need, Output, Place, Spec, TICK, Tool, ToolError, text_of};
use crate::backend::harness::sandbox::{self, State};
use crate::model::ToolKind;
use crate::process::Process;

pub const NAME: &str = "job";

/// So many at once. More are a mistake, or a loop.
const MAX_RUNNING: usize = 8;

/// A command that cannot work ends at once, and the model should know it at once.
const FIRST_LOOK: Duration = Duration::from_millis(400);

/// How long to wait if the model does not say it, and the most.
const WAIT: u64 = 60;
const MAX_WAIT: u64 = 3600;

/// Helpers of a session that have a record. Of more only those at work.
const MAX_KNOWN: usize = 50;

/// How long somebody else may take to stop one.
const STOPPING: Duration = Duration::from_secs(3);

/// The most of a command where it is only named.
const MAX_NAME: usize = 60;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct Now {
    /// The output that the model has not seen.
    kept: Kept,
    pipe_ended: bool,
    end: Option<String>,
    /// The model knows that it has ended.
    is_told: bool,
}

#[derive(Debug)]
struct Background {
    id: usize,
    command: String,
    sandboxed: State,
    started: Instant,
    now: Mutex<Now>,
    changed: Condvar,
    /// `None` when somebody has begun to stop it.
    process: Mutex<Option<Process>>,
}

impl Background {
    /// Wait until this is so, or the time is over.
    fn wait(&self, time: Duration, is_done: impl Fn(&Now) -> bool) -> MutexGuard<'_, Now> {
        let wait = self
            .changed
            .wait_timeout_while(lock(&self.now), time, |now| !is_done(now));
        wait.unwrap_or_else(PoisonError::into_inner).0
    }

    /// End it with everything it started. Returns when it is gone.
    fn finish(&self, why: Option<&str>) {
        let process = lock(&self.process).take();
        let Some(process) = process else {
            drop(self.wait(STOPPING, |now| now.end.is_some()));
            return;
        };
        let status = process.stop(Duration::ZERO, TERM);
        let mut now = self.wait(LAST_OUTPUT, |now| now.pipe_ended);
        let end = shell::how_it_ended(why, status);
        now.end = Some(end.unwrap_or_else(|| "exit code 0".into()));
        self.changed.notify_all();
    }

    fn name(&self) -> String {
        let line = self.command.lines().next().unwrap_or_default();
        let end = line.floor_char_boundary(MAX_NAME);
        let more = if end < self.command.len() { "…" } else { "" };
        format!("{}{more}", line.get(..end).unwrap_or_default())
    }
}

/// Those of a session, by their numbers.
#[derive(Debug, Default)]
pub struct Jobs {
    all: Mutex<Vec<Arc<Background>>>,
    /// Helpers, also those that the model waits for. Their answers come another way.
    helpers: Mutex<Vec<Arc<Work>>>,
    /// Numbers that the model knows from before yach was started again.
    used: AtomicUsize,
}

impl Jobs {
    /// Do not give the first numbers again.
    pub fn skip(&self, count: usize) {
        self.used.store(count, Ordering::Relaxed);
    }

    fn all(&self) -> Vec<Arc<Background>> {
        lock(&self.all).clone()
    }

    fn next_id(&self) -> usize {
        self.used.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A helper starts with this task.
    pub fn begin(&self, task: &Task, round: usize, cancel: Cancel) -> Arc<Work> {
        let work = Arc::new(Work::new(self.next_id(), task, round, cancel));
        let mut helpers = lock(&self.helpers);
        if helpers.len() >= MAX_KNOWN {
            helpers.retain(|one| !one.has_ended());
        }
        helpers.push(Arc::clone(&work));
        work
    }

    /// The helper that does this task already, and whether it is word by word the same.
    pub fn same(&self, task: &Task, round: usize) -> Option<(usize, bool)> {
        let helpers = lock(&self.helpers);
        let at_work = || helpers.iter().filter(|one| !one.has_ended());
        let same = at_work().find(|one| one.is_same(task));
        let alike = || at_work().find(|one| one.is_alike(task, round));
        same.map(|one| (one.id, true))
            .or_else(|| alike().map(|one| (one.id, false)))
    }

    /// A helper has ended, and the model does not know its answer.
    pub fn has_answers(&self) -> bool {
        lock(&self.helpers).iter().any(|one| one.has_news())
    }

    fn helper(&self, id: usize) -> Option<Arc<Work>> {
        let helpers = lock(&self.helpers);
        helpers.iter().find(|one| one.id == id).cloned()
    }

    pub fn running(&self) -> usize {
        let runs = |one: &&Arc<Background>| lock(&one.now).end.is_none();
        self.all().iter().filter(runs).count()
    }

    fn find(&self, id: usize) -> Result<Arc<Background>, ToolError> {
        let all = self.all();
        all.iter().find(|one| one.id == id).cloned().ok_or_else(|| {
            let helpers = lock(&self.helpers);
            let helpers = helpers.iter().map(|one| one.id);
            let mut ids: Vec<_> = all.iter().map(|one| one.id).chain(helpers).collect();
            ids.sort_unstable();
            let ids: Vec<_> = ids.iter().map(usize::to_string).collect();
            ToolError(match ids.is_empty() {
                true => format!("There is no job {id}: none was started since yach runs."),
                false => format!("There is no job {id}, only: {}.", ids.join(", ")),
            })
        })
    }

    /// Start one with `sh`. The text for the model has its number.
    pub fn start(&self, command: &str, place: &Place) -> Result<String, ToolError> {
        if self.running() >= MAX_RUNNING {
            return Err(ToolError(format!(
                "Not started: {MAX_RUNNING} jobs run already. Stop one that is not needed."
            )));
        }
        let sandboxed = place.sandboxed;
        let words = ["sh", "-c", command].map(str::to_string).into();
        let words = place.sandbox.command(sandboxed, words, place);
        let words = words.map_err(ToolError)?;
        let env = shell::environment(place, sandboxed);
        let started = Process::start_merged(&words, &place.cwd, &env, None);
        let (process, mut pipe) =
            started.map_err(|err| ToolError(format!("Cannot run a command here: {err}.")))?;
        let waiter = process.exit_waiter();
        let one = {
            let mut all = lock(&self.all);
            let one = Arc::new(Background {
                id: self.next_id(),
                command: command.into(),
                sandboxed,
                started: Instant::now(),
                now: Mutex::new(Now {
                    kept: Kept::new(place.outputs.as_deref()),
                    pipe_ended: false,
                    end: None,
                    is_told: false,
                }),
                changed: Condvar::new(),
                process: Mutex::new(Some(process)),
            });
            all.push(Arc::clone(&one));
            one
        };
        let reader = Arc::clone(&one);
        thread::spawn(move || {
            let mut buffer = [0; 16 * 1024];
            while let Ok(count @ 1..) = pipe.read(&mut buffer) {
                let part = buffer.get(..count).unwrap_or_default();
                lock(&reader.now).kept.add(part);
            }
            lock(&reader.now).pipe_ended = true;
            reader.changed.notify_all();
        });
        let exited = Arc::clone(&one);
        thread::spawn(move || {
            waiter();
            exited.finish(None);
        });
        let id = one.id;
        if one.wait(FIRST_LOOK, |now| now.end.is_some()).end.is_none() {
            return Ok(format!(
                "{STARTED} as job {id}. The tool job reads its output, waits for it and stops it."
            ));
        }
        let text = self.look(id, Duration::ZERO, &Cancel::default(), &|| false, place)?;
        Ok(format!("Job {id} has ended already.\n{text}"))
    }

    /// What it wrote since the last look. Waits so long for its end.
    fn look(
        &self,
        id: usize,
        time: Duration,
        cancel: &Cancel,
        is_called: &dyn Fn() -> bool,
        place: &Place,
    ) -> Result<String, ToolError> {
        let one = self.find(id)?;
        let until = Instant::now() + time;
        let mut now = loop {
            let left = until.saturating_duration_since(Instant::now());
            let now = one.wait(left.min(TICK), |now| now.end.is_some());
            if now.end.is_some() || left.is_zero() || cancel.is_cancelled() {
                break now;
            }
            // Something else for the model came first.
            if self.has_answers() || is_called() {
                break now;
            }
        };
        let fresh = Kept::new(place.outputs.as_deref());
        let mut text = std::mem::replace(&mut now.kept, fresh).finish();
        if text.is_empty() {
            text.push_str("[no new output]\n");
        } else if !text.ends_with('\n') {
            text.push('\n');
        }
        match &now.end {
            Some(end) => {
                let hint = sandbox::hint(one.sandboxed, &text);
                let hint = hint.filter(|_| end.starts_with("exit code") && end != "exit code 0");
                let hint = hint.map_or(String::new(), |hint| format!("; {hint}"));
                text.push_str(&format!("[it has ended: {end}{hint}]"));
                now.is_told = true;
            }
            // Without a time the same look gives the same text, so that a loop is seen.
            None if time.is_zero() => text.push_str("[it still runs]"),
            None => {
                let seconds = one.started.elapsed().as_secs();
                text.push_str(&format!("[it still runs, since {seconds} s]"));
            }
        }
        Ok(text)
    }

    /// For the user.
    pub fn stop(&self, id: usize) -> Result<String, String> {
        let one = self.find(id).map_err(|ToolError(why)| why)?;
        if lock(&one.now).end.is_some() {
            return Err(format!("Job {id} has ended before."));
        }
        one.finish(Some("the user stopped it"));
        Ok(format!("Stopped job {id}: {}", one.name()))
    }

    /// For the model, when it has forgotten them.
    pub fn list_running(&self) -> String {
        let runs = |one: &Arc<Background>| lock(&one.now).end.is_none();
        let line = |one: Arc<Background>| format!("- job {}: {}\n", one.id, one.name());
        self.all().into_iter().filter(runs).map(line).collect()
    }

    /// What the model was told about the end of one. `None` if there is no such job, and nothing
    /// in it if it still runs, or if that is still to be told.
    pub fn told_end(&self, id: usize) -> Option<Option<String>> {
        let one = self.find(id).ok()?;
        let now = lock(&one.now);
        let end = now.end.as_ref().filter(|_| now.is_told);
        Some(end.map(|end| ended(id, &one.name(), end)))
    }

    /// Notes about those that have ended, each one once.
    pub fn news(&self) -> Vec<String> {
        let news = |one: Arc<Background>| {
            let mut now = lock(&one.now);
            let end = now.end.clone().filter(|_| !now.is_told)?;
            now.is_told = true;
            Some(ended(one.id, &one.name(), &end))
        };
        self.all().into_iter().filter_map(news).collect()
    }
}

impl fmt::Display for Jobs {
    /// For the user.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all = self.all();
        if all.is_empty() {
            return f.write_str("No command was started in the background.");
        }
        for one in all {
            let (id, name) = (one.id, one.name());
            match &lock(&one.now).end {
                Some(end) => writeln!(f, "- {id}, ended, {end}: {name}")?,
                None => {
                    let seconds = one.started.elapsed().as_secs();
                    writeln!(f, "- {id}, runs since {seconds} s: {name}")?;
                }
            }
        }
        f.write_str("\n/jobs stop NUMBER stops one. All of them end with the session.")
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        let stop = |one: Arc<Background>| thread::spawn(move || one.finish(Some("yach ends")));
        let threads: Vec<_> = self.all().into_iter().map(stop).collect();
        for thread in threads {
            let _ = thread.join();
        }
    }
}

/// How the result of a call starts that goes on.
pub const STARTED: &str = "Started in the background";

/// Before the list of [`Jobs::list_running`].
pub const LISTED: &str = "[yach: these run in the background:]";

const JOB: &str = "[yach: job ";

fn ended(id: usize, name: &str, end: &str) -> String {
    format!("{JOB}{id} ({name}) has ended: {end}. The tool job reads its last output.]")
}

/// The same for one of a yach that was closed.
pub fn gone(id: usize) -> String {
    format!(
        "{JOB}{id} is not known any more, the program was started again. It has ended, unless the \
         program crashed.]"
    )
}

/// The number in such a note.
pub fn ended_in(note: &str) -> Option<usize> {
    note.strip_prefix(JOB)?.split_once(' ')?.0.parse().ok()
}

/// The numbers in a text that has the list.
pub fn listed_in(text: &str) -> impl Iterator<Item = usize> {
    let list = text.split_once(LISTED).map_or("", |(_, list)| list);
    let lines = list.trim_start().lines();
    lines.map_while(|line| line.strip_prefix("- job ")?.split_once(':')?.0.parse().ok())
}

pub struct JobTool(Spec);

impl JobTool {
    pub fn new() -> Self {
        Self(Spec {
            name: NAME.into(),
            description: "Look after a command or helper in the background. read gives new \
                          output or what it does, wait returns when it has ended, stop ends it."
                .into(),
            input: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer"},
                    "action": {"type": "string", "enum": ["read", "wait", "stop"]},
                    "timeout": {"type": "integer", "description": "Seconds to wait for a command, 60 if not given"}
                },
                "required": ["id", "action"],
                "additionalProperties": false
            }),
            kind: ToolKind::Execute,
        })
    }
}

fn id_of(args: &Value) -> usize {
    let id = args.get("id").and_then(Value::as_u64).unwrap_or(0);
    usize::try_from(id).unwrap_or(usize::MAX)
}

/// Its answer is not here: it comes after the results of all calls, as if nobody had waited.
fn about_helper(work: &Work, args: &Value, job: &super::Job) -> Result<Output, ToolError> {
    let what = text_of(args, "action");
    let text = match what {
        "wait" => {
            // The time counts only when nothing comes from it: to look whether it is ready
            // would only slow it down.
            let time = Duration::from_secs(shell::seconds(args, WAIT, MAX_WAIT)?);
            let start = Instant::now();
            while !work.has_ended()
                && !job.cancel.is_cancelled()
                && !job.place.jobs.has_answers()
                && !(job.is_called)()
                && !(work.is_silent() && start.elapsed() >= time)
            {
                thread::sleep(TICK);
            }
            work.state(true)
        }
        "stop" => {
            work.stop("You have stopped it before it was done.");
            let start = Instant::now();
            while !work.has_ended() && start.elapsed() < STOPPING {
                thread::sleep(TICK);
            }
            work.state(true)
        }
        _ if work.has_ended() => work.state(false),
        _ => format!(
            "{}. Do not look again and again, wait for it",
            work.state(false)
        ),
    };
    Ok(Output {
        is_stopped: job.cancel.is_cancelled(),
        ..Output::text(format!("[{text}]"))
    })
}

impl Tool for JobTool {
    fn spec(&self) -> &Spec {
        &self.0
    }

    fn view(&self, args: &Value, place: &Place) -> Intent {
        let id = id_of(args);
        let what = match text_of(args, "action") {
            "wait" => "Wait for",
            "stop" => "Stop",
            _ => "Look at",
        };
        let jobs = &place.jobs;
        let helper = jobs.helper(id).map(|one| one.name());
        let name = helper.or_else(|| jobs.find(id).ok().map(|one| one.name()));
        let name = name.map_or(String::new(), |name| format!(": {name}"));
        // The user has allowed the command, and it can do nothing to others.
        Intent::new(format!("{what} job {id}{name}"), Need::Nothing)
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let id = id_of(args);
        if place.jobs.helper(id).is_none() {
            place.jobs.find(id)?;
        }
        shell::seconds(args, WAIT, MAX_WAIT)?;
        Ok(self.view(args, place))
    }

    fn run(&self, args: &Value, _: &Intent, job: &super::Job) -> Result<Output, ToolError> {
        let id = id_of(args);
        let jobs = &job.place.jobs;
        if let Some(work) = jobs.helper(id) {
            return about_helper(&work, args, job);
        }
        let time = match text_of(args, "action") {
            "wait" => Duration::from_secs(shell::seconds(args, WAIT, MAX_WAIT)?),
            "stop" => {
                jobs.find(id)?.finish(Some("stopped"));
                Duration::ZERO
            }
            _ => Duration::ZERO,
        };
        Ok(Output {
            text: jobs.look(id, time, job.cancel, job.is_called, job.place)?,
            is_stopped: job.cancel.is_cancelled(),
            images: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::{Project, run};

    fn start(p: &Project, command: &str) -> String {
        let args = json!({"command": command, "background": true});
        match run("shell", args, &p.place) {
            Ok(output) => output.text,
            Err(ToolError(text)) => format!("error: {text}"),
        }
    }

    fn job(p: &Project, id: usize, action: &str, timeout: u64) -> String {
        let args = json!({"id": id, "action": action, "timeout": timeout});
        match run("job", args, &p.place) {
            Ok(output) => output.text,
            Err(ToolError(text)) => format!("error: {text}"),
        }
    }

    #[test]
    fn from_start_to_end() {
        let p = Project::new();
        let go = p.place.cwd.join("go");
        let wait = format!("until [ -e {} ]; do sleep 0.05; done", go.display());
        let text = start(&p, &format!("echo a; {wait}; echo b; exit 3"));
        assert!(
            text.starts_with("Started in the background as job 1."),
            "{text}"
        );
        assert_eq!(job(&p, 1, "read", 1), "a\n[it still runs]");
        assert_eq!(job(&p, 1, "read", 1), "[no new output]\n[it still runs]");
        assert!(job(&p, 1, "wait", 1).starts_with("[no new output]\n[it still runs, since "));
        assert!(p.place.jobs.news().is_empty() && p.place.jobs.running() == 1);
        std::fs::write(&go, "").unwrap();
        assert_eq!(job(&p, 1, "wait", 20), "b\n[it has ended: exit code 3]");
        // The model knows it now.
        assert!(p.place.jobs.news().is_empty() && p.place.jobs.running() == 0);
        assert_eq!(
            job(&p, 1, "stop", 1),
            "[no new output]\n[it has ended: exit code 3]"
        );
        // One that ends at once says why at once.
        let text = start(&p, "echo no; exit 1");
        assert_eq!(
            text,
            "Job 2 has ended already.\nno\n[it has ended: exit code 1]"
        );
        assert!(job(&p, 7, "read", 1).contains("only: 1, 2"));
        assert!(job(&p, 1, "wait", 9999).contains("timeout must be"));
    }

    /// H3: what a job has started goes with it, however it ends.
    #[test]
    fn nothing_is_left() {
        let mut p = Project::new();
        let deaf = |name: &str| {
            format!(
                "trap '' TERM; (trap '' TERM; while :; do sleep 60; done) & \
                 echo $$ $! > {name}; while :; do sleep 60; done"
            )
        };
        let alive = |name: &str| {
            let pids = std::fs::read_to_string(p.place.cwd.join(name)).unwrap();
            let is_there = |pid: &&str| {
                let mut kill = std::process::Command::new("kill");
                kill.args(["-0", pid]).output().unwrap().status.success()
            };
            pids.split_whitespace().filter(is_there).count()
        };
        start(&p, &deaf("one"));
        start(&p, &deaf("two"));
        assert_eq!((alive("one"), alive("two")), (2, 2));
        assert!(job(&p, 1, "stop", 1).ends_with("[it has ended: stopped]"));
        assert_eq!((alive("one"), alive("two")), (0, 2));
        // As when the session ends.
        drop(std::mem::take(&mut p.place.jobs));
        let pids = std::fs::read_to_string(p.place.cwd.join("two")).unwrap();
        // The system may still have to take note of it.
        let is_there = || {
            let mut ps = std::process::Command::new("ps");
            let ps = ps.args(["-p", &pids.trim().replace(' ', ",")]).output();
            ps.unwrap().status.success()
        };
        let start = Instant::now();
        while is_there() {
            assert!(start.elapsed() < Duration::from_secs(5), "{pids}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn limits_and_news() {
        let p = Project::new();
        p.place.jobs.skip(4);
        for n in 5..13 {
            assert!(start(&p, "sleep 60").contains(&format!("as job {n}.")));
        }
        assert!(start(&p, "true").starts_with("error: Not started: 8 jobs"));
        assert!(p.place.jobs.stop(5).unwrap().ends_with("job 5: sleep 60"));
        assert!(p.place.jobs.stop(5).is_err());
        let news = p.place.jobs.news();
        assert!(news.len() == 1 && news[0].contains("job 5 (sleep 60) has ended: the user"));
        assert!(p.place.jobs.news().is_empty());
        // H9
        assert!(start(&p, "yes 0123456789; sleep 60").contains("as job 13"));
        let text = job(&p, 13, "read", 1);
        assert!(
            text.len() < 52 * 1024 && text.contains("all of it is in"),
            "{}",
            text.len()
        );
        assert!(job(&p, 13, "stop", 1).len() < 52 * 1024);
        let list = p.place.jobs.to_string();
        assert!(
            list.contains("- 5, ended, the user stopped it: sleep 60\n"),
            "{list}"
        );
        assert!(list.contains("- 6, runs since "), "{list}");
    }
}
