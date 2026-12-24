# yach

A terminal interface for coding agents, in Rust. It will run agents such as
[goose](https://github.com/block/goose) over the
[Agent Client Protocol](https://agentclientprotocol.com), in a full-screen
interface with few dependencies.

Early work, but usable: `yach` runs `goose acp` in the current directory, `yach --
AGENT` another agent. `/help` lists the commands, [docs/CONFIG.md](docs/CONFIG.md) describes
the configuration file. `cargo run --example demo` shows the
interface with a scripted agent. The plan is in [docs/DESIGN.md](docs/DESIGN.md).

The keys that are not obvious: Ctrl-J for a new line, Ctrl-O to fold, copy and
select with the keyboard, Ctrl-C to stop the agent, Ctrl-D to quit. A prompt that you send while the agent works is read at
its next step. The fields of the
status line can be clicked. Drag selects and copies; with Shift (Option in iTerm2, Fn
in Terminal.app) the terminal selects by itself.

yach has an agent of its own as well, `yach --agent yach`. It is new. It reads
and changes files, runs commands and keeps its sessions. It talks to any server with an OpenAI chat API, such as a local one:
[docs/CONFIG.md](docs/CONFIG.md) shows how to set it up. For `https` it has `rustls`; built with
`--no-default-features` it is smaller and runs `curl` instead.

Needs Rust 1.97 or later. MIT license.
