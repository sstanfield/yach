# yach

A terminal interface for coding agents, in Rust. Full-screen, with mouse support, few
dependencies and no JavaScript. It runs

- **its own agent**, with any server that has an OpenAI chat API, on your machine or hosted;
- **other agents** that speak the [Agent Client Protocol](https://agentclientprotocol.com), such as
  [goose](https://github.com/block/goose) or opencode.

It is new, but usable.

## Start

Needs Rust 1.97 or later.

```
cargo install --locked --git https://github.com/sstanfield/yach
```

Without a configuration `yach` runs `goose acp` in the current directory, and `yach -- AGENT`
another program. For yach's own agent write `~/.config/yach/config.yaml`:

```yaml
agent: yach
models:
  local:
    url: http://127.0.0.1:8000/v1
```

`/model` shows what the server has. [docs/CONFIG.md](docs/CONFIG.md) describes the file, with
several models, tools of your own, MCP servers and skills.

## Use

`/help` lists all commands and keys. The ones that are not obvious:

| | |
|---|---|
| Ctrl-J | A new line |
| Ctrl-O | Fold, copy and select with the keyboard |
| Ctrl-G | Go on with the prompt in `$VISUAL` or `$EDITOR` |
| Ctrl-R | Search in the old prompts |
| Ctrl-C, or Esc twice | Stop the agent |
| Ctrl-D | Quit |
| `/btw question` | Ask something on the side while the agent works. Esc closes it. Only with yach's own agent. |
| `!command` | Run a command yourself, without a question or a sandbox. The agent reads its output with your next prompt. Only with yach's own agent. |
| `/agents` | Watch a subagent |
| `/sessions` | Go back to an old session |

A prompt that you send while the agent works is read at its next step. The fields of the status
line can be clicked. Drag selects and copies; with Shift (Option in iTerm2, Fn in Terminal.app) the
terminal selects by itself.

## yach's own agent

It reads and changes files, runs commands, gives searches to subagents and keeps its sessions.
[docs/TOOLS.md](docs/TOOLS.md) lists its tools.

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
- **More:** `/project add DIR` to work in a second directory, `/compact`, `/jobs`, `/mcp`, `/shell`.

Other agents have their own rules for all of this.

For `https` yach has `rustls`. Built with `--no-default-features` it is smaller and runs `curl`
instead.

## Development

`cargo run --example demo` shows the interface with a scripted agent. [docs/DESIGN.md](docs/DESIGN.md)
is the design, [docs/HARNESS.md](docs/HARNESS.md) that of the agent.

MIT license.
