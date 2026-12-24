//! A helper for the model: it searches with a context of its own, and only its answer comes
//! back. What it has read does not fill the conversation.

use std::collections::VecDeque;
use std::time::Instant;

use super::compact::room;
use super::context::Context;
use super::model::Model;
use super::permission::Decision;
use super::session::{Call, Entry};
use super::tools::{self, Cancel, Job, Known, Output, ToolError};
use super::turn::{self, Failure, Turns};
use crate::model::{Tokens, ToolId, ToolPatch};

const INSTRUCTIONS: &str = include_str!("agent.md");

/// It can only look: nobody sees each of its steps.
const TOOLS: [&str; 3] = ["read", "grep", "find"];

const MAX_STEPS: usize = 40;

const LAST_STEP: &str = "[yach: this is your last step. Call no tool, answer with what you know, \
                         and say what is missing.]";

impl Turns {
    /// Give it a task, and wait for the answer.
    pub fn agent(
        &mut self,
        id: &ToolId,
        task: &str,
        model: &Model,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> Result<Output, ToolError> {
        // The model has not read what the helper reads, so it may not change that yet. And an
        // image would be shown to the wrong one.
        let seen = std::mem::take(&mut self.place.seen);
        let sees = self.place.sees.take();
        let aside = self.aside.replace(id.clone());
        let answer = self.search(id, task, model, cancel, tokens);
        self.aside = aside;
        self.place.sees = sees;
        self.place.seen = seen;
        answer
    }

    fn search(
        &mut self,
        id: &ToolId,
        task: &str,
        model: &Model,
        cancel: &Cancel,
        tokens: &mut Tokens,
    ) -> Result<Output, ToolError> {
        let failed = |why: &str| ToolError(format!("The helper has no answer: {why}."));
        let tools = self.tools.only(&TOOLS);
        let mut system = format!(
            "{INSTRUCTIONS}\nThe project is in {}.\n",
            self.place.cwd.display()
        );
        for dir in &self.place.others {
            system.push_str(&format!("Another one is in {}.\n", dir.display()));
        }
        let mut context = Context::new(system, tools.declared());
        context.add(&Entry::Prompt(task.into()), true);
        let mut last = VecDeque::new();
        for step in 1..=MAX_STEPS {
            if self.until.is_some_and(|until| Instant::now() >= until) {
                return Err(failed("the time for this turn is over"));
            }
            if step == MAX_STEPS {
                context.add(&Entry::Note(LAST_STEP.into()), true);
            }
            let room = room(model);
            if context.size() > room.limit() {
                let keep = context.clear_some(room).unwrap_or(0);
                context.add(&Entry::Cleared { keep }, true);
                if context.size() > room.limit() {
                    return Err(failed("its context is full. Give it a smaller task"));
                }
            }
            let reply = match self.ask(model, &context.request(model), cancel) {
                Ok(reply) => reply,
                Err(Failure::Cancelled) => {
                    return Err(ToolError("Not done: the user stopped the turn.".into()));
                }
                Err(Failure::TooLong(why) | Failure::Later(why, _) | Failure::Final(why)) => {
                    return Err(failed(&why));
                }
            };
            if let Some(count) = reply.count {
                tokens.total += count.read + count.written;
                tokens.written += count.written;
            }
            if reply.calls.is_empty() {
                let text = reply.text.trim();
                return match (text.is_empty(), reply.is_cut()) {
                    (true, _) => Err(failed("it said nothing")),
                    (_, true) => Ok(Output::text(format!("{text}\n[The end is cut off.]"))),
                    _ => Ok(Output::text(text.into())),
                };
            }
            let mut calls = Vec::new();
            for raw in &reply.calls {
                let known = match reply.is_cut() {
                    true => Err(ToolError(turn::CUT_CALL.into())),
                    false => tools.known(&raw.name, &raw.arguments),
                };
                let (name, arguments) = turn::as_kept(raw, &known);
                let id = context.call_id(&raw.id);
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
            for (call, known) in calls {
                let (failed, mut text) = match self.look(id, known, cancel) {
                    Ok(Output { text, .. }) => (false, text),
                    Err(ToolError(text)) => (true, text),
                };
                tools::limit(&mut text, room.result());
                turn::watch(&mut last, &call, &mut text);
                let id = call.id;
                context.add(&Entry::Result { id, text, failed }, true);
            }
            if turn::repeats(&last) {
                return Err(failed("it repeats the same call"));
            }
        }
        Err(failed("it did not come to an end"))
    }

    /// Do what needs no question.
    fn look(
        &self,
        id: &ToolId,
        known: Result<Known, ToolError>,
        cancel: &Cancel,
    ) -> Result<Output, ToolError> {
        let (tool, args) = known?;
        let intent = tool.plan(&args, &self.place)?;
        if self.rules.decide(self.session.settings().mode, &intent) != Decision::Run {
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
        self.tool_event(id, patch);
        let job = Job {
            cancel,
            place: &self.place,
            live: &|_| {},
        };
        tool.run(&args, &intent, &job)
    }
}
