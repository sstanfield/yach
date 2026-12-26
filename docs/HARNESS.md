# yach: the built-in harness and its tools

Status, 2026-12-23: steps 0 to 7 of section 7 are built, with several models, helpers at the same
time, `/btw`, `/skills`, `/skill` and `!command`. Step 8 is a plan. How to use it is in
[CONFIG.md](CONFIG.md) and [TOOLS.md](TOOLS.md). This expands milestones 6 (MCP) and 7 (built-in
harness) of [DESIGN.md](DESIGN.md), section 9. Requirement ids here start with H.

Facts about other programs come from reading their source on 2026-12-22 and 23, at the
commits in section 10. What was tried here is in section 9. The rest is judgement, and
says so.

## 1. Summary

1. **Four tools were enough to start:** `read`, `write`, `edit`, `shell`. That is pi's
   default set. goose has the same without a text `read` (it uses the shell).
2. **The tools are the small part.** The larger part is around them: the loop, model
   streaming, repairing bad calls, limits on output, permissions, compaction, and stopping
   processes. It was there from the first version.
3. **Use standards at every edge:** OpenAI chat completions to the model, MCP for tools
   from outside, JSON Schema for arguments, `AGENTS.md` for instructions, Agent Skills for
   knowledge, and ACP's kinds of tools towards our own interface, which has them already.
4. **A new tool should rarely be Rust.** In this order: a program that the shell can run,
   described by a skill; a command in the configuration; an MCP server; a built-in tool.
5. **`rustls` is the one new thing in the program**, with `rustls-graviola` and `webpki-roots`, for
   hosted models. Search and other helpers run
   programs that are installed. The state of the decisions is in section 8.
6. **`ui` hardly changed.** Nearly everything needed was in `AgentEvent`: tools, diffs, plans,
   permissions, options, usage, steering. H1 lists what was added, for any agent.

## 2. What others have

### Built-in tools

"yes" is a tool of its own. "shell" means that the prompt tells the model to use the shell.

| | pi | goose | opencode | codex | crush | gemini-cli | mini-swe |
|---|---|---|---|---|---|---|---|
| Read a file | yes | shell | yes | shell | yes | yes | shell |
| Write a file | yes | yes | yes | in the patch | yes | yes | shell |
| Edit a file | yes, several at once | yes, one | yes, one or all | `apply_patch` | yes, one or several | yes | shell |
| Shell | yes | yes | yes | yes, with a terminal | yes | yes | **the only one** |
| Search text | optional | shell | yes | shell | yes | yes | shell |
| Find files | optional | `tree` | yes | shell | yes | yes | shell |
| Look at images | in `read` | yes | in `read` | yes | in `read` | in `read` | no |
| Background commands | no | no | yes | yes | yes | yes | no |
| Todo list or plan | no | off by default | yes | yes | yes | yes | no |
| Ask the user | no | no | yes | yes | yes | yes | no |
| Subagents | no | yes | yes | yes | yes | yes | no |
| Skills | through `read` | yes | yes | yes | yes | yes | no |
| Fetch from the web | no | shell | yes | search by the provider | yes | yes | shell |
| Language server | no | no | no | no | yes, 8 tools | no | no |
| MCP client | yes | yes | yes | yes | yes | yes | no |
| Scripts that call tools | yes | yes, off | yes | yes | no | no | no |

"Optional" for pi: `grep`, `find` and `ls` exist and are off by default. For goose and pi
the "no" for some rows means that an extension can add it.

What this shows:

- Everybody has read, write, edit and shell in some form. mini-swe-agent shows the lower
  limit: one tool and a loop of about 200 lines.
- Search is split. pi, goose and codex rely on `rg` in the shell. The others have tools,
  which gives limits, `.gitignore` and permission without a question.
- **Scripts that call tools** ("code mode") are the trend of 2026: four of these seven have
  it. They need a JavaScript engine inside the harness, so it does not fit yach. The aim
  behind it, keeping bulky results out of the context, is reached by limits and files.

### The Rust ports of pi

| | Lines of Rust | Crates in the lock file |
|---|---|---|
| qhkm/pi-rs (last commit March 2026) | 47,000 | no lock file |
| xmonader/pirs | 92,000 | 442 |
| nowa/ri | 114,000 | 221 |
| Dicklesworthstone/pi_agent_rust | 1,740,000 | 824 |

Lines include tests and generated code. None is something to build on: yach had 14,000
lines and 16 crates then. They are useful for cases to test. qhkm/pi-rs is the readable one, its
file tools are 80 to 730 lines each.

### Details worth copying

| Topic | What they do | For yach |
|---|---|---|
| Output limit | pi and opencode: 2,000 lines or 50 KiB. crush: 30,000 characters. codex: 10,000 tokens. pi keeps the start of files and the end of commands, crush both ends. A note says how to get the rest. | 2,000 lines or 50 KiB |
| Cut output | Saved to a file whose path is in the note (pi, opencode, goose, crush) | Same, in the state directory |
| Edit | Exact text that must be there once. `\r\n`, BOM, typographic quotes and spaces at line ends are forgiven, in that order. | Line ends, BOM, and copied line numbers. For other spaces the error names the line. |
| Failed edit | goose adds a similar place from the file, and the lines of the matches when there are several | Same: the next try costs less |
| Two edits of one file | pi, opencode: a queue or lock for each file | Run them one after another |
| Several calls at once | pi: at the same time, unless one of them says it must be alone | In order. Only helpers run at the same time. |
| Long commands | opencode: 2 min, then background. crush: 60 s, then background. pi: no limit. | 2 min, then stopped. `background` is there for longer ones. |
| Bad arguments | opencode repairs them with the schema: `"20"` for 20, a list as a string, null for a missing field. crush repairs broken JSON and names of tools. | Both, see 4.3 |
| Call written as text | crush finds an answer that is only a call in text, and asks again | Same: local models do this |
| Loops | crush stops when more than 5 of the last 10 steps are the same call with the same result | Told at 4 of the last 10, ended at 7 |
| Full context | pi keeps 16,384 tokens free and the last 20,000 as they are, the rest becomes a summary with fixed headings. opencode: 15% free, at least 16,000. | As pi, for windows that are large enough |
| Secrets | opencode's search agent asks before reading `*.env` | Same, for all |
| Tools by model | opencode gives GPT-5 `patch` and all others `edit` and `write` | `edit` and `write` for all |

### Which edit format

This is the choice with the most opinions and little data for our models:

- Can Bölük's benchmark (16 models, 180 tasks, 3 runs) finds that codex's patch format is
  the worst for nearly every model, and that lines marked with hashes are as good as or
  better than exact replacement for most. No open Qwen model from the last year is in it.
- nwyin's test has qwen3.5-397b: exact replacement 90, 85 and 85% (Python, TypeScript,
  Rust), hashes 85, 85 and 90%. With 20 tasks each, one task is 5 points, so this is a tie.
- In that test the forgiving match was never what made an edit succeed. Most failed edits
  had line numbers in the text to find, or text that was not in the file.

**Decision:** exact replacement. At first `read` showed no line numbers, since models copy them into
edits. Now it does, and `edit` accepts copied ones: section 9 has the numbers.

### Safety

There are three schools:

- **None, on purpose:** pi runs everything and tells the user to use a container. It only
  asks once whether a project's own extensions may load.
- **Ask:** opencode, crush, goose. Rules for each tool, with allow, ask and deny. crush
  parses the command to know harmless ones, and its list shows how hard that is: `git diff
  --ext-diff` runs a program, `git status` can too with a hostile configuration.
- **Sandbox:** codex. macOS Seatbelt or Linux Landlock limit writing to the project and
  block the network. It asks when a command needs more than that.

A program that asks for everything trains people to say yes. A parser of shell commands is
a security border made of string matching. **A sandbox is the better protection**, and
programs for it exist (4.5).

## 3. Tools

[TOOLS.md](TOOLS.md) has all tools with their arguments and limits, for users. Here is why they
are so.

### Layer 1: the core

Names are short and the most common ones, since models know them. Wrong names from other
harnesses (`bash`, `read_file`, `str_replace`) are mapped.

| Tool | Arguments | Result | ACP kind | Permission |
|---|---|---|---|---|
| `read` | `path`, `offset?`, `limit?` | Text from that line, each with its number. The names in a directory. An image, if the model can see. | read | free in the project and the places of [SANDBOX.md](SANDBOX.md), section 2; ask elsewhere and for `.env` |
| `write` | `path`, `content` | "Created src/a.rs (12 lines)" | edit | ask, free in `edit` and `auto`, refused in `plan` |
| `edit` | `path`, `edits: [{old, new}]`, all or none | "Changed src/a.rs at lines 10, 40." | edit | as `write` |
| `shell` | `command`, `timeout?` (seconds), `background?` | Output of both streams in order, exit code | execute | ask, or free in mode `auto` |
| `grep` | `pattern`, `path?`, `glob?`, `ignore_case?`, `literal?` | Files, each with its lines and their numbers | search | as `read` |
| `find` | `pattern`, `path?` | Names of files, sorted | search | as `read` |
| `plan` | `steps: [{step, status}]`, all of them each time | "Noted, 1 of 3 steps done." | think | free |

Rules:

- **Which paths a tool uses is known before it runs.** They are arguments of their own, and yach
  resolves and checks them, also on a system without a sandbox. That holds for the built-in
  tools. For commands from the configuration only arguments declared as paths can be checked, and
  the program can still do anything: they need the sandbox. For MCP servers nothing can be
  checked: a local one runs in the sandbox, and there is the question.
- **read** puts the number and a tab before each line. `edit` accepts a text that was copied
  with them.
- **read:** at most 2,000 lines or 50 KiB, the note gives the next `offset`. One line that
  is longer is cut. A file that is not text is an error with its size.
- **write** makes directories. It writes a temporary file next to the real one and renames
  it, keeps the mode, and follows a symbolic link to its target.
- **edit** compares every `old` with the file as it was, not with the result of the edit
  before. They must not overlap. Line ends and BOM of the file stay: `old` is found whatever
  its line ends are, and new lines get those of that place. In a file with both kinds a text
  that is there twice, once with each, is refused.
- **write and edit** refuse if the file changed since the model last read it. This protects
  what the user types in an editor at the same time. The error says to read it again.
  `write` also refuses to replace a file that the model has not read to its end: what it has not
  seen would be gone. Parts without a gap between them count together. `edit` does not, the right
  `old` shows that it knows the file, from a command maybe.
- **Line numbers of `read`** are taken off if `old` was copied with them. If that cannot be done for
  `new`, because a line came or went, the edit is refused: they must not get into the file.
- **Paths** are resolved with their links, also of files that do not exist yet, before the
  question. Before the change they are resolved again. `.git` is never written.
- **`.env`** and its kind ask before reading and before a change, also in `edit` and `auto`. So does a
  change below `.agents`, also where it leads to if it is a link. In `plan` every change but in `$TMPDIR` is refused.
- **What is wrong with an `edit`** tells something about the text of the file. For a file outside of
  the project, a `.env` or one in `.agents` the model learns it only after a yes.
- **Temporary files:** yach makes one directory when it starts, `yach-<pid>-<n>` in the
  directory of the system for them, with mode 0700. In there nothing asks, in any mode, except for
  `.env` and `.agents`. Commands
  have it as `TMPDIR`, and all tools with a path understand `$TMPDIR/name` too. So the
  instructions need no path: it is another one after `--resume`, and the server would have to
  read the whole session again (H11). The rest of `/tmp` is outside as everything else. yach removes the directory at
  its end only if it is empty: the user may want what is in there.
- **shell** starts a new process group each time in the project directory, without a
  terminal and with stdin closed, so that a question for a password fails at once.
  `PAGER=cat` and `GIT_TERMINAL_PROMPT=0` are set. What is left of its processes is stopped
  when it ends. `process.rs` does this for a whole session already.
- `edits` is a list, but one edit without a list is accepted too.

**Without the shell.** `shell: off` in the configuration, or `/shell off` for a session, takes the tool `shell`
away. `job` stays: helpers need it, and it only reaches commands that were allowed before. The model is told, and the request does not have the tool any more. What is left are tools whose paths yach checks, and what the user has configured: commands and MCP
servers. So this gives some safety on a system without a sandbox.
It is a command and no setting in the status line, since the interface has no field for it (H1).
A session that is opened again still has it off. The list of tools is at the start of a request,
so after a change the server reads all of it again.

### Layer 2: the next step up

All of it is built. This was the order, by what they give for the work, by my judgement:

| | What | Why | Size |
|---|---|---|---|
| 1 | `grep`, `find` | No question for a harmless search. Bounded results. They run `rg` if it is there, else `git grep` and `git ls-files`, else `grep -r` and `find`. | small |
| 2 | `plan` | The interface shows plans already. Helps weaker models to stay on a long task. | small |
| 3 | Skills | A list in the prompt and `read`: no tool needed. Shared with other agents. | small |
| 4 | Commands from the configuration as tools | A tool without Rust and without a server | small |
| 5 | MCP client over stdio | All other tools of the world. `rpc.rs` and `process.rs` are used again. | medium |
| 6 | Background commands: `shell` with `background`, and `job` to read, wait and stop | Servers, watchers, long builds. Rules below. | medium |
| 7 | `ask` | A question with up to 6 choices, or an answer in own words. The event and the panel of a permission do it with one more field. Rules below. | medium |
| 8 | Images in `read` | Screenshots, for models that can see. Base64 by hand is short. Rules below. | small |
| 9 | `agent` | A helper with an empty context, for searches. It can only read. It saves context, and time too if the server can do several things at once. Rules below. | medium |

**Rules for `grep` and `find`**, since they walk through directories and start other programs:

- The directory where it starts is checked as in `read`, with the same question and answers.
- Links are not followed: they can lead out of what was allowed.
- `.git` is left out, and `grep` leaves out `.env` and its kind. The description says so, the
  result does not: "one was left out" would tell whether the pattern fits, and with a few patterns
  the password is known. `find` shows their names, as `read` does for a directory. To search in
  one of them it has to be the `path`, and that asks.
- What `.gitignore` names is left out with `rg` and `git`, unless `path` is in there. `grep` and
  `find` do not know it.
- Without `rg`, `git` leaves out repositories inside of the repository and submodules, unless `path`
  is in one.
- yach has its own patterns for names (`tools/glob.rs`), since the programs do not agree about
  them. For regular expressions it is up to the program: `rg` has its own, `git` those
  of Perl, and `grep` the extended ones. There `\d` is an error, or it would find nothing without a word.
- At most 200 lines with 400 bytes of each, or 500 names, and 60 seconds.
- No shell. The pattern goes in as `-e PATTERN`, and paths after `--`. Otherwise a pattern such as
  `--pre=CMD` makes `rg` start a program.
- Nothing from settings that could start a program: `rg --no-config`,
  `git -c core.fsmonitor=false`.
- They run in the sandbox too when there is one. It is the second wall, not the first: it does
  not limit reading.
- A test with a link that leads out, a `.env`, and patterns and names that start with `-`, for
  each of the programs that can be used.

**Rules for background commands:**

- A question as for any command, and "in the background" is in its title. `job` needs none: it only
  reaches what the user has allowed.
- They belong to the session. Cancel ends the turn and not them, and all are gone with everything
  they started when the session ends, or yach. At most 8 at once.
- **A command that ends within 0.4 s says so at once.** Otherwise a typing error looks like a server
  that runs.
- `job` gives only what is new, with the limits of `shell`. When one ends the model gets a note with
  the next request, once. Nothing starts a turn by itself.
- `/jobs` lists them for the user, `/jobs stop NUMBER` stops one. With `/shell off` what runs goes on, and `job` stays.
- After `--resume` the model is told that they are gone, and numbers are not used again.
- One keeps the sandbox that it was started with, also after `/sandbox`.

**Rules for `ask`:**

- It allows nothing. A permission is asked by yach and only by yach, and has another title.
- In `auto` it waits as long as any question (10 minutes). Then, and for each one after it
  until the user is back, the model is told to decide itself and to say what it assumed (H15). The
  same with `--print`.
- The description says when not to ask, since small models ask a lot.

**Rules for `agent`:**

- It gets the task, short instructions of its own and where the projects are. Not the conversation,
  and not `AGENTS.md`, unless it writes.
- **It can write files only in `$TMPDIR`**, which it has together with the main model. That needs no question and no copy,
  and is enough for a report that is too long for an answer.
- **One with `write: true` works in a copy**: [WRITERS.md](WRITERS.md) has the rules and the reasons.
- **Which model:** the main model chooses a helper of the configuration by name and description. Without a
  name it is the one of `helper` in the configuration, else the model of the session.
- **A helper can have several models.** It takes one when it has a place there, not before, so the choice is
  between servers that are free now (`pick`). If that one has no answer the next one goes on with the same
  context. While there are others a server is asked once and not again and again, and for a minute it is
  the last choice.
- It has `read`, `grep` and `find`, and no `agent`. **It never asks**: what would need a question is
  refused, and it says in its answer what is missing. So the tool needs no permission. What the user
  has allowed by the time it starts counts for it.
- **All helpers of an answer work at the same time**, and the other calls of that answer run
  meanwhile. The results are in the order of the calls in the request, since some servers do not
  look at the ids.
- **With `background` the model goes on over several steps.** The answer comes as a message with the
  next request. If the model has nothing else to do the turn waits for the first answer, and goes on. A
  prompt of the user does not wait.
- **The model can wait without a request.** A helper has a number, and `job` waits for it. Without that a model
  asked the server again and again only to pass the time, held the lost answer for likely, and started the same
  review twice (a real session, 2026-12-24).
- **What takes long is not stuck.** `wait` ends when the helper ends, when another one has its answer, when the
  user writes, or when nothing came from the server of the helper for 3 minutes and the time of the call is over.
  A sign of life is anything that the server sends, also a comment that only keeps the connection open. Waiting
  for a place with a busy server is no silence. After 10 minutes without anything the request counts as failed and
  is tried again, as for the main model.
- **Who waits for a helper at its call is called too**: then the call ends with "goes on in the background". Not
  if the helper needs the server of the model and that does one thing at a time.
- **No task twice.** While a helper works the same task, word by word, is refused. If three of four words of the
  shorter one are in the other (from 20 words on, for the same helper), or two of five and all of its files (two or
  more), it is refused once: the model may have forgotten the first, and if not it calls again.
  Where these limits lie comes from few real tasks: the same one had 99% and 52% of the words, others 41 to 54%
  but no files in common. Not within one answer, where similar tasks for
  different files are on purpose.
- **One can be stopped alone**, by the model with `job`, by the user with `/stop`. The model reads who it was. This is
  a command of the interface (`StopHelper`), since commands of the harness wait for the end of the turn.
- **The limit is `parallel`** of the helper's model, 4 without it. All helpers of the session on the
  same server count, also those of another entry: the server is the bottleneck. With 1 the model
  waits for a helper on its own server, also if it wanted to go on.
- They belong to the turn. When it ends in any other way they are stopped, and the model is told.
  After a crash too.
- Only its last text comes back, and only that is in the file of the session. The user sees each
  call as the output of the tool while it works, and can watch all of it (design, section 6). That
  is not saved. Its tokens count for the turn.
- What it has read does not count as read for `edit` and `write`: the model has not seen it (H7).
- When its context is full it makes room as a session does (4.4), also after a server has refused it as too long.
- It ends after 200 steps (`helper_steps`), when it repeats itself, when its context is full and that does
  not help, on cancel, and with the time of the turn. A helper that fails is a failed call, and
  the turn goes on. At most 16 are in the background.

**Rules for `hand_over`:** [WRITERS.md](WRITERS.md) has the reasons.

- It is only declared if `modes.plan.then` is there, and then in all modes: the tools stay the same for the
  server (H11). Outside of `plan` it is refused.
- Only the user's yes, or `handover: auto` in the user's file, leaves `plan`. No answer is a no.
- **The change comes after the last call of the answer.** What the planner wrote beside it is still judged by `plan`.
- The builder has the whole conversation, or a `summary` entry that keeps nothing but the plan, the prompts and what
  yach adds to each summary. The plan stays word for word when room is made later, but after its turn it is no order any more.
- With `handover: auto` a model that looked around and ended without the tool is reminded once.

**Rules for a question on the side** (`/btw`):

- It is a session with a copy of the conversation, taken before each request, when calls start and
  at the end of a turn. A call that has no result yet says so. The text that the model writes at
  that moment is missing.
- **The request starts with the same bytes as that of the main one**, tools included, so a server
  that keeps what it has read need not read it all again. For that the tools that do not work
  here are still declared: calls to anything but `read`, `grep` and `find` are refused by yach, and
  so is what would need a question.
- It has the model and the effort of the session at that time, and a loop, cancel, tries and making
  room as every session. It is in no file, and its tokens are not counted for the turn of the main
  one.
- It does not wait for a place among the helpers: a user waits for it. With a server that does one
  thing at a time it is the server that decides who is first.

**Rules for images:**

- Only with `images: true` for the model. Nothing in the API says whether a model can see.
- The kind comes from the first bytes, not from the name. PNG, JPEG, GIF and WebP
  up to 4 MiB, from `read` and from MCP tools. All together 20 MiB as base64 in a request, about
  15 MiB of files.
- A result can only be text in this API. So the image is in a message of the user after the results
  of all calls, with its path. The file of the session has it too (H11).
- It counts as 1,600 tokens, whatever its size. When room is made they go with the old results.
- **A server that refuses one would refuse every request after it.** If it refuses a request with a new image,
  the image is taken out for good, the user gets a warning, and the request is sent again. Not if the server
  is away, busy, or does not take the key: then the image is not the reason.
- A model without `images` gets a text in their place, also after `/model`.

### Layer 3: probably not

| | Why not |
|---|---|
| Web search and fetch | `curl` in the shell does the simple case. Search needs a service and a key: an MCP server is the place for it. |
| Language server | Large. `cargo check` in the shell gives the same errors, a little later. |
| Scripts that call tools | Needs a JavaScript engine |
| A real terminal for the model | codex and crush have it. Rarely needed, much work. |
| `apply_patch` | Only for GPT models |
| Memory, schedules, artifacts, image generation | Not what yach is for |

## 4. The machinery around them

### 4.1 The loop

One thread for each session:

```
prompt -> context -> model stream -> text and thought events
                         |
                         v  calls
   repair -> check the schema -> permission -> run -> limit -> result in the context
                         ^                                         |
                         +------- waiting prompts are added -------+
```

- It ends when the model answers without a call, at a limit, on an error, or on a cancel.
- **Steer** is easy here: a waiting prompt is added after the results of a step. It is the
  same feature that goose and opencode needed methods of their own for.
- **Every call gets a result**, also when cancelled, refused or lost in a crash. Model
  servers refuse a history in which one is missing.
- A turn stops after 100 steps, except in `auto`, and sooner in a loop. When 4 of the last 10 calls were the
  same with the same result, the model is told. At 7 the turn ends. It also ends when the last 30 calls
  were only 4 different ones or fewer, each with the same result: a model can go round in a circle. The same for up to 40 calls that came three
  times in the same order, and before that the model is told.
  Section 4.6 has what happens then.
- Calls in an answer that was cut off do not run, each gets an error as its result. If such an answer
  is empty the model is told, twice in a row at most. With only text the turn ends.
- Prompts that nobody has read when a turn ends with an error go back to the interface, which
  sends them as the next prompt.

### 4.2 The model

**OpenAI chat completions with streaming**, since every local server has it: omlx, llama.cpp,
vLLM, Ollama, LM Studio, and OpenRouter for hosted ones. Known differences between servers,
from pi's list of switches:

- how thoughts come (`reasoning_content`, `reasoning`, or `<think>` in the text) and are
  turned on (`reasoning_effort`, `enable_thinking`, `chat_template_kwargs`);
- `max_tokens` or `max_completion_tokens`;
- whether usage comes while streaming, and needs `stream_options`;
- whether results need the name of the tool, and whether thoughts have to be sent back.

**Data that only its server understands.** Google signs calls (`extra_content`) and refuses a request
without the signatures of the turn. OpenAI wants its items back, with thoughts that are encrypted. An
answer in the journal has such data with the address and the API it came from, and it goes back only
there: other servers refuse fields that they do not know, or could not read them.

**The Responses API** (`api: responses`, `responses.rs`) is the second form, for OpenAI, whose newest
models call tools only there. Only the edges differ: the conversation is kept as for chat completions, and
a request is made of it at the end. The parser takes the events of both without being told. yach sends
`store: false` and all of the conversation, as everywhere, so sessions work the same.

**A server on this machine** is found without a configuration, on the usual ports (H1 is about models, and
no name of one is in the code). With several models it takes none: loading another one can take minutes and
the place of the one that is in use.

**yach works with any model and any server of this kind.** Qwen4 on omlx is only what it is
tried with first. So that others are easy to add:

- No name of a model or server in the code. What comes in many forms is accepted in all of
  them at any time: names of the field for thoughts, `<think>`, calls in one piece or in many,
  with or without `index`, usage in its own event or with the last one, or never.
- What has to be sent in another way is a field in the configuration of that server. The
  field `request` is JSON that is added to each request, so a new switch needs no new code:

```yaml
models:
  local:
    url: http://127.0.0.1:8000/v1
    model: some-model
    key_env: LOCAL_KEY
    request: {chat_template_kwargs: {enable_thinking: true}}
```

- **The server says which models it has.** `GET /models` is sent to every server of the
  configuration when a session starts, on a thread of its own, and nothing waits for it. Its models
  can be chosen as `ENTRY/ID`, and it often says how many tokens fit. Without `model` in the entry
  the user takes one. If the server has only one, that is used. yach never picks one of several: on
  a local server that could load another model and push out the one in use.
- **Effort** is a setting of the session with a name, and each name adds fields to a request.
  `reasoning_effort` is what most servers know, `efforts` can say something else.

- `thoughts` says whether thoughts are sent back, in the field they came in. Yes by default:
  some servers need them between calls, and the others ignore them.
- Two prompts in a row become one message, since some models know only one after the other.
- The instructions and the descriptions of tools are the same for all models.
- A new server or model is first tried with `cargo run --example probe`. Its recordings become
  fixtures, and the parser has to read all of them.

**The start of the prompt never changes in a session:** the tools in a fixed order, the
instructions, no time of day. The server's cache of the prompt depends on it, and on a local
model this is the difference between an instant and many seconds for each step. For the same reason a
call goes back exactly as the model wrote it, with its arguments in the same order, unless it had to be
repaired. Some models have their effort at the very start, so another `/effort` means to read all again.

### 4.3 Calls that are not right

Local models make more of these mistakes, so yach repairs some of them:

1. Text that is not JSON: close what is open, remove a comma at the end. Nothing else.
2. A wrong name of a tool: other case, or a known name from another harness. The same for a
   few arguments, such as `new_text` or `new_string` for `new`: only if the right one must be
   there and is not, and only one other name is given. Without this Qwen4 sent `new_text` again
   after each error, was sure that it had not, and went on with `perl`.
3. A wrong type, only where the schema leaves one reading: `"20"` for a number, a list as a
   string, one thing for a list, null for something optional.
4. Still wrong: an error for the model that says which field and what was expected.
5. An answer that is only a call in the text: say that nothing ran. Once in a turn.

A repair is **before** the permission question, and the user sees what will run. **The
text of a command or a path is never changed.**

### 4.4 Context

- **The size** comes from the usage that the server reports, plus an estimate for what is new:
  one token for 3 bytes. The window is `context` of the model in the configuration,
  or else what the server's list says.
- **Above the limit** yach makes room before the next request. The limit is the window minus
  16,384 tokens, or minus a quarter for small windows.
  1. Old results of tools are replaced by one line each, the oldest first, until two thirds of
     the limit are left. No model is needed for it. Not less at once, since the server has to
     read everything after such a place again. And not more: at first all but the last ones went,
     and a model made up what was in a file, because the file was gone before it had used it.
     Only if the server has at most 40,000 tokens to read again then, so not with a large context: a
     local one can read 440 in a second, and a summary is faster than minutes of that.
  2. Else the model writes a summary, which takes the place of what is old. It gets the whole
     conversation with one question at the end, so the server has read nearly all of it already.
     **If that does not fit, it gets shorter at its end:** results and thoughts go, the last ones first,
     and the question says so. The start stays as the server knows it. Only if that is not enough all results
     go, and then the start.
- **What always stays word for word:** the last 20,000 tokens, or a quarter of a small window. Never cut
  between a call and its result. Instructions are never part of a summary.
- **What yach adds to a summary,** since models do not always copy well: the last prompts of the
  user (up to 8 KiB, a longer one without its middle, and the user is told if that is the new one), a plan with open steps, that the shell is off, the added projects with
  their instructions, that a plan is wanted, and what runs in the background: commands and helpers.
- After it `write` does not replace a file that the model has not read again.
- **If the server says that it is too long,** the window is smaller than we were told, or nobody
  told us. Then the same, once for each request, and until the end of the turn yach remembers the size that was refused:
  results are smaller from then on. Every server has other words for this, so yach
  looks for words such as "context" and "exceed". Ollama says nothing and cuts the start off: there
  `context` has to be right.
- **If there is no summary** after 4 tries, the work goes on without one, and the user is told. If
  the server fails or the user stops it, nothing is left out.
- If the instructions alone fill the window: an error, not one summary after the other.
- One result is at most a quarter of the window, also below 50 KiB, and all results of one answer
  together about half of it, with the `AGENTS.md` of directories and the images that come with them.
  `read` says where to go on, so that nothing counts as read that is not. A call for which nothing is
  left does not run, and the model is told to make it again. What helpers have found in the background shares this too.
- **Results are read before they go,** and so are prompts and what helpers have found. Those that no answer has followed stay, also above the limit as
  long as an answer still fits. What was before them goes first. Not after the server has refused them, or with
  `/compact`.
- `/compact [what matters most]` makes a summary at any time.
- `/forget`, `/once`, `/mark`, `/rewind` and `/back` take a part out and bring it back: [CONTEXT.md](CONTEXT.md) for users, [REWIND.md](REWIND.md) for the design.
- **The user sees everything,** also what the model has forgotten, and a line where room was made
  with the summary in it. The session file has all of it too, with `cleared` and `summary` as
  entries that say how many of the last messages stay. So a session that is opened again goes on
  with the same bytes (H11).

### 4.5 Permissions and sandbox

The sandbox is what protects. The modes only say how often yach asks. They are offered as a
`SessionOption` of the category `mode`, which the status line shows and changes already:

| Mode | read, search | write, edit | shell |
|---|---|---|---|
| `plan` | free | refused | ask |
| `ask` (default) | free | ask | ask |
| `edit` | free | free in the project | ask |
| `auto` | free | free in the project | free. Asks only about other files, see below. |

- `plan` says so to the model too, with the prompt, and once more when it ends. A command that the
  user allows can still change files.
- The variables with keys are taken out of the environment of commands. That is no protection
  from a command that looks at yach's own process, a sandbox can be.
- **`auto` asks about files outside of the project, `.env` and `.agents`,** as the other modes do. To
  refuse would surprise a user who is there and wants just that. It happens rarely.
  **A question waits for 10 minutes, then it counts as a no,** and the model goes on without it.
  After one without an answer the next ones are refused at once, until the user gives a prompt
  or changes a setting: so a night loses 10 minutes, not 10 for each. In the other modes a
  question waits for ever.
- `auto` is allowed without the setting `sandbox` too: yach may be in a container or a virtual machine already. The status line
  shows the state.
- Our own tools check paths, after links and `..` are resolved: the
  project, directories from the configuration, and places that yach knows. `.git` is not written by
  them. `read`, `write` and `edit` run inside of yach and not in the sandbox, so this check is what
  limits them.
- **No lists of commands.** "Always" is for the session, and covers either exactly this
  command or file, or all commands, or all files of the project for `write` and `edit`
  together. Outside of the project: to read this, its directory or
  everything; to change this file, or to add its directory as a project. For an MCP tool: every use
  of it.
- **Project files that run something** (commands, MCP servers) load only after the user has
  trusted the directory. `AGENTS.md` loads always, as in all of them.
- **`AGENTS.md` below the project** comes as a note after the results, when `read`, `write` or `edit`
  has used a file there. Whether the model has it is asked of the context itself, so it is right after
  a restart, on the side, and when room was made. Git says whether it is ignored, in the sandbox.
- **A prompt that was kept** when a turn was cancelled is read with the next prompt. If that is a
  command that asks no model, such as `/jobs` or `!command`, the model answers after it.
- **`!command` is a command of its own (`Run`)** and not a prompt with a mark, since `--print` can have
  a text from anywhere. The interface makes one only of what was typed.

**The sandbox is a program that exists already**, put in front of each command. yach brings the
command for `sandbox-exec` and `bwrap`, and uses it by default. **The network is a matter of the
sandbox** too. What it allows, the setting and its limits are in [SANDBOX.md](SANDBOX.md), section
5. Commands from the configuration and MCP servers get it too, unless their entry says no.

Candidates, from their own pages on 2026-12-23. yach has the first two built in. The others can
be configured, in `sandboxes`, and were not tried:

| | System | How | For us |
|---|---|---|---|
| `sandbox-exec` | macOS | Seatbelt | Nothing to install. We write a profile of some lines. |
| [bubblewrap](https://github.com/containers/bubblewrap) | Linux | namespaces | In all distributions, used by Flatpak. What is not mounted cannot be seen. Network on or off. Ubuntu 24.04 may need an AppArmor profile. |
| [landrun](https://github.com/Zouuup/landrun) | Linux | Landlock | A plain prefix, no root. Network by port. For where namespaces are not allowed. |
| [agent-safehouse](https://github.com/eugene1g/agent-safehouse) | macOS | Seatbelt | Made for agents, with profiles that are kept up to date. |
| [nono](https://github.com/nolabs-ai/nono) | both | not said | Prefix with profiles, can filter by host. Before 1.0. |
| [ai-jail](https://github.com/akitaonrails/ai-jail) | both | the first two, and Landlock | Can filter by host. Made for a whole agent. |
| [sandvault](https://github.com/webcoyote/sandvault) | macOS, Apple silicon | another user, and Seatbelt | The separate Unix user, ready made. Needs an administrator once. |
| [sandbox-runtime](https://github.com/anthropics/sandbox-runtime) | both | the first two | Can filter by host. Needs Node. |

The other way is to start all of yach in one of them. This works today, with goose as well,
but the network cannot be off then, since the model is reached through it.

### 4.6 Keeping at it

Work should go on without the user as far as it can. In every mode:

- A server that is away or busy: try again with growing pauses, for up to an hour after the first failure. It can say so in
  the middle of an answer too, when it is too late for a status. One
  that has never answered gets 3 tries: its address may be wrong. "Busy" (429, 503, 529) is an answer too.
  When a part of the answer was already shown, the user is told each time, as it comes again from the start. With
  `--print` both are on stdout, and stderr says why.
- A full context: compact and go on.
- A loop: first tell the model, stop only if it goes on.

Only in `auto`, since the user is not there:

- If the model ends its turn with open points in its plan, it is told to go on. If it ends
  with a question, it is told to decide and to note what it assumed. Only a plan of this turn
  counts, an older one may be about something else. And only a question after some work: "How can
  I help?" is a fine answer. A prompt that waits comes first.
- After 3 such reminders in a row without a call to a tool, the turn ends.
- A limit for time and one for steps can be set: `"auto": {"steps": 500, "minutes": 480}`. They
  are for one turn, and looked at before each request. The 100 steps of 4.1 do not count here.

No separate mode for the night, then. **Later, an idea: `/until <command>`.** The work goes
on until this command succeeds, for example `cargo test`. That is a better end than the word
of the model.

### 4.7 Sessions

One file for each session with one JSON object on a line, only ever appended to: `meta`,
`prompt`, `note` (what yach told the model), `answer` with its calls, `result`, `project`,
`cleared` and `summary` (4.4), `mark` and `back` (REWIND.md), `image` and `unseen` (one that the server did not take), `helper`, the
answer of one in the background, and `ran`, a command of the user. An answer is written before its calls run. A line that is cut off by a crash is
ignored, and a call without a result gets one that says that nobody knows whether it ran.
Loading sends the usual events, so `/sessions` and `--resume` work as they are. Mode 0600, as
the log.

- What the model is told goes through the same code while it happens and when it is loaded. So
  the next request starts with the same bytes, and H2 holds for any file.
- A session belongs to its directory, and loads in another one only if the old one is gone.
- Only one yach has a session at a time, by a lock on its file.
- The model comes back with a session. The mode does not, nor what was allowed: `auto` is
  something to choose each time.
- **Deleting:** in the list of `/sessions` or from an ACP client, which closes the session first if it is its own. Never one
  that is open: yach needs the lock of the file for it, and does not delete where the system has no locks. A yach that
  waited for the lock meanwhile looks whether the file is still there. `keep_sessions` deletes what has not changed for so
  many days, off by default, since a session can be the only record of what was done. It runs when the first
  session is open, because that may be an old one itself. The prompts stay in `history`, and long output for 7 days.
- The file is made with the first prompt. If it cannot be written, the user is told once and the
  work goes on.

## 5. How a new tool is made

**First that fits:**

| | When | What to write | Standard |
|---|---|---|---|
| A | A program does it already | `SKILL.md` that says when and how to use it | [Agent Skills](https://agentskills.io/specification) |
| B | A command with checked arguments, or without a question each time | An entry in the configuration | JSON Schema |
| C | It keeps a state or a connection, or others have made it | An MCP server, in any language | [MCP](https://modelcontextprotocol.io/specification/2026-07-28) |
| D | It needs the loop, the context, or yach's interface | Rust | the trait below |

**A. Skills.** Directories `.agents/skills/` in the project and in the home directory, as
the guide for clients recommends. The name, description and path of each are in the prompt,
and the model reads the file with `read`. No YAML crate: only `name` and `description` are
needed, and the guide asks for forgiving parsers anyway. Lines `key: value`, with quotes and
`>` or `|` blocks. A skill that cannot be read is skipped with a warning. Directories: those of
the project from `cwd` up to the root of the repository, `~/.agents/skills` and
`~/.claude/skills`. One with `disable-model-invocation: true` is not in the list: it is for the
user to start, with `/skill`. A list has at most 16 KiB, one for the project and
one for the user. Skills of a project need no trust, since they are only text, as `AGENTS.md` is.

`/skill NAME text` is a prompt: the session has it as it was typed, and after it a note with the text
of the skill. For a skill of a project that is a link the rule of `AGENTS.md` counts.

`/skills` shows all of them, by the directory they come from. It looks at the files again, and
compares each with what the model was told: so it says which are new, changed or left out, which
cannot be read and why, and which are the same file by a link.

**B. Commands.** In the configuration, or `.agents/yach.yaml` of a trusted project:

```yaml
tools:
  issue:
    description: Show an issue of this project by its number
    input:
      properties: {number: {type: integer}}
      required: [number]
    command: [gh, issue, view, "{number}"]
    kind: fetch
    ask: false
```

A list and not a line for a shell, so an argument is never more than one word. All of the
arguments are on stdin as JSON too. A value that starts with `-` is refused for `{…}`, unless
the entry has `--` before it. All rules are in [CONFIG.md](CONFIG.md). crush and gemini-cli have
something similar, and there is no standard for it. The schema and the names of the fields are
those of MCP, so moving to a server later is easy.

- **A path outside is refused** and not asked about: there is one question for a call, and a yes to
  the path would be one to the command too.
- **`ask: false` and `sandbox: false` can be only in the user's own file.** With one of them in the
  file of a project nothing in it is used, and yach says so. The model can write the
  one of the project from a command, and would be free in the next session.
- **Trust** is a list in the configuration. A question would be nicer, but needs a place to keep
  the answer.

**C. MCP.** `mcpServers` in the form that all clients share (`command`, `args`, `env`). Tools
are named `mcp__server__tool`. They ask, except in `auto`, unless allowed by name: what a server says
about its own tools is only a hint. Output goes through the same limits.

The protocol **changed a lot on 2026-07-28**: no handshake and no session, the version is in
every request, a server never sends requests, and Roots, Sampling and Logging are deprecated.
So:

- yach supports both. Most servers will speak the older one (2025-11-25 and before) for a long time.
- The specification says to try `server/discover` first and fall back. pi does it the other
  way round: `initialize` first, because older Python servers stop answering after a request
  they do not know. **yach does as pi**, with a field in the configuration for the new one only.
- Tools only: no resources, prompts, Sampling or Roots. A result `input_required` that wants something
  from the user becomes an error, one that only gives a `requestState` is sent again. `ask` could show it now, but that is a step of its own: a server sends a form with a
  schema.
- With more than about 20 tools their schemas fill a small context. Others load them on
  demand through a search. yach has a field for the tools to use, and warns with the estimated
  tokens from 5,000 on.
- **"Always" is for one tool**, with any arguments. "All commands" does not cover it, since a
  server can do things that no sandbox limits, such as closing a ticket.
- **The tools are fixed when the session has started** (H11): the first request waits for the
  servers. `/project`, `/shell`, `/jobs` and `/skills` do not wait. News of a server about its list are ignored.
- Sessions in the same directory share a server. It starts again if it has ended, and if the
  sandbox or the projects of the session change, since a sandbox cannot be changed from outside.
- A server that hangs costs one call its time limit. One that floods is stopped after 64 MiB
  without an answer, or 16 MiB in one message. After a call without a result the model is told
  that nobody knows what was done, as after a crash (H2).
- One from a project never runs without a sandbox, and `allow` counts only in the user's own file.

**D. Built in.**

```rust
pub trait Tool: Send + Sync {
    fn spec(&self) -> &Spec;                       // name, description, JSON Schema, kind
    /// How to show a call without a look at the files: also one of an old session.
    fn view(&self, args: &Value, place: &Place) -> Intent;
    /// What it would do, for the question and the title. No side effects.
    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError>;
    /// Do it. Looks at `job.cancel` and sends output while it runs.
    fn run(&self, args: &Value, intent: &Intent, job: &Job) -> Result<Output, ToolError>;
}
```

- What a call needs has no default, so a tool that does not say it does not compile. (It was
  "nothing" at first: a check that was forgotten would have been a yes.)
- `plan` is called right before a call runs, since the calls before it may have changed things.
- `Intent` has the title, places, diffs, what it needs (nothing, run, use a tool
  of a server, write, read or write outside),
  and the file without links: what was allowed is what is opened. **Only the loop decides about permission**, never the tool.
- `Output` has the text for the model, images, and whether it was stopped. The diffs for the interface
  are in `Intent`.
- `ToolError` is text for the model, and says what to do next.
- Commands from the configuration and MCP tools implement it too: three real users of the
  trait, as the rule about abstractions wants.
- The schema is a JSON text in the source, checked by a test. No derive.

Checklist for a built-in tool: description of at most three sentences; the schema refuses
unknown fields; limits; cancel within a second; a test for each error that a model can cause;
a row and a section in
[TOOLS.md](TOOLS.md), which a test compares with the code; the size of all specs in tokens has a limit in a test (H12).

## 6. Where it goes

```
backend/
  harness/
    mod.rs        Backend: commands in, events out
    turn.rs       the loop
    context.rs    messages, their size, what is left out, prompt
    compact.rs    when room is made, and the summary. summary.md is the question for it
    rewind.rs     marks, /forget, /once, /rewind and /back, and the note about what was taken out
    agent.rs      helpers: threads, limits and their loop. agent.md are their instructions
    writer.rs     a helper that writes: instructions (writer.md), and what it brings back
    copy.rs       its copy of the project: a worktree or a plain one, merge, clean up
    client.rs     asks a model, for the session and each helper
    image.rs      kinds and limits of images
    models.rs     the models of the configuration and of their servers, effort
    session.rs    the file of a session
    skills.rs     the list of skills, and /skills
    permission.rs modes, rules, what "always" covers
    places.rs     which directories are projects, free to read, or caches
    sandbox.rs    what is put in front of commands, ours or the user's
    repair.rs     bad calls
    prompt.md     the instructions
    model/
      http.rs     HTTP/1.1 and its stream, over TCP, rustls or curl
      chat.rs     OpenAI chat completions
      responses.rs  the Responses API of OpenAI
      mod.rs      what a model is
    tools/
      mod.rs      Tool, registry, limits
      read.rs write.rs edit.rs shell.rs plan.rs, and files.rs for what they share
      background.rs jobs, and the tool job
      ask.rs agent.rs  only what the model sees: turn.rs and agent.rs do it
      search.rs     grep and find, and glob.rs for the patterns of names
      command.rs  from the configuration
      mcp.rs      tools of MCP servers
    mcp.rs        the servers: start, both protocols, calls, stop
```

`harness` does not know `acp`, and the other way round. `tests/architecture.rs` checks this.
`serde_json` is allowed in `backend` already. `ui/diff.rs` makes diffs for the screen. The
harness only sends old and new text, as goose does.

**Used again as it is:** `Backend`, the events, `process.rs` (stopping everything a command
started), `rpc.rs` (framing for MCP), `config.rs`, the contract tests, `examples/demo.rs`.



## 7. Steps

Each is usable at its end, and has its exit condition.

**Step 0. Try the model.** Done on 2026-12-23, see section 9. `examples/probe.rs` sends requests
with the four tools to any server and reports what comes back. Its recordings are fixtures.

**Step 1. Loop, `read` and `shell`.** Done on 2026-12-23, see section 9. `http.rs`, `chat.rs`, loop, repair, limits, modes `ask` and
`auto`, `AGENTS.md`. Started with `yach --agent yach`. Exit: contract tests pass with a
scripted model server. A question about this repository is answered with the local model.

**Step 2. `write` and `edit`, sessions.** Done on 2026-12-23, see section 9. Exit: a small bug in a scratch copy of yach is fixed and
tested by the local model. Killed in the middle, the session loads and goes on.

**Step 3. Sandbox and modes.** The prefix, `plan`, `edit` and `auto`, the limits for `auto` of
4.6, `docs/SANDBOX.md` with examples for macOS and Linux. Exit: in `auto` with the example for macOS, `cargo test` runs
without a question, and nothing is written outside of the project.
*Done on 2026-12-23*, with the rules for places and `/project add` and `remove` of
[SANDBOX.md](SANDBOX.md). On by default, not only as an example. `/project switch` and `back`
were planned with them and are not built.

**Step 4. Context.** Compaction, `/compact`, loop detection. Exit: a task that needs three times
the window ends well. *From here it can be used for daily work.*
*Done on 2026-12-23.* Loop detection was there since step 1.

**Step 5. Layer 2, first half:** `grep`, `find`, `plan`, skills, commands from the configuration,
and `shell` can be turned off. *Done on 2026-12-23*, see section 9. The last one was an idea of the
owner, for some safety on a machine without a sandbox; section 3 has how it works. The user's own
commands stay then. They can run code that the model has changed, so it is for accidents too.

**Step 6. MCP** over stdio, both versions. Exit: works with a server of each version, and with
one that hangs, floods or dies. *Done on 2026-12-23*, see section 9.

**Step 7. Layer 2, second half:** background commands, `ask`, images, `agent`. Each on
its own, when missed in daily use. *Done on 2026-12-23*, see section 9. The owner wanted all four.

**Step 8. Helpers that do more.** *Planned.* Helpers at the same time and with other models are done, in
step 7. An ACP agent as a helper was in this plan and is out: it has tools of its own, so "can only
read" cannot be promised, and nothing needs it. Open:

- **Helpers that change files:** done on 2026-12-24, each in a copy of its own, see [WRITERS.md](WRITERS.md). Tested with
  scripted servers only, not with a real model yet.
- **`/project switch` and `back`**, from step 3: SANDBOX.md, section 3.

### Requirements

| ID | Requirement | Check |
|---|---|---|
| H1 | No change in `ui` or `model` up to step 6. Two were made, for any agent: a question goes when its tool has ended, and an option of the category `sandbox` is in the status line. Step 7 adds the question of `ask`, and the event for the conversation of a helper, and `/btw` a conversation on the side, also for any agent. Then `Run` for a command of the user. | `git diff` over the milestones |
| H2 | Every call in the history has exactly one result, whatever happens. | random test: cancel, crash, refusal and bad calls at every step |
| H3 | Cancel ends the turn within 1 s, and no process of a command is left. Those in the background end with the session, in the same way. | test with a command that ignores `SIGTERM`, for both |
| H4 | A tool that needs permission does nothing before the answer. Not by a repair, a link, `..`, or a second call in the same step. | tests for each |
| H5 | With a sandbox set, no command of the model runs outside of it, also when it is missing or fails. What the user types with `!` does. Every example in `SANDBOX.md` does what it says. | tests with a prefix that records, one that fails, and one that is missing; the examples, read from the document, on macOS and Linux |
| H6 | `edit` changes nothing but the places it names: line ends, BOM, mode and the last newline stay. | random test against a simple reference |
| H7 | A file that changed after it was read is not overwritten. | test |
| H8 | Any bytes from the model or a tool give an error for the model or the user, never a panic or endless memory. | random bytes at the stream, the arguments and the output |
| H9 | A result is at most 50 KiB in the context, and a short note. All output of a command or an MCP tool is in a file, up to 256 MiB, of an MCP tool up to 16 MiB. | test with 100 MB of output |
| H10 | The key of a server is never in arguments of a process, the log, the session or the environment of a tool. Also not if the server repeats it in an error: `[the key]` stands there then. | test that looks for it |
| H11 | The start of the request stays the same bytes for the whole session, except where room is made (4.4) and when the shell is turned on or off. | test that compares requests, also after a session was opened again |
| H12 | The instructions and all built-in tools, of both layers, are at most 1,500 tokens (estimated as bytes / 4). | test |
| H13 | A project that is not trusted starts nothing by itself. | test |
| H14 | A session loads after a crash at any byte of its file. | test that cuts the file at every byte |
| H15 | In `auto` no command waits for the user, and a question about a file only for its time, once until the user is back. | test: everything that asks in `ask`; test without an answer |
| H16 | yach builds and reaches a hosted server without the feature `tls`. | CI runs the tests of the harness without it too, one of them compares `curl` with a socket; by hand with an `https` address |
| H17 | A question on the side knows the conversation, starts its request with the same bytes, changes nothing, never asks, and leaves nothing in the main one or in a file. Closing it stops it and only it. | tests: during a command, with calls that are refused, closed while it answers; on the screen |
| H18 | A helper that writes changes nothing in the project before it is done and allowed, then all or nothing, and never over a change of somebody else. The user's index, branch and stash stay. Its copy goes away however it ends, and work that did not come in is kept. | tests with and without git: conflicts, a no, cancel, a crash, writes in between; hooks and filters do not run |

## 8. Decisions

| | Question | State |
|---|---|---|
| 1 | HTTPS for hosted models | **Decided: `rustls` with `graviola`,** as the feature `tls`, on by default. Without it, yach runs `curl` for `https` addresses. |
| 2 | Local server | **Decided: the same client** over plain TCP |
| 3 | Search in layer 2 | **Decided: run `rg`**, else `git`, else `grep` and `find` |
| 4 | Sandbox | **Decided: programs that exist,** as a prefix. Ours is on by default, and the user can define others by name, with examples that a test runs. No setuid program and no sandbox of our own. The network is part of it. |
| 5 | Default mode | **Decided: `ask`.** The aim is to work on without questions, inside a sandbox, and no lists of commands. The modes are in 4.5 and the rules for `auto` in 4.6. |
| 6 | Order | **Decided: steps 0 to 4 before MCP** |

**One HTTP client, three ways to connect.** Plain TCP, `rustls`, or `curl -i --raw --http1.1`,
which gives the answer as it came, with headers and chunks. The same code reads all three, so
`curl` is a way to connect and not a second client. It gets the key and the body on stdin.
A body over 4 MB, with images for example, does not fit there: it goes through a temporary file that
only the user can read, and that is removed after it.

`rustls` leaves the cryptography to a provider. `graviola` was chosen from these:

| Provider | Crates, with build | C files | Notes |
|---|---|---|---|
| `graviola` | 13 | 0 | Only `rustc` is needed. Assembly inside of Rust, much of it formally proven, so not only safe Rust. Its authors call it very new. Only aarch64 and x86_64, not older than about 2014 or a Raspberry Pi 4. |
| `ring` | 15 | 17 | Proven for years. Needs a C compiler to build, no library to run. |
| `aws-lc-rs` | 18 | 429 | Default of rustls. Needs a C compiler. |
| `rustls-rustcrypto` | not measured | | Closest to only safe Rust, but experimental: only alpha and pre-releases. |

Counts are for `rustls` 0.23.49 with `webpki-roots` on macOS, 2026-12-23, and include `libc`,
which yach has. Root certificates are part of the program, so a server with a private
certificate needs a field in the configuration, which is not there yet.

## 9. What was tried

On macOS 15, on 2026-12-22 and 23, by hand and once. These are not tests.

**`rustls` with `graviola`.** A program of 25 lines got answers over TLS 1.3 from four hosts,
three of them model APIs. It refused an expired, a wrong and a self-signed certificate.

**`curl` as a way to connect**, against a small server that sends an event every 0.3 s:

- With `-N -i --raw --http1.1` the headers and chunks came as they were sent, each in time.
- The key and a body of 5 MB went through stdin as a configuration (`-K -`). Neither was in
  the list of processes or in a file.
- An answer 404 came with its text. A refused connection gave code 7 and a message.
- Not tried: a hosted server, a slow connection, stopping in the middle.

**`sandbox-exec`** with a profile of one line, which allows everything but the network and
writing outside of the project and the temporary directories:

- Unit tests of yach were built and passed in it (118), without the network.
- Writing to the home directory and connecting to a server failed, as they should.
- With one more rule `git commit` could not write to `.git`.
- It adds about 10 ms to a command.
- Known limits: Apple calls the program deprecated, though codex builds on the same thing.
  A sandbox cannot start in another one, so programs that use one themselves fail.
  `cargo` has to write to `~/.cargo` to fetch crates, so a new dependency asks.
- Not tried: the tests that need tmux, and other languages.

**The local model (step 0).** omlx with Qwen4-35B-A3B, its four levels of thinking, with the
schemas of the four tools:

- Every call was valid JSON with the right names and types. No repair was needed. That says
  little about others: 4.3 stays.
- 63 of 66 small edits were right: other quotes, the same line twice, a rename. In the other 3,
  all with the most thinking, the model looked at the file in the shell first, which is no
  mistake. These tasks are easy, so this only shows that the format of `edit` is understood.
- **omlx sends a call when it is complete.** While the model writes a file nothing comes: 7 s for
  a poem of 40 lines, so minutes for a large file. A short limit for silence would end good
  answers. yach shows that it waits, and has no limit under 10 minutes by default.
- **A call that is cut off by `max_tokens` is missing** without a trace, only with
  `finish_reason: length`. The model has to be told, or the turn ends with nothing.
- The first event comes at once, before the prompt was read. It says nothing about progress.
- Thoughts are in `reasoning_content`, and are often only a line end: not worth showing.
- Usage comes in an event without `choices`, with the cached part of the prompt. The same start
  took 0.3 s in place of 1.5 s, so H11 pays off.
- A history with a call and no result was accepted. Others are said to refuse it: H2 stays.
- Errors have a status and `{"error": {"message": ...}}`.
- Instructions and four tools are about 600 tokens, H12 allows 1,500.

**The harness (step 1)**, with the same model at its lowest level of thinking:

- It answered a question about this repository, on events and on the time before a key counts as
  an answer. Files, names and values were right. `--print` refused its commands, and it went on
  with `read`.
- **Its line numbers were wrong by 2 to 8**, since `read` showed none and it counted by itself.
- In a terminal: a question with "allow once", `auto`, a prompt while it worked, a cancel (the
  process was gone), a server that is not there, and a window of 24 by 6.
- An `https` address worked with `rustls` and, built without `tls`, with `curl`: `example.com`
  answered that it does not take such requests. A hosted model was not tried, that needs a key.

**Numbers in `read` (step 2).** The same model named the lines of functions in four files, and
made five edits, once with each form:

| | without | with |
|---|---|---|
| Lines named right | 26 of 30 | 32 of 32 |
| Edits right | 5 of 5 | 5 of 5 |
| Tokens | 103,000 | 63,000 |
| Time | 203 s | 95 s |

Without numbers it counted in its thoughts, for up to a minute. One run each and a server that
may have done other work, so only the direction counts.

**A bug in a scratch copy of yach (step 2)**, in the date of the log. The same model had to find
it from a failing test, fix it and run the test. yach was killed with `kill -9` while it asked
about the first edit, and started again with `--resume`. The model looked whether that edit was
there, as it was told, and went on. It took two wrong ideas and one more resume, then the bug
was fixed, its other changes were undone, and the test passed.

**`auto` in the sandbox (step 3)**, on macOS with the same model at `low`, in a scratch copy of
yach. It ran `cargo test` without a question in 51 s and all tests passed. A command that wrote to
the home directory failed, the file was not there afterwards, and the model said why and did not
try to get around it. After `/sandbox offline` `curl` found no host. It read and changed a file in
a second repository after the answer for its directory and `/project add`.

**A context that is too small (step 4).** The same model at `low`, told that it has 30,000 tokens,
had to read all 18 files of the harness and write notes with the names of all public functions,
101 of them. A script compared them with the code.

| | First rule: clear all but the last ones | Now: only as many as needed |
|---|---|---|
| Results read, tokens | 208,000, stopped by hand while it checked its notes | 179,000, ended by itself after 13 min |
| Most in the context | 22,300 | 22,000 |
| Functions that are missing in the notes | 9, and the notes for `sandbox.rs` were made up | 4, all in the longest file |

It lost its list of files several times, tried names that do not exist, and listed them again. The
session was opened again with `--resume`. `/compact` brought it from 73% to 31% in 15 s, and after
that the model still knew the first line of the notes and most of the wrong names. One run each.

**Not tried:** other models and servers.

### Step 5, on 2026-12-23

With `Qwen4-35B-A3B-oQ4e-mtp:low` on a copy of this repository:

- "Where is the time limit for a question in the mode auto set, and which function waits for the
  answer? Then show me the last 3 commits." Right, with file and line, after 38 s. It used `grep`,
  `read` and a tool from the configuration (`git log`), and nothing had to be asked.
- Three parts of work with `/shell off` in `auto`: it read the skill about the change log before it
  wrote the entry and followed it, wrote a plan and closed it, and said which commands the user
  should run, since it could not. 37 s, 8 calls.
- All instructions and tools have about 1,110 tokens (bytes / 4), so the limit of H12 did not have
  to grow.

The programs for searching were compared in a test: with links, `.env`, names and patterns that
look like options, binary files and what `.gitignore` names, `rg`, `git` and `grep` give the same.
Without its filter, `git -c core.fsmonitor=false` or `-e`, that test fails.

Not tried: other models, a task that is so long that the reminders of 4.6 matter, and a system
whose `grep` is neither GNU nor BSD.

### Step 6, on 2026-12-23

With servers made with the official Python SDK, in the sandbox of macOS, and the same model at
`low`. The task was to read a note, save one, and read it back:

| SDK | Protocol | |
|---|---|---|
| 1.30.0 | 2025-11-25, found out | right |
| 2.4.1 | 2025-11-25, found out: it speaks both | right |
| 2.4.1 | 2026-07-28, from the configuration | right |

The bad ones are in `examples/mcp_server.rs`, which the tests use: dead or silent at the start, a
flood before and in a call, a line without an end, no answer, one that stops reading, an unknown
version, and one with a child that ignores `SIGTERM`.

Not tried: servers in other languages, those that `npx` or `uvx` download first, and one with many
tools.

### Step 7, on 2026-12-23

With the same model at `low`:

- **Images:** a picture, half red and half blue, was described right, so this model can see.
- **`agent`:** found the constants in a directory of three source files. The conversation got only
  the answer. Once the model read the main file again to be sure: a helper saves less than one
  hopes with a model that does not trust it.
- **`ask`:** with nobody there it took Markdown and said so. In the interface it repeated an answer
  in own words.
- **Background:** a small web server was started, asked with `curl`, its log read with `job`,
  and stopped, all in 10 s.

The instructions and all tools have nearly 1,500 tokens now, which is what H12 allows. The lines about
git made other lines shorter. **The next built-in tool
needs shorter texts elsewhere, or a decision about the limit.**

- **Helpers at the same time**: two in the background with different settings of this model,
  a command meanwhile, and one answer about all three, in 58 s. Not measured: how much faster it is
  with two servers, since there was only one.

- **Waiting for a helper**, on 2026-12-24, with a copy of the real session that went wrong, at 235,000 tokens: the
  model started one verifier in the background, called `job` with `wait` once, and sent nothing for the next 6.5
  minutes, until the test was ended. Another time it waited at the call, for 9 minutes. The verifier did not come to
  its end in either.
- **`hand_over`**: `:high` planned a small change, called the tool without a reminder, and `:low` built and tested it,
  in 69 s, with `handover: auto`.
- **The same task again, on request:** the second one was not recognized, it had half of the words. Since then the
  files count too. The next time it was refused, the model waited for the first one, and started the second after it.
- oMLX sends something every 10 s while it reads a request, which takes 9 minutes for 235,000 new tokens. So that
  is no silence. A server that sends nothing meanwhile would be asked again after 10 minutes.

- **Summaries of a large context**, from the log of oMLX on the same day: with a window of 262,144 each of the three
  took 6 to 9 minutes until its first word, because old results were left out at the start and nearly all was read
  again. Since then the end gets shorter. Tried with a window that is a little too small for a session of 21,787 tokens:
  20,480 came from the cache, first word after 2.8 s. At first the last steps were left out completely, and the model
  wrote that a file it had read was still to be read. Not tried again at 245,000 tokens.
- **Start of a helper:** 1,157 tokens and 2.7 s until its first call, in a project without `AGENTS.md`. A session that was opened
  again had 21,499 of 21,787 tokens in the cache.

Not tried: a server that refuses an image (only the one of the tests does), other models that see,
and a helper in a large project.

## 10. Sources

| Program | Commit | Read |
|---|---|---|
| [pi](https://github.com/earendil-works/pi) | 2411087 | tools, loop, prompt, MCP, code mode, safety, switches for servers |
| [opencode](https://github.com/anomalyco/opencode) | 176e95d3 | tools, repair, permissions, compaction |
| [goose](https://github.com/aaif-goose/goose) | 2c15ebd | `developer` tools, extensions, large results |
| [codex](https://github.com/openai/codex) | 254fb63 | tool trait, shell, patch format, sandbox, command rules |
| [crush](https://github.com/charmbracelet/crush) | 77c07a8 | tools, commands as tools, repair, loops, safe commands |
| [gemini-cli](https://github.com/google-gemini/gemini-cli) | 2c4e541 | list of tools, tools from commands |
| [mini-swe-agent](https://github.com/SWE-agent/mini-swe-agent) | eea7bc9 | all |

The larger ones were read in part: the tools and what is around them, not all of the code.
Aider was only looked at, it edits through text formats and has no tool calls of this kind.
Claude Code is not here, since its source is not public.

- MCP: [changes of 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/changelog),
  [stdio](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio),
  [tools](https://modelcontextprotocol.io/specification/2026-07-28/server/tools)
- Agent Skills: [format](https://agentskills.io/specification), and the guide for clients in
  [its repository](https://github.com/agentskills/agentskills)
- Edit formats: [Bölük](https://stencil.so/blog/the-harness-problem),
  [nwyin](https://dev.to/nwyin/hashline-vs-replace-does-the-edit-format-matter-15n2)
- Ports: [pi-rs](https://github.com/qhkm/pi-rs), [pirs](https://github.com/xmonader/pirs),
  [ri](https://github.com/nowa/ri),
  [pi_agent_rust](https://github.com/Dicklesworthstone/pi_agent_rust)
