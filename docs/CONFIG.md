# The configuration file

yach reads one file when it starts:

- `~/.config/yach/config.yaml`, or `config.yml` or `config.json` in the same directory;
- in `$XDG_CONFIG_HOME/yach` if that variable is set.

There can be only one of them. No file is fine too: then yach runs `goose acp`. Every key can be
left out. A change is used at the next start, and `/restart` does not read the file again.

[config.yaml](config.yaml) is an example with every key.

## Quick start

Another agent, as `yach`, or as `yach --agent opencode` when it is not the first:

```yaml
agent: opencode
agents:
  opencode: [opencode, acp]
```

yach's own agent, with a server on this machine. It asks the server which models it has:

```yaml
agent: yach
models:
  local:
    url: http://127.0.0.1:8000/v1
    key: "1234"
```

If the server has one model, that is used. If it has several, take one with `/model`. To start
with it the next time:

```yaml
model: local/NAME-OF-THE-MODEL
```

## All keys

| Key | Value | Without it |
|---|---|---|
| `agent` | The agent to start: `yach`, or a name in `agents` | `goose` |
| `agents` | Names, each with a list: a program and its arguments | `goose: [goose, acp]`, which is always there |
| `editor` | `emacs` or `vi`, the keys for writing prompts | `emacs` |
| `thinking` | `true` or `false`, whether thoughts are shown. `/thinking` changes it. | `true` |

`yach --agent NAME` starts another agent, `yach -- PROGRAM ARGUMENTS` one that is not in the file.

The rest is only for the agent `yach`. Other agents have their own configuration for these things,
and yach does not change it.

| Key | Value | Without it |
|---|---|---|
| `models` | Names, each with a model or a server, see below | The agent `yach` cannot start |
| `model` | The one to start with: a name in `models`, or `NAME/MODEL` for any model of that server | The first name in the alphabet |
| `mode` | `plan`, `ask`, `edit` or `auto`, what may happen without a question | `ask` |
| `effort` | How much the model thinks, one of its `efforts` | `default` |
| `sandbox` | `on`, `offline` (no network), `off`, or a list with a program | `on` if the system has one, else `off` with a warning |
| `shell` | `on` or `off`, whether the model can run any command. `/shell` changes it for a session. | `on` |
| `read` | A list of directories that may be read without a question | Only what [SANDBOX.md](SANDBOX.md) lists |
| `write` | A list of directories that count as projects, besides the one yach starts in | None |
| `auto` | `steps` and `minutes`, limits of a turn in the mode `auto` | No limits |

What a session starts with can be changed in it: `/model`, `/mode`, `/effort`, `/sandbox` and
`/project add DIR`. A session that goes on with `--resume` keeps its model, the rest is as in
the file.

With `mode: auto`, `yach --print` runs commands without a question too.

Directories start with `/` or `~/`. `sandbox` with a program of your own is in
[SANDBOX.md](SANDBOX.md).

### A model

| Key | Value | Without it |
|---|---|---|
| `url` | The address of an OpenAI chat API, the part before `/chat/completions` | It has to be there |
| `model` | The server's name for the model | You choose from the list of the server |
| `key` | The key for the server, if it needs one | None is sent |
| `key_env` | The environment variable with the key. Only one of `key` and `key_env` can be there. | |
| `context` | How many tokens fit | What the server's list says |
| `efforts` | What `/effort` offers, see below | `[none, low, medium, high, xhigh]` |
| `thoughts` | `true` or `false`, whether the model gets its own thoughts back | `true` |
| `request` | Fields that are added to every request. `null` removes one that yach sends. | Nothing |

**Other models of the same server.** `/model` lists the names in `models`, and everything else
that their servers have. Another model of a server gets the same `key`, `efforts`, `thoughts` and
`request`. It does not get `context`, if the entry names a `model`.

**`context` matters.** yach makes room before it is full. Many servers say how much fits, in
`max_model_len` or `context_length` of their list, and then you do not need it. If yours does not,
write it down. Ollama cuts off the start of a conversation without an error.

**The key in the file** is fine for a server on your own machine. Otherwise use `key_env`: yach
hides that variable from the commands of the agent. It cannot hide the file from them, they may
read what you may read. If the file has a key: `chmod 600 ~/.config/yach/config.yaml`.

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

If a model thinks as much as before, whatever you choose, the server decides. oMLX for example
can force a setting of a model (`forced_ct_kwargs` in its model settings), and then ignores what a
client sends.

## The format

The file is YAML, but only the part that such files need. JSON is YAML too, so `config.json` is
read in the same way, and may even have comments.

- `key: value`, one in each line. What belongs to a key is further right, with spaces, not tabs.
- Lists: `[a, b]`, or a line with `- ` for each. `{a: 1, b: 2}` for keys in one line.
- `# comments`, at the start of a line or after a space.
- A text needs quotes, `"…"` or `'…'`, only if it has `: ` or ` #` in it, starts with a character
  such as `*`, `&`, `!`, `@`, `%`, `{` or `[`, or is `true`, `null` or `~` and meant as a text. In
  brackets also if it has a comma or a bracket.
- `true` and `false` can also be `on` and `off`.

Not supported: texts over several lines (`|`, `>`), anchors (`&`, `*`), tags (`!`) and more than
one document. They are errors, and never read as something else.

A key that yach does not know, one that is there twice, or a wrong value is an error with the file
and the line, and yach does not start.
