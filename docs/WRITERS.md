# Models that write code for another one

Status, 2026-12-24: **A, B and C are built**, A without the review. How to use it is in CONFIG.md:
[a plan that another model builds](CONFIG.md#models-for-modes) and
[helpers that write](CONFIG.md#helpers-that-write). B and C became one step: every writer has a copy, also a single
one. They were tested with scripted servers, not with a real model yet.

Two wishes: one model designs and another one implements without a hand in between, and several models
write code at the same time. They need different things, so these are two parts. Each one is of use
without the other.

| Step | What | Who writes | Size |
|---|---|---|---|
| A | Hand over: plan, build, review | One at a time, in one session | small |
| B and C | Helpers that write | Many, each in a copy of its own | large |

## What stays true

- **Nobody gets more rights than the session.** A writer has its mode, its sandbox and its rules. In `ask`
  its questions go to the user, with its name on them. In `plan` it cannot write.
- **A change of the mode is the user's decision**: a key, or a line in the configuration file. A model
  cannot give itself the right to write.
- **A file that changed after it was read is not overwritten** (H7). This holds for each writer, since each
  knows only what it has read itself.
- One writer never sees a file that another one has half written.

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

## B and C. Helpers that write

```
helpers:
  builder: {model: [desk, rack], write: true, description: Implements a step that is described well}
```

This is how a strong main model can lead: it splits the work, gives each step to a local model, reads the
result and corrects it. It pays for its own words and not for the code. People share a code base with a copy
for each one and a merge, and models do the same.

**Its tools** are those of the session, without what talks to the user or starts others (`plan`, `ask`, `hand_over`, `agent`),
and without MCP servers, which know only the project itself. It gets the `AGENTS.md` of the user, of the project, and of the
directories that it works in.

**The copy** is outside of the project. With git it is a worktree. yach makes a commit of the files as they are, with an
index of its own and on no branch, so the user's index, branch, stash and files stay as they are. Without git, or in a directory that
git ignores, there are two plain copies: one to work in, and one to compare with. Paths of the project in the task lead to the copy, and
paths of the copy in the answer lead back.

**The merge** happens when the helper says that it is done, one after another:

1. What changed is compared with the start and with the project as it is now, file by file, and with
   `git merge-file` line by line if both sides changed. This was `git merge-tree` in the plan; that needs commits of the project at
   every merge, and does not work without git.
2. **Without a conflict** the user is asked if the mode asks for changes, once for all of them, with the diffs. Then
   they come in, not committed. If somebody writes there at that moment it starts again, and if one file fails
   those before it are put back.
3. **With a conflict** nothing changes in the project. The copy gets the new state of the project and both sides of each conflict, and
   the helper tries once more. If that fails its work is kept, and the main model hears where.
4. yach writes the list of what changed, not the model. It says that the main model has not seen the files (H7 holds
   for it), and has to build and test: a merge without a conflict can still be wrong.

**In `ask` a change in the copy asks nothing**, only the merge does. In the plan each change asked. But nothing happens to
the project before the merge, and one look at all changes together is better than twenty at pieces.

**What does not come in:** changes of `.agents`, `.env` and files that are read-only, links, and repositories in the project. Each of them can do more than its
content shows. They are kept beside it. If a directory became a link or a file,
what was in it stays in the project too, or that would only lose it. Files in the place of a submodule, which
is empty in a copy, do not come in either.

New files that git ignores do not come in: most are what a build has made. git does not say a word about
them, so yach does: the answer names them, and they are kept with the rest of what did not come in, but for directories and
files of more than 1 MB or 100 files.

**Nobody's file is lost in the merge.** Each file is compared once more right before it is replaced or deleted. If somebody has just
saved it, everything goes back and the merge starts again with the new text.

**Several questions** can be open in a session, one of the main model and one of each helper. The panel shows them in turn. The
rules are one for all: an "always" that a helper got holds for the main model too.

**The copy goes away** when the helper ends: done, failed, stopped, or with yach. Work that did not come in is kept in the
outputs for 30 days. After a crash nobody holds the lock of a copy: then the next start saves its work and takes it away. If it cannot be saved
the copy stays, and the user is told where.

**git runs outside of the sandbox for this**, so it is told where its files are (a `.git` in the copy could say something else),
runs no hooks and no `fsmonitor`, and forgets repositories in the copy before each look, since it would run in them with what they configure.

What is still hard about it:

- **Files that git ignores are missing in a copy**: `node_modules`, `.env`, build results. Rust builds everything
  again for each writer. A line `setup: [command]` in the configuration could prepare a copy. Not built: first see what is
  missed.
- **One local server** does not get faster with more writers. It pays with several servers, or in the cloud.
- **If git does not want to work in the repository** (it belongs to somebody else, its configuration is broken, the `.git` leads to a place that is gone), no copy is
  made, and the helper does not start. A copy without git would bring in what git ignores too.
- **After a stop** yach looks for at most 2 s for what the helper has changed. In a repository where git takes longer the
  whole copy is kept for 30 days, and the answer says where it is.
- **Only the case of a name**: on a disk that does not care about it (macOS), a file that is renamed from `a` to `A` keeps its
  old name.
- **The way back is by file**: who renames a file that somebody else changes meanwhile gets a conflict.

**Not built: all in the same directory**, as `writers: shared`. H7 keeps two writers from overwriting each other with `edit` and
`write`. It does not help with commands: `cargo fmt` changes the files of all, and a build fails because another
one is in the middle of something. Models then "repair" what is not broken.

## Decided

- **A:** the builder has the whole conversation if it fits, else only the plan (2026-12-24).
- **B and C:** a worktree, or a directory without git, and they are cleaned up. A helper that only wants to write a file of its own needs
  no copy: it has `$TMPDIR` (2026-12-24, the owner).

## To decide

1. **A:** is a review of its own wanted? Proposed: after the hand over was used for a while.
2. **C:** should merged changes stay uncommitted, or be one commit for each writer? Built: uncommitted, since yach
   commits nothing that nobody asked for.
