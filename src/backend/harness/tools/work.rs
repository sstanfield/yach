//! What is known of a helper at work. Whether it is stuck shows in what comes from its
//! server, not in how long it takes: a big task may take an hour.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::Cancel;
use super::agent::{Task, short};

/// So long nothing may come before somebody should know it. A server that reads a long
/// request for the first time is as quiet.
pub const SILENT: Duration = Duration::from_secs(3 * 60);

#[derive(Debug)]
pub struct Work {
    pub id: usize,
    /// All of the task, and who was asked.
    task: String,
    helper: Option<String>,
    /// Counts the answers of the model: which one has started it.
    round: usize,
    started: Instant,
    cancel: Cancel,
    now: Mutex<Now>,
}

#[derive(Debug)]
struct Now {
    /// It has a place among those that work with its server.
    has_place: bool,
    step: usize,
    /// Its last call.
    call: String,
    /// The last sign of life.
    heard: Instant,
    /// Its server had no answer, and is asked again.
    is_trying: bool,
    has_ended: bool,
    /// Nobody waits for it at the call that started it.
    is_background: bool,
    /// The model has its answer.
    is_told: bool,
    /// Who has stopped it, as the model reads it.
    stopped: Option<&'static str>,
}

impl Work {
    pub fn new(id: usize, task: &Task, round: usize, cancel: Cancel) -> Self {
        Self {
            id,
            task: task.text.clone(),
            helper: task.helper.clone(),
            round,
            started: Instant::now(),
            cancel,
            now: Mutex::new(Now {
                has_place: false,
                step: 0,
                call: String::new(),
                heard: Instant::now(),
                is_trying: false,
                has_ended: false,
                is_background: false,
                is_told: false,
                stopped: None,
            }),
        }
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn name(&self) -> String {
        short(&self.task)
    }

    pub fn has_place(&self, has_place: bool) {
        let mut now = self.now();
        now.has_place = has_place;
        now.heard = Instant::now();
    }

    pub fn step(&self, step: usize) {
        self.now().step = step;
    }

    pub fn calls(&self, call: String) {
        let mut now = self.now();
        now.call = call;
        now.heard = Instant::now();
    }

    /// Something came from its server.
    pub fn heard(&self) {
        let mut now = self.now();
        now.heard = Instant::now();
        now.is_trying = false;
    }

    pub fn tries_again(&self) {
        self.now().is_trying = true;
    }

    pub fn goes_to_background(&self) {
        self.now().is_background = true;
    }

    /// `text` is the answer then.
    pub fn stop(&self, text: &'static str) {
        let mut now = self.now();
        if !now.has_ended {
            now.stopped.get_or_insert(text);
            self.cancel.cancel();
        }
    }

    pub fn stopped(&self) -> Option<&'static str> {
        self.now().stopped
    }

    pub fn end(&self) {
        self.now().has_ended = true;
    }

    pub fn has_ended(&self) -> bool {
        self.now().has_ended
    }

    pub fn is_told(&self) {
        self.now().is_told = true;
    }

    /// The model does not wait for it, and does not have its answer yet.
    pub fn has_news(&self) -> bool {
        let now = self.now();
        now.has_ended && now.is_background && !now.is_told
    }

    /// Nothing comes although something should.
    pub fn is_silent(&self) -> bool {
        let now = self.now();
        now.has_place && !now.has_ended && now.heard.elapsed() >= SILENT
    }

    /// It was asked for the same, word by word.
    pub fn is_same(&self, task: &Task) -> bool {
        self.helper == task.helper
            && self
                .task
                .split_whitespace()
                .eq(task.text.split_whitespace())
    }

    /// It looks like the same in other words, and the model may have forgotten this one. In
    /// one answer it has not: there it gives similar tasks for different files.
    pub fn is_alike(&self, task: &Task, round: usize) -> bool {
        self.round != round && self.helper == task.helper && are_alike(&self.task, &task.text)
    }

    /// For the model. Without the times the text stays the same as long as nothing happens,
    /// so that a loop is seen.
    pub fn state(&self, with_times: bool) -> String {
        let now = self.now();
        match (now.has_ended, now.is_told) {
            (true, true) => return "it has ended, and you have its answer".into(),
            (true, false) => return "it has ended, its answer follows".into(),
            _ => {}
        }
        let mut text = String::from("it still works");
        if now.stopped.is_some() {
            text = "it is about to stop".into();
        } else if !now.has_place {
            text = "it waits, its server is busy with others".into();
        } else {
            if now.step > 0 {
                text.push_str(&format!(", step {}", now.step));
            }
            if !now.call.is_empty() {
                text.push_str(&format!(", last call: {}", now.call));
            }
        }
        let quiet = now.heard.elapsed();
        if now.is_trying {
            text.push_str("; its server had no answer and is asked again");
        } else if now.has_place && quiet >= SILENT {
            text.push_str(&format!(
                "; nothing came from its server for {} min: that can be a long request, or it hangs",
                quiet.as_secs() / 60
            ));
        } else if now.has_place && with_times {
            text.push_str(&format!("; last sign of life {} s ago", quiet.as_secs()));
        }
        if with_times {
            text.push_str(&format!(
                "; started {} s ago",
                self.started.elapsed().as_secs()
            ));
        }
        text
    }
}

/// With less there is too little to tell.
const LEAST_WORDS: usize = 20;

/// Most words of the shorter one are in the longer one: the second time a model often writes
/// less.
fn are_alike(a: &str, b: &str) -> bool {
    let words = |text: &str| -> std::collections::HashSet<String> {
        let words = text.split(|c: char| !c.is_alphanumeric() && c != '_');
        words
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let (a, b) = (words(a), words(b));
    let least = a.len().min(b.len());
    least >= LEAST_WORDS && a.intersection(&b).count() * 4 >= least * 3
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(text: &str) -> Task {
        Task {
            text: text.into(),
            helper: None,
            is_background: true,
        }
    }

    const LONG: &str = "You verify the findings of a review. Read each file that is named, look \
                        at the lines, and say for every finding whether it is right, wrong, or \
                        only partly so, with the reason. Change nothing.";

    #[test]
    fn the_same_task_again() {
        let work = Work::new(1, &task(LONG), 1, Cancel::default());
        assert!(work.is_same(&task(&LONG.replace(' ', "\n"))));
        let shorter = "Verify the findings of a review: read each file that is named, look at the \
                       lines, and say for every finding whether it is right or wrong, with the \
                       reason.";
        assert!(work.is_alike(&task(shorter), 2) && !work.is_same(&task(shorter)));
        // Many at once is on purpose.
        assert!(!work.is_alike(&task(shorter), 1));
        let other = "Find all places that open a socket, a pipe or a file, list them with their \
                     line, how errors are handled there, who closes them again, which thread that \
                     happens in, and what a test would need";
        assert!(!work.is_alike(&task(other), 2));
        assert!(!are_alike("find foo in src", "find bar in src"));
        // A second opinion.
        let architect = Task {
            helper: Some("architect".into()),
            ..task(LONG)
        };
        assert!(!work.is_same(&architect) && !work.is_alike(&architect, 2));
    }

    #[test]
    fn what_it_does() {
        let work = Work::new(1, &task("x"), 1, Cancel::default());
        assert!(work.state(false).starts_with("it waits"));
        work.has_place(true);
        work.step(3);
        work.calls("read a.rs".into());
        assert_eq!(
            work.state(false),
            "it still works, step 3, last call: read a.rs"
        );
        assert!(work.state(true).contains("last sign of life 0 s ago"));
        assert!(!work.is_silent());
        work.now().heard = Instant::now().checked_sub(SILENT).unwrap();
        assert!(work.is_silent() && work.state(false).contains("for 3 min"));
        // Who waits for a place is not silent, however long it takes.
        work.now().has_place = false;
        assert!(!work.is_silent());
        work.has_place(true);
        work.tries_again();
        assert!(work.state(false).contains("asked again"));
        work.heard();
        assert!(!work.state(false).contains("asked again"));
        work.goes_to_background();
        work.end();
        assert!(work.has_news() && work.state(false).ends_with("its answer follows"));
        work.is_told();
        assert!(!work.has_news() && work.state(false).ends_with("you have its answer"));
    }
}
