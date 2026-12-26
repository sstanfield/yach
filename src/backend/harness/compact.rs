//! Make room when the context is full: first without old results, then with a summary in
//! place of what is old. The file of the session keeps everything, and the user still sees
//! it. Only the model forgets.

use std::path::Path;

use super::client::Failure;
use super::context::{self, Context, Room};
use super::model::Model;
use super::model::chat::Reply;
use super::session::Entry;
use super::tools::{Cancel, Jobs, plan};
use super::turn::{ASIDE, NO_SHELL, Turns};
use crate::model::{AgentEvent, Tokens, ToolContent, ToolId, ToolKind, ToolPatch, ToolStatus};

pub const QUESTION: &str = include_str!("summary.md");

/// How often to ask for a summary, before it has to go without.
const TRIES: u32 = 4;

/// Words beside a call are no summary, unless there are more of them and nothing better comes.
const LEAST_BESIDE: usize = 300;

/// The most of a summary, in bytes.
const MAX_SUMMARY: usize = 32 * 1024;

const START: &str = "[yach: the conversation was too long, so this took the place of its older \
                     part. Files are as they are now, not as you remember them: read them before \
                     you change them. If the last request is not done yet, go on with it.]";
/// What to do with a plan that somebody else may have made.
pub const BUILD: &str = "Build all of it now, step by step, and test it. If something in it cannot \
                         work, say so and take the closest way that does.";
const BUILT: &str = "That was in an earlier turn, and it may be done. Go on with it only if the \
                     last prompts want that.";
const NONE: &str = "There is no summary, it did not work. Look at the files, and at git status \
                    and git diff, to see what was done.";

/// The same for one who builds a plan and sees only that.
pub const HANDED: &str = "[yach: you start here, and have not seen the conversation in which this \
                          was planned. Files are as they are now, read them before you change \
                          them.]";

pub const CLEARED: &str = "Left out old results, to make room";
pub const ONLY_PLAN: &str = "Goes on with only the plan and the prompts";
pub const SUMMARY: &str = "Summary of the older conversation, to make room";

/// Why there has to be room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason<'a> {
    /// The limit of this model is reached.
    Full,
    /// The server says that it is too long.
    Refused,
    /// The user wants it, and may say what matters.
    User(&'a str),
}

pub fn room(model: &Model) -> Room {
    Room {
        window: model
            .context
            .into_iter()
            .chain(model.refused)
            .min()
            .unwrap_or(u64::MAX),
    }
}

/// A server has refused so many tokens. Results are as large as what fits from now on.
pub fn learn(refused: &mut Option<(String, u64)>, model: &Model, size: u64) {
    let known = refused.as_ref().filter(|(name, _)| *name == model.name);
    let mut size = size.min(known.map_or(u64::MAX, |(_, size)| *size));
    if model.context.is_none() {
        // Nobody knows by how much it was too long.
        size = size / 4 * 3;
    }
    *refused = Some((model.name.clone(), size));
}

/// Ask for a summary. `None` if there never is one.
pub fn summary(
    context: &Context,
    model: &Model,
    question: &str,
    room: Room,
    mut ask: impl FnMut(&[u8]) -> Result<Reply, Failure>,
) -> Result<Option<String>, Failure> {
    let mut fits = (room.window < u64::MAX).then_some(room);
    let mut beside = None;
    for number in 0..TRIES {
        let mut body = context.ask_for_summary(model, question, fits);
        if number > 0 {
            // Not at first: with it some servers have to read everything again.
            body["tool_choice"] = "none".into();
        }
        let body = body.to_string();
        match ask(body.as_bytes()) {
            Ok(reply) => {
                let mut text = reply.text.trim().to_string();
                let most = MAX_SUMMARY.min(room.result() / 2);
                text.truncate(text.floor_char_boundary(most));
                if !reply.calls.is_empty() {
                    // It goes on with the work: "Let me look at the file."
                    let least = beside.as_ref().map_or(LEAST_BESIDE, String::len);
                    beside = Some(text).filter(|text| text.len() > least).or(beside);
                } else if !text.is_empty() {
                    return Ok(Some(text));
                }
            }
            Err(Failure::TooLong(_)) => {
                let window = fits.map_or(u64::MAX, |room| room.window);
                let window = window.min(context.size()).min(context::tokens(body.len())) / 4 * 3;
                fits = Some(Room { window });
            }
            Err(other) => return Err(other),
        }
    }
    Ok(beside)
}

/// What takes the place of the older part: the summary, and what the model must know besides its
/// own words, since it does not always copy well.
pub fn instead(summary: &str, context: &Context, keep: usize, room: Room, jobs: &Jobs) -> String {
    let start = format!("{START}\n\n{summary}");
    let mut text = with_prompts(&start, context, keep, room);
    add_jobs(&mut text, jobs);
    text
}

fn with_prompts(start: &str, context: &Context, keep: usize, room: Room) -> String {
    let prompts = context.old_prompts(keep, room);
    match prompts.is_empty() {
        true => start.into(),
        false => format!(
            "{start}\n\nWhat the user asked before, word for word, the last one at the end:\n{prompts}"
        ),
    }
}

/// When the model does not know any more that it was added.
pub fn project_text(dir: &Path) -> String {
    let dir = dir.display();
    format!("[yach: the user has added the project {dir}, you may work in it.]")
}

pub fn add_jobs(text: &mut String, jobs: &Jobs) {
    let jobs = jobs.list_running();
    if !jobs.is_empty() {
        text.push_str(&format!("\n\n[yach: these run in the background:]\n{jobs}"));
    }
}

impl Turns {
    /// Whether anything was left out.
    pub fn compact(
        &mut self,
        model: &Model,
        reason: Reason,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> Result<bool, Failure> {
        let before = self.context.size();
        let prompt = self.context.new_prompt().cloned();
        let mut room = room(model);
        if reason == Reason::Refused {
            // It is smaller than we were told.
            room.window = room.window.min(before);
        }
        let Some(keep) = self.context.keep(room, reason == Reason::Full) else {
            return Ok(false);
        };
        let clear = self.context.clear_some(room);
        if let Some(keep) = clear.filter(|_| !matches!(reason, Reason::User(_))) {
            let id = self.aside(CLEARED);
            self.forget(&Entry::Cleared { keep });
            self.ended(&id, self.freed(before), false);
        } else {
            let id = self.aside(SUMMARY);
            self.client.aside = Some(id.clone());
            let text = self.summary(model, room, reason, cancel, tokens);
            self.client.aside = None;
            let text = match text {
                Ok(text) => self.frame(&format!("{START}\n\n{text}"), keep, room),
                Err(why) => {
                    self.ended(&id, "It did not work, nothing was left out.".into(), true);
                    return Err(why);
                }
            };
            self.forget(&Entry::Summary {
                text: text.clone(),
                keep,
            });
            self.ended(&id, format!("{}\n\n{text}", self.freed(before)), false);
        }
        if prompt.is_some_and(|prompt| !self.context.has(&prompt)) {
            self.send(AgentEvent::Warning(
                "your last message is too long for this model, so it sees only the start and the \
                 end of it. Better put a long text into a file, and name that"
                    .into(),
            ));
        }
        let now = self.context.size();
        self.usage(Some(now), model.context);
        if reason == Reason::Full && !self.context.fits(room) {
            return Err(Failure::Final(format!(
                "the instructions and the last messages alone fill the context of {} tokens. \
                 Use a model with a larger one, or shorter files with instructions",
                room.window
            )));
        }
        Ok(true)
    }

    /// The next one does not see how the plan was made.
    pub fn leave_only_plan(&mut self, model: &Model) {
        let before = self.context.size();
        let id = self.aside(ONLY_PLAN);
        let text = self.frame(HANDED, 0, room(model));
        self.forget(&Entry::Summary {
            text: text.clone(),
            keep: 0,
        });
        self.ended(&id, format!("{}\n\n{text}", self.freed(before)), false);
    }

    fn forget(&mut self, entry: &Entry) {
        self.record(entry, true);
        // To replace a file it has to be read again.
        self.place.seen.forget();
    }

    pub fn freed(&self, before: u64) -> String {
        let now = self.context.size();
        format!("About {before} tokens before, {now} now.")
    }

    /// Show something that yach does, as if it was a tool.
    pub fn aside(&mut self, title: &str) -> ToolId {
        let id = self.tool_id();
        self.tool_event(
            &id,
            ToolPatch {
                title: Some(title.into()),
                kind: Some(ToolKind::Think),
                status: Some(ToolStatus::Running),
                content: Some(Vec::<ToolContent>::new()),
                ..ToolPatch::default()
            },
        );
        id
    }

    /// Ask the model. If it never gives one the work still goes on.
    fn summary(
        &mut self,
        model: &Model,
        room: Room,
        reason: Reason,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> Result<String, Failure> {
        let mut question = QUESTION.trim_end().to_string();
        if let Reason::User(focus) = reason
            && !focus.is_empty()
        {
            question.push_str(&format!("\nThe user says what matters most: {focus}"));
        }
        if let Some(text) = self.ask_aside(model, room, &question, cancel, tokens)? {
            return Ok(text);
        }
        self.send(AgentEvent::Warning(
            "the model gave no summary, so it has forgotten the older conversation".into(),
        ));
        Ok(NONE.into())
    }

    /// A question about the conversation that is no part of it. `None` if there is no answer.
    pub fn ask_aside(
        &mut self,
        model: &Model,
        room: Room,
        question: &str,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> Result<Option<String>, Failure> {
        summary(&self.context, model, question, room, |body| {
            let reply = self.client.ask(model, body, cancel);
            if let Err(Failure::TooLong(_)) = reply {
                let size = context::tokens(body.len());
                learn(&mut self.refused, model, size);
            }
            let reply = reply?;
            if let Some(count) = reply.count {
                tokens.total += count.read + count.written;
                tokens.written += count.written;
            }
            Ok(reply)
        })
    }

    /// What the model must know besides its own words, since it does not always copy well.
    fn frame(&self, start: &str, keep: usize, room: Room) -> String {
        let mut text = with_prompts(start, &self.context, keep, room);
        if self.is_side {
            text.push_str(&format!("\n\n{ASIDE}"));
        }
        if let Some(plan) = &self.handed {
            let end = plan.floor_char_boundary(MAX_SUMMARY.min(room.result() / 2));
            let more = if end < plan.len() {
                " [… cut off]"
            } else {
                ""
            };
            let what = if self.is_building { BUILD } else { BUILT };
            text.push_str(&format!(
                "\n\n[yach: the user has agreed with this plan. {what}]\n{}{more}",
                &plan[..end]
            ));
        }
        let (others, configured) = (&self.place.others, &self.place.configured);
        // The instructions have those of the configuration, and they stay.
        for dir in others.iter().filter(|dir| !configured.contains(dir)) {
            let (texts, _) = context::of_project(dir, &self.place);
            text.push_str(&format!("\n\n{}\n{texts}", project_text(dir)));
        }
        for dir in configured.iter().filter(|dir| !others.contains(dir)) {
            let dir = dir.display();
            text.push_str(&format!(
                "\n\n[yach: {dir} is no project any more. Its files need a yes of the user.]"
            ));
        }
        if plan::open(&self.plan) > 0 {
            let plan = plan::text(&self.plan);
            text.push_str(&format!(
                "\n\n[yach: your plan, as you wrote it last:]\n{plan}"
            ));
        }
        add_jobs(&mut text, &self.place.jobs);
        let tasks = self.helpers.tasks();
        if !tasks.is_empty() {
            text.push_str(&format!(
                "\n\n[yach: helpers still work on these, their answers come by themselves:]\n{tasks}"
            ));
        }
        if self.told_to_plan {
            text.push_str(&format!("\n\n{}", self.plan_note()));
        }
        if !self.knows_shell {
            text.push_str(&format!("\n\n{NO_SHELL}"));
        }
        text
    }
}
