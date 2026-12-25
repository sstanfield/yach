# The tools of yach's own agent

What the model can do when the agent is `yach`. Other agents, such as goose, bring their own tools,
and yach only shows them.

You do not call these yourself: you say what you want, and the model picks. Each call is a line in
the transcript. A click on it, or Ctrl-O and Enter, shows its arguments and its result.

| Tool | What it does | Needs a yes |
|---|---|---|
| [`read`](#read) | Shows a file, an image or the names in a directory | outside of the project |
| [`write`](#write) | Creates a file, or replaces all of it | yes |
| [`edit`](#edit) | Changes places in a file | yes |
| [`grep`](#grep) | Searches for text in files | outside of the project |
| [`find`](#find) | Finds files by name | outside of the project |
| [`plan`](#plan) | Writes down the steps of longer work | no |
| [`ask`](#ask) | Asks you something | no |
| [`agent`](#agent) | Gives a search to a helper | no |
| [`hand_over`](#hand_over) | Gives a finished plan to the model that builds it | always asks, unless the configuration says `handover: auto` |
| [`shell`](#shell) | Runs a command | yes |
| [`job`](#job) | Looks after a command in the background | no |

More of them come from [you or a project](#more-tools).

## When you are asked

The last column is about the mode `ask`, where a session starts. `/mode` changes it:

| | `plan` | `ask` | `edit` | `auto` |
|---|---|---|---|---|
| `read`, `grep`, `find` in the project | free | free | free | free |
| The same in other places | asks | asks | asks | asks |
| `write`, `edit` in the project | refused | asks | free | free |
| The same in other places | refused | asks | asks | asks |
| `shell`, your own tools, MCP | asks | asks | asks | free |

- A file such as `.env` always asks, also in the project, and `.agents` asks before a change. `.git`
  is never changed by `write` and `edit`. In `$TMPDIR` nothing else asks, also in `plan`.
- Some other places are free to read, such as the source of libraries. [SANDBOX.md](SANDBOX.md) has
  the exact rules.
- An answer can be for once, or for longer. The longer ones are for this session and end with yach.
- In `auto` a question waits for 10 minutes and counts as a no then. In the other modes it waits.
- **Commands run in a sandbox**, and yach checks the paths of the other tools itself.

## Files

`path` starts at the project, or is absolute. `$TMPDIR/name` is a file in the directory for temporary
files. `~` is not known.

### `read`

| Argument | |
|---|---|
| `path` | The file or directory |
| `offset` | The first line to read, from 1 |
| `limit` | How many lines |

- At most 2,000 lines or 50 KiB at once. The end says where to go on.
- Each line has its number and a tab in front. Other files than text give an error with their size.
- **Images** only for a model with `images: true` in the [configuration](CONFIG.md#a-model): PNG,
  JPEG, GIF and WebP up to 4 MiB.

### `write`

| Argument | |
|---|---|
| `path` | The file. Directories that are missing are made. |
| `content` | All of its text |

A file that is there is only replaced if the model has read it, and if it did not change since. So
it does not overwrite what you type in an editor at the same time.

### `edit`

| Argument | |
|---|---|
| `path` | The file |
| `edits` | A list of `old` and `new`: a text that is in the file, and what takes its place |

- Each `old` has to be there exactly once. If one does not fit, nothing is changed.
- Line ends stay as they are in the file.
- `edit` and `write` put a new file in place of the old one, so it is never half written. Mode and group stay, but
  not ACLs, extended attributes and hard links. A file that nobody may write (`chmod a-w`) is refused.
- It refuses a file that changed since the model read it, and one over 16 MiB.

### `grep`

| Argument | |
|---|---|
| `pattern` | A regular expression |
| `path` | A directory or a file, else the project |
| `glob` | Only files with such a name: `*.rs`, `src/**/*.{c,h}` |
| `ignore_case` | Capitals do not matter |
| `literal` | `pattern` is plain text |

- At most 200 lines, 400 bytes of each, and 60 seconds.
- `.git` and files such as `.env` are left out, and what `.gitignore` names. A `path` in an ignored
  directory searches there. Links are not followed.
- It runs `rg` if that is installed, else `git grep`, else `grep`. With `rg` it is faster and knows
  more expressions, such as `\d`.

### `find`

| Argument | |
|---|---|
| `pattern` | `*.rs`, or with a slash about the path: `src/**/test_*` |
| `path` | The directory, else the project |

At most 500 names of files, no directories. What is left out is as for `grep`, but names such as
`.env` are shown.

## Work

### `plan`

| Argument | |
|---|---|
| `steps` | A list of at most 50, each with `step` and `status`: `pending`, `in_progress` or `completed` |

It is in the transcript, and the status line counts the steps. In `auto` the model is reminded if it
stops while steps are open. This is not the mode `plan`.

### `ask`

| Argument | |
|---|---|
| `question` | What it wants to know |
| `choices` | Up to 6 answers |

You choose one or write your own. It allows nothing: a permission is always asked by yach. If nobody
answers in `auto`, and with `--print`, the model decides and says what it assumed.

### `hand_over`

| Argument | |
|---|---|
| `plan` | All of the plan, as Markdown |

Only there if the configuration has a mode that builds plans ([CONFIG.md](CONFIG.md#models-for-modes)), and it works
only in the mode `plan`. You see the plan and say whether it is built. Then the mode and the model change.

### `agent`

| Argument | |
|---|---|
| `task` | What to find out or to do. The helper knows nothing else. |
| `background` | The model goes on meanwhile |
| `helper` | Which one, only there if the configuration has some. Without it the one of `helper` in the configuration, else one with the model of the session |

- A helper has a context of its own, and only its answer comes back. It has `read`, `grep` and `find`,
  and `write` and `edit` only for files in `$TMPDIR`: a long report goes there, and the main model reads it. It
  asks nothing: what would need a yes is refused.
- One with [`write: true`](CONFIG.md#helpers-that-write) has also `shell`, `job` and your own tools, and changes files in a
  copy of the project. What it wants to run asks as usual, with its name. Its changes come into the project
  when it is done: in `ask` there is one question with all of them, in `edit` and `auto` none, and in
  `plan` it does not start.
- Several work at the same time. How many, and with which models, is in
  [CONFIG.md](CONFIG.md#helpers).
- With `background` it gets a number, and [`job`](#job) waits for it, says what it does, or stops it. The answer
  comes by itself in any case, as soon as it is there.
- One task does not start twice. The same one is refused while the first works. One that only looks the same
  is refused once, and starts if the model calls it again.
- It has no limit of time of its own. It ends after `helper_steps` requests, 200 without it, or when it repeats itself.
- `/agents` lists them, to watch one. `/stop` ends the one that you watch, or lets you choose.

## Commands

### `shell`

| Argument | |
|---|---|
| `command` | What `sh -c` runs, in the directory of the session |
| `timeout` | Seconds until it is stopped, 120 without it, at most 3600. It does not count in the background. |
| `background` | It goes on, and `job` looks after it |

- Each call is a new shell: `cd` and variables are gone after it. There is no input and no terminal,
  so a program that asks for something fails or ends.
- The model gets the last 2,000 lines or 50 KiB, and the exit code. All of a long output is in a file
  in `~/.local/state/yach/outputs`, for 7 days.
- What a command leaves running is stopped when it ends, except in the background.
- It does not see the variables with the keys of your models (`key_env`). `YACH_MODEL` has the id of
  the model, for commit messages that name it.
- **`/shell off`** takes `shell` away for a session, `shell: off` in the configuration for
  all of them.

### `job`

| Argument | |
|---|---|
| `id` | The number from `shell` or `agent` |
| `action` | `read`: what is new, or what a helper does. `wait`: the same when it ends. `stop`: end it. |
| `timeout` | Seconds for `wait`, 60 without it, at most 3600 |

**Commands:** at most 8 run at once. They belong to the session and end with it. The model is told when one ends,
with its next request. You see them with `/jobs`, and `/jobs stop NUMBER` stops one.

**Helpers:** they belong to the turn. `read` says at which step one is and what it did last. `wait` does not end
because the time is over, as long as something comes from the helper: it takes as long as it needs. The
answer comes right after the result of `wait`. You see them with `/agents`, and `/stop` stops one.

`wait` also ends when another helper has its answer, or when you write something.

## More tools

| | What to do | Where it is described |
|---|---|---|
| A command as a tool | `tools` in the configuration | [CONFIG.md](CONFIG.md#tools-of-your-own) |
| MCP servers | `mcpServers`. Their tools are `mcp__SERVER__TOOL`, and `/mcp` lists them. | [CONFIG.md](CONFIG.md#mcp-servers) |
| A project with its own | `.agents/yach.yaml`, only if you trust it | [CONFIG.md](CONFIG.md#what-a-project-brings) |
| Knowledge, not a tool | A skill. `/skills` lists them, `/skill NAME` uses one. | [CONFIG.md](CONFIG.md#skills) |

**You can run commands too.** `!git status` as a prompt runs it with `sh` in the directory of the
session. Nothing asks and **there is no sandbox**, as in any other terminal, but it has no input. It
ends after an hour, or with Esc twice. The model does not answer. It reads the command and its output
with your next prompt. While the agent works it waits for the end of the turn. This also works with
`/shell off` and in `plan`. With a space in front it is a prompt like others, and so it is in
`yach --print`.

There is no tool for the web: the model can use `curl` in the shell, and an MCP server can search.

In a question on the side (`/btw`) only `read`, `grep` and `find` work, and nothing asks.

Small models get calls wrong. yach repairs the form where only one meaning is left, such as `"20"`
for a number, `bash` for `shell` or `new_text` for `new`, before you are asked. It never changes the
text of a command or a path.
[HARNESS.md](HARNESS.md) says why the tools are as they are.
