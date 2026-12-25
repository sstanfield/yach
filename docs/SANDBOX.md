# yach: what its own agent may touch

Status: built, except `/project switch` and `back` in section 3. What the owner decided is
marked. This is about yach's own agent. Others, such as goose, have their own rules.

**In short, without any configuration:**

- The model can **read** the project and some known places. For everything else `read` asks.
- It asks before it **changes** a file. In the modes `edit` and `auto` it does not ask in the project.
- **Commands** ask too, except in `auto`. They run in a sandbox, if the system has one: they can
  change only the project, temporary files and caches. They **can read all of your files** and use
  the network.
- `/sandbox offline` takes the network away, `/sandbox off` the sandbox. [Your own
  programs](#another-program) can be the sandbox too.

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
| The directory for temporary files, `$TMPDIR` | free | free | free | free |
| Places of section 2, and yach's files with long output | free | refused | asks | asks |
| Everything else, also the rest of `/tmp` | asks | refused | asks | asks |

**Decided: `auto` asks too,** and does not refuse. A question there waits for 10 minutes, then it
counts as a no and the work goes on. After one without an answer the next ones are refused at
once, until the user does something in the session.

An answer can be for once, or for more in this session: reading a directory or everything, one file,
or all files of the projects. "Everything" includes `.env` files. `/new`, a restart or opening the
session again ends that. For changes outside of them there is no "all".

`grep` and `find` ask as `read` does for the place where they start. They do not follow links, and
`grep` leaves out `.env` and its kind. They run `rg`, `git`, or `grep` and `find` with arguments that yach
makes, in the sandbox if there is one.

Accepted for now: `read`, `write` and `edit` say whether a file outside exists, before you are
asked. A question for each file that is not there would be worse.

**Without a sandbox** there is `/shell off`, or `shell: off` in the configuration. Then the model
has the built-in tools without `shell`, and for those this table is all that they can do.
Your own `tools` and MCP servers stay, and mostly yach cannot check what they do, see
[CONFIG.md](CONFIG.md). Commands that run in the background already go on,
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

A directory in `write` has the rules of a project, for the tools and for the sandbox. The model is told about it when a
session starts, with its `AGENTS.md` and skills, as with `/project add`. One in `write` cannot be the home directory or above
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
it as `TMPDIR`, the built-in tools understand `$TMPDIR/name`, and nothing in it asks except for `.env` and `.agents`. The rest of
`/tmp` is outside. At its end yach removes the directory only if it is empty.

A helper that only reads writes in there too, and nowhere else.

### Copies for helpers

A [helper that writes](CONFIG.md#helpers-that-write) has a copy of the project, which is the only project for its tools and
commands. The real one is free to read for it. Its commands cannot change the `.git` of the repository, not even the index: a worktree
shares it with the project. yach takes the changes from the files. It runs git for that outside of
the sandbox, without hooks, and never lets it work in a repository that the helper has put into the copy. What
comes into the project obeys the rules below, and is checked again there: a link that is
on the way, `.agents`, `.env` and `.git` stay out.

### Inside of the project

- `.git` stays refused for changes.
- `write` and `edit` ask before a change in `.agents`, or where it or a link in it or in its `skills`
  leads to (not if that is around the project), also in
  `edit` and `auto`, and refuse it in `plan`. Commands cannot change it in the sandbox, see section 5. What is in
  there tells later sessions what to do, and can start programs (`.agents/yach.yaml`). Free to read.
- `AGENTS.md` is a file like others: to change it is normal work.

### Starting in the home directory

If the project is the home directory or above it, it does not count as one: its files ask. The places
above, `$TMPDIR` and directories of the configuration stay free. yach says so at the start.

### Links

A place is free by where a file really is. A skill in `~/.agents/skills` or `~/.claude/skills` can
be a link to somewhere else: when a session starts, the real directory of each one becomes free to
read as well. Not for the skills of a project: with a link it could open anything.

`AGENTS.md` or `CLAUDE.md` of a project is given to the model without a question. If it is
a link it has to lead to a file in the same repository, or one that `read` may read without a question.
Else it is not used, and yach says so. The same goes for the file of a skill.

### Answers for a directory

**Decided:** a question about reading outside has the answer "Allow to read all of DIR",
for this session. The directory is the root of the repository that the file is in, or else the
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
- Commands start in the first project, and the model is told so.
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
| change the projects, and the `.git` of the repository that they are in | yes | yes | yes |
| change `$TMPDIR` and caches | yes | yes | yes |
| change `.git/hooks` and `.git/config`: git runs what is there later, outside | no | no | yes |
| change `.agents` of a project: it tells later sessions what to do | no | no | yes |
| change anything else, also `/tmp` | no | no | yes |
| use the network | yes | no | yes |
| read any file, secrets too | **yes** | **yes** | yes |

- `/sandbox` shows and changes it, for this session and from the next command on. The status line
  has it too, and a click there does the same.
- **A `.git` that is a file** leads to a repository somewhere else. That is free only if it is a
  worktree or a submodule that says itself that it belongs to this directory. For another one, such
  as after `git init --separate-git-dir`, or where `.git` is a link, put the real directory in
  `write`. Then commands can change its `hooks` and `config` too.
- On macOS a command cannot open the terminal that yach runs in: it could draw over a question, or
  read what you type. It can open your other ones, and in tmux and its kind also the one around it.
- `sandbox: on`, `offline`, `off` or the name of your own in the configuration is what a session
  starts with.
- On Linux it needs the package `bubblewrap`. Ubuntu since 24.04 may also forbid what it does, see
  its AppArmor setting `kernel.apparmor_restrict_unprivileged_userns`. The warning has the reason.
- **Caches** are what tools have downloaded or built: `registry`, `git` and the locks of cargo in `$CARGO_HOME`,
  `$XDG_CACHE_HOME` (`~/.cache`), `$GOMODCACHE` (`~/go/pkg`), `~/.npm` and `~/Library/Caches`. Not
  `~/.cargo/bin`: what is in there runs later. So `cargo install` fails.
- Started in the home directory or above it, commands can change only `$TMPDIR` and caches.
- **`.git/config` cannot be changed** (decided, to try it). With `core.fsmonitor` or
  `core.hooksPath` in it git starts a program. `commit`, `switch`, `fetch`, `gc` and `push` work.
  `git config` and `git remote add` fail. `git push -u` pushes and `git switch` switches, but
  which branch it belongs to is not saved, and git says so. For those: do it yourself with
  `!git ...`, or `/sandbox off`.
- **`.agents` cannot be changed.** If it is in the repository and differs between two branches, `git
  switch` and `git pull` fail on it. Then do it yourself with `!git ...`, or `/sandbox off`.
- **What you run yourself with `!` is outside of the sandbox.** Only what you type in the interface
  counts for that, never a text from the model, a file or `yach --print`.
- If a command fails and it looks like the sandbox, the model is told what the limits are.
- **MCP servers and commands of the configuration** run in it too, unless their entry says
  `sandbox: false`. A server starts again at its next call when the sandbox or the list of
  projects has changed. One that a project brings does not run without a sandbox.
- With it, commands are not told about the tmux or pitter of the user. They could start programs in there.

Known limits:

- Only the repository of a project itself has its hooks and `config` protected. Submodules, and
  repositories that commands make or that are further down, do not.
- **`.git/hooks` and `.git/config` are protected from accidents, not from a trick.** A command can
  rename `.git`, change what is in it, and put it back: tried, on macOS that works, on Linux with a
  copy. On Linux only what exists is protected: without a `hooks` directory a command can make one.
- `.agents` is protected at the top of a project, not further down. On Linux only if it is there: else a
  command can make one.
- If `.agents`, something right in it or in its `skills`, or `.git/hooks` is a link, what it leads to is
  protected too. On Linux a command can
  still replace the link itself.
- The directories of caches themselves cannot be deleted, renamed or replaced, only what is in them. One that
  is not there yet can be made as a link on macOS. If that leads to your home directory, yach does not open it.
- On Linux a cache can be changed only if its directory is there. The first `npm install` for example
  cannot make `~/.npm`.
- **Reading secrets.** To hide `~/.ssh` would break `git push` over ssh, so it is not hidden. The
  examples below do that.
- **Unix sockets are a way out.** With the socket of docker a command can start programs outside.
- **`/tmp` cannot be changed.** An empty one for each command was tried on Linux: what a command
  leaves in there is gone without a word for the next one. An error is better.
- No sandbox starts inside of another one, so programs that use one themselves fail on macOS.
  `swift build` is one. With `--disable-sandbox` it still wants to write to the system's directory for temporary
  files, whatever `$TMPDIR` says. `swiftc` and clang work: yach sets `CLANG_MODULE_CACHE_PATH` to a place in
  `~/Library/Caches`, unless you have one.
- Programs of macOS that belong to root and have special rights do not start in it, such as `sudo`.
  `ps` is an exception that yach makes: it runs outside, since it only looks.
- `sandbox-exec` is marked as deprecated by Apple, though it works.

### Another program

You can use your own programs instead: another sandbox, a container, a script. Give each a name in
`sandboxes`. `/sandbox NAME` takes it for a session, and `sandbox: NAME` says what a session
starts with. `on`, `offline` and `off` are always there too.

The value is a list with a program and its arguments. yach puts it in front of every command, and
`sh -c COMMAND` follows. So a program has to run what comes after its own arguments, in the
directory where it was started, with the same environment, and give back its exit code.

| In the list | Stands for |
|---|---|
| `{cwd}` | The directory of the session |
| `{tmp}` | The directory for temporary files, `$TMPDIR` |
| `{home}`, or `~/` at the start of a word | Your home directory |
| `[..., "{project}", ...]` | A list inside of the list is there once for each directory. `{project}`: all projects, and the `.git` of their repository if that is outside of them |
| `[..., "{cache}", ...]` | The caches from above. Not all of them have to exist. |
| `[..., "{protected}", ...]` | `hooks`, `config` and `config.worktree` of these git repositories, and `.agents` of the projects. Not all of them have to exist. |
| `{n}` | In such a list: the number of the directory, from 1 |

The quotes are needed: `{` means something in YAML.

**Example for Linux.** The same as `on`, but commands cannot see `~/.ssh`. That directory has to be
there, else `bwrap` refuses and nothing runs:

```yaml
# Linux
sandbox: strict
sandboxes:
  strict: [bwrap, --ro-bind, /, /, --dev, /dev, --proc, /proc, --unshare-pid, --die-with-parent,
           --tmpfs, ~/.ssh,
           --bind, "{tmp}", "{tmp}",
           [--bind, "{project}", "{project}"],
           [--bind-try, "{cache}", "{cache}"],
           [--ro-bind-try, "{protected}", "{protected}"],
           --]
```

For one without the network as well, add another name with `--unshare-net` before the `--`.

**Example for macOS.** The same, with the rules in a file `~/.config/yach/strict.sb`:

```scheme
(version 1)
(allow default)
(deny file-write*)
(allow file-write* (subpath "/dev") (subpath (param "TMP")))
; No terminals. Programs cannot make their own with this either.
(deny file-read-data file-write* (regex #"^/dev/ttys[0-9]+$"))
; A rule for each PROJECT1, PROJECT2 and so on that there is. The last rule that fits counts.
(define (each name rule)
  (let next ((n 1))
    (let ((dir (param (string-append name (number->string n)))))
      (if dir (begin (rule dir) (next (+ n 1)))))))
(each "PROJECT" (lambda (dir) (allow file-write* (subpath dir))))
(each "CACHE" (lambda (dir) (allow file-write* (subpath dir))))
(each "PROTECTED" (lambda (dir) (deny file-write* (subpath dir))))
(deny file-read* file-write* (subpath (string-append (param "HOME") "/.ssh")))
; Without the network: (deny network*)
```

```yaml
# macOS
sandbox: strict
sandboxes:
  strict: [/usr/bin/sandbox-exec, -D, "HOME={home}", -D, "TMP={tmp}",
           [-D, "PROJECT{n}={project}"], [-D, "CACHE{n}={cache}"],
           [-D, "PROTECTED{n}={protected}"],
           -f, ~/.config/yach/strict.sb]
```

**A container** (this one was not tried). It has only what the image has, and the environment has
to be passed on. `--init` lets yach stop a command:

```yaml
sandboxes:
  docker: [docker, run, --rm, -i, --init, --user, "1000:1000", -e, TMPDIR, -w, "{cwd}",
           -v, "{tmp}:{tmp}", [-v, "{project}:{project}"], rust:latest]
```

**What yach does not do for your own program:**

- It cannot tell what the program allows. `/sandbox` says only which one runs. Whether the network
  is there and `.git/config` is protected is up to you.
- It does not try the program when it starts, only whether it is there. If it is not, yach says so
  and no command runs. If it fails later, the command fails.
- `grep`, `find`, your `tools` and MCP servers start with it too. In a container the image needs `rg`
  or `git` at the same path as your machine, if you have them. For a tool or a server there is
  `sandbox: false`.
- `read`, `write` and `edit` do not go through it. They are part of yach, and section 1 holds.

A list directly at `sandbox:` works as well. That one is called `own`.

### How it was checked

A test in `sandbox.rs` runs commands in the real one, on macOS and on Linux, and in CI on both:
writing inside and outside of the project, through a link, to a hook, to `.git/config` and to `/tmp`, reading
outside, git, the network with and without, exit codes, and that nothing stays behind after a
limit. The two examples for your own program are taken from this document and run by
`the_examples_of_sandboxes` in `tests/harness.rs`, each on its system. By hand on 2026-12-23, macOS 15: a local model ran `cargo test` of yach in it, with all
tests and without a question, and could not write to the home directory.
