# yach: what its own agent may touch

Status: built, except `/project switch` and `back` in section 3. What the owner decided is
marked.

There are two different things here:

- **Built-in tools** (`read`, `write`, `edit`, `grep`, `find`) take paths that yach checks
  itself, before it does anything. Sections 1 and 2 are about them.
- **`shell`** can do whatever you can do, except for the sandbox. No rule for paths in this document holds for it: in
  `auto`, `cat ~/.ssh/id_ed25519` runs. What limits it is a sandbox around it, section 5.

## 1. Built-in tools

A project is the directory where yach was started, with everything below it, and each one that
was added (section 3). Paths are followed through links and `..` first, so what counts is where a
file really is. The first line that fits counts:

| Where | read | change in `plan` | `ask` | `edit`, `auto` |
|---|---|---|---|---|
| `.git` in any place | as its place | refused | refused | refused |
| `.env`, `.env.*` (not `.example`, `.sample`, `.template`) | asks | refused | asks | asks |
| `.agents` in a project | free | refused | asks | asks |
| In a project | free | refused | asks | free |
| The directory for temporary files, `$TMPDIR` | free | refused | free | free |
| Places of section 2, and yach's files with long output | free | refused | asks | asks |
| Everything else, also the rest of `/tmp` | asks | refused | asks | asks |

**Decided: `auto` asks too,** and does not refuse. A question there waits for 10 minutes, then it
counts as a no and the work goes on. After one without an answer the next ones are refused at
once, until the user does something in the session.

An answer can be for once, or for more until yach ends: reading a directory or everything, one
file, or all files of the projects. For changes outside of them there is no "all".

`grep` and `find` ask as `read` does for the place where they start. They do not follow links, and
`grep` leaves out `.env` and its kind. They run `rg`, `git` or `grep` with arguments that yach
makes, in the sandbox if there is one.

Accepted for now: `read`, `write` and `edit` say whether a file outside exists, before you are
asked. A question for each file that is not there would be worse.

**Without a sandbox** there is `/shell off`, or `shell: off` in the configuration. Then the model
has only the built-in tools, and this table is all that it can do. Commands that are tools in your
configuration stay, see [CONFIG.md](CONFIG.md). Commands that run in the background already go on,
`/jobs` shows them. They also keep the sandbox that they were started with.

## 2. The rules for places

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

```yaml
read: [~/notes]
write: [~/work/sl-liner]
```

A directory in `write` is a project as the first one is. It cannot be the home directory or above
it.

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

A place is free by where a file really is. A skill in `~/.agents/skills` or `~/.claude/skills` can
be a link to somewhere else: when a session starts, the real directory of each one becomes free to
read as well. Not for the skills of a project: with a link it could open anything.

### Answers for a directory

**Decided:** a question about reading outside has the answer "Allow to read all of DIR",
until yach ends. The directory is the root of the repository that the file is in, or else the
one with the file. It is never the home directory or above it: then there is no such answer, and
none for a file with passwords either.

For a change outside, the answer is "Add DIR as a project", section 3. So there is one way to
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
| `/project` | Lists the projects of this session, later also where `back` goes |
| `/project add DIR` | Work in a second one as well |
| `/project remove DIR` | Undo that. Deletes no files, and says so. Never the first project. |
| `/project switch DIR` | *Not built.* Go to another one, with a context of its own |
| `/project back [TEXT]` | *Not built.* Return, and tell what was done |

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
- The sandbox knows it as well, from the next command on.
- While a turn runs, `/project` waits for its end, as a prompt does.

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

1. Done in step 3: `read` and `write`, the answers for a directory, `/project add` and `remove`,
   and the sandbox for several directories. They are the same rules, so they belong together.
2. Next `switch` and `back` as a small step of its own. It is in `app` and mostly apart from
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

**It stops accidents:** a wrong `rm`, a script that writes where it should not, a build that changes
the home directory. It does that without any work by the user. It is **not** for a model or a
project that wants to do harm: the kernel is shared, most files can be read, and there are ways
out such as Unix sockets. For that, run all of yach in a virtual machine, or at least in a
container.

### What is there

Every command of `shell` starts with a program of the system in front: `sandbox-exec` on macOS,
`bwrap` (bubblewrap) on Linux. **On by default**, in every mode. If the system has none, or
forbids it, yach says so at the start and goes on without one. Who asked for it in the
configuration gets no command without it.

| A command can | `on` | `offline` | `off` |
|---|---|---|---|
| change the projects, and the git repositories that they are in | yes | yes | yes |
| change `$TMPDIR` and caches | yes | yes | yes |
| change `.git/hooks` and `.git/config`: git runs what is there later, outside | no | no | yes |
| change anything else, also `/tmp` | no | no | yes |
| use the network | yes | no | yes |
| read any file, secrets too | **yes** | **yes** | yes |

- `/sandbox` shows and changes it, for this session and from the next command on. The status line
  has it too, and a click there does the same.
- `sandbox: on`, `offline` or `off` in the configuration is what a session starts with.
- **Caches** are what tools have downloaded or built: `registry` and `git` in `$CARGO_HOME`,
  `$XDG_CACHE_HOME` (`~/.cache`), `$GOMODCACHE` (`~/go/pkg`), `~/.npm` and `~/Library/Caches`. Not
  `~/.cargo/bin`: what is in there runs later. So `cargo install` fails.
- Started in the home directory or above it, commands can change only `$TMPDIR` and caches.
- **`.git/config` cannot be changed** (decided, to try it). With `core.fsmonitor` or
  `core.hooksPath` in it git starts a program. `commit`, `switch`, `fetch`, `gc` and `push` work.
  `git config` and `git remote add` fail. `git push -u` pushes and `git switch` switches, but
  which branch it belongs to is not saved, and git says so. For those: `/sandbox off`, or do it
  yourself.
- If a command fails and it looks like the sandbox, the model is told what the limits are.
- **MCP servers and commands of the configuration** run in it too, unless their entry says
  `sandbox: false`. A server starts again at its next call when the sandbox or the list of
  projects has changed. One that a project brings does not run without a sandbox.
- With it, commands do not see the tmux of the user. They could start programs in there.

Known limits:

- Only the repository of a project itself has its hooks and `config` protected. Submodules, and
  repositories that commands make or that are further down, do not.
- **Reading secrets.** To hide `~/.ssh` would break `git push`. Open: a list of places to hide.
- **Unix sockets are a way out.** With the socket of docker a command can start programs outside.
- **`/tmp` cannot be changed.** An empty one for each command was tried on Linux: what a command
  leaves in there is gone without a word for the next one. An error is better.
- No sandbox starts inside of another one. So programs that use one themselves fail on macOS, such
  as `swift build` without `--disable-sandbox`.
- Programs of macOS that belong to root and have special rights do not start in it, such as `sudo`.
  `ps` is an exception that yach makes: it runs outside, since it only looks.
- `sandbox-exec` is marked as deprecated by Apple, though it works.

### Another program

A list is a command that is put in front instead. A list inside of the list is repeated for each
directory that the work is in. In it `{project}` is the directory and `{n}` its number, from 1.
`{tmp}` is the directory for temporary files.

```yaml
sandbox: [bwrap, --ro-bind, /, /, --dev, /dev, --proc, /proc,
          --bind, "{tmp}", "{tmp}", [--bind, "{project}", "{project}"], --]
```

`sh -c COMMAND` follows. yach knows nothing about the program, so there is no `offline` then. If
it does not start, the command fails.

### How it was checked

A test in `sandbox.rs` runs commands in the real one, on macOS and on Linux, and in CI on both:
writing inside and outside of the project, through a link, to a hook, to `.git/config` and to `/tmp`, reading
outside, git, the network with and without, exit codes, and that nothing stays behind after a
limit. By hand on 2026-12-23, macOS 15: a local model ran `cargo test` of yach in it, with all
tests and without a question, and could not write to the home directory.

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
