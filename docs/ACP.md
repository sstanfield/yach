# yach in an editor

`yach --acp` is yach's own agent without its interface: a program such as
[Zed](https://zed.dev) starts it and talks to it over the
[Agent Client Protocol](https://agentclientprotocol.com) (ACP). The first part is for users, the
second one is the design.

Status, 2026-12-24: built, and tested with a scripted editor and with yach as its own client. All
messages of these tests fit the schema of the protocol. It was written with the source of Zed 1.33.0 at
hand, but nobody has tried it in Zed yet.

This is the opposite of `yach -- some-agent acp`, where yach is the interface for another agent.

## Use it in Zed

First make sure that `yach` works in a terminal: it has the same configuration here
([CONFIG.md](CONFIG.md)). Then add this to the settings of Zed (`zed: open settings file`), with
the full path of yach (`which yach`):

```json
{
  "agent_servers": {
    "yach": {
      "type": "custom",
      "command": "/usr/local/bin/yach",
      "args": ["--acp"],
      "env": {}
    }
  }
}
```

Open the agent panel, and start a new thread with yach. A key that the configuration takes from
the environment (`key_env`) has to be in the environment of Zed, or in `env` here.

What works:

- Answers, thoughts, the plan, tools with their output, and changes as diffs.
- Every question of yach, also those of helpers. The answers are the same as in the terminal,
  and Zed shows them. What needs a question depends on the mode.
- Mode, model, effort and sandbox are in the menus of the thread. They start as the configuration
  says.
- The commands `/compact`, `/mark`, `/forget`, `/once`, `/rewind`, `/back`, `/project`, `/shell`, `/jobs`, `/mcp`,
  `/skills`, `/skill` and `/version`, which shows which yach the editor runs. After an update, a thread can
  still have the old one until the editor is started again. `/rewind` alone answers with the places as text, to type one of them ([CONTEXT.md](CONTEXT.md)). What it takes out of
  the context stays in the thread of the editor.
- `@` to name files, directories, symbols, selections and other context. A file of more than 32 KiB is only
  named, and the model reads what it needs of it.
- Old sessions: those of the terminal are in the list of Zed too, and the other way around
  (`yach --resume ID`). A session can be open in one of them at a time. A client can delete them
  too (`session/delete`), but not one that is open in another yach.
- More than one thread at once, each with its own directory.
- The MCP servers of Zed that are programs. They run in the sandbox, as those in yach's own
  configuration do. If one does not work there, put a server with the same name into yach's
  configuration, with `sandbox: false`: yours is used then. In its name, write `_` for
  everything but letters from A to Z, digits, `_` and `-`: `my server` is `my_server`.

What is different, or missing:

- yach works with the files on disk. It does not see changes in an editor that are not saved,
  except in what you give it with `@`.
- It changes files itself, so Zed shows the diffs in the thread, but has no buttons to keep or reject a
  change. Use git, or the mode `ask`, which asks before each one.
- No images in prompts, no `!command`, no `/btw`, and no way to look into a helper: its answer is
  shown as it is written.
- A prompt that comes while yach works waits for the end of the turn.

A change in yach's configuration counts for the next thread. If a thread does not start, its error
says why. For more: `zed: open log` has what yach writes to stderr, `dev: open acp logs` shows the
messages, and with `"args": ["--acp", "--log-protocol"]` yach writes them to a file. That has your prompts and
files, but no values of `env` or `headers` of MCP servers.

Other editors with ACP should work as well. Nothing here knows about Zed.

## Design

### Where it is

`src/serve/` is a front end, as `app` and `app/print.rs` are: it gives `Command`s to a `Backend`
and shows its `AgentEvent`s, only as JSON. The harness knows nothing about it.

```
 stdin ─▶ reader thread ─┐
                         ├─▶ one channel ─▶ main thread (owns all state) ─▶ stdout
 events of each backend ─┘                          │
                                                    └─▶ Backend::submit
```

- `mod.rs`: requests, sessions, turns, questions.
- `encode.rs`: from the model to JSON. It is the mirror of `backend/acp/decode.rs`.
- `prompt.rs`: from the blocks of a prompt to text.

### Decisions

| # | Decision | Why |
|---|---|---|
| E-D1 | Each session has a `HarnessBackend` of its own. | Every event, warning and error then belongs to one session, also when two are opened at once. MCP servers and directories from the client count only for their session. A session that fails or closes takes nothing with it. The cost is a few threads for each. |
| E-D2 | The configuration is read for each new session. | The client keeps yach running for days. An error in it is shown where the user is, and a new thread is enough after a correction. |
| E-D3 | Protocol version 1, also if the client offers more. | Version 2 is a draft. |
| E-D4 | Both `configOptions` and the older `modes`. | Clients that know the first ignore the second. |
| E-D5 | Files are read and written on disk, not with `fs/*` of the client, and commands do not run in its `terminal/*`. | Rules for places, the sandbox and "has the file changed" are about real files. Version 2 removes these methods. |
| E-D6 | Questions of the model go out as `elicitation/create` with a form. A client without it gets `session/request_permission` with the choices. | Only the first one can take words of the user. |
| E-D7 | A question of a helper is a tool call of its own in the session. | The call of the helper stays as it is, and the user sees what is asked. |
| E-D8 | Output of tools is in a code block, but not that of helpers. | Clients show text as Markdown, and output is none. |
| E-D9 | A second prompt waits. | The protocol has nothing for a prompt while the agent works. An error would lose the text. |

### Requirements

| Id | Requirement | Check |
|---|---|---|
| E1 | Stdout has nothing but messages of the protocol. | `tests/serve.rs` parses every line |
| E2 | Each request gets exactly one answer, also one that is wrong or that comes at a bad time. A bad line does not end yach, unless it has more than 64 MiB. | `tests/serve.rs`: bad input |
| E3 | The answer to a prompt is sent after all its updates. A cancelled one is `cancelled`, not an error. | `tests/serve.rs`, and `tests/contract.rs` with yach as the agent of yach |
| E4 | Nothing is allowed without `selected` and one of the offered options: not after an error, a cancel, or something unknown. | `tests/serve.rs`: answers |
| E5 | `session/load` shows the old conversation before its answer, `session/resume` does not. | `tests/serve.rs` |
| E6 | When stdin ends, stdout breaks or a signal comes, yach ends, and nothing that it started stays, also of sessions that were just closed. Not even yach can clean up after `kill -9`. | `tests/serve.rs` |
| E7 | Paths are absolute. | unit tests in `encode.rs` |
| E8 | Values of `env` from the client are in no message, error, session file or protocol log. | `tests/serve.rs` |

### Later

- Helpers as sessions of their own (`subagent_update`): Zed can show them. The events must say
  first where a helper works, since one that writes is in a copy of the project.
- Images in prompts, when `Command::Prompt` can take them.
- Changes through `fs/write_text_file`, if keeping or rejecting them in the editor is missed.
