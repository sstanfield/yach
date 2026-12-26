# yach

A coding agent for your terminal, in Rust. It works with the model you choose: on your own machine,
or from a cloud provider. It reads and changes files, runs commands in a sandbox, and gives
searches to subagents. Full-screen, with mouse support, one small program, no JavaScript.

It is new, but usable.

## Quick start

**1. Install.** Needs Rust 1.97 or later. On Linux also install `bubblewrap`, for the sandbox.

```
cargo install --locked --git https://github.com/sstanfield/yach
```

**2. Start a model server** on your machine, if you do not have one. yach finds oMLX, llama.cpp,
LM Studio, Ollama and vLLM where they listen by default. For another place, a key or a cloud
provider, see [Connect a model](#connect-a-model).

**3. Start `yach`** in the directory of your project, and say what you want. If the server has
several models, take one with `/model`. `/help` lists all commands and keys.

yach asks before it changes a file or runs a command. `/mode edit` and `/mode auto` ask less,
`/mode plan` changes nothing.

## Connect a model

Name it in `~/.config/yach/config.yaml`. This is all it takes for a server on your machine:

```yaml
models:
  local:
    url: http://127.0.0.1:8000/v1
```

yach speaks the OpenAI chat completions API, which most servers have, and the Responses API of
OpenAI. The model has to be able to call tools. Use one with a context of 64,000 tokens or more: an
agent reads a lot.

### On your machine

| Server | `url` | What to know |
|---|---|---|
| [oMLX](https://github.com/jundot/omlx) | `http://127.0.0.1:8000/v1` | Add `key` if you have set one. |
| [llama.cpp](https://github.com/ggml-org/llama.cpp) | `http://127.0.0.1:8080/v1` | `llama-server -m MODEL.gguf -c 65536 --port 8080`. Without `--port` a new version takes 9931. |
| [LM Studio](https://lmstudio.ai) | `http://127.0.0.1:1234/v1` | Start its server, and load the model with a large context. |
| [Ollama](https://ollama.com) | `http://127.0.0.1:11434/v1` | `OLLAMA_CONTEXT_LENGTH=65536 ollama serve`. The default can be as small as 4096, and it cuts off the start without an error. |
| [vLLM](https://docs.vllm.ai) | `http://127.0.0.1:8000/v1` | Needs `--enable-auto-tool-choice` and the `--tool-call-parser` for your model. |

Not all of them tell how much fits. Then write down what you started the server with, so that yach
makes room in time:

```yaml
models:
  local:
    url: http://127.0.0.1:11434/v1
    model: NAME-OF-THE-MODEL    # without it, /model shows what the server has
    context: 65536
```

### In the cloud

Put the key into an environment variable and give its name in `key_env`. yach hides that variable
from the commands that the model runs.

[OpenRouter](https://openrouter.ai) has the models of most providers with one key, so it is the
easiest start:

```yaml
model: openrouter
models:
  openrouter:
    url: https://openrouter.ai/api/v1
    key_env: OPENROUTER_API_KEY
    model: anthropic/claude-sonnet-5.6    # /model shows all of them
```

Directly from Anthropic or DeepSeek:

```yaml
model: claude       # the one to start with
models:
  claude:
    url: https://api.anthropic.com/v1
    key_env: ANTHROPIC_API_KEY
    model: claude-sonnet-5-6
    context: 1000000
    efforts: []     # it ignores them here
  deepseek:
    url: https://api.deepseek.com
    key_env: DEEPSEEK_API_KEY
    model: deepseek-v4-pro
```

Anthropic has no prompt caching in this API, so long sessions cost more than with its own.

From OpenAI or Google. The newest models of OpenAI call tools only through its Responses API, so that
one needs `api: responses`:

```yaml
model: openai
models:
  openai:
    url: https://api.openai.com/v1
    api: responses
    key_env: OPENAI_API_KEY
    model: gpt-6.2-sol
    context: 922000
    efforts: [low, medium, high, xhigh]
  gemini:
    url: https://generativelanguage.googleapis.com/v1beta/openai
    key_env: GEMINI_API_KEY
    model: gemini-3.8-flash
    context: 1000000
    efforts: [low, medium, high]
```

**What was tried:** yach is used every day with oMLX. **The cloud providers are untested**: nobody has
worked with them in yach yet. Their settings and formats come from the documentation of each one. If
something does not work, please open an issue.

You can have as many entries in `models` as you like, change between them with `/model`, and give
questions to several at once: [Several models at work](docs/CONFIG.md#several-models-at-work) shows
how, for example to design with one and build with another, or to let several write code, each in a copy of its own. [docs/CONFIG.md](docs/CONFIG.md) describes the whole file, with thinking,
helpers, tools of your own, MCP servers and skills, and
[docs/config.yaml](docs/config.yaml) is an example with every key.

## Use

`/help` lists everything. What is not obvious:

| | |
|---|---|
| Ctrl-J | A new line |
| Ctrl-O | Fold, copy and select with the keyboard |
| Ctrl-G | Go on with the prompt in `$VISUAL` or `$EDITOR` |
| Ctrl-R | Search in the old prompts |
| Ctrl-C, or Esc twice | Stop the agent |
| Ctrl-D | Quit |
| `/btw question` | Ask something on the side while the agent works. Esc closes it. |
| `!command` | Run a command yourself, without a question or a sandbox. The agent reads its output with your next prompt. |
| `/agents` | Watch a subagent |
| `/stop` | Stop only one subagent |
| `/forget`, `/once PROMPT` | Keep the context small: [how](docs/CONTEXT.md) |
| `/rewind` | Go back to an earlier prompt, and say it in another way |
| `/sessions` | Go back to an old session, or delete one with Ctrl-D |

A prompt that you send while the agent works is read at its next step. The fields of the status
line can be clicked. Drag selects and copies; with Shift (Option in iTerm2, Fn in Terminal.app) the
terminal selects by itself.

## What it does

[docs/TOOLS.md](docs/TOOLS.md) lists the tools of the model.

- **Modes:** `/mode plan`, `ask` (the default), `edit` and `auto` say what needs a question.
- **Sandbox:** commands run in one by default, with `sandbox-exec` on macOS and `bwrap` (package
  `bubblewrap`) on Linux. They can change only the project, temporary files and caches, but read
  all of your files. If there is none, yach warns and commands run without one.
  `/sandbox` shows and changes it, and you can define your own.
  [docs/SANDBOX.md](docs/SANDBOX.md) says what it does and what it does not.
- **Skills:** `/skills` lists them, from `.agents/skills` in the project, `~/.agents/skills` and
  `~/.claude/skills`. `/skill NAME` uses one.
- **Instructions:** `AGENTS.md` of the project and of its directories, and `~/.agents/AGENTS.md` for
  all projects.
- **Context:** a long conversation makes a model slow and worse. `/forget` takes your last prompt and all that came of
  it out of what the model reads, `/once PROMPT` does it by itself when the work is done, and `/mark` before a job on the side lets
  `/forget` take out all of it. `/rewind` goes back to any prompt, and `/back` undoes each of these. Your files stay
  as they are. When it gets full yach makes room by itself, or with `/compact`.
  **[docs/CONTEXT.md](docs/CONTEXT.md) shows how to use them.**
- **More:** `/project add DIR` to work in a second directory, `/jobs`, `/mcp`, `/shell`. `/version` shows which yach
  this is, also in an editor.

## In an editor

`yach --acp` is the same agent without the interface, for an editor that speaks the
[Agent Client Protocol](https://agentclientprotocol.com). In the settings of Zed:

```json
"agent_servers": {
  "yach": {"type": "custom", "command": "/usr/local/bin/yach", "args": ["--acp"]}
}
```

It has the same configuration, tools, sandbox and sessions. [docs/ACP.md](docs/ACP.md) says what works there and what
does not.

## Other agents

yach can also be the interface for another agent that speaks the
[Agent Client Protocol](https://agentclientprotocol.com), such as
[goose](https://github.com/block/goose) or opencode: `yach -- opencode acp`, or `yach --agent NAME`
for one in the configuration. yach knows goose without one. They bring their own
models, tools, permissions and skills, so `/btw`, `!command`, `/sandbox` and the like are not there.

## Development

`cargo run --example demo` shows the interface with a scripted agent. [docs/DESIGN.md](docs/DESIGN.md)
is the design, [docs/HARNESS.md](docs/HARNESS.md) that of the agent. `yach --version`, or `/version`, names the
commit it was built from, please add it to an issue.

For `https` yach has `rustls`. Built with `--no-default-features` it is smaller and runs `curl`
instead.

MIT license.
