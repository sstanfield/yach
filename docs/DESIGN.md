# yach design

Status, 2026-12-23: milestones 0, 1 and 4 are done. 2 and 3 are built and tested. Missing are
a look at 2 in Terminal.app, and a day of real work with 3. Of what came after, 6 (MCP) and 7
(an agent of its own) are built, see [HARNESS.md](HARNESS.md).

yach is a coding agent for the terminal, written in Rust (MIT license). Its own harness is the
main feature. It also drives external agents such as goose over the
[Agent Client Protocol](https://agentclientprotocol.com), which came first, so much of this
document is about them. Both sit behind one interface. For users there are
[CONFIG.md](CONFIG.md), [TOOLS.md](TOOLS.md) and [SANDBOX.md](SANDBOX.md).

Contents: [Goals](#1-goals) · [Decisions](#2-decisions) ·
[Architecture](#3-architecture) · [Backend interface](#4-backend-interface) ·
[ACP](#5-acp-backend) · [Terminal UI](#6-terminal-ui) ·
[Dependencies](#7-dependencies) · [Requirements](#8-requirements) ·
[Milestones](#9-milestones) · [Testing](#10-testing) · [Risks](#11-risks)

## 1. Goals

1. Be a pleasant daily interface to goose and to an agent of its own, with no JavaScript anywhere.
2. Keep the agent replaceable. The UI must not know whether it is talking to
   goose, another ACP agent, or yach's own harness.
3. Stay small: few dependencies, fast start, one binary.
4. Let the user work with history: scroll it, expand and collapse it, select
   and copy from it, with the mouse or the keyboard.
5. Be robust. A crashed, hung or misbehaving agent never costs the user their
   terminal, their typed text or the transcript so far.

### Not goals for the first version

- Our own model calls, tools or MCP client. (They came later, see milestones 6 and 7.)
- Themes, images, split panes.
- Windows. Do not break it for no reason, but nothing is tested there.
- Being an ACP *agent* (letting an editor drive yach). (It came later too, see [ACP.md](ACP.md).)

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | Full-screen UI on the alternate screen, with our own scrolling. | History can be expanded, collapsed and re-wrapped at any time. The cost: scrolling, selection, copying and search are ours to provide, and nothing is left in the terminal on exit unless we print it (section 6). |
| D2 | Threads and `std::sync::mpsc`. No async runtime. | There are about five blocking byte streams. Threads handle that without tokio. |
| D3 | Write our own JSON-RPC and ACP code. | The official SDK resolves to 75 crates (section 7). We need a small part of it, and MCP over stdio uses the same framing, so the code is used twice. |
| D4 | `serde_json` for JSON, without `serde` derive. Decode `Value` into our own types by hand. | See section 7. |
| D5 | Speak ACP v1 first, but shape the internal events like v2. | goose 1.64 only speaks v1. v2 is in preview and reports turn state as events, which also suits our own harness. |
| D6 | Do not offer ACP's client file system or terminal methods. | They are optional in v1 and removed in v2. goose runs its own tools. |
| D7 | One package with a library and a binary. Module boundaries are checked by a test. | Workspaces add ceremony this size does not need. |
| D8 | Edition 2024, `rust-version = "1.97"`. | Matches sl-liner and sl-console, and is just inside the six month window. |
| D9 | Capture the mouse from the start. | Wheel, click to expand and drag to select are expected in a full-screen program. Shift (Option in iTerm2, Fn in Terminal.app) gives the mouse back to the terminal, so yach has no key for it. |
| D10 | Use modern terminal features when present, and need none of them. | It should be excellent in patter and pitter, and still work in a plain terminal or over ssh. |

## 3. Architecture

```
 tty ──▶ input thread ─────┐                       ┌──▶ ui (compositor) ──▶ tty
                           ▼                       │
                     one event channel ──▶ app (main thread, owns all state)
                           ▲                       │
 agent stdout ─▶ reader ───┤                       └──▶ Backend::submit
 agent stderr ─▶ drain ────┘                                 │
 agent stdin  ◀─ writer thread ◀─────────────────────────────┘
```

The main thread owns all state and is the only thread that writes to the
terminal. Other threads never touch that state, they send events. What a backend
shares between its own threads stays inside of it.

```
build.rs           the version with the commit
src/
  main.rs          wiring, exit codes
  cli.rs           command line arguments
  lib.rs
  app/             event loop and restarts; commands.rs for our own commands; editor.rs for that of the user;
                   export.rs for Markdown; print.rs for --print
  model/           session state, transcript, commands and events (no I/O)
  backend/mod.rs   the Backend trait
  backend/acp/     ACP over a child process
  backend/harness/   yach's own agent, see HARNESS.md
  backend/script.rs  replays a scripted session (tests, UI work)
  serve/           yach --acp: yach's own agent for an editor, see ACP.md
  rpc.rs           JSON-RPC 2.0: framing, ids, pending requests (ACP and MCP)
  process.rs       start, watch and stop a child process and all it started
  ui/mod.rs        layout, frames, and what keys and the mouse do
  ui/              transcript (view, folding, selection), text (wrapping), line,
                   editor, status, permission, picker, sanitize, clipboard, terminal
                   (modes, features, keys), markdown (and markdown/table), diff, numbers,
                   transcript/find
  config.rs        the configuration file, and where files go
  config/yaml.rs   the part of YAML that it is written in
  log.rs           log and protocol log
  clock.rs         the time as text
  base64.rs        for OSC 52 and images
  sys.rs           the only module with unsafe code
```

Allowed imports, checked by `tests/architecture.rs`:

| Module | May use |
|---|---|
| `model` | nothing else in the crate |
| `rpc`, `process`, `clock` | `sys` |
| `log` | `clock` |
| `backend/*` | `model`, `rpc`, `process`, `clock`, `base64` |
| `ui` | `model`, `base64` |
| `serve` | `backend`, `model`, `rpc`, `sys` |
| `app`, `main` | everything |
| `cli`, `config`, `sys`, `base64` | nothing else in the crate |

One backend does not use another. `serde_json` types stay inside `rpc`, `backend`,
`serve`, `config` and `log`, those of `rustls` inside `backend`.
sl-liner and sl-console types stay inside `ui`.

**Signals.** `SIGWINCH`, `SIGTERM`, `SIGHUP` and `SIGINT` handlers write one byte to a
pipe, and a small thread turns it into an event. Do not block signals and use
`sigwait` instead: a test showed that child processes inherit the block, so the
agent would ignore `SIGTERM`. macOS also drops `SIGWINCH` without a handler.

## 4. Backend interface

```rust
pub trait Backend: Send {
    /// Queue a command. Never blocks and never waits for the agent.
    fn submit(&mut self, cmd: Command) -> Result<(), BackendError>;
    /// Stop, within `grace`. Leaves no processes behind.
    fn shutdown(self: Box<Self>, grace: Duration);
}

pub enum Command {
    NewSession { cwd: PathBuf },
    LoadSession { id: SessionId, cwd: PathBuf },
    ListSessions { cwd: Option<PathBuf> },
    DeleteSession { id: SessionId },
    Prompt { session: SessionId, text: String },
    Run { session: SessionId, command: String }, // of the user, without the model
    Steer { session: SessionId, id: SteerId, text: String }, // while a turn runs
    Cancel { session: SessionId },
    AnswerPermission { request: PermissionId, answer: PermissionAnswer },
    SetOption { session: SessionId, option: String, value: String },
    OpenSide { session: SessionId, side: SessionId }, // a question on the side
    Close { session: SessionId },
}

pub enum AgentEvent {
    Ready { agent: AgentInfo, features: Features },
    SessionStarted { session: SessionId },
    Sessions(Vec<SessionSummary>),
    Deleted(SessionId),
    Turn { session: SessionId, state: TurnState },   // Running | Idle(reason)
    Text { session: SessionId, role: Role, message: Option<MessageId>, text: String },
    Tool { session: SessionId, id: ToolId, patch: ToolPatch },
    Plan { session: SessionId, entries: Vec<PlanEntry> },
    Permission { session: SessionId, request: PermissionId, ask: PermissionAsk },
    Options { .. }, Commands { .. }, Usage { .. }, Tokens { .. }, Title { .. },
    Helper { session: SessionId, tool: ToolId, event: Box<AgentEvent> }, // of a subagent
    Steered { session: SessionId, id: SteerId, fate: Fate }, // Refused | Kept | Taken
    Failed { request: Request, message: String },    // sessions, their list, options
    Warning(String),
    Log(String),                                     // no message contents
    Closed(CloseReason),
}
```

A backend is given an event sender when it is built. The rules every backend
must follow:

- `Ready` comes before everything but a `Log`, unless the agent does not get that far.
  `Closed` comes last. `Closed` is sent exactly once, however
  the backend ends.
- Every accepted `Prompt` leads to one `Turn::Idle`, including on error, cancel
  or crash. The UI never has to guess whether work is still going on.
- `Tool` events create or patch by id. A field that is missing is unchanged.
- Unknown input from the agent becomes a `Warning` or a `Log`, never a panic.
- `submit` never sends events itself. The event channel has a limit, so that a
  flood slows the agent down instead of filling memory, and the main thread would
  wait for itself. It may put them in a queue of its own that has no limit, for a thread
  that sends them. yach's own agent does so: what it queues is small and slow.
- `shutdown` works while nobody takes events.

The same set of contract tests runs against every backend. Only the crash of an agent
is not tested with our own one: it cannot crash alone, its server can.

**Our own agent** is a backend as well. It runs its model loop on a thread for each
session and sends these same events. Tools, permissions, the sandbox and MCP clients live
behind it. What the UI had to learn for it (`Helper`, `OpenSide`, a question that is no
permission) is there for any agent. HARNESS.md, H1, has the list.

## 5. ACP backend

### What goose does (recorded with goose 1.64.0, `goose acp`)

The recording is in `tests/fixtures`.

- It answers `initialize` with protocol version 1, including when asked for 2.
- It offers `loadSession`, and list, delete and close for sessions.
- It sends both the older `modes` and the newer `configOptions` (provider, mode,
  model, thinking effort). The modes are `auto`, `approve` and `smart_approve`.
  The mode comes from goose's own configuration. In `auto` it never asks for
  permission.
- Ids of its requests are strings. Tool calls have no `kind`, and `other` in the
  permission request. An edit comes as arguments (`before`, `after`), not as a
  diff. The decoder makes one of it, without line numbers: goose says line 1 for
  every edit.
- Output of a running tool comes in `_meta.toolNotification`.
- A loaded session is replayed before the response, with whole messages.
- It sends updates after the response to a prompt too (usage, title).
- **Its tools run in process groups of their own.** They stop when goose's stdin
  is closed. When goose is killed they stay.
- The names of its own tools are in `_meta.goose.toolCall`. yach takes the kind of a
  tool from there. The permission request says `other` for the same tool.
- "Always" answers go to `permission.yaml` in its configuration, for all sessions. Test
  with `GOOSE_PATH_ROOT` set to a directory of its own.
- It does not report subagents, also when the client supports them. There is a
  tool call `delegate` with the id of the other session in `_meta`, and nothing
  about the work in it. yach shows such a
  call as a task and does not count it as an agent.
- It ends by itself when stdin is closed.

### A prompt while the agent works

ACP v1 has nothing for it, and both agents refuse a second `session/prompt`. But both
have a method of their own. yach uses what `initialize` shows (`decode::Steering`):

| | goose 1.64.0 | opencode 2.5.1 |
|---|---|---|
| Known by | `agentCapabilities._meta.goose` | `_meta.steering.supported` |
| Method | `_goose/unstable/session/steer` with the id of the run, which comes in an update | `_session/steering`, answered with `injected` |
| When the model reads it | after the running tool, or after the answer that it writes | the same |
| How yach knows | goose repeats the prompt with the id of its answer | nobody says it: when the next message starts |
| Cancelled before that | forgotten, so yach sends it again or gives it back | kept, and read with the next prompt, so yach does neither |

The model decides nothing about this and the turn stays the same one. A prompt that
starts with `/` waits for the end of the turn, and so does everything after it. An
agent that knows neither way, or that refuses, gets the prompts one by one after the
turn. To cancel and then send works with both agents: they know what was interrupted.

### Protocol handling

- **Framing:** one JSON object per line, UTF-8. A line over 64 MiB closes the
  connection with an error. A line that is not JSON is logged and skipped, up to
  100 in a row.
- **Start:** `initialize`, then `session/new` or `session/load`. We send
  `clientInfo` and only the capabilities we implement.
- **Requests from the agent** we do not support get error `-32601`.
- **Unknown** update kinds, enum values and fields are accepted and logged.
- **Cancel:** send `session/cancel`, answer every open permission request with
  `cancelled`, and mark unfinished tools cancelled. Keep accepting updates until
  the prompt response arrives. After 10 seconds without one, offer to kill the
  agent.
- **Not signed in** (`-32000`): show the agent's own instructions. For goose that
  is "Run `goose configure`".
- **stderr** goes to the log. The last 20 lines are shown if the agent dies.
- **Shutdown:** close stdin, wait 2 s, `SIGTERM`, wait 1 s, `SIGKILL`. An agent that broke the
  protocol or does not answer gets `SIGTERM` at once, and `SIGKILL` 0.25 s later. The signals
  go to every process in the agent's *session*, which `setsid` gives it: goose's
  tools leave the process group, but keep the session id even when orphaned. A
  process that starts a session of its own gets away. Without a terminal of its
  own, a tool that wants a password fails at once and cannot take keys from us.
- **Limits:** 60 s for the first answer, 1024 messages waiting for an agent that
  does not read. Then the agent is stopped and the user is told why.

ACP v2 becomes a second decoder beside v1, picked after `initialize`.

## 6. Terminal UI

```
┌──────────────────────────────────────────────────────────────┐
│ ▸ shell  cargo test                               ✗ 4.1s  +38│ collapsed
│ The failing test is in parser.rs. I'll fix the off-by-one    │
│ error so that empty input is accepted.                       │
│ ▾ edit  src/parser.rs                             ✓ 0.2s     │ expanded
│   41 -    if i < len - 1 {                                   │
│   41 +    if i + 1 < len {                                   │
│ ◐ shell  cargo test                                 12s      │ running
│                                             ↓ 14 new lines   │ when scrolled up
│ ──────────────────────────────────────────────────────────── │ if there is room
│ > next prompt, editable while the agent works▏               │ sl-liner editor
│ ◐ working 12s │ agents 1 │ tasks 1 │ ctx 41% │ auto │ ~/yach │ status
└──────────────────────────────────────────────────────────────┘
```

### Transcript

The transcript is a list of blocks: prompt, answer, thought, tool call, plan,
notice, end of a turn. `model` holds the full content of each. The UI keeps only how a block is
shown: folded or not, and its wrapped lines for the current width.

- Tool calls and thoughts start folded to one line with a count of hidden lines.
  Failed tools and everything else start open.
- `/thinking off`, or `thinking: false` in the configuration, hides thoughts: on the
  screen, for `/find`, for the keys and in what is copied. `/save` still writes them.
  This is only about what yach shows; how much the model thinks is `/effort`.
- Prompts that the agent has not read are dim rows below the transcript, at most three,
  and say what they wait for: `(queued)` in yach, `(for the next step)` with the
  agent, `(read with the next prompt)` when the agent kept it after a cancelled turn.
  They become part of the transcript, where the model read them.
- A line separates the transcript from the prompt, a list or a question. It is left out
  when fewer than 4 rows are above the prompt.
- Folding is remembered when a block changes or the window is resized.
- The view follows new output while it is at the bottom. Once the user scrolls
  up it stays on the same text, whatever arrives or folds, and shows how much is
  new.
- Only visible blocks are wrapped and drawn, so a long session stays fast. The
  place of the view is a point in a block, not a number of rows, so the height
  of the whole transcript is never needed.
- A tool line names the file if the agent's title does not: opencode only says
  "edit".
- A block's stored output is capped at 1 MiB. The middle is dropped, and the
  block says so.

### The end of a turn

After each turn one dim line says what it took:

    12s · 2 tools · 9.9k tokens (9.7k in, 180 out) · 0.02 USD · context 5.1k of 128k (3%), +1.2k

What the agent does not tell is left out. Input counts what came from a cache, output
counts thoughts. Usage updates after the end still count. A loaded session has no such
lines, since agents do not store the numbers. Browsing with the keyboard skips them.

ACP does not say whether the tokens in the answer to a prompt are those of all
requests to the model. opencode 2.5.1 adds them up; goose 1.64.0 sends the last
request, and after some cancelled turns the numbers of the turn before. Such a total is
the size of the context, so yach leaves the tokens out when the total equals the
context and either tools ran or the context did not change. The context with its growth
is still there.

### Markdown

`ui/markdown.rs` reads answers and thoughts line by line while they stream:
headings, emphasis, lists, quotes, code in a line and fenced code. Only the last line
is read again when more text comes.

The text stays the source. Styles and hidden marks lie over it, so copying and
`/copy` give the Markdown the agent wrote, and `/find` looks through what is seen.
Only the stars of emphasis are hidden, and the backticks of code when there is color
to show it. A list or quote that wraps lines up under its first row.

When in doubt a character is text: a missing star in a glob or a command is worse than
one too many. So emphasis needs a space or bracket outside and a word inside, ends in
its line, and `_x_` keeps its underscores. Links and everything else are plain text.

**Tables** are aligned, and every column wraps in its place. Words stay whole as long as
there is room, and the rest of the width goes to the columns with the most text. Each
row on the screen is a list of parts (`GridRow`): pieces of the source, and what is
drawn between them. Every part knows its bytes, so the mouse, `/find` and copying work
on the source as everywhere else, and a cell that wraps is copied without its neighbors.
The first byte of a row is always after that of the row above, which scrolling needs. A
table that grows is laid out again from its first line, up to 64 KiB. With fewer than
about six columns for each cell it is shown as it was written.

### Changes

`ui/diff.rs` compares line by line (Myers), and shows three lines around each change
and how many lines are left out. Numbers are in the margin and are not copied. They
start at the line the agent gives, or at 1, and are left out where it is known that
nobody knows them. Lines begin with `-` and `+`, so color is not needed. Over 500
changes the rest is shown as one large change.

### Drawing

A frame is built in memory and sent in one write inside synchronized output
(`CSI ? 2026 h/l`), at most 60 times a second. Each row is placed absolutely and
sent only if it changed. A resize or Ctrl-L redraws everything, also a resize that
ends at the old size: the terminal may have cut rows off in between. Autowrap is
off, except for the editor's bytes.

**What is active has a mark that turns**, `◐ ◓ ◑ ◒`, or `| / - \` without Unicode, one step in
200 ms. These are: a tool that runs, the thought or the answer that the model writes, the step of
the plan it is at, the bar over something watched, and the status line. All count from the start of
the turn, so they turn together. When it is over the mark is that of the result, or goes away. What
waits for the user stands still, `○`, and so does everything outside of a turn: a call without an
end in an old session is no work. There are no frames for it when nothing works, and one has only
the rows with a mark.

### Embedding sl-liner

`Context::read_line` blocks, reads the keyboard itself and holds the output lock,
so yach runs its own loop around the public `Editor` and `KeyMap`, and gives
`Editor` an in-memory writer. For each frame:

1. `erase_display()`, and drop what is in the writer.
2. `display_term()`, and take the bytes: the editor drawn from its first row.
3. Read `screen_layout()` for its height and cursor.
4. Place the bytes just above the status line, draw the status line, and set the
   cursor.

I tested this with a throwaway program in tmux: 300 lines streaming in while
typing on two rows, wheel scrolling, drag-select copied with OSC 52, a resize
from 60x14 to 44x9, and `SIGTERM`. All of it worked, the terminal settings were
restored, and the slowest frame took 3 ms. Rules that came out of the tests:

- **A click is computed.** sl-liner says where its cursor is, and not what is in the other rows. Of a
  prompt that does not fit it shows the rows up to the cursor, so to walk to a place moves the rows on the way.
  yach lays the text out in the same way once, and moves the cursor there.
- **Filter `CSI ? 1000 l` and `CSI ? 1 l` from the editor's bytes.** sl-liner
  sends them on every redraw. They are right for a shell, but patter, xterm and
  kitty take the first as "mouse off", and so did tmux in the test.
- **Draw the status line after the editor**, which clears everything below itself.
- **Drop what Enter prints.** The transcript shows the prompt once it is sent.
- **Take Ctrl-C, Ctrl-L and scrolling keys before the keymap.**
- **Collect bracketed paste ourselves** and call `KeyMap::handle_paste`. That part
  of sl-liner is private to `Context`.
- **Read input with a 100 ms timeout and join the input thread before leaving raw
  mode.** sl-console needs the input lock to change modes, and `RawTerminal`
  ignores the failure on drop, which would leave the terminal raw.
- **Call `set_escape_timeout`.** Without it, mouse sequences split in transit are
  read as typed text: 406 stray keys from 3,000 events in a test. With it the bytes
  after `ESC [` may take 500 ms each. After an Esc that comes alone we wait 150 ms,
  and so does the Esc key; 50 ms was too short on a busy machine. With the kitty
  protocol the key is a sequence too, so no key waits and we allow 500 ms.

### Mouse

| Action | Effect |
|---|---|
| Wheel | Scroll the transcript |
| Click a block's first line | Fold or unfold |
| Drag | Select text, scrolling at the edges. Copied on release. |
| Double, triple click | Select a word, a line, and copy it |
| Click in the editor | Move the cursor |
| Click "new lines" | Jump to the bottom |
| Click a field of the status line | Show more, or change a setting, see "Status line" |

A click counts as a click only if the pointer has not moved to another cell, so
folding and selecting do not fight.

**Selection** is of the text, not the screen. Wrapped lines are joined, and fold
marks, line numbers and padding are left out. It stays put while output streams.

**Native selection.** Shift+drag, or whatever the terminal uses, selects without yach.
In pitter it is pitter that selects then. So yach never uses Shift with the mouse. There
was a key, F2, to turn mouse capture off; nobody needed it, and it was removed.

### Clipboard

Copying sends OSC 52, which patter and pitter accept by default and which works
over ssh. Terminals do not say whether they accepted it, so in a local session
yach also runs `pbcopy`, `wl-copy` or `xclip` if there is one. The status line
reports how much was copied. Text over 100 KB skips OSC 52, since many terminals
refuse it, and the message says which way was used.

yach never reads the clipboard. Pasting is the terminal's job.

### Terminal features and fallback

Nothing is chosen by terminal name. At start yach asks for the kitty keyboard
flags (`CSI ? u`) and does not wait: the protocol is turned on when an answer
arrives. No answer means no feature, and no delay. The other features are harmless
where they are missing.

| Feature | With it | Without it |
|---|---|---|
| Kitty keyboard, first flag | Shift+Enter is a new line, Esc is unambiguous, Ctrl-I is not Tab | Ctrl-J and Alt+Enter are a new line. Every action has a key that works without the protocol. |
| Mouse | As above | All of it from the keyboard |
| Synchronized output | No tearing | Ignored by the terminal, harmless |
| OSC 52 | Copy from anywhere | Local clipboard command, or save to a file |
| Bracketed paste | A paste is one edit | An Enter that arrives together with later keys is a new line and does not send |
| Color | The 16 colors of the terminal's own theme | None with `NO_COLOR` |
| UTF-8 locale | Symbols and box drawing | ASCII |

`TERM=dumb`, or no terminal at all, is refused with a message that suggests
`--print`.

With the kitty flag on, Ctrl-[ is no longer Esc. yach turns it back into Esc for
vi users, and Shift+Tab into `BackTab`. The flag is set after entering the
alternate screen and removed before leaving it, because terminals keep it for
each screen.

### Watching an agent or a task

A click on `agents` or `tasks`, or `/agents`, lists them with the main one first, what each one
does now, and for agents also those that have ended. Choosing one shows it alone in the place of
the transcript, choosing `main` goes back.

```
 SUBAGENT  Helper quick: find MAX_FILE            works 12s  Esc: back to main
❯ Find where MAX_FILE is defined.
▸ thought                                                                   +4
▸ grep MAX_FILE in src                                                    ✓ +3
── what you type goes to main ─────────────────────────────────────────────────
>
◐ working 41s │ viewing a subagent │ agents 2 │ tasks 1
```

- **It is always clear what this is**: a bar in reverse colors, the line above the prompt, and the
  status line say so. Each of them is there without colors too. When the window is so small that
  one row of transcript is left, the bar goes and the status line still says it.
- Esc goes back and does not count as the first Esc that stops the agent. So does a click on the
  bar. While a question waits Esc belongs to it, and the question has its usual place.
- Folding, scrolling, browsing, selecting and `/find` work on what is shown. The main view keeps its
  place meanwhile. `/copy` and `/save` are always about the main one.
- A prompt goes to the main agent, and the view with it. Nobody can talk to a helper. `/stop` ends it, the bar says so.
- If nothing came of one for a minute, not even a thought, the bar and the list say for how long. Nothing ends because of it.
- For an agent this is its own conversation: its task, thoughts, calls with results and answer. For
  another tool, or an agent that reports nothing of it, it is the tool with its output.
- In the model it is another `State`, fed by the event `Helper`, so the same code draws it. It is
  not saved: after a session is loaded only the answers are there. The newest 50 are kept.

### A question on the side

`/btw question` asks something while the agent works, or when it is idle, without a trace in the
main conversation. It takes the place of the transcript with the same three marks as above: the bar
says `BTW`, the line above the prompt "what you type stays here", and the status line `viewing a
side question`.

- **It knows what was said** up to the last step of the main one, and can look at files. It changes
  nothing and asks for nothing. The main one does not see any of it. If that fails or warns meanwhile, the
  message line says so.
- What is typed goes there, so more questions need no command. They wait or are read at the next
  step as in the main one. `/copy` and `/find` are about it too; `/save` never is.
- **Esc closes it for good**, also while it answers, and so do a click on the bar, another session,
  a restart, and choosing something in the list of agents. There is only one, and it is there as
  long as it is on the screen, so none can be forgotten while it costs something.
- Ctrl-C stops its answer, then clears the prompt, then closes it. It never stops the main agent
  from here. A permission request of the main one has its usual place, and there Esc and Ctrl-C are
  about that.
- For the backend it is another session, which `OpenSide` starts and `Close` ends. The interface
  chooses the id. An agent without the feature `side` refuses the command and yach says so. ACP has
  nothing for it.

### Keys

| Key | Action |
|---|---|
| Enter | Send. While the agent works it gets the prompt for its next step, see section 5. |
| Enter, Enter | Nothing typed, and prompts wait: stop the agent and send them now |
| Esc | When watching another agent or a task: back to the main one. In a side question: close it. |
| Esc, Esc | Stop the agent, as Ctrl-C does. With the keys of vi only in normal mode. |
| Up, Down | Old prompts. One that yach still holds is taken out of the queue while it is in the editor. It goes back if the user moves on without a change. If the work has ended meanwhile it is not sent, and yach says so. |
| Ctrl-J, Alt+Enter, Shift+Enter | New line. Ctrl-J works in every terminal. |
| Ctrl-C | Working: cancel the turn, and put queued prompts back into the editor. Text typed: clear it. Otherwise: press twice to quit. |
| Ctrl-D | Quit, on an empty prompt |
| PageUp, PageDown | Scroll |
| Ctrl-Home, Ctrl-End | Top, bottom |
| Ctrl-O | Browse the transcript, see below |
| Ctrl-G | Go on with the text in `$VISUAL`, `$EDITOR` or `vi`, see below |
| Ctrl-R | Search in the old prompts, from sl-liner. Ctrl-G ends that. |
| Ctrl-L | Redraw |
| Tab | Complete slash commands and file names. Names with control characters are not offered. |

**The user's editor.** Ctrl-G writes the text into a private temporary file and gives the terminal
away: it stops the input thread, leaves every mode and the alternate screen, and starts the editor
through `sh -c`, as git does. Meanwhile the main thread takes the events of the agent, so that this
goes on. It draws nothing and keeps keys for later. When the editor has ended yach takes the terminal
again and reads the file. If it failed, the text is as it was. Ctrl-C belongs to the editor then.
`SIGTERM` and `SIGHUP` end the editor first and then yach.

**Browsing.** Ctrl-O gives plain keys to the transcript until Esc, `q` or Ctrl-O,
and the status line shows them:

| Key | Action |
|---|---|
| Up, Down (`k`, `j`) | Choose a block |
| Home, End (`g`, `G`) | First, last block |
| Enter, Space | Fold or unfold it |
| `y` | Copy it |
| `v` | Select text: arrows move, Space marks the start, Enter or `y` copies |
| `n`, `N` | After `/find`: the next place up, down |

This replaced Alt-O, Alt-Y, Alt-Up and Alt-Down. Alt is not portable on macOS:
patter and Terminal.app send accented characters unless told otherwise. Ctrl-O is
free in pitter (its leader is Ctrl-A) and in sl-liner's keymaps.

Everything else belongs to sl-liner's keymap (emacs by default, vi optional).
A single Esc is left to the editor because vi mode needs it. With the keys of vi the prompt begins
with `i` or `n`, for insert and normal mode.

**Our own commands**, the only ones that do not go to the agent:

| Command | Action |
|---|---|
| `/help` | Our commands, those of the agent, and the keys, as a list. Choosing a command types it. |
| `/new` | An empty session. What still runs in the background of the old one ends, as with another session from `/sessions` |
| `/sessions [all]` | Go back to a session of this directory, or of any. Ctrl-D or Delete in the list deletes the chosen one after a question, if the agent has the feature `delete_sessions` |
| `/mode [name]`, `/sandbox [name]`, `/model [name]` | Change it, from a list without a name. What there is comes from the agent: for our own one also the sandboxes of the user. |
| `/effort [name]` | Change how much the model thinks, if the agent has an option of ACP's category `thought_level` |
| `/thinking [on\|off]` | Show thoughts or hide them; without a word the other way round |
| `/options` | Change any setting the agent has |
| `/btw [question]` | Ask something on the side, see above. Without a question it opens the place for one. It may have several lines. |
| `/agents` | Lists the agents of this session, to watch one |
| `/stop` | Ends the agent that is watched, or one from a list, if the main agent can do that (`StopHelper`). The turn goes on. |
| `/status` | What can be clicked in the status line, as a list with whole values. Choosing one does what a click does. |
| `/copy [code]` | Copy the last answer, or the last code block |
| `/save [file]` | Write the whole transcript as Markdown, unfolded, with mode 0600. Asks before it overwrites a file. |
| `/restart` | Stop the agent, start another one and load the session |
| `/version` | What `yach --version` prints, as a line in the transcript. Our own agent has it too, for an editor. |
| `/quit` | Leave |
| `/find text` | Go through the places with this text, from the last one up. Unfolds what it is in. Capitals count only if there are some. |

**Commands of the agent** come from it, and `/help` and Tab show them too. Our own one has `/project`,
`/compact`, `/mark`, `/forget`, `/once`, `/rewind`, `/back`, `/shell`, `/jobs`, `/mcp`, `/skills`, `/skill` and `/version` (HARNESS.md,
REWIND.md, SANDBOX.md). Their answers are in
the transcript. `/compact` and `/forget: WHAT MATTERS` ask the model, `/skill` and `/once` are
prompts, and the others need no model. `/rewind` alone sends the event `Places`, and yach shows a list of them.

**`!command`** runs a command of the user, if the agent has the feature `run`: our own has it. It is a
turn without the model, and waits in the queue as a prompt does. Its output is not folded. Other
agents get the text as a prompt.

Our own commands do not write to the transcript: that is for the work. They use the place of the
editor or the message in the status line.

With a space in front a command goes to the agent, for one of the same name. Lists
take the editor's place: arrows and Enter or a click choose, typing searches, Esc
goes back. A click in the first 400 ms does not count: it is the second one of a double click on what
opened the list.

### Sessions and restarting

What an agent sends while it loads a session is collected apart, and takes the
place of the transcript only when loading worked. So a session that cannot be
loaded costs nothing. After a restart our transcript stays, the replayed history is
dropped: ours has times and output that the agent may not have kept. An agent that
cannot load sessions gets a new one, and the user is told that it knows nothing.

When the agent dies, prompts that wait go back to the editor. Enter starts it again,
and sends the prompt if there is one. When it ignores a cancel for 10 seconds, yach
suggests `/restart`. Each agent has a number, and events of an old one are ignored.
It is stopped on another thread, which yach waits for before it exits (A4).

Updates for a session that is not the current one are ignored.

### Version

`build.rs` puts the branch, the commit and a `+` for changes that are not committed behind the
version of `Cargo.toml`. The first line of the transcript, the log and a panic have that, for example
`0.2.0 (main:1a2b3c4)`, and `--version` also the build, the system, the date and the compiler.
Without git, or if the sources are only somewhere inside of another repository, it is the version
alone. The handshakes of ACP and MCP get the plain number.

### Configuration

`$XDG_CONFIG_HOME/yach/config.yaml`, by default `~/.config/yach/config.yaml`, or `config.yml` or
`config.json`; two of them are an error. The file is optional, and so is each key.
[CONFIG.md](CONFIG.md) has all of them for users, and a test compares it with the code.

**YAML, and our own parser for it.** People write this file by hand, so it has comments and few
quotes. JSON is a part of YAML, so one parser reads both, and it knows the line of every key,
which `serde_json` does not tell. `config/yaml.rs` has what such files need. All the rest of YAML
(anchors, tags, texts over several lines) is an error with its line: a file never means something
else to yach than to another program. On 40,000 random texts it was compared with libyaml: where
both read one, they gave the same. TOML was the other candidate. It is not
less work, and `request`, which is JSON at heart, is harder to read in it.

A key that is not known, there twice or of the wrong type is an error with the file, line and key,
and yach does not start: a typo that is ignored is hard to find.

### Files

In `$XDG_STATE_HOME/yach`, by default `~/.local/state/yach`, a directory with mode
0700, and all files 0600:

- `history`: the prompts, written by sl-liner.
- `log`: starts, ends, errors, what the agent wrote to stderr and what it sent that
  we do not know. No messages. Put aside as `log.old` over 4 MiB.
  One run writes no more than that, and its last line says so.
- `protocol-*.jsonl`: every message, only with `--log-protocol`. The form is that of
  `tests/fixtures`.
- `outputs/`: output of commands that is too long for the model of our own agent. Removed
  after 7 days.
- `sessions/`: the sessions of our own agent, see HARNESS.md 4.7. They go only when the user deletes one, or with `keep_sessions`.
- `transcript-*.md`: what was not saved when a signal or a panic ended yach.

### On exit

yach leaves the alternate screen and prints a short summary: session title and
id, prompts, time, tokens and cost if known, files the agent reported changing, and
the command that resumes the session (`yach --resume ID`). If it ended because of an
error, that comes last. After a panic or signal, the unsaved transcript is written to
the state directory and its path is printed. Nothing is printed if nothing was said.

### Status line

| Field | Meaning | A click |
|---|---|---|
| state | `starting`, `no session`, `idle`, `working`, `needs approval`, `has a question`, `cancelling` or `disconnected`, with the time while a turn runs | |
| agents | 1 if the main turn is running, plus the agents that work for it | lists all of this session, to watch one |
| viewing | a subagent, a task or a side question, when the screen shows one and not the session | |
| tasks | tool calls that are in progress or wait for their turn | lists them, to watch one |
| queued | prompts that the agent has not read | |
| plan | finished/total steps, when the agent sends a plan | goes to it |
| ctx | how full the context is, from the agent's usage updates | shows or hides the numbers |
| mark | what came since the place that `/mark` remembers, in tokens | types `/forget` |
| cost | of the session, from the same updates | |
| mode, sandbox, model, effort | current values, as far as the agent has them; effort only if there is a choice | lists the choices |
| directory | session directory | copies the whole path |
| message | "copied 214 characters" and the like, for a few seconds | |

Empty fields are hidden. On narrow terminals fields are dropped from the right;
state is never dropped, and a message is cut off instead. `/status` lists all
that can be clicked, with whole values.
Fields that do nothing are dim. While a permission request waits only ctx can be
clicked, so nothing comes between. An agent that works for
another is a tool call of the kind `Agent`: the built-in one reports them, goose does not.
One that waits for its turn is a task and not yet an agent. Both lists are
about the session, whatever is on the screen.

### Permission requests

The request takes the editor's place, any typed text is kept, and the transcript
can still be scrolled. It shows the full command or paths, an
edit as a change, the kind of operation if there is nothing else, and the agent's options
numbered. The agent's title is marked as the agent's words. If it does not fit into its row,
all of it is in the details too: some agents say only there what they want to do. So is an option that is too long for
its row, which shows it without its middle: the end says for how long it counts. Options can be clicked or chosen by
number. There is no default answer: Enter does nothing. Several requests queue. A
request goes away when its tool call has ended: an agent can have a time limit for it.
A helper can ask too. The title names it then, and the request goes away with the call in the helper's
own conversation.

Two rules keep typed text from approving anything. Keys and clicks before the
request has been visible for 300 ms are ignored. And a number counts only 700 ms
after the key before it: a trial with goose showed that a request can appear while
somebody types a prompt, and the number in it was taken as an answer.

**A question that is no permission** uses the same panel: the agent wants to know something, and
the options are its suggestions. Its title says so and never "Allow". There is always one answer
more, "Write an answer": then the editor takes the place of the panel, with the question above it.
Enter sends the text, Esc goes back. A text is refused as the answer to a permission. The two rules
above hold here too, and a prompt that was half typed is set aside while the user writes an answer. It
comes back after that. An answer that was begun is kept while the user looks at the choices again. If
the question goes away before the answer is sent, both texts are in the editor.

In a small window the panel may take all rows. An option that still is not on the
screen cannot be chosen.

Options are shown in the order allow once, allow always, reject once, reject always,
whatever the agent sends. goose puts "allow always" first, and keeps such an answer
for all sessions in its own `permission.yaml`.

### Untrusted text

All agent text becomes `SafeText` (`ui/sanitize.rs`) before it is drawn. C0/C1 controls (except
newline and tab) and changes of direction become a visible sign, so what is left of a control
sequence is plain text. In commands, paths, output, diffs and permission requests zero-width and
tag characters are made visible too. In ordinary text they stay, since emoji and some scripts need
joiners. The functions that draw take a plain `&str`, so the callers have to see to it.

## 7. Dependencies

Crate counts from `cargo tree` on 2026-12-22, including the crate itself:

| Option | Crates | Verdict |
|---|---|---|
| `sl-liner` + `sl-console` | 11 | **Use** (given) |
| `serde_json` | 5 | **Use** |
| `unicode-width`, `libc` | 0 more | **Use**, already pulled in by the two above |
| `serde` derive + `serde_json` | 11 | Not now |
| `agent-client-protocol-schema` (types only) | 39 | No |
| `agent-client-protocol` (official SDK) | 75 | No |
| `rmcp` (official MCP SDK) | 77 | No |
| `tokio` (minimal features) | 12 | No |
| `pulldown-cmark` | 4 | No. A line-based subset of Markdown is enough. |

That makes 16 crates in the whole tree. Milestone 0 sets the limit at 20. The feature `tls`
(`rustls`, `rustls-graviola`, `webpki-roots`) may add 12 more.

**Why not write the JSON parser too?** ACP, MCP, model APIs, the config file and
the log all need it, and escapes, surrogate pairs, number edge cases and nesting
limits are easy to get wrong on untrusted input. `serde_json` earns its place.

**Why not derive?** ACP patches distinguish "missing", `null` and a value, which
derive handles awkwardly, and everything is converted to our own types anyway.
If hand decoding passes about 800 lines or causes repeated bugs, add derive. It
costs six more crates, all but one needed only at build time.

**sl-liner and sl-console** are git dependencies on the branch `modernize-2024`
until their pull requests land. Both must use `branch`, not `rev`: sl-liner
names sl-console by branch, and a different spelling gives two copies of
sl-console with incompatible types and separate locks. `Cargo.lock` is committed
and pins the exact commits.

**TLS.** Hosted model APIs need HTTPS, and that is not something to write ourselves.
`rustls` with `graviola` is the feature `tls`, on by default. Without it yach runs `curl`
for `https` addresses. Why these, is in [HARNESS.md](HARNESS.md), section 8.

Rules for adding a dependency are in `AGENTS.md`.

## 8. Requirements

"Must" items block the milestone named in section 9. Each lists its check.

### Terminal

| ID | Requirement | Check |
|---|---|---|
| T1 | Text typed while output streams is never lost or reordered, and the transcript holds every line once and in order. | tmux test at 80x24 and 40x12, 2,000 lines |
| T2 | After any resize the screen matches a fresh drawing at that size. | tmux test, 20 random sizes, compared with a full redraw |
| T3 | Raw mode, alternate screen, mouse, kitty flag, bracketed paste and cursor are all restored after normal exit, Ctrl-C, panic, `SIGTERM`, `SIGHUP` and agent crash. | tmux test compares `stty -a` and tmux's own mode flags; the kitty flag is checked in the bytes sent |
| T4 | A key press shows within 50 ms (95th percentile) while the agent sends 10,000 updates per second, with 100,000 lines of history. | by hand with `fast` in the demo |
| T5 | Input taller than the screen keeps the cursor and status line visible, and at least 3 transcript rows where there is room. | tmux test |
| T6 | Below 20 columns or 5 rows, show a short message and recover when enlarged. | tmux test |
| T7 | Idle CPU use is under 1% of one core. | measured over 30 s |
| T8 | When scrolled up, the text on screen does not move because of new output or folding elsewhere. | test on the transcript view |
| T9 | Folding keeps the clicked line in place and never changes stored content. | test on the transcript view |

### Mouse, copying and fallback

| ID | Requirement | Check |
|---|---|---|
| M1 | Copied text is exactly the source text: wrapped lines joined, no marks or padding, wide characters and combining marks whole. | unit tests; tmux test through OSC 52 |
| M2 | Every mouse action has a keyboard equivalent. | review against the tables, one test each |
| M3 | Mouse input that is split, flooded or malformed never types into the prompt. | tmux test: 3,000 events in 100 byte chunks, and events in slow pieces |
| M4 | Mouse capture stays on through redraws, and yach never uses Shift with the mouse, so that the terminal's own selection works with it. | tmux flag test; by hand in patter and pitter |
| M5 | With no optional feature at all, every action still works. | tmux test with a terminal that answers no queries |
| M6 | With the kitty flag on, shortcuts work with Caps Lock and Num Lock on. | input test |
| M7 | `/save` and the exit summary contain nothing that was sanitized away on screen. | unit test |
| M8 | When the screen shows a subagent or a task, it says so and how to get back, at any size that shows a transcript. Prompts and questions still belong to the session. | tmux tests: running, ended, with a question, small windows |

### Agent connection

| ID | Requirement | Check |
|---|---|---|
| A1 | A full turn works with real goose: text, tool call, result, end. | recorded session, saved as a fixture |
| A2 | Cancel works during text, during a tool, and with a permission request open. | scripted agent, then goose by hand |
| A3 | If the agent crashes or hangs, the UI stays usable, says why, keeps typed text, and offers a restart. | scripted agent: exit, `SIGKILL`, silence |
| A4 | No agent processes remain after yach exits, including ones the agent started. | tests with a tool in another process group that ignores `SIGTERM` |
| A5 | No input from the agent can cause a panic. | mutated fixtures, 100,000 cases with a fixed seed |
| A6 | Unknown updates, fields and enum values are ignored and logged. | unit tests |
| A7 | A full pipe in either direction cannot deadlock yach. | scripted agent that stops reading, then floods |

### Safety

| ID | Requirement | Check |
|---|---|---|
| S1 | No control sequence from the agent reaches the terminal. | unit tests; tmux test with OSC 52, title, clear and cursor sequences |
| S2 | Nothing is approved without a deliberate key press, or without having been shown. | tests: type ahead, then a request arrives; type text with numbers while it is shown; a tiny window |
| S3 | Permission requests show the whole command and all paths, scrolling if needed. | test with a 200 line command |
| S4 | Logs are created with mode 0600. Message contents are logged only with `--log-protocol`. | unit test |

### Structure

| ID | Requirement | Check |
|---|---|---|
| X1 | Module imports follow section 3. | `tests/architecture.rs` |
| X2 | Every backend passes the shared contract tests. | `cargo test` |
| X3 | At most 20 crates in the normal dependency tree, 12 more with `tls`, and one copy of sl-console. | `tests/dependencies.rs` |
| X4 | Builds on the declared `rust-version` and on stable. | CI |
| X5 | `unsafe` appears only in `sys.rs`. | `unsafe_code = "deny"` lint, allowed there |

## 9. Milestones

A milestone is finished when all its exit conditions hold **and** the general
definition of done in `AGENTS.md` is met. Nothing is "done except for".

### 0. Scaffold

Repository, package, lints and CI on macOS and Linux.

- [x] sl-liner has what yach needs (pull request 25, `9c6002f`).
- [x] sl-console has what yach needs (pull request 7, `9812b36`).
- [x] fmt, clippy with warnings denied, tests and docs run in CI on 1.97 and
      stable, on macOS and Linux. (Format only on stable. Sometimes GitHub has no
      macOS machine for a run, then only the Linux ones count.)
- [x] X1, X3 and X5 are enforced by `cargo test`, and were seen to fail when
      broken.
- [x] X4 is enforced by CI.

### 1. ACP without a UI

`rpc`, `process`, `backend/acp`, a scripted fake agent, and
`yach --print "prompt"`, which streams the answer to stdout. It rejects
permission requests, since nobody is there to answer. The agent's command can be
given after `--`.

- [x] A1 with `--print`. Fixtures from real goose cover text, a tool call and a
      permission request.
- [x] A4, A5, A6, A7 and X2.

### 2. UI without an agent

Screen, transcript view with folding, editor, mouse, selection, clipboard, status
line and fallbacks, on the scripted backend. Can be built alongside milestone 1,
since they share only `model`. Build it in this order, each step usable:

1. Screen, editor, status line, input and signals.
2. Transcript view: wrapping, scrolling, following.
3. Folding, wheel and click.
4. Selection, clipboard and mouse capture on/off.

Exit conditions:

- [x] T1 to T9, M1 to M6 and S1, except the parts of M4 that need patter and
      pitter. T4 measured with 120,000 lines of history and 12,900 updates per
      second: 95% of the keys within 12.5 ms. T7: 0.02 s in 30 s.
- [x] Every status field and state is reachable from a script
      (`cargo run --example demo`).
- [ ] Tried by hand in patter, in pitter, and in one terminal without the kitty
      protocol (Terminal.app). (Done by the owner in pitter inside of patter.)

### 3. Usable with goose

Joins the two: permissions, cancel, queued prompts, restart, mode and model
selection, session list and load, input history, `/copy`, `/save` and the exit
summary.

- [x] A1, A2 and A3 through the UI; S2, S3 and S4; M7. A1 and A2 also by hand with
      goose 1.64.0: an edit, a cancel with a running command, `kill -9` and going on.
- [x] Loading an old goose session shows its history.
- [ ] You have used it for a day of real work, and what you found is fixed or
      written down.

### 4. Comfortable

Markdown, diffs, completion, vi mode, `/find`, config file, more than one agent
configured.

- [x] Markdown: headings, emphasis, lists, quotes, inline code and fenced code
      are styled while streaming. Anything else shows as plain text, unharmed.
- [x] `/find` reaches text inside folded blocks.
- [x] Diffs show line numbers and stay readable without color. `NO_COLOR` works.
      (Not for goose: its edits do not say which lines.)
- [x] A second ACP agent completes A1 without any agent-specific code in `ui` or
      `app`. By hand with opencode 2.5.1 and a local model.
- [x] A config error names the file, line and key.

### Later

Each gets its own design first. The one for 6 and 7, with a survey of what other
harnesses do, is in [HARNESS.md](HARNESS.md).

- **8. An ACP agent for editors**: `yach --acp`. Built, the design and its requirements (E1 to E8)
  are in [ACP.md](ACP.md).
- **5. ACP v2**, once goose supports it or v2 leaves preview.
- **6. MCP client** over stdio, on the same `rpc` and `process` code. Built, for
  yach's own agent. Other agents have their own configuration for servers.
- **7. Built-in harness:** a model loop, read/edit/shell tools, permission
  policy, sandbox, saved sessions. Built, steps 0 to 7 of its plan. The exit condition
  was: no changes in `ui`. It held for the first version, H1 lists what came after.

## 10. Testing

- **Unit tests** next to the code for `model`, decoding, sanitizing, wrapping.
- **Fake agent:** `examples/fake_agent.rs`, a real child process that follows a
  script: send this, wait, flood, stop reading, exit, ignore `SIGTERM`.
- **Fixtures:** real goose traffic with personal data removed. When goose
  changes, record again and review the difference.
- **Our own agent:** a scripted model server (`tests/common/model_server.rs`) and
  `examples/mcp_server.rs`. `examples/probe.rs` records what a real server sends.
- **yach as an agent:** `tests/serve.rs` plays an editor, and in `tests/contract.rs` the ACP
  backend drives `yach --acp`.
- **Demo agent:** `examples/demo.rs`, the interface with a scripted agent, to try
  it by hand and for the tmux tests.
- **tmux tests** for anything about what is on screen. tmux is required; a
  missing tmux fails the run, unless `YACH_NO_TMUX=1` is set, which prints what
  was skipped.
- **Unit tests of the editor** need a terminal too, since it asks for the size: each one runs
  itself again in tmux.
- **Real goose** is a manual check, since it needs a model. Results go in the
  pull request.

Tests run in parallel and need no network. The full suite should take under a
minute.

## 11. Risks

| Risk | Plan |
|---|---|
| Our own scrolling, folding and selection is the largest piece of the UI. | Milestone 2 builds it in four steps, each tested by itself. The view is plain data in, rows out, so most of it needs no terminal. |
| Long sessions get slow or large. | Only visible blocks are wrapped, heights are cached, output is capped. T4 measures it. |
| Terminals differ from tmux, and tmux tests do not cover the kitty protocol. | By hand in patter, pitter, Terminal.app and one Linux terminal before milestone 3 ends. |
| goose's real traffic differs from the specification. | Record it first in milestone 1. |
| ACP moves quickly; several additions landed this month. | Ignore the unknown, advertise only what we implement, keep version details in one module. |
| The two pull requests change before landing. | `Cargo.lock` pins commits. Update on purpose. |
