# yach: what its own agent may touch

Status: a draft for step 3 of [HARNESS.md](HARNESS.md). Section 1 is how it is now. Nothing of
sections 2 and 3 is built. What the owner decided is marked, the rest is a proposal.
Section 5 is empty until its examples were tried.

There are two different things here:

- **Built-in tools** (`read`, `write`, `edit`) run inside of yach. yach checks each path
  itself. Sections 1 and 2 are about them.
- **`shell`** can do whatever you can do. No rule for paths in this document holds for it: in
  `auto`, `cat ~/.ssh/id_ed25519` runs. What limits it is a sandbox around it, section 5.

## 1. Built-in tools now

The project is the directory where yach was started, with everything below it. Paths are
followed through links and `..` first, so what counts is where a file really is.

| Where | read | change, `ask` | change, `auto` |
|---|---|---|---|
| In the project | free | asks | free |
| `.env`, `.env.*` (not `.example`, `.sample`, `.template`) | asks | asks | asks |
| The directory for temporary files, `$TMPDIR` | free | free | free |
| `.git` in any place | as its place | refused | refused |
| yach's files with long output | free | asks | asks |
| Everything else, also the rest of `/tmp` | asks | asks | asks |

**Decided: `auto` asks too,** and does not refuse. A question there waits for 10 minutes, then it
counts as a no and the work goes on. After one without an answer the next ones are refused at
once, until the user does something in the session.

An answer can be for once, for this file, or for more until yach ends: reading everything, or
changing all files of the project. For changes outside of the project there is no "all".

What is not right yet:

- `read`, `write` and `edit` say whether a file outside exists, before you are asked. Accepted
  for now: a question for each file that is not there would be worse.
- Started in the home directory, the project is all of it, with `~/.ssh`. See section 2.

## 2. Built-in tools in step 3

### Places that are free to read, and ask before a change

| Place | Why |
|---|---|
| `~/.agents` | The place that agents share, with skills in `~/.agents/skills` |
| `~/.claude/skills` | Skills too, other clients read them for the same reason. Only this directory, see below. |
| Downloaded open source, see below | **Decided.** Models often need the source of a library |
| The rest of the repository, if yach was started in a directory of it | **Decided.** But not if the repository is the home directory or above it, as with dotfiles in git |
| yach's files with long output | Free already |
| `read` in the configuration | **Decided** |

**Collections of downloaded open source.** Only the directories with the source, since the ones
above them can have tokens or settings:

| | Directories |
|---|---|
| Rust | `registry/src` and `git/checkouts` in `$CARGO_HOME`, `toolchains` in `$RUSTUP_HOME` |
| Go | `$GOMODCACHE`, by default `~/go/pkg/mod` |
| Homebrew | `Cellar` and `include` in `/opt/homebrew`, `/usr/local` or `/home/linuxbrew/.linuxbrew`. Not `etc` and `var`. |
| Nix | `/nix/store`, every user of the machine can read it anyway |
| System | `/usr/include`, `/usr/share`, `/Library/Developer/CommandLineTools/SDKs` |

`node_modules` and Python's `.venv` are in the project most of the time. Java's are archives,
which `read` cannot open. Private packages are in some of these directories too, next to the
open ones: that is accepted.

**In the configuration (decided).** `write` includes reading. Both only in the user's own file,
never in one that comes with a project:

```json
"read": ["~/notes"],
"write": ["~/work/sl-liner"]
```

A directory in `write` is treated as the project is: a change asks in `ask`, and is free in
`auto`.

`.env` asks in these places too.

### Places that are not free, though they look like it

| Place | Why not |
|---|---|
| `~/.claude` as a whole | Has the history of prompts and pasted text |
| `~/.codex`, `~/.gemini`, `~/.pi`, `~/.config/goose`, `~/.config/opencode` | Other programs keep settings, logins or keys there |
| `~/.config/yach`, `~/.local/state/yach` | Settings, and sessions of other projects |
| `~/.cargo` as a whole | Can have the token for crates.io |
| `/tmp`, and the system's directory for temporary files | Files of other programs, and of other agents. yach has its own directory in there. |

### Temporary files

**Decided and built:** yach makes one directory when it starts, only for the user. Commands have
it as `TMPDIR`, the built-in tools understand `$TMPDIR/name`, and nothing in it asks. The rest of
`/tmp` is outside. At its end yach removes the directory only if it is empty.

### Inside of the project

- `.git` stays refused for changes.
- `.agents` asks before a change, in every mode. What is in there tells later sessions what to
  do, and later starts programs (`.agents/yach.json`). Free to read.
- `AGENTS.md` is a file like others: to change it is normal work.

### Starting in the home directory

If the project is the home directory or above it, nothing is free: every file asks. yach says
so at the start.

### Links

A place is free by where a file really is. A skill in `~/.agents/skills` that is a link to
somewhere else would ask. When yach reads the list of skills (step 5), the real directory of
each one becomes free to read as well.

### Answers for a directory

**Decided:** a question about reading outside has the answer "allow reading in this directory",
until yach ends. The directory is the root of the repository that the file is in, or else the
one with the file. It is never the home directory or above it, and it is named in the answer.

For a change outside, the answer is "add it as a project", section 3. So there is one way to
open a directory for changes, and the user sees which ones are open.

## 3. More than one project

Two needs, and both are wanted:

| | Add a project | Switch projects |
|---|---|---|
| For | A small change in a library, for the work here | Other work, with a context of its own |
| Context | The same one, with the other `AGENTS.md` added | A new or old session of that project |
| The model knows of both | yes | no, unless told |
| Agents | Only yach's own: others have their own rules | All of them |

**Decided:** all of it is under one command.

| Command | |
|---|---|
| `/project` | Lists the projects of this session, and where `back` goes |
| `/project add DIR` | Work in a second one as well |
| `/project remove DIR` | Undo that. Deletes no files, and says so. Never the first project. |
| `/project switch DIR` | Go to another one, with a context of its own |
| `/project back [TEXT]` | Return, and tell what was done |

### Add and remove

- Read and changes as in the first project, in every mode.
- Only the user adds one: with the command, with `write` in the configuration, or as an answer
  to a question. The model cannot.
- Its `AGENTS.md` comes as a new message, with the directory it is for. The start of the prompt
  stays the same, so the server keeps what it has read (H11).
- Commands start in the first project, as now. The model is told to use `cd` for the other.
- **Decided:** it is kept in the session, and there again after `--resume`, until it is removed.
  yach names the added projects at the start. The mode and other answers are not kept. If the
  directory is gone, yach says so and goes on without it.
- `remove` is written to the session too, so it stays removed. From then on the rules for other
  directories hold, and the sandbox leaves it out. The model is told. What it has read, with the
  other `AGENTS.md`, stays in the context: to take it out would change what the server has read
  already. For a clean context there is `/new`, which starts without added projects.
- One from `write` in the configuration can be removed for the session, and is there again in a
  new one.
- **The sandbox has to know it as well**, or `cargo test` in the second one fails. See section 5.

### Switch and back

What is there already: a session is written while it goes on, so there is nothing to save. It
belongs to its directory, and `/sessions all` goes to one in another directory.

What is missing:

- `switch` starts a new session there. If that directory has old ones, it shows them, with
  "new" first.
- `back` returns to where `switch` came from, also over several steps.
- **Coming back must be exact.** Now a session that is opened again is read from its file, and
  the mode and what was allowed are gone. That is right after a restart of yach, but a nuisance
  here. yach's own agent keeps the session open while the user is away, and `back` goes on with
  that one. With other agents it is loaded from them, as now.
- `back TEXT` sends the text as the next prompt, to tell the first session what was done.
  Later perhaps a summary by the model.
- Files may have changed in the meantime. That is covered: a change is refused until the model
  has read the file again.
- The status line shows the directory already. It also has to show that there is a way back.
- Only while no turn is running. Work that goes on in the background of another session is for
  later.

### Order

1. Step 3: `read` and `write`, the answers for a directory, `/project add` and `remove`, and
   the sandbox for several directories. They are the same rules, so they belong together.
2. Then `switch` and `back` as a small step of its own. It is in `app` and mostly apart from
   the sandbox.

## 4. What others do

From search results about their documentation on 2026-12-23, not from reading all of it:

- **Agent Skills** names `~/.agents/skills` and `.agents/skills` in the project as the places
  that clients share, and `.claude/skills` as one that some read too
  ([guide](https://agentskills.io/client-implementation/adding-skills-support)).
- **codex** keeps `.git`, `.agents`, `.codex` and `.aws` at the top of the project read-only
  ([permissions](https://developers.openai.com/codex/permissions)).
- **opencode** asks before it reads `.env`, and has a list of directories outside of the project
  ([permissions](https://opencode.ai/v2/docs/permissions/)). Its versions differ in whether
  other directories ask by default.

## 5. A sandbox for `shell`

Not built. The plan is in [HARNESS.md](HARNESS.md), section 4.5: a program that exists already,
in front of each command.

### What it is for

It stops accidents: a wrong `rm`, a script that writes where it should not, a build that changes
the home directory. It should do that as well as it can without any work by the user. It is
**not** for a model or a project that wants to do harm. The kernel is shared, most files can be
read, and there are ways out such as Unix sockets. For that, run all of yach in a virtual
machine, or at least in a container. The document has to say so at its start.

### Proposal: it works without a list

`"sandbox": true` takes what yach knows for this system: `sandbox-exec` on macOS, `bwrap` on
Linux. Those are the two examples below, which yach then has built in and tests in CI. A list is
for everything else. If the program is missing, commands fail with a text that says what to
install: they never run without it (H5).

### A shell of our own, with limits

An idea of the owner: the POSIX shell from sl-sh, with restrictions. Looked at on 2026-12-23. **It
cannot be the sandbox:**

- A shell decides what it opens itself, for `>` and `cd`, and which programs it starts. What a
  program does then, it does not see. `rm`, `cargo`, `python` and `git` are all programs, and
  they do nearly all of the work.
- To limit which programs start would be a list of names, which was decided against. And
  `python -c` or a build script does everything else anyway.
- Only the kernel can limit a program and what it starts. That is what both examples use, and it
  does not matter which shell runs in it.

What it could be good for, later and apart from this: it **reads** a command as a shell does.
So a question could show which programs start and which files `>` replaces, also in a long
command. That needs its parser alone (`posix/parse.rs` and `ast.rs`, 4,700 lines), and is a help
for the user, not a limit.

### Proposal: the form of the setting

A list inside of the list is repeated for each project. In it `{project}` is the directory and
`{n}` its number, from 1. `{tmp}` is the directory for temporary files. Nothing else is
needed for both systems:

```json
"sandbox": ["bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
            "--bind", "{tmp}", "{tmp}", ["--bind", "{project}", "{project}"],
            "--unshare-net", "--unshare-pid", "--die-with-parent", "--"]
```

```json
"sandbox": ["sandbox-exec", ["-D", "PROJECT_{n}={project}"], "-D", "TMP={tmp}",
            "-f", "/Users/me/.config/yach/yach.sb"]
```

The profile for macOS names a few numbers, and leaves out those that are not there:

```
(version 1)
(allow default)
(deny network*)
(deny file-write*)
(allow file-write* (subpath (param "TMP")))
(allow file-write* (subpath (param "PROJECT_1")) (literal "/dev/null") (literal "/dev/tty"))
(if (param "PROJECT_2") (allow file-write* (subpath (param "PROJECT_2"))))
(if (param "PROJECT_3") (allow file-write* (subpath (param "PROJECT_3"))))
```

### What was tried

By hand on 2026-12-23, without yach, with small commands in two projects: bubblewrap 0.13.1 on
Arch Linux, and `sandbox-exec` on macOS 15.

| | Linux | macOS |
|---|---|---|
| Write in both projects | works | works |
| Write in another directory, also through a link in a project | refused | refused |
| Write in the second project when it was not added | not tried | refused |
| Network | none | none |
| A file in `{tmp}` is there for the next command | yes | not tried |
| A file elsewhere in `/tmp` is there for the next command | **no, it is lost** | not tried |
| Connect to a Unix socket outside of the projects | **works** | not tried |
| Exit code of the command | kept | kept |
| **Read any file, secrets too** | **works** | **works** |

### To solve before these are examples to copy

- Reading secrets: hide `~/.ssh` and the like, or show only what is needed.
- **Unix sockets are a way out.** A read-only file system and `--unshare-net` do not stop a
  command from connecting to one. With the socket of tmux or docker it could start programs
  outside. The empty `/tmp` hides those in there, but not the ones in `/run`.
- With that empty `/tmp`, a file in `/tmp/name` is gone after the command, and `read` does not
  find it. With all of `/tmp` shared it works, but the sockets are there again. Proposed: keep it
  empty, and tell the model to use `$TMPDIR`.
- Real work: `cargo test` writes to `~/.cargo` and needs the network for new crates. Some
  programs on macOS may not follow `TMPDIR`.
- `.git/hooks` in a project can be written by a command, and runs later outside of the sandbox.
- `sandbox-exec` is marked as deprecated by Apple, though it works.
- What happens when a command runs out of time or yach is killed.
