# Models that write code for another one

Status, 2026-12-24: **step A is built, without the review. B and C are a proposal.** How to use what is there is
in [CONFIG.md](CONFIG.md#models-for-modes). Helpers can only read.

Two wishes: one model designs and another one implements without a hand in between, and several models
write code at the same time. They need different things, so these are three steps. Each one is of use
without the next.

| Step | What | Who writes | Size |
|---|---|---|---|
| A | Hand over: plan, build, review | One at a time, in one session | small |
| B | A helper that writes | One helper, the main model waits | medium |
| C | Several of them | Many, each in a copy of its own | large |

## What stays true

- **Nobody gets more rights than the session.** A writer has its mode, its sandbox and its rules. In `ask`
  its questions go to the user, with its name on them. In `plan` it cannot write.
- **A change of the mode is the user's decision**: a key, or a line in the configuration file. A model
  cannot give itself the right to write.
- **A file that changed after it was read is not overwritten** (H7). This holds for each writer, since each
  knows only what it has read itself.
- One writer never sees a file that another one has half written, except in the last variant of C.

## A. Hand over

```yaml
modes:
  plan: {model: opus, then: edit}
handover: ask            # or auto
```

1. In `plan` the strong model looks around, and gives the finished plan to the tool `hand_over`. So nobody has to
   guess from a text whether it is a plan or a question. The tool is only declared with a `then`.
2. yach shows the plan and asks. With `handover: auto` it does not: only the user's own file can say that.
3. The builder gets the whole conversation if it fits into its context, else only the plan with the prompts of the
   user. The user can choose the second one in any case.

There is never more than one writer and nothing to merge.

**Not built: a review.** The strong model would get the plan and the changes, could only read, and what it finds
would go back to the builder, a limited number of times. Until then: `/mode plan` and "review what was done", or a
helper with the strong model that the builder asks.

## B. A helper that writes

```
helpers:
  builder: {model: [desk, rack], write: true, description: Implements a step that is described well}
```

- It gets all tools of the session except `agent` and `ask`, and works in the project itself.
- **The main model waits**, `background` is refused, and a second writer waits for the first. So no two
  write at the same time.
- Its answer ends with a list of the files that changed. yach makes it, not the model. The main model has
  not seen them, so it has to read a file before it changes it.
- Questions name who asks: "builder wants to run cargo test". The answer "always" counts for the session.
- If it fails or is stopped its changes stay, as those of the main model do, and the list says what they are.
- It gets the `AGENTS.md` of the project, unlike a helper that only reads: rules for code are in there.

This is how a strong main model can lead: it splits the work, gives each step to a local model, reads the
result and corrects it. It pays for its own words and not for the code.

## C. Several writers

People share a code base with a copy for each one and a merge. Models can do the same:

1. **A copy for each writer**, a git worktree outside of the project. It starts from the files as they are now,
   also those that are not committed. yach makes a commit of them with an index of its own, without a
   change to the user's index, branch or files.
2. The writer works there as in B. Its sandbox can write only there, and git is read-only for it, because all
   worktrees share one `.git`.
3. **At the end yach merges**, one after another, in the order in which they end. `git merge-tree` does it
   without touching files (git 2.38 or later). Without a conflict the changes come into the project, not
   committed.
4. **With a conflict** nothing is changed in the project. The writer gets the new state and its conflicts, and
   tries once more. If that fails the main model gets both versions.
5. A merge without a conflict can still be wrong. After all of them the main model has to build and test, and
   the result of the tool tells it so.

What is hard about it:

- **Files that git ignores are missing in a copy**: `node_modules`, `.env`, build results. Rust builds everything
  again for each writer, unless they share a target directory, and then they wait for each other. A line
  `setup: [command]` in the configuration can prepare a copy.
- **Questions come from several writers.** A session has one open question now, it would need a queue.
- **One local server** does not get faster with more writers. It pays with several servers, or in the cloud.
- **Copies must go away**, also after a crash, but never with work in them that was not merged.
- Without git there is only one writer, as in B.

**The other variant: all in the same directory**, as `writers: shared`. It is much less work, and it is what
people do on one machine when they are careful. H7 keeps two writers from overwriting each other with `edit` and
`write`. It does not help with commands: `cargo fmt` changes the files of all, and a build fails because another
one is in the middle of something. Models then "repair" what is not broken. It works for parts that are far
apart, so it can be an option, but not what happens by default.

## Order

A is there. B is next, and C needs it in any case. C after B was used for a while, best when there is a second server
to use it with.

## Decided

- **A:** the builder has the whole conversation if it fits, else only the plan (2026-12-24).

## To decide

1. **A:** is a review of its own wanted? Proposed: after the hand over was used for a while.
2. **B:** may the main model go on reading while a helper writes? Proposed: no, it is simpler and safer.
3. **C:** should merged changes stay uncommitted, or be one commit for each writer? Proposed: uncommitted, since yach
   commits nothing that nobody asked for.
