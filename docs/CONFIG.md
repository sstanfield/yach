# The configuration file

yach reads one file when it starts:

- `~/.config/yach/config.yaml`, or `config.yml` or `config.json` in the same directory;
- in `$XDG_CONFIG_HOME/yach` if that variable is set.

There can be only one of them. No file is fine too: then yach
looks for a model server on this machine, see below. Every key can be
left out. A change is used at the next start, and `/restart` does not read the file again.

[config.yaml](config.yaml) is an example with every key.

## Quick start

A server on this machine. yach asks the server which models it has:

```yaml
models:
  local:
    url: http://127.0.0.1:8000/v1
    key: "1234"
```

**Without `models`** yach asks at 127.0.0.1 on the ports 8000 (oMLX, vLLM), 8080 and 9931 (llama.cpp),
1234 (LM Studio) and 11434 (Ollama), and says at the start what it uses. Each server becomes an entry
`local-PORT`, the first of them in this order is used. One that wants a key has to be in the file. As
soon as there is anything in `models`, yach does not look.

If the server has one model, that is used. If it has several, take one with `/model`. To start
with it the next time:

```yaml
model: local/NAME-OF-THE-MODEL
```

The [README](../README.md#connect-a-model) has the addresses of common servers and providers.

Another agent, as `yach`, or as `yach --agent opencode` when `agent` names another one:

```yaml
agent: opencode
agents:
  opencode: [opencode, acp]
```

## All keys

| Key | Value | Without it |
|---|---|---|
| `agent` | The agent to start: `yach`, or a name in `agents` | `yach` |
| `agents` | Names, each with a list: a program and its arguments | `goose: [goose, acp]`, which is always there |
| `editor` | `emacs` or `vi`, the keys for writing prompts | `emacs` |
| `thinking` | `true` or `false`, whether thoughts are shown. `/thinking` changes it. | `true` |

`yach --agent NAME` starts another agent, `yach -- PROGRAM ARGUMENTS` one that is not in the file.

The rest is only for the agent `yach`. Other agents have their own configuration for these things,
and yach does not change it.

| Key | Value | Without it |
|---|---|---|
| `models` | Names, each with a model or a server, see below | yach looks for servers on this machine |
| `model` | The one to start with: a name in `models`, or `NAME/MODEL` for any model of that server | The first name in the alphabet |
| `mode` | `plan`, `ask`, `edit` or `auto`, what may happen without a question | `ask` |
| `effort` | How much the model thinks, one of its `efforts` | `default` |
| `sandbox` | `on`, `offline` (no network), `off`, a name in `sandboxes`, or a program of your own as a list, see below | `on` if the system has one, else `off` with a warning |
| `sandboxes` | Names, each with a program of your own that is put in front of commands, see below | None |
| `shell` | `on` or `off`, whether the model can run any command. `/shell` changes it for a session. | `on` |
| `read` | A list of directories that may be read without a question | Only what [SANDBOX.md](SANDBOX.md) lists |
| `write` | A list of directories that may be changed as the project, besides the one yach starts in. The model gets their `AGENTS.md` and skills too. | None |
| `tools` | Names, each with a command that the model can use as a tool, see below | None |
| `helpers` | Names, each with what the main model can give tasks to, see below | One with the model of the session |
| `helper` | The name in `helpers` that gets the tasks for which the model names none | The model of the session does them |
| `helper_steps` | The most requests of a helper for one task. It is only for one that never ends: one that repeats itself is stopped much earlier. | `200` |
| `keep_sessions` | A number of days. A session that has not changed for so long is deleted, when yach has opened another one. One that is open somewhere stays. | Sessions stay until you delete them |
| `handover` | `ask` or `auto`, whether you are asked before a plan is built. Only with `then` in `modes`, see there. | `ask` |
| `modes` | Modes with a model or an effort of their own, see below | All work with `model` and `effort` |
| `mcpServers` | Names, each with a program that brings tools over MCP, see below | None |
| `trusted` | A list of directories. Projects in them may bring tools and MCP servers of their own. | None |
| `auto` | `steps` and `minutes`, limits of a turn in the mode `auto`. In the other modes a turn ends after 100 steps, and you can say to go on. | No limits |

What a session starts with can be changed in it: `/model`, `/mode`, `/effort`, `/sandbox`, `/shell`
and `/project add DIR`. `/skills` and `/mcp` show what the model has, `/jobs` the commands that run
in the background, and `/jobs stop NUMBER` stops one. `/help` lists all commands. A session that goes on with
`--resume` keeps the model of its last answer (unless that is one of `modes`) and added projects, and a shell that was turned off stays off. The rest is
as in the file.

With `mode: auto`, `yach --print` runs commands without a question too.

Directories start with `/` or `~/`.

[TOOLS.md](TOOLS.md) has the tools of the model, and what needs a yes in which mode.

### Instructions for the model

They need no configuration. The model gets these files, at most 64 KiB of each:

| File | When |
|---|---|
| `~/.agents/AGENTS.md`: yours, for all projects | At the start of a session, before those of the project |
| `AGENTS.md`, or `CLAUDE.md` if that is not there, of the project and of each directory above it in the same repository | At the start of a session |
| The same of a directory below the project | When the model reads or changes a file in there with `read`, `write` or `edit`, together with those of the directories between them |

- Each one comes once. When yach makes room in a long conversation, those from below the project are
  forgotten, and come again with the next file from there.
- `grep`, `find` and commands do not bring them. If the first thing in a directory is a new file, the
  model gets them right after that, and is told to change what does not fit.
- One in a subdirectory that git ignores does not count, such as those in `node_modules`: they are about work on that
  package.
- One of a project that is a link has to lead to a file that is free to read, see
  [SANDBOX.md](SANDBOX.md#links).

The model also knows the day. To name yach and the model in a commit message, have a line about it in
one of these files: commands have the id of the model in `$YACH_MODEL`.

### The sandbox

**By default the commands of the model run in a sandbox**, in every mode, without anything in the
configuration. yach puts a program of the system in front of each command: `sandbox-exec` on macOS,
which is always there, and `bwrap` on Linux, from the package `bubblewrap`. If there is none, or the
system does not allow it, yach warns at the start and commands run without one.

| | `on` | `offline` | `off` |
|---|---|---|---|
| Change files in the project, `$TMPDIR`, and caches such as `~/.cache` and `~/.cargo/registry` | yes | yes | yes |
| Change `.git/hooks` and `.git/config` of the project, except by a trick | no | no | yes |
| Change `.agents` of the project | no | no | yes |
| Change all other files, also `/tmp` | no | no | yes |
| Use the network | yes | no | yes |
| **Read all of your files, keys and passwords too** | yes | yes | yes |

- `/sandbox` shows and changes it for a session, from the next command on. The status line shows it.
- `sandbox: offline` in the configuration is what every session starts with.
- With `on`, `offline` or a name here, no command runs if the sandbox does not work. Without the key
  they run, with the warning. `off` says that this is fine, for example in a container.
- More directories to change: `write` in the configuration, or `/project add DIR`.
- It is for accidents, and does not hold a program that wants to get out. For that use a virtual
  machine or a container for all of yach.
- `read`, `write` and `edit` do not run in it. yach checks their paths itself, and asks.

**Your own.** Any program that runs the command after it can be a sandbox. Each has a name, for
`sandbox` and for `/sandbox NAME`:

```yaml
sandbox: tight
sandboxes:
  tight: [bwrap, --ro-bind, /, /, --dev, /dev, --proc, /proc, --unshare-net,
          --bind, "{tmp}", "{tmp}", [--bind, "{project}", "{project}"], --]
  script: [~/bin/my-sandbox, "{cwd}"]
```

`{project}`, `{cache}` and `{protected}` go into a list inside of the list, which is there once for
each directory. `{cwd}`, `{tmp}` and `{home}` can be anywhere. [SANDBOX.md](SANDBOX.md), section 5,
has all rules, and examples for Linux and macOS that hide `~/.ssh`.

A program is in `PATH`, or a path from `/` or `~/`. If it is not there, no command runs.
Only your own file can have sandboxes, a project cannot bring one.

### Skills

A [skill](https://agentskills.io/specification) is a directory with a file `SKILL.md`: instructions
for a kind of work. The model gets a list of the names and descriptions, and reads the file when
the work fits. There is nothing to configure. yach looks in:

1. `.agents/skills` of the project, and of the directories above it in the same repository;
2. `~/.agents/skills` and `~/.claude/skills`, for all projects.

```
---
name: release
description: How to make a release of this project. Use it for a new version.
---
1. Run the tests ...
```

- **`/skills` lists them**, with the place of each one, and says which of them the model does not
  have and why.
- **`/skill NAME`, and after that what to do**, makes the model work as this skill says. It is for any
  skill that is not broken, also for one that is not in the list. If a project and you have one of
  the same name, it is that of the project. This is also the way to keep a prompt that you need often.
- A new or changed one counts from the next session on (`/new`), since the list is at the start of
  each request. Those of a project come with `/project add DIR` at once.
- With `disable-model-invocation: true` it is not in the list of the model. `/skill` uses it.
- Only directories right in these places count, not deeper ones. A link to a skill somewhere else
  works. For one of a project that leads outside, reading it asks.
- All of the user's together have at most 16 KiB of names and descriptions, and so do those of a
  project. What is too much is left out, with a warning.
- Other agents, such as goose, have their own rules for skills. `/skills` and
  `/skill` are only for `yach`.

### A model

| Key | Value | Without it |
|---|---|---|
| `url` | The address of an OpenAI chat API, the part before `/chat/completions` or `/responses` | It has to be there |
| `api` | `chat` for OpenAI chat completions, or `responses` for the Responses API of OpenAI, see below | `chat` |
| `model` | The server's name for the model | You choose from the list of the server |
| `key` | The key for the server, if it needs one | None is sent |
| `key_env` | The environment variable with the key. Only one of `key` and `key_env` can be there. | |
| `context` | How many tokens fit | What the server's list says, else yach makes room only when the server says that a request is too long |
| `efforts` | What `/effort` offers, see below | `[none, low, medium, high, xhigh]` |
| `images` | `true` if the model can see images. Then `read` shows it PNG, JPEG, GIF and WebP files up to 4 MiB, and images from MCP servers. | `false` |
| `parallel` | How many helpers may work with this model at the same time, 1 to 16. All of the session that use the same server count. `off` is 1: for a server that does one thing at a time. | `4` |
| `thoughts` | `true` or `false`, whether the model gets its own thoughts back | `true` |
| `request` | Fields that are added to every request. `null` removes one that yach sends. | Nothing |

**Other models of the same server.** `/model` lists the names in `models`, and everything else
that their servers have. Another model of a server gets everything
else from the entry, such as `key`, `efforts`, `images` and `parallel`. It does not get `context`, if
the entry names a `model`.

**`context` matters.** yach makes room before it is full. Many servers say how much fits, in
`max_model_len` or `context_length` of their list, and then you do not need it. If yours does not,
write it down. Ollama cuts off the start of a conversation without an error. You can also write down less
than there is: then room is made earlier. A local server reads each new conversation once more after that,
at most some hundred tokens in a second. [CONTEXT.md](CONTEXT.md) says how you keep a conversation small yourself.

**The key in the file** is fine for a server on your own machine. Otherwise use `key_env`: yach
hides that variable from the commands of the agent. If it is not set, yach does not start with a model or a
helper that needs it, and leaves others with it out of `/model`. It cannot hide the file from them, they may
read what you may read. If the file has a key: `chmod 600 ~/.config/yach/config.yaml`.

**`api: responses`** is for OpenAI itself: its newest models call tools only there. yach keeps the
conversation and has nothing stored at OpenAI. The thoughts of the model go back to it encrypted, unless
`thoughts` is `false` or the model has none that are encrypted. To see a summary of them, add `request: {reasoning: {summary: auto}}`; OpenAI may
want your organization to be verified for that.

**Google Gemini** works with `chat`. Its signatures for calls go back with them. If you change to a
Gemini model while another one is in the middle of its work, Google can refuse the next request, since
the calls of the other one have none. Send a prompt again then.

Both are made from the documentation. Nobody has tried them with the real servers yet; the Responses
API was tried with that of oMLX.

### Helpers

The model can give a search to a helper, with the tool `agent`. A helper has a context of its own,
can read and search, and asks nothing. It can write a file only in `$TMPDIR`, for example a long report. Several work at the same time, and the model can go on
meanwhile. Without `helpers` there is one with the model of the session. More of them can spread the work over
other machines, or a mix of local and hosted models:

```yaml
models:
  desk: {url: "http://127.0.0.1:8000/v1", model: some-model, parallel: off}
  rack: {url: "http://192.168.1.5:8080/v1", model: other-model, parallel: 2}
  cloud: {url: "https://api.example.com/v1", model: big-model, key_env: EXAMPLE_KEY}
helpers:
  quick: {model: rack, description: Find names and files}
  deep: {model: cloud, description: Questions about how the code works}
```

| Key | Value | Without it |
|---|---|---|
| `description` | When to use it. The main model reads this to choose. | It has to be there |
| `model` | A name of `models`, or `NAME/MODEL` for another one of its server. Or a list of them: each task gets one. | The model of the session |
| `pick` | Which one of a list, see below | `free` |
| `write` | `true`: it changes files and runs commands, in a copy of the project, see below | `false` |
| `effort` | How much it thinks, one of the `efforts` of its model. In a list it counts for those that have it. | The default of the server, or that of the session if there is no `model` |

**A list of models** spreads the tasks, for example over several machines:

| `pick` | Each task goes to |
|---|---|
| `free` | the one with the least to do for its `parallel`. If that is the same for some, they take turns. |
| `turns` | the next one of the list, strictly in turn, also if it has to wait there |
| `order` | the first one with a free place. The others get what is too much for it, so put a paid one last. |

If a server has no answer the next model goes on with the same task, and has all that was read so
far. For a minute new tasks go to the others first. The screen shows who works: `Helper scout (rack): ...`.

- **`parallel` belongs to the model**, since the server is what gets busy. It counts the helpers and
  not the main model. More of them wait for their turn.
- With `parallel: off` the main model waits for a helper on its own server. One on another server
  still works at the same time.
- A helper reads your files, and what it reads goes to its server. Think about that before you make
  one with a hosted model.

### Helpers that write

```yaml
models:
  desk: {url: "http://127.0.0.1:8000/v1", model: some-model}
  rack: {url: "http://192.168.1.5:8080/v1", model: other-model}
helpers:
  builder:
    model: [desk, rack]
    write: true
    description: Implements one step that is described well
```

The main model splits the work and gives the parts to `builder`. Several can work at once.

- **Each one has a copy of the project**, in `~/.local/state/yach/copies`. With git that is a worktree. It has all your
  files as they are now, also what is not committed, but not what git ignores: no `node_modules`, no `.env`, no
  build results. So the first build in it takes long. git keeps the contents of files that were not committed in its store until it
  tidies up, usually for two weeks. Without git, or if git ignores the directory, all files are copied, up to
  500 MB.
- **When it is done its changes come into your project**, and nothing is committed. If you or another helper have
  changed other lines meanwhile, both changes stay. If it was the same place the helper gets both versions
  and brings them together, once. If that does not work nothing of it comes in. New files that git ignores
  do not come in either; the answer says where they are.
- **It has the rights of the session, not more.** In `plan` it does not start. In `ask` its commands ask, with its name, and
  at the end there is one question with all its changes. In `edit` and `auto` the changes come in without one.
- With the sandbox its commands can change only its copy, and git is only to look. MCP servers are not there for it, since
  they work in the project itself.
- `.agents`, `.env`, links and repositories in the project are not brought in. The answer says so.
- **The copy goes away** when the helper ends, however it ends. What did not come into the project is
  kept for 30 days in `~/.local/state/yach/outputs/unmerged-...`, and the answer says where. After a crash the next start
  of yach does the same and tells you.
- It gets the `AGENTS.md` of the project and yours, unlike one that only reads.

Changes that fit line by line can still be wrong together. The main model is told to build and test after
that. Look at the result with `git diff` before you commit it.

### Models for modes

```yaml
model: local
models:
  local: {url: "http://127.0.0.1:8000/v1"}
  opus: {url: "https://api.anthropic.com/v1", key_env: ANTHROPIC_API_KEY, model: claude-opus-5-6}
modes:
  plan: {model: opus}
  auto: {effort: high}
```

| Key | Value | Without it |
|---|---|---|
| `model` | The model in this mode, as `model` of the file | It stays |
| `effort` | The effort in this mode | It stays |
| `then` | Only in `plan`: `ask`, `edit` or `auto`, the mode that builds the plan, see below | You change the mode yourself |

`/mode plan` takes Opus, and `/mode edit` goes back to the model and the effort from before. The conversation
stays. `/model` works in every mode; what you take in a mode that is listed here is only until you leave it, or until you come back with `--resume`
if the last answer is from it.

**One model plans, another one builds**, without a `/mode` in between:

```yaml
model: local
models:
  local: {url: "http://127.0.0.1:8000/v1"}
  opus: {url: "https://api.anthropic.com/v1", key_env: ANTHROPIC_API_KEY, model: claude-opus-5-6}
modes:
  plan: {model: opus, then: edit}
handover: ask
```

Start with `/mode plan`. When Opus has a complete plan yach shows it and asks "Build this with local, in the mode
edit?":

- **Yes**: the local model goes on in the same conversation.
- **Yes, with only the plan and my prompts**: it starts with an empty context, which is faster and cheaper, but it
  does not see what was read and said on the way. If the conversation does not fit into the model, this is the
  only yes.
- **No**, or write what should be different: Opus goes on with the plan.

With `handover: auto` yach does not ask. It gives all of the conversation if it fits, else only the plan. Use it
with `then: auto` for work that goes on without you, also with `yach --print` and `mode: plan`. After the work the
session stays in the mode that builds. `/mode plan` starts the next round.

### Several models at work

There is always one main model. It changes files and runs commands. Helpers read, search and answer, and those with
`write: true` change files too.

| You want | Write |
|---|---|
| One model for design, another one to build | `modes: {plan: {model: opus, then: edit}}`, see above |
| All helpers on another model | `helper: NAME`, and that one in `helpers` |
| Helpers spread over several servers | A list as `model` of a helper |
| A paid model only when the local one is busy or gone | The same with `pick: order` |
| A strong model that leads, and local ones that write | The strong one as `model`, and a [helper that writes](#helpers-that-write) |
| A strong model that the main one can ask | A helper with a `description` that says when |
| Another main model for now | `/model` |
| Searches with less thinking, on the same server | A helper with only an `effort` |

This file has most of it:

```yaml
model: desk
models:
  desk: {url: "http://127.0.0.1:8000/v1", model: qwen4, context: 65536, parallel: off}
  rack: {url: "http://192.168.1.5:8080/v1", model: qwen4, context: 65536, parallel: 2}
  opus:
    url: https://api.anthropic.com/v1
    key_env: ANTHROPIC_API_KEY
    model: claude-opus-5-6
    context: 1000000
    efforts: []
modes:
  plan: {model: opus, then: edit}
helper: scout
helpers:
  scout:
    model: [rack, desk]
    description: Broad searches for names, files and uses
  architect:
    model: opus
    description: Design questions, and a review of a plan before the work starts
```

`/mode plan`, and talk with Opus about the design until the plan is right. Say yes, and the local model builds it.
You can also change with `/mode edit` at any time. Then a conversation that does not fit is made shorter first, and
details can get lost.

**When to ask a helper** is the choice of the main model, by the `description`. To be more certain, say it in the
`AGENTS.md` of the project, or in `~/.agents/AGENTS.md` for all projects. A model can still forget it:

```
Before you change more than one file, give your plan to the helper "architect" and ask what is
wrong with it. Write all it has to know into the task, it does not see our conversation.
```

Good to know:

- A helper gets its task and where the project is, but not the conversation. Only one that writes gets `AGENTS.md`.
- `/agents` shows what each one does, and `/stop` ends one of them. The others and the main model go on.
- No helper ends because it takes long. If nothing comes from it for a minute the screen says so.
- With several servers each has its own `parallel`. Two entries with the same server share it.
- Several writers on one local server are not faster than one. They pay with several servers, or in the cloud.

### Efforts

A list has names that the server knows. yach sends `reasoning_effort: NAME`, as OpenAI does:

```yaml
efforts: [low, high]
```

Some servers want something else, such as a switch for the template of the model. Then each name
has the fields that are added to the request:

```yaml
efforts:
  off: {chat_template_kwargs: {enable_thinking: false}}
  deep: {chat_template_kwargs: {enable_thinking: true, thinking_budget: 8000}}
```

`default` is always there and sends nothing. `efforts: []` hides `/effort`.

With some models, such as Qwen4, the server has to read the whole conversation again after `/effort`. When it is long
and the server is slow, use `/compact` before.

If a model thinks as much as before, whatever you choose, the server decides. oMLX for example
can force a setting of a model (`forced_ct_kwargs` in its model settings), and then ignores what a
client sends.

### Tools of your own

A command that the model often needs can be a tool. It gets arguments that are checked, and you
decide whether it needs a yes each time:

```yaml
tools:
  issue:
    description: Show an issue of this project by its number
    command: [gh, issue, view, "{number}"]
    input:
      properties:
        number: {type: integer}
      required: [number]
    kind: fetch
    ask: false
  test:
    description: Run the tests, all of them or those with a name
    command: [cargo, test, "{name}"]
    input: {properties: {name: {type: string}}}
    ask: false
```

| Key | Value | Without it |
|---|---|---|
| `description` | What it does and when to use it, for the model | It has to be there |
| `command` | A program and its arguments. `"{name}"` stands for an argument, in quotes. | It has to be there |
| `input` | The arguments, as JSON Schema of an object | No arguments |
| `kind` | `read`, `search`, `edit`, `delete`, `move`, `execute`, `fetch` or `other`: how it is shown, and see `paths` | `execute` |
| `ask` | `false`: runs without a question, in every mode, also in `plan` | `true`: asks as `shell` does |
| `sandbox` | `false`: runs outside of the sandbox | `true` |
| `timeout` | Seconds, at most 3600 | `120` |
| `paths` | Names of arguments that are paths. yach checks them, and refuses what is outside of the project. | None are checked |

- There is no shell, so a value is always one word, whatever is in it. For pipes use a script.
- A word is left out if it has an argument that the model did not give: `"--limit={limit}"`.
- A value that starts with `-` could be an option of the program. It is refused, unless `--` is
  before it in the command, or the word starts with something else.
- All arguments are also on the standard input, as JSON.
- yach checks `type`, `enum`, `properties`, `required` and `items` of the schema. What else is in
  it is only for the model to know.
- With `paths` the command gets the whole path, without links. For the kinds `read` and `search`
  it can be where the tool `read` may read without a question, else it has to be in a project or in
  `$TMPDIR`. `.env` files are refused, and for the
  other kinds `.git` and `.agents` too. A path without `paths` is only a text.
- A name has up to 64 letters, digits, `_` and `-`, and is none of the built-in tools. For an MCP
  server it is up to 32.
- The tools stay when the shell is off, with `/shell off`. Think about what they run: a test runs
  code that the model has written.

### MCP servers

A server is a program that brings tools. The form is the one of other clients, so an entry can be
copied, also as JSON:

```yaml
mcpServers:
  tickets:
    command: tickets-mcp
    args: [--project, yach]
    env: {TICKETS_TOKEN: "..."}
    allow: [search, show]
```

| Key | Value | Without it |
|---|---|---|
| `command` | The program, a single word | It has to be there |
| `args` | A list of its arguments | None |
| `env` | More environment variables. Those of a server that a project brings are set only inside of the sandbox, and can be seen with `ps`. | It has yours, without the keys of models |
| `tools` | A list of its tools to use. Each one is in every request, so with many it is good to choose. | All |
| `allow` | A list of its tools that need no question, in every mode | All ask, as `shell` does |
| `sandbox` | `false`: it runs outside of the sandbox | `true` |
| `timeout` | Seconds for one call, at most 3600 | `120` |
| `protocol` | `2026-07-28` for a server that speaks only this version, and says nothing to an older client. `2025-11-25` changes nothing. | yach finds out |
| `type` | Only `stdio`. Servers with a `url` cannot be used yet. | `stdio` |

- `/mcp` shows the servers and their tools. The model sees them as `mcp__SERVER__TOOL`.
  If two tools get the same name that way, the second one is not used, and yach says so.
- A server starts with the session, in the directory of the project. The first prompt waits for
  it: up to a minute for its first answer, and 30 seconds for the list of its tools. One that does not work gives a warning, and the rest goes on without it.
- yach checks no paths in the arguments, since it cannot know what they mean. What limits a server
  is the sandbox: it can change files only in the project, `$TMPDIR` and caches. One that keeps
  its data elsewhere needs that directory in `write`, or `sandbox: false`.
- It starts again at the next call if it has ended, and if you change the sandbox or the projects
  of the session. What it has remembered is gone then.
- New tools of a server count from the next session on: the list is at the start of each request.
- It is not stopped by `/shell off`.

### What a project brings

**Tools of a project** are in its `.agents/yach.yaml` (or `.yml`, `.json`), or in
that of a directory above it in the same repository, in the same form under
`tools:` and `mcpServers:`. yach uses them only if the directory, or one above it, is in `trusted`. Without that it
says that there are some. There `ask` and `sandbox` cannot be `false`, since the model could change this
file for the next session. With one of them nothing in the file is used, and yach says so. For the same reason a server cannot have `allow` there, and runs
only in a sandbox, never without one. If a name is in both files, yours counts. Tools of a project that
came with `/project add` are not used.

## The format

The file is YAML, but only the part that such files need. JSON is YAML too, so `config.json` is
read in the same way, and may even have comments.

- `key: value`, one in each line. What belongs to a key is further right, with spaces, not tabs.
- Lists: `[a, b]`, or a line with `- ` for each. `{a: 1, b: 2}` for keys in one line.
- `# comments`, at the start of a line or after a space.
- A text needs quotes, `"…"` or `'…'`, only if it has `: ` or ` #` in it, starts with a character
  such as `*`, `&`, `!`, `@`, `%`, `{` or `[`, or is `true`, `null`, `~` or a number (`12`, `.5`, `0x1f`) and meant as a text. In
  brackets also if it has a comma or a bracket.
- `true` and `false` can also be `on` and `off`, but not inside of `request`, `efforts` and `input`:
  what is there goes on as it is, and `on` can be a text for the server.

Not supported: texts over several lines (`|`, `>`), anchors (`&`, `*`), tags (`!`) and more than
one document. They are errors, and never read as something else.

A key that yach does not know, one that is there twice, or a wrong value is an error with the file
and the line (for an address or a key with the name of the model), and yach does not start.
