//! Going back in the conversation: marks, `/forget` and `/back` (docs/REWIND.md).
//!
//! The context is a function of the entries of the session, and those only get more. To go back is
//! one more entry: it says after which of them the conversation goes on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use super::client::Failure;
use super::compact::{add_jobs, project_text, room};
use super::context::{self, Context, LOST};
use super::copy::some;
use super::session::{Entry, title};
use super::tools::{Cancel, Known, Place, Tools, agent, background, files, handover, plan};
use super::turn::{self, Turns};
use super::writer::{CHANGED, CHANGED_END};
use crate::model::{self, AgentEvent, PlanEntry, StopReason, Tokens, ToolKind};

/// The most of the last answer that a note has.
const MAX_ANSWER: usize = 1024;

/// The most of each prompt, and how many there are at most.
const MAX_PROMPT: usize = 300;
const MAX_PROMPTS: usize = 12;

/// The most of all notes of the model that go on from one note to the next.
const MAX_KEPT: usize = 4096;

const FORGOTTEN: &str = "[yach: the user has taken a part of the conversation out, you do not see \
                         it any more. It is done, so do not go on with it.";
const ELSEWHERE: &str = "[yach: the user went on from here in another way, and has now come back \
                         here. You do not see what was said meanwhile.";

const ASK_NOTE: &str = "[yach: the user takes the last part of this conversation out of the context, and \
                        you will not see it any more. Write a note now that takes its place, for \
                        yourself: what was found, decided and done, as far as it matters for the rest. \
                        At most ten lines. Which files have changed is added to it. Do not go on with \
                        the work and call no tool.]";

/// All that was said, also what is not in the context any more. The number of an entry is its line
/// in the file of the session.
#[derive(Default)]
pub struct History {
    /// And whether its thoughts were kept.
    entries: Vec<(Arc<Entry>, bool)>,
}

/// Where to go back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target<'a> {
    /// That of a side quest, or before the last prompt.
    Usual,
    Mark(&'a str),
    /// Before this prompt: from the start, the first is 1, or from the end, the last is -1.
    Prompt(i64),
}

impl<'a> Target<'a> {
    fn new(text: &'a str) -> Result<Self, String> {
        if let Ok(number) = text.parse() {
            return Ok(Self::Prompt(number));
        }
        match text {
            "" => Ok(Self::Usual),
            _ if text.contains([' ', ':', '\n']) => {
                Err(format!("{text:?} is no name of a mark, and no number"))
            }
            _ => Ok(Self::Mark(text)),
        }
    }
}

impl History {
    pub fn add(&mut self, entry: Arc<Entry>, keep_thoughts: bool) {
        self.entries.push((entry, keep_thoughts));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn has_prompt(&self) -> bool {
        let mut entries = self.entries.iter();
        entries.any(|(entry, _)| matches!(**entry, Entry::Prompt(_)))
    }

    fn get(&self, at: usize) -> Option<&Entry> {
        self.entries.get(at).map(|(entry, _)| &**entry)
    }

    /// The entries that the context has when there are only the first ones.
    fn path(&self, count: usize) -> Vec<usize> {
        let mut path = Vec::new();
        let mut left = count.min(self.entries.len());
        while left > 0 {
            left -= 1;
            path.push(left);
            if let Some(Entry::Back { to, .. }) = self.get(left) {
                // Never forward, whatever the file says.
                left = left.min(*to);
            }
        }
        path.reverse();
        path
    }

    /// The conversation as it is now.
    fn now(&self) -> Vec<usize> {
        self.path(self.entries.len())
    }

    fn prompts(&self, path: &[usize]) -> Vec<usize> {
        let is_prompt = |at: &usize| matches!(self.get(path[*at]), Some(Entry::Prompt(_)));
        (0..path.len()).filter(is_prompt).collect()
    }

    /// How many entries are before this prompt. What came with it goes too: the output of a command
    /// of the user, or a project.
    fn before(&self, number: i64) -> Result<usize, String> {
        let path = self.now();
        let prompts = self.prompts(&path);
        let count = prompts.len();
        let index = usize::try_from(number.unsigned_abs()).unwrap_or(usize::MAX);
        let index = match number {
            1.. => index.checked_sub(1),
            _ => count.checked_sub(index),
        };
        let at = index.and_then(|index| prompts.get(index));
        let at = *at.ok_or_else(|| match count {
            0 => "there is no prompt in the conversation".to_string(),
            1 => "there is only one prompt, 1 or -1".into(),
            _ => format!(
                "there are {count} prompts, from the start 1 to {count}, from the end -1 to -{count}"
            ),
        })?;
        let comes_with = |at: &usize| {
            matches!(
                self.get(path[*at]),
                Some(Entry::Ran { .. } | Entry::Note(_) | Entry::Project { .. } | Entry::Lost)
            )
        };
        let more = (0..at).rev().take_while(comes_with).count();
        let before = (at - more).checked_sub(1).map(|at| path[at]);
        Ok(match before.map(|at| (at, self.get(at))) {
            None => 0,
            // Nobody answered that, so the notes are its own.
            Some((_, Some(Entry::Prompt(_)))) => path[at - 1] + 1,
            Some((last, _)) => last + 1,
        })
    }

    /// The last mark with this name.
    fn mark(&self, wanted: &str) -> Option<(usize, usize)> {
        let mut entries = self.entries.iter().enumerate().rev();
        entries.find_map(|(at, (entry, _))| match &**entry {
            Entry::Mark { name, to } if name == wanted => Some((at, (*to).min(at))),
            _ => None,
        })
    }

    /// How many of the first entries stay.
    fn find(&self, target: Target<'_>) -> Result<usize, String> {
        let now = self.now();
        let to = match target {
            Target::Prompt(number) => return self.before(number),
            Target::Usual => match self.open_mark(&now) {
                Some(to) => to,
                None => return self.before(-1),
            },
            Target::Mark(name) => match self.mark(name) {
                Some((_, to)) => to,
                None => return Err(self.no_mark(name)),
            },
        };
        // `/rewind` can go there: with a note about what was before that would make no sense.
        match self.is_here(to) {
            true => Ok(to),
            false => Err("this mark is in a part of the conversation that was taken out".into()),
        }
    }

    /// Whether the context has what is there after so many entries.
    fn is_here(&self, to: usize) -> bool {
        let last = self.path(to).last().copied();
        last.is_none_or(|last| self.now().binary_search(&last).is_ok())
    }

    /// The place of the side quest. The mark is gone with the part that it began.
    fn open_mark(&self, now: &[usize]) -> Option<usize> {
        let (at, to) = self.mark("")?;
        now.binary_search(&at).is_ok().then_some(to)
    }

    /// The same when there were only the first entries.
    fn open_mark_at(&self, count: usize) -> Option<usize> {
        let entries = self.entries.get(..count)?.iter();
        let (at, to) = entries
            .enumerate()
            .rev()
            .find_map(|(at, (entry, _))| match &**entry {
                Entry::Mark { name, to } if name.is_empty() => Some((at, (*to).min(at))),
                _ => None,
            })?;
        self.path(count).binary_search(&at).is_ok().then_some(to)
    }

    /// Of all marks.
    fn names(&self) -> BTreeSet<&str> {
        let names = self.entries.iter().filter_map(|(entry, _)| match &**entry {
            Entry::Mark { name, .. } if !name.is_empty() => Some(name.as_str()),
            _ => None,
        });
        names.collect()
    }

    fn no_mark(&self, name: &str) -> String {
        let names: Vec<_> = self.names().into_iter().collect();
        match names.is_empty() {
            true => format!("there is no mark {name}, /mark {name} sets it"),
            false => format!("there is no mark {name}, only {}", names.join(", ")),
        }
    }

    /// The first one after this place: in the conversation as it is now, or if the place is not in
    /// it, in the part that was taken out.
    fn next_prompt(&self, to: usize) -> Option<&str> {
        let after = match self.is_here(to) {
            true => self.now().split_off(self.path(to).len()),
            false => (to..self.len()).collect(),
        };
        after.into_iter().find_map(|at| match self.get(at) {
            Some(Entry::Prompt(text)) => Some(text.as_str()),
            _ => None,
        })
    }

    /// Before the last time that it went back.
    fn before_back(&self) -> Option<usize> {
        let mut entries = self.entries.iter();
        entries.rposition(|(entry, _)| matches!(**entry, Entry::Back { .. }))
    }
}

/// The calls that have no result yet, with the names that the model used.
#[derive(Default)]
struct Calls(HashMap<String, (String, Option<Known>)>);

impl Calls {
    /// The call that ends with this entry, and the tool if there is one now.
    fn end(&mut self, entry: &Entry, tools: &Tools) -> Option<(String, Option<Known>)> {
        match entry {
            Entry::Answer { calls, .. } => {
                for call in calls {
                    let known = tools.known(&call.name, &call.arguments).ok();
                    self.0.insert(call.id.clone(), (call.name.clone(), known));
                }
                None
            }
            Entry::Result { id, .. } => self.0.remove(id),
            _ => None,
        }
    }
}

/// What the model knows after these entries.
#[derive(Default)]
pub struct Told {
    pub to_plan: bool,
    pub has_no_shell: bool,
    pub handed: Option<String>,
    pub plan: Vec<PlanEntry>,
    projects: Vec<PathBuf>,
    calls: Calls,
}

impl Told {
    /// The instructions have the projects of the configuration.
    pub fn new(place: &Place) -> Self {
        Self {
            projects: place.configured.clone(),
            ..Self::default()
        }
    }

    pub fn add(&mut self, entry: &Entry, tools: &Tools) {
        let ended = self.calls.end(entry, tools);
        match entry {
            Entry::Note(text) => match text.as_str() {
                turn::PLAN | turn::PLAN_FOR_OTHERS => {
                    self.to_plan = true;
                    self.handed = None;
                }
                turn::PLAN_ENDS => self.to_plan = false,
                turn::NO_SHELL => self.has_no_shell = true,
                turn::SHELL_AGAIN => self.has_no_shell = false,
                _ => {}
            },
            Entry::Project { dir, added } => {
                self.projects.retain(|known| known != dir);
                if *added {
                    self.projects.push(dir.clone());
                }
            }
            Entry::Result { text, failed, .. } => {
                let Some((_, Some((tool, args)))) = ended else {
                    return;
                };
                match tool.spec().name.as_str() {
                    plan::NAME if !failed => self.plan = plan::entries(&args),
                    handover::NAME if text.starts_with(handover::AGREED) => {
                        self.handed = handover::plan_in(handover::NAME, &args.to_string());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// What a part of the session has done outside of the conversation.
#[derive(Default)]
struct Done {
    files: BTreeSet<String>,
    /// What helpers brought into the project, in the words of their reports.
    by_helpers: BTreeSet<String>,
    commands: usize,
    /// Tools of the user and of MCP servers. yach does not know what they do.
    others: BTreeMap<String, usize>,
}

impl Done {
    fn new<'a>(entries: impl Iterator<Item = &'a Entry>, tools: &Tools, place: &Place) -> Self {
        let mut done = Self::default();
        let mut calls = Calls::default();
        for entry in entries {
            let ended = calls.end(entry, tools);
            match entry {
                Entry::Ran { .. } => done.commands += 1,
                Entry::Helper { text, .. } => done.by_helpers.extend(brought(text)),
                Entry::Result { text, failed, .. } => {
                    let Some((name, known)) = ended else {
                        continue;
                    };
                    if *failed && turn::did_not_run(text) {
                        continue;
                    }
                    let Some((tool, args)) = known else {
                        // It was there then, or the call has failed.
                        if !failed {
                            *done.others.entry(name).or_default() += 1;
                        }
                        continue;
                    };
                    let spec = tool.spec();
                    match spec.name.as_str() {
                        // Nobody knows whether a call without a result has done it.
                        "write" | "edit" if !failed || text == LOST => {
                            let path = args["path"].as_str().unwrap_or_default();
                            done.files.insert(files::as_given(path, place));
                        }
                        "shell" => done.commands += 1,
                        agent::NAME => done.by_helpers.extend(brought(text)),
                        name if tools.is_built_in(name) => {}
                        name => {
                            let only_looks = matches!(
                                spec.kind,
                                ToolKind::Read
                                    | ToolKind::Search
                                    | ToolKind::Fetch
                                    | ToolKind::Think
                            );
                            if !only_looks {
                                *done.others.entry(name.into()).or_default() += 1;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        done
    }

    /// Without a word if there is nothing to say.
    fn text(&self) -> String {
        let mut text = String::new();
        let files: Vec<_> = self.files.iter().cloned().collect();
        let files = (!files.is_empty()).then(|| some(&files));
        let files: Vec<_> = files.into_iter().chain(self.by_helpers.clone()).collect();
        if !files.is_empty() {
            text.push_str(&format!(
                " Files changed in it, and they stay so: {}. Read them again before you rely on \
                 what you know of them.",
                files.join(", ")
            ));
        }
        match self.commands {
            0 => {}
            1 => text.push_str(" One command ran, it may have changed more."),
            count => text.push_str(&format!(
                " {count} commands ran, they may have changed more."
            )),
        }
        if !self.others.is_empty() {
            let others = self.others.iter().map(|(name, count)| match count {
                1 => name.clone(),
                _ => format!("{name} ({count} times)"),
            });
            let others: Vec<_> = others.collect();
            text.push_str(&format!(
                " These tools ran, and may have changed more too: {}.",
                others.join(", ")
            ));
        }
        text
    }
}

/// The files in the report of a helper that wrote.
fn brought(report: &str) -> Option<String> {
    let (_, rest) = report.rsplit_once(CHANGED)?;
    Some(rest.split_once(CHANGED_END)?.0.into())
}

/// In one line, and not too long.
fn short(text: &str, most: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let end = text.floor_char_boundary(most);
    let more = if end < text.len() { "…" } else { "" };
    format!("{}{more}", &text[..end])
}

/// As much of the notes as goes on, from the end.
fn last_of(notes: &str) -> &str {
    &notes[notes.ceil_char_boundary(notes.len().saturating_sub(MAX_KEPT))..]
}

fn prompts(count: usize) -> String {
    match count {
        1 => "1 prompt".into(),
        _ => format!("{count} prompts"),
    }
}

impl Turns {
    /// `/mark [NAME] [NUMBER]`
    pub fn mark(&mut self, rest: &str) -> String {
        self.set_mark(rest)
            .unwrap_or_else(|why| format!("Nothing was changed: {why}."))
    }

    fn set_mark(&mut self, rest: &str) -> Result<String, String> {
        let words: Vec<_> = rest.split_whitespace().collect();
        let (name, number) = match words[..] {
            [] => ("", None),
            [one] => match Target::new(one)? {
                Target::Prompt(number) => ("", Some(number)),
                _ => (one, None),
            },
            [name, number] => match (Target::new(name)?, Target::new(number)?) {
                (Target::Mark(name), Target::Prompt(number)) => (name, Some(number)),
                _ => return Err("use /mark, /mark NAME, /mark -2 or /mark NAME -2".into()),
            },
            _ => return Err("a name of a mark is one word".into()),
        };
        let to = match number {
            Some(number) => self.history.before(number)?,
            None => self.history.entries.len(),
        };
        self.record(
            &Entry::Mark {
                name: name.into(),
                to,
            },
            true,
        );
        self.find_marked();
        self.show_usage();
        let place = match number.and_then(|_| self.history.next_prompt(to)) {
            Some(prompt) => format!("before »{}«", title(prompt)),
            None => "here".into(),
        };
        Ok(match name {
            "" => format!("Marked, {place}. /forget takes out what comes after it."),
            _ => {
                format!("Marked as {name}, {place}. /forget {name} takes out what comes after it.")
            }
        })
    }

    /// `/forget [NAME or NUMBER] [: WHAT MATTERS]`
    pub fn forget_part(
        &mut self,
        rest: &str,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> (String, StopReason) {
        let (target, focus) = rest.split_once(':').unwrap_or((rest, ""));
        let (target, focus) = (target.trim(), focus.trim());
        let to = Target::new(target).and_then(|target| self.history.find(target));
        let to = to.and_then(|to| self.gone(to).map(|_| to));
        let done = match to {
            Ok(to) if !focus.is_empty() => match self.ask_for_note(to, focus, cancel, tokens) {
                Ok(Some(note)) => self.take_out_from(to, Some(&note)),
                Ok(None) => Err("the model did not write a note".into()),
                Err(why) => return (String::new(), why.into()),
            },
            Ok(to) => self.take_out_from(to, None),
            Err(why) => Err(why),
        };
        let said = done.unwrap_or_else(|why| format!("Nothing was changed: {why}."));
        (said, StopReason::Done)
    }

    /// The words of the model for what goes. It still has all of it, so its server does too.
    fn ask_for_note(
        &mut self,
        to: usize,
        focus: &str,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> Result<Option<String>, Failure> {
        let model = self.model(cancel)?;
        let first = self.history.next_prompt(to).map(title).unwrap_or_default();
        let question = format!("{ASK_NOTE}\nThe part starts with: {first}\nWhat matters: {focus}");
        let id = self.aside("Writes a note about what is taken out");
        self.client.aside = Some(id.clone());
        let note = self.ask_aside(&model, room(&model), &question, cancel, tokens);
        self.client.aside = None;
        let is_there = matches!(note, Ok(Some(_)));
        self.ended(&id, String::new(), !is_there);
        note
    }

    /// The turn of `/once` is over, which began after so many entries.
    pub fn end_once(&mut self, start: usize, reason: &StopReason) {
        if *reason == StopReason::Done {
            // It says what it did in a line of its own.
            let _ = self.take_out_from(start, None);
        } else {
            // Others came while it worked, and /forget alone would go to an open mark.
            let since = self.history.now().split_off(self.history.path(start).len());
            let count = self.history.prompts(&since).len();
            self.send(AgentEvent::Warning(format!(
                "it was not done, so it stays in the context. /forget -{count} takes it out"
            )));
        }
    }

    /// What goes when only these entries stay.
    fn gone(&self, to: usize) -> Result<Vec<usize>, String> {
        let (now, stays) = (self.history.now(), self.history.path(to));
        let gone: Vec<_> = now.get(stays.len()..).unwrap_or_default().to_vec();
        let is_of_yach = |at: &usize| match self.history.get(*at) {
            Some(Entry::Mark { .. } | Entry::Note(_) | Entry::Lost) => true,
            // They would be said again.
            Some(Entry::Project { .. } | Entry::Helper { .. }) => true,
            // It says what was taken out from here before.
            Some(Entry::Back { to: other, .. }) => *other == to,
            _ => false,
        };
        if gone.iter().all(is_of_yach) {
            return Err("nothing was said since then".into());
        }
        Ok(gone)
    }

    /// The note is that of the model, or else the last answer.
    fn take_out_from(&mut self, to: usize, by_model: Option<&str>) -> Result<String, String> {
        let gone = self.gone(to)?;
        let count = self.history.prompts(&gone).len();
        let mut note = String::from(FORGOTTEN);
        let asked: Vec<_> = gone
            .iter()
            .filter_map(|at| match self.history.get(*at) {
                Some(Entry::Prompt(text)) => Some(format!("\n- {}", short(text, MAX_PROMPT))),
                _ => None,
            })
            .collect();
        if !asked.is_empty() {
            note.push_str(" The user asked in it:");
            let left_out = asked.len().saturating_sub(MAX_PROMPTS);
            if left_out > 0 {
                note.push_str(&format!("\n- ({} before these)", prompts(left_out)));
            }
            note.extend(asked.into_iter().skip(left_out));
            note.push('\n');
        }
        note.push_str(&self.done_since(to).text());
        let answer = gone
            .iter()
            .rev()
            .find_map(|at| match self.history.get(*at) {
                Some(Entry::Answer { text, calls, .. }) if calls.is_empty() => Some(text),
                _ => None,
            });
        // What the user wanted to keep is not lost when the same mark is used again.
        let older = gone.iter().filter_map(|at| match self.history.get(*at) {
            Some(Entry::Back { kept, .. }) if !kept.is_empty() => Some(kept.as_str()),
            _ => None,
        });
        let older = last_of(&older.collect::<Vec<_>>().join("\n")).to_string();
        if !older.is_empty() {
            note.push_str(&format!(
                "\nYour notes about what was taken out before that: {older}"
            ));
        }
        let mut kept = older;
        if let Some(text) = by_model {
            note.push_str(&format!("\nYour note about it: {text}"));
            if !kept.is_empty() {
                kept.push('\n');
            }
            kept.push_str(text);
            kept = last_of(&kept).into();
        } else if let Some(answer) = answer.filter(|text| !text.trim().is_empty()) {
            note.push_str(&format!(
                "\nYour last answer in it: {}",
                short(answer, MAX_ANSWER)
            ));
        }
        note.push(']');
        let first = self.history.next_prompt(to).map(title);
        let title = match count {
            0 => "Took what came since then out of the context".into(),
            _ => format!("Took {} out of the context", prompts(count)),
        };
        let mark = self.mark_before(to);
        let freed = self.go_back(to, title, note, kept);
        self.mark_again(mark);
        Ok(match first {
            Some(first) if count > 0 => format!(
                "Took out {} from »{first}« on. {freed} /back undoes it.",
                prompts(count)
            ),
            _ => format!("{freed} /back undoes it."),
        })
    }

    /// The place of the side quest, if only a part of it goes, but that has the mark.
    fn mark_before(&self, to: usize) -> Option<usize> {
        let (at, place) = self.history.mark("")?;
        let is_open = self.history.now().binary_search(&at).is_ok();
        let goes = self.history.path(to).binary_search(&at).is_err();
        (is_open && goes && place < to && self.history.is_here(to)).then_some(place)
    }

    fn mark_again(&mut self, place: Option<usize>) {
        if let Some(to) = place {
            let name = String::new();
            self.record(&Entry::Mark { name, to }, true);
            self.find_marked();
            self.show_usage();
        }
    }

    /// `/back`
    pub fn undo_back(&mut self, rest: &str) -> String {
        if !rest.is_empty() {
            return "Nothing was changed: /back takes nothing after it. /rewind goes to a mark or \
                    before a prompt."
                .into();
        }
        let Some(to) = self.history.before_back() else {
            return "Nothing was changed: nothing was taken out of this conversation.".into();
        };
        let mark = self.history.open_mark_at(to);
        let title = self.travel(to, "Back where it was");
        if mark != self.history.open_mark(&self.history.now()) {
            // One that was set after that has taken its place.
            self.mark_again(mark);
        }
        format!("{title} /back changes to the other one again.")
    }

    /// `/rewind [NAME or NUMBER]`
    pub fn rewind(&mut self, rest: &str) -> String {
        self.rewind_to(rest)
            .unwrap_or_else(|why| format!("Nothing was changed: {why}."))
    }

    fn rewind_to(&mut self, rest: &str) -> Result<String, String> {
        let (to, place) = match Target::new(rest)? {
            Target::Usual => {
                let places = self.places()?;
                self.send(AgentEvent::Places {
                    session: self.id.clone(),
                    places,
                });
                return Ok(String::new());
            }
            Target::Prompt(number) => {
                let to = self.history.before(number)?;
                let prompt = self.history.next_prompt(to).map(title);
                (to, format!("before »{}«", prompt.unwrap_or_default()))
            }
            Target::Mark(name) => match self.history.mark(name) {
                Some((_, to)) => (to, format!("at the mark {name}")),
                None => return Err(self.history.no_mark(name)),
            },
        };
        if self.history.is_here(to) {
            self.gone(to)?;
        }
        let mark = self.mark_before(to);
        let title = self.travel(to, &format!("The conversation is {place}"));
        self.mark_again(mark);
        Ok(format!("{title} /back undoes it."))
    }

    /// The marks, and the prompts from the last one on.
    fn places(&self) -> Result<Vec<model::Place>, String> {
        let now = self.history.now();
        let prompts = self.history.prompts(&now);
        let count = prompts.len();
        let mut places = Vec::new();
        for name in self.history.names() {
            let Some((_, to)) = self.history.mark(name) else {
                continue;
            };
            let next = self.history.next_prompt(to).map(title);
            places.push(model::Place {
                command: format!("/{} {name}", super::REWIND),
                name: format!("mark {name}"),
                detail: next.map_or("the end".into(), |next| format!("before: {next}")),
                prompt: None,
            });
        }
        for (at, prompt) in prompts.iter().enumerate().rev() {
            if let Some(Entry::Prompt(text)) = now.get(*prompt).and_then(|at| self.history.get(*at))
            {
                let (number, from_end) = (at + 1, count - at);
                places.push(model::Place {
                    command: format!("/{} {number}", super::REWIND),
                    name: format!("{:>4} {number:>4}", format!("-{from_end}")),
                    detail: title(text),
                    prompt: Some(text.clone()),
                });
            }
        }
        match places.is_empty() {
            true => Err("there is no prompt in the conversation".into()),
            false => Ok(places),
        }
    }

    /// Go to a place that can be in another part of the session.
    fn travel(&mut self, to: usize, place: &str) -> String {
        let (now, then) = (self.history.now(), self.history.path(to));
        let without = |one: &[usize], other: &[usize]| {
            let one: Vec<_> = one
                .iter()
                .filter(|at| other.binary_search(at).is_err())
                .copied()
                .collect();
            self.history.prompts(&one).len()
        };
        let (again, out) = (without(&then, &now), without(&now, &then));
        let done = self.done_since(to).text();
        let note = match done.is_empty() {
            true => String::new(),
            false => format!("{ELSEWHERE}{done}]"),
        };
        let again = (again > 0).then(|| format!("{} again", prompts(again)));
        let out = (out > 0).then(|| format!("{} taken out", prompts(out)));
        let changes: Vec<_> = again.into_iter().chain(out).collect();
        let title = match changes.is_empty() {
            true => place.to_string(),
            false => format!("{place}, with {}", changes.join(" and ")),
        };
        let freed = self.go_back(to, title.clone(), note, String::new());
        format!("{title}. {freed}")
    }

    /// Everything since then, also in parts that were taken out: files stay as they are.
    fn done_since(&self, to: usize) -> Done {
        let since = self.history.entries.get(to..).unwrap_or_default().iter();
        let entries = since.map(|(entry, _)| &**entry);
        Done::new(entries, &self.tools.everything(), &self.place)
    }

    /// Go on from these entries. What it says is about the size.
    fn go_back(&mut self, to: usize, title: String, mut note: String, kept: String) -> String {
        let before = self.context.size();
        // It is not about the place where the conversation is now.
        let ended = self.ended_since(to);
        let told = self.go_to(to);
        add_jobs(&mut note, &self.place.jobs);
        let note = note.trim().to_string();
        let id = self.aside(&title);
        let entry = Entry::Back {
            to,
            title,
            note: note.clone(),
            kept,
        };
        self.record(&entry, true);
        self.ended(&id, note, false);
        for entry in ended.into_iter().chain(self.other_projects(&told)) {
            self.record(&entry, true);
        }
        // Now, since a session that is opened again takes it from there whether it is off.
        self.tell_shell();
        // Nothing of it was read any more.
        self.place.seen.forget();
        self.find_marked();
        self.show_usage();
        self.freed(before)
    }

    /// Settings of the user stay as they are now, and the model has to know them. In entries of
    /// their own, so that it is not told again the next time.
    fn other_projects(&self, told: &Told) -> Vec<Entry> {
        let others = &self.place.others;
        let mut entries = Vec::new();
        for dir in others.iter().filter(|dir| !told.projects.contains(dir)) {
            let (texts, _) = context::of_project(dir, &self.place);
            let text = format!("{}\n{texts}", project_text(dir));
            let dir = dir.clone();
            entries.push(Entry::Project { dir, added: true });
            entries.push(Entry::Note(text.trim_end().into()));
        }
        for dir in told.projects.iter().filter(|dir| !others.contains(dir)) {
            let text = format!(
                "[yach: {} is no project any more. Its files need a yes of the user.]",
                dir.display()
            );
            let dir = dir.clone();
            entries.push(Entry::Project { dir, added: false });
            entries.push(Entry::Note(text));
        }
        entries
    }

    /// The model knows there that jobs and helpers work, and would wait for them: what it was told
    /// about their end after that place, and does not come by itself any more.
    fn ended_since(&self, to: usize) -> Vec<Entry> {
        let mut jobs = BTreeSet::new();
        let mut helpers = BTreeMap::new();
        for at in self.history.path(to) {
            match self.history.get(at) {
                Some(Entry::Result { id, text, .. }) if text.starts_with(agent::STARTED) => {
                    helpers.insert(id.as_str(), at);
                }
                Some(Entry::Result { text, .. }) if text.starts_with(background::STARTED) => {
                    jobs.extend(agent::number_in(text));
                }
                Some(Entry::Helper { id, .. }) => {
                    helpers.remove(id.as_str());
                }
                Some(Entry::Note(text)) if text == turn::JOBS_GONE => jobs.clear(),
                Some(Entry::Note(text)) => {
                    if let Some(id) = background::ended_in(text) {
                        jobs.remove(&id);
                    }
                }
                Some(Entry::Back { note: text, .. } | Entry::Summary { text, .. }) => {
                    jobs.extend(background::listed_in(text));
                }
                _ => {}
            }
        }
        let mut entries = Vec::new();
        for (id, at) in helpers {
            let after = self.history.entries.get(at..).unwrap_or_default().iter();
            let answer = after
                .map(|(entry, _)| &**entry)
                .find(|entry| matches!(entry, Entry::Helper { id: of, .. } if of == id));
            entries.extend(answer.cloned());
        }
        let is_gone = |entry: &Entry| matches!(entry, Entry::Note(text) if text == turn::JOBS_GONE);
        let comes = self.pending.iter().any(is_gone);
        for id in jobs {
            match self.place.jobs.told_end(id) {
                Some(end) => entries.extend(end.map(Entry::Note)),
                // Of a yach that has ended.
                // With its number, since others can run now.
                None if !comes => entries.push(Entry::Note(background::gone(id))),
                None => {}
            }
        }
        entries
    }

    /// How large the context is now, as far as it is known without the server.
    fn show_usage(&self) {
        let model = self.common.models.get(self.session.settings().model);
        let size = model.and_then(|model| model.context);
        self.usage(Some(self.context.size()), size);
    }

    /// How much there was before the open mark, for the status line.
    pub fn find_marked(&mut self) {
        let mark = self.history.open_mark(&self.history.now());
        self.marked = mark.map(|to| self.until(to).0.bytes());
    }

    /// Make the context as it was after these entries.
    pub fn go_to(&mut self, to: usize) -> Told {
        let (mut context, told) = self.until(to);
        context.count_like(&self.context);
        self.context = context;
        self.now_told(&told);
        told
    }

    /// The context after these entries.
    fn until(&self, to: usize) -> (Context, Told) {
        let tools = self.tools.everything();
        let mut told = Told::new(&self.place);
        let mut context = self.context.empty();
        for at in self.history.path(to) {
            if let Some((entry, keep_thoughts)) = self.history.entries.get(at) {
                context.add(entry, *keep_thoughts);
                told.add(entry, &tools);
            }
        }
        (context, told)
    }

    /// What changed since is said before the next prompt.
    pub fn now_told(&mut self, told: &Told) {
        self.told_to_plan = told.to_plan;
        self.knows_shell = !told.has_no_shell;
        self.handed = told.handed.clone().filter(|_| !told.to_plan);
        if self.plan != told.plan {
            self.set_plan(told.plan.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(entries: Vec<Entry>) -> History {
        let mut history = History::default();
        for entry in entries {
            history.add(Arc::new(entry), true);
        }
        history
    }

    fn prompt() -> Entry {
        Entry::Prompt("a".into())
    }

    fn answer() -> Entry {
        Entry::Answer {
            text: "b".into(),
            thoughts: String::new(),
            field: None,
            calls: Vec::new(),
            model: String::new(),
            used: None,
            extra: None,
        }
    }

    fn back(to: usize) -> Entry {
        Entry::Back {
            to,
            title: String::new(),
            note: String::new(),
            kept: String::new(),
        }
    }

    #[test]
    fn paths() {
        let mut all = vec![prompt(), answer(), prompt(), answer(), back(2), prompt()];
        let path = |all: &[Entry]| history(all.to_vec()).now();
        assert_eq!(path(&all), [0, 1, 4, 5]);
        // To before it went back, and then to the start.
        all.push(back(4));
        assert_eq!(path(&all), [0, 1, 2, 3, 6]);
        all.push(back(0));
        assert_eq!(path(&all), [7]);
        // To a place that comes after another one.
        all.push(back(6));
        assert_eq!(path(&all), [0, 1, 4, 5, 8]);
        // A file that somebody has changed.
        all.extend([back(usize::MAX), back(10)]);
        assert_eq!(path(&all), [0, 1, 4, 5, 8, 9, 10]);
    }

    #[test]
    fn what_comes_with_a_prompt() {
        let ran = || Entry::Ran {
            command: "c".into(),
            text: "t".into(),
            failed: false,
        };
        let note = || Entry::Note("n".into());
        let before = |entries: Vec<Entry>| history(entries).before(-1).unwrap();
        assert_eq!(before(vec![ran(), note(), prompt()]), 0);
        assert_eq!(before(vec![prompt(), answer(), note(), ran(), prompt()]), 2);
        // Nobody has answered the first one, so it is not clear whose they are.
        assert_eq!(before(vec![prompt(), note(), ran(), prompt()]), 3);
        // The note about what is gone stays.
        assert_eq!(
            before(vec![prompt(), answer(), back(0), ran(), prompt()]),
            3
        );
    }
}
