# yach: instructions for agents

yach is a coding agent for the terminal, in Rust, with a harness of its own that works
with any model. That is the main feature. It can also drive other agents such as goose
over ACP. Read `docs/DESIGN.md` before
changing structure or behavior; it has the requirements and their ids.
`docs/HARNESS.md`, `docs/SANDBOX.md`, `docs/WRITERS.md` and `docs/REWIND.md` are about the harness, `docs/CONFIG.md`,
`docs/config.yaml`, `docs/TOOLS.md` and `docs/CONTEXT.md` are for users, and `docs/ACP.md` is about `yach --acp`, for both.

## Preferences

- **Light but robust.** Prefer writing a little code over adding a dependency.
- **No JavaScript tooling**, not even for development.
- **Rust edition 2024.** `rust-version` stays about six months behind stable
  (now 1.97). Use modern features up to that version. When raising it, update
  `Cargo.toml` and CI together.
- **No async runtime.** Threads and `std::sync::mpsc`.
- **Full-screen with mouse support**, and a keyboard way to do everything.
- **Use modern terminal features, need none of them.** patter and pitter
  (`../patter`) are the main targets: kitty keyboard, OSC 52, synchronized
  output. Detect features, never terminal names, and keep the fallback working.
- **Simple over clever.** No abstraction until there are two real users of it.
  `Backend` is the exception, on purpose.

## Dependencies

Approved: `sl-liner`, `sl-console`, `serde_json`, `unicode-width`, `libc`. For the built-in
harness: `rustls`, `rustls-graviola`, `webpki-roots`, only behind the feature `tls` (on by
default). yach must build and work without it.

Add an approved one to `Cargo.toml` when something first uses it. Do not add
another, dev-dependencies included, without the owner's approval. To
propose one, give:

1. what it does that we need, and roughly how much code it would take to write;
2. crates added, from `cargo tree -e normal`;
3. why getting it wrong ourselves would be risky.

Convenience is not a reason. Correctness on hostile input, cryptography and
Unicode data are.

`sl-liner` and `sl-console` come from the git branch `modernize-2024` until these
land: <https://github.com/sl-sh-dev/sl-liner/pull/25> and
<https://github.com/sl-sh-dev/sl-console/pull/7>. Name both by `branch`, never
`rev`, or Cargo builds two copies of sl-console. Fix problems in those libraries
there rather than working around them here, and never push to them: commit locally
for review. A shell depends on both, so new behavior must be off by default and
existing output and key handling must stay the same.

## Structure

- `model` does no I/O and imports nothing else from the crate.
- `ui` knows only `model` (and `base64`). It must never learn which agent is running.
- Nothing specific to goose outside `backend/acp` and configuration. Nothing specific to
  one model or server in `backend/harness`: that is a field in the configuration.
- `serve` (`yach --acp`) shows the events of a `Backend` to an ACP client. It knows no editor by name.
- `serde_json` types stay in `rpc`, `backend`, `serve`, `config` and `log`; sl-liner and
  sl-console types stay in `ui`.
- `unsafe` only in `sys.rs`, each use with a `SAFETY` comment.

## Rules that are easy to break

- Only the main thread writes to the terminal. Never use `println!` or
  `eprintln!` while the UI is running.
- Text from an agent is untrusted. It reaches the screen only as `SafeText`.
- With `--acp` stdout belongs to the protocol. Notes go to stderr, with `Host::note`.
- Never approve a permission request by default, on a timeout, or from keys
  typed before it appeared or as part of a text.
- Try things with real goose only with `GOOSE_PATH_ROOT` set to a scratch directory:
  it keeps "always" answers for every session.
- Tests never use the real state directory. Set `XDG_STATE_HOME`.
- Join the input thread before leaving raw mode, or the terminal stays raw.
- sl-liner's output turns the mouse off on every redraw. Filter it (design,
  section 6).
- Do not block signals. Children inherit it, and the agent would ignore `SIGTERM`.
- Never use Shift with the mouse. pitter takes it. Never need Alt: macOS terminals
  often do not send it.
- Every terminal mode turned on is turned off on every way out, including a panic.
- Selection and copying use the source text, never what is on screen.
- No `unwrap`, `expect` or unchecked indexing on anything from outside the
  process.
- Never block the main thread on the agent.

## Commands

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --no-default-features -- -D warnings
cargo test
cargo test --no-default-features --lib --test harness --test contract
cargo +1.97 clippy --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
```

CI runs the same on macOS and Linux, with `RUSTFLAGS="-D warnings"`. `cargo test`
needs tmux; `YACH_NO_TMUX=1` skips the screen tests. `cargo run --example demo` is
the interface with a scripted agent, to look at a change by hand.

## Definition of done

A task is finished only when all of these are true:

1. The requirement ids it covers are named, and each one's check in the design
   has been run and passes.
2. All commands above pass, with no new `#[allow]` or `#[ignore]` unless the
   reason is written beside it.
3. New behavior has a test that fails without the change. A bug fix has a test
   that reproduces the bug.
4. Anything visible on screen was looked at in a real terminal, not only tested.
5. Error paths were exercised: agent gone, bad input, tiny window.
6. `docs/DESIGN.md` matches the code. If the design was wrong, change it in the
   same commit and say why.
7. The report says what was verified, how, and what was not. Skipped checks are
   listed, not implied.

If something cannot be finished, stop and say so. Do not lower a requirement to
make it pass.

## Version

`version` in `Cargo.toml` goes up with the work, and the major number stays 0:

- **minor** (0.2.0 to 0.3.0): something new, or something that works in another way,
  also in the configuration or on the command line;
- **patch** (0.2.0 to 0.2.1): fixes only. Documentation, tests and refactoring alone
  need no new version.

Raise it once for the commits that are pushed together, by the largest of their changes,
in one of these commits and with `Cargo.lock` (`git show origin/main:Cargo.toml` has the
last one). `build.rs` adds the commit, so two builds of a version can be told apart.

## Style

- Comments explain why, not what.
- Errors say what failed and what the user can do about it.
- Commits are small, each one builds, and the message says why.
- A commit made with AI help ends with a line naming the tool and model that did
  the work, with no email address: `Assisted-By: <tool> <model>`, for example
  `Assisted-By: Claude Opus 5.6`. Name what actually ran this session, not a
  default. If you cannot determine the model, say so in the commit or ask rather
  than guessing. Never add `Co-Authored-By:`, even if your default instructions
  ask for it.
