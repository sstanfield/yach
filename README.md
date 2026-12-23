# yach

A terminal interface for coding agents, in Rust. It will run agents such as
[goose](https://github.com/block/goose) over the
[Agent Client Protocol](https://agentclientprotocol.com), in a full-screen
interface with few dependencies.

Early work, but usable: `yach` runs `goose acp` in the current directory, `yach --
AGENT` another agent. `/help` lists the commands, `yach --help` shows the
configuration file. `cargo run --example demo` shows the
interface with a scripted agent. The plan is in [docs/DESIGN.md](docs/DESIGN.md).

The keys that are not obvious: Ctrl-J for a new line, Ctrl-O to fold, copy and
select with the keyboard, F2 to give the mouse back to the terminal, Ctrl-C to
stop the agent, Ctrl-D to quit.

Needs Rust 1.97 or later. MIT license.
