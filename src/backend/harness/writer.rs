//! A helper that writes: the copy that it works in, and how its changes come back.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::TryLockError;
use std::thread;

use super::agent::{Helper, STOPPED};
use super::copy::{self, Change, Copy, Entry, Merge, some};
use super::permission::{self, Decision};
use super::tools::files::MAX_SHOWN;
use super::tools::{Intent, Jobs, Need, Place, TICK, ToolError};
use super::{context, turn};
use crate::model::{
    AgentEvent, Asker, Diff, Location, PermissionAsk, ToolId, ToolKind, ToolPatch, ToolStatus,
};

const INSTRUCTIONS: &str = include_str!("writer.md");

/// How often in a row the project may change just when something comes into it.
const TRIES: usize = 5;

pub struct Writer {
    pub name: String,
    copy: Copy,
    /// Where its changes go.
    project: Place,
    /// Files with instructions that it does not get.
    pub skipped: HashSet<PathBuf>,
    /// It has solved conflicts once. There is no second time.
    has_tried: bool,
    merges: usize,
}

/// What follows when a helper says that it is done.
pub enum Next {
    Done(String),
    /// It has to go on with this.
    Again(String),
}

/// How a file was and is, for the eyes of the user. What cannot be shown is said, and never looks
/// as if nothing changes.
fn shown(both: [&Option<Entry>; 2]) -> [Option<String>; 2] {
    let texts = both.map(|entry| match entry {
        Some(Entry::File { bytes, runs }) => {
            let why = match bytes.contains(&0) {
                _ if bytes.len() > MAX_SHOWN => "too long to show",
                true => "no text",
                // Also in an old encoding: most of it can be read.
                false => return Some((String::from_utf8_lossy(bytes).into_owned(), *runs)),
            };
            Some((format!("({why}, {} bytes)\n", bytes.len()), *runs))
        }
        _ => None,
    });
    let is_same = both[0] != both[1] && texts[0] == texts[1];
    let [old, new] = texts.clone();
    // Only one of the two can be a file, or only this differs.
    let runs = |text: &Option<(String, bool)>| text.as_ref().is_some_and(|(_, runs)| *runs);
    let differs = old.is_some() && new.is_some() && runs(&old) != runs(&new);
    let add = |text: Option<(String, bool)>, is_new: bool| {
        text.map(|(text, runs)| match (is_same, differs) {
            (true, _) if is_new => format!("{text}(other content)\n"),
            (_, true) if runs => format!("(can be run)\n{text}"),
            (_, true) => format!("(cannot be run)\n{text}"),
            _ => text,
        })
    };
    [add(old, false), add(new, true)]
}

impl Writer {
    /// Make the copy. The place is the one in there, and the text what the helper starts with.
    pub fn start(
        name: String,
        project: Place,
        (user, day): (&context::User, &str),
    ) -> Result<(Self, Place, String), ToolError> {
        let failed = |why: String| ToolError(format!("The helper has no copy to work in: {why}."));
        let common = project.copies.clone();
        let copies = common.ok_or_else(|| failed("yach has no directory for it".into()))?;
        let copy = Copy::make(&copies, &project.cwd).map_err(failed)?;
        let mut place = project.apart();
        place.cwd = copy.cwd();
        place.is_copy = true;
        // What git ignores is only there. And the other projects are not its task.
        place.readable.push(project.cwd.clone());
        place.readable.append(&mut place.others);
        place.readable.push(copy.theirs());
        place.configured.clear();
        // Read in the project: a file with instructions can be one that git ignores.
        let mut alone = project.apart();
        alone.others.clear();
        alone.configured.clear();
        let (system, _) = context::instructions_with(INSTRUCTIONS, &alone, user, day);
        let system = copy.for_helper(&system);
        let writer = Self {
            name,
            copy,
            project,
            skipped: HashSet::new(),
            has_tried: false,
            merges: 0,
        };
        Ok((writer, place, system))
    }

    pub fn for_helper(&self, text: &str) -> String {
        self.copy.for_helper(text)
    }

    pub fn for_others(&self, text: &str) -> String {
        self.copy.for_others(text)
    }

    /// It ends without a merge. What its work was is kept, and this says where.
    pub fn give_up(&mut self) -> Option<String> {
        let saved = self.copy.save(self.project.outputs.as_deref(), None)?;
        Some(format!("Its changes are not in the project. {saved}"))
    }

    fn list(&self, changes: &[Change]) -> String {
        let name = |change: &Change| {
            let runs =
                |entry: &Option<Entry>| matches!(entry, Some(Entry::File { runs: true, .. }));
            let how = match (&change.before, &change.after) {
                (None, new) if runs(new) => " (new, can be run)",
                (None, _) => " (new)",
                (_, None) => " (deleted)",
                (old, new) if runs(new) && !runs(old) => " (can be run now)",
                (old, new) if runs(old) && !runs(new) => " (cannot be run any more)",
                _ => "",
            };
            format!("{}{how}", self.copy.name(&change.path))
        };
        some(&changes.iter().map(name).collect::<Vec<_>>())
    }

    /// What the user sees of changes.
    fn details(&self, changes: &[Change]) -> ToolPatch {
        let diff = |change: &Change| {
            let [old, new] = shown([&change.before, &change.after]);
            Diff {
                path: self.copy.name(&change.path),
                old,
                new: new.unwrap_or_default(),
                is_part: false,
            }
        };
        let location = |change: &Change| Location {
            path: self.copy.name(&change.path),
            line: None,
        };
        let count = changes.len();
        let files = if count == 1 { "file" } else { "files" };
        ToolPatch {
            title: Some(format!("change {count} {files} of the project")),
            kind: Some(ToolKind::Edit),
            locations: Some(changes.iter().map(location).collect()),
            input: Some(vec![("files".into(), self.list(changes))]),
            edits: Some(changes.iter().map(diff).collect()),
            ..ToolPatch::default()
        }
    }

    /// What the main model has to know besides the answer.
    fn report(&mut self, merge: &Merge) -> String {
        let mut text = match merge.changes.as_slice() {
            [] => "[yach: nothing new came into the project from it.".to_string(),
            changes => format!(
                "[yach: {CHANGED}{}{CHANGED_END}: read a file before you change it. Other work can \
                 have changed what they rely on, so build and test it all.",
                self.list(changes)
            ),
        };
        let left = merge.left_out.iter();
        let paths: Vec<_> = left.map(|(path, _)| path.clone()).collect();
        if !merge.left_out.is_empty() {
            let line = |(path, why): &(PathBuf, String)| {
                format!("{} ({})", self.copy.name(path), self.copy.for_others(why))
            };
            let list: Vec<_> = merge.left_out.iter().map(line).collect();
            text.push_str(&format!(" Not brought into it: {}.", some(&list)));
        }
        let outputs = self.project.outputs.as_deref();
        if let Some(saved) = self.copy.save(outputs, Some(&paths)) {
            text.push_str(&format!(" {saved}"));
        }
        text.push(']');
        text
    }
}

/// Around the list of files in a report.
pub const CHANGED: &str = "its changes are in the project now, not committed: ";
pub const CHANGED_END: &str = ". You have not seen them";

const AGAIN: &str = "Your changes are not in the project yet: others have changed the same places \
                     there since you started. Your copy has the new state of all other files now. \
                     Solve this in your copy, so that both changes work, and leave no marks. Read \
                     the files again first, and test again. This is the only other try. Then say \
                     again all that you did.";

impl Helper {
    /// The helper says that it is done: bring its changes into the project.
    pub fn deliver(&mut self, text: &str) -> Result<Next, ToolError> {
        let Some(writer) = &mut self.writer else {
            return Ok(Next::Done(text.into()));
        };
        // Its commands in the background could still write.
        self.place.jobs = Jobs::default();
        let failed = |why: String| ToolError(format!("The changes cannot be merged: {why}."));
        writer.merges += 1;
        let call = ToolId(format!("merge-{}", writer.merges));
        let mut agreed: Option<Vec<Change>> = None;
        let mut tries = 0;
        let session = self.session.clone();
        let result = loop {
            let stopped = || Err(ToolError(STOPPED.into()));
            // Another one can be at it for long.
            let merging = loop {
                match session.merging.try_lock() {
                    Ok(merging) => break Some(merging),
                    Err(TryLockError::Poisoned(merging)) => break Some(merging.into_inner()),
                    Err(TryLockError::WouldBlock) if self.cancel.is_cancelled() => break None,
                    Err(TryLockError::WouldBlock) => thread::sleep(TICK),
                }
            };
            if merging.is_none() || self.cancel.is_cancelled() {
                break stopped();
            }
            let project = &writer.project;
            let merge = copy::until_cancelled(&self.cancel, || writer.copy.merge(project));
            // Also if it got to the end: nothing changes after the user has stopped it.
            if self.cancel.is_cancelled() {
                break stopped();
            }
            let merge = match merge {
                Ok(merge) => merge,
                Err(why) => break Err(failed(why)),
            };
            if merge.has_conflicts() {
                if writer.has_tried {
                    let text = "Others have changed the same places in the project, and the \
                                helper could not bring both together.";
                    break Err(ToolError(text.into()));
                }
                writer.has_tried = true;
                match copy::until_cancelled(&self.cancel, || writer.copy.renew(&merge)) {
                    Ok(list) => {
                        if agreed.is_some() {
                            // The user said yes to something that does not come any more.
                            self.client.apart_event(AgentEvent::Tool {
                                session: self.client.id.clone(),
                                id: call,
                                patch: ToolPatch {
                                    status: Some(ToolStatus::Failed),
                                    ..ToolPatch::default()
                                },
                            });
                        }
                        return Ok(Next::Again(format!("[yach: {AGAIN}]\n{list}")));
                    }
                    Err(_) if self.cancel.is_cancelled() => break stopped(),
                    Err(why) => break Err(failed(why)),
                }
            }
            if merge.changes.is_empty() {
                break Ok(merge);
            }
            let details = writer.details(&merge.changes);
            let title = details.title.clone().unwrap_or_default();
            let intent = Intent::new(title, Need::Write);
            match self.rules.decide(session.settings().mode, &intent) {
                Decision::Refuse(_) => {
                    let text = "The user wants a plan now, so no file of the project is changed.";
                    break Err(ToolError(text.into()));
                }
                Decision::Ask if agreed.as_ref() != Some(&merge.changes) => {
                    // Others can go on while the user looks at it.
                    drop(merging);
                    let ask = PermissionAsk {
                        tool: self.id.clone(),
                        details,
                        options: permission::options_for_changes(),
                        question: None,
                        from: Some(Asker {
                            name: writer.name.clone(),
                            call: call.clone(),
                        }),
                    };
                    let permitted = turn::permit(
                        &session,
                        &self.client,
                        &self.rules,
                        &intent,
                        ask,
                        &self.cancel,
                    );
                    if let Err(why) = permitted {
                        break Err(why);
                    }
                    agreed = Some(merge.changes);
                }
                Decision::Run | Decision::Ask => match writer.copy.apply(&merge) {
                    Ok(()) => {
                        self.client.apart_event(AgentEvent::Tool {
                            session: self.client.id.clone(),
                            id: call.clone(),
                            patch: details,
                        });
                        break Ok(merge);
                    }
                    // Somebody has just written there. Look again at what fits.
                    Err(_) if tries < TRIES => tries += 1,
                    Err(why) => break Err(failed(why)),
                },
            }
        };
        // Also takes a question away that nobody has answered.
        let is_shown = agreed.is_some() || result.as_ref().is_ok_and(|m| !m.changes.is_empty());
        if is_shown || result.is_err() {
            self.client.apart_event(AgentEvent::Tool {
                session: self.client.id.clone(),
                id: call,
                patch: ToolPatch {
                    title: result.is_err().then(|| "change the project".into()),
                    status: Some(match result {
                        Ok(_) => ToolStatus::Completed,
                        Err(_) => ToolStatus::Failed,
                    }),
                    ..ToolPatch::default()
                },
            });
        }
        let merge = result?;
        let report = writer.report(&merge);
        Ok(Next::Done(format!(
            "{}\n\n{report}",
            writer.for_others(text)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user allows what they see: a change that cannot be shown is one too.
    #[test]
    fn what_a_question_shows() {
        let file = |bytes: &[u8], runs| {
            Some(Entry::File {
                bytes: bytes.into(),
                runs,
            })
        };
        let long = |c: u8| vec![c; MAX_SHOWN + 1];
        for (old, new, part) in [
            (file(b"a\0", false), file(b"b\0", false), "other content"),
            (
                file(&long(b'a'), false),
                file(&long(b'b'), false),
                "other content",
            ),
            (file(b"\xff", false), file(b"\xfe", false), "other content"),
            (file(b"a\0", false), file(b"bb\0", false), "3 bytes"),
            (file(b"a\n", false), file(b"a\n", true), "(can be run)"),
            (file(b"a\0", true), file(b"b\0", false), "(cannot be run)"),
            (None, file(b"a\0", false), "no text"),
        ] {
            let [before, after] = shown([&old, &new]);
            assert_ne!(before, after);
            assert!(after.unwrap().contains(part), "{part}");
        }
        let texts = shown([&file(b"a", true), &file(b"b", true)]);
        assert_eq!(texts, [Some("a".into()), Some("b".into())]);
        assert_eq!(shown([&file(b"a", false), &None]), [Some("a".into()), None]);
    }
}
