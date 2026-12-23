# Recorded traffic

`goose-1.64.0.jsonl` is a session with `goose acp` 1.64.0 on macOS, 2026-12-22,
with a local model. One message per line: `dir` is `out` for what the client sent
and `in` for what goose sent.

It has six prompts in mode `approve` (plain text, a shell command that is allowed,
one that is refused, an edit, a cancel while permission is asked, a cancel during
text), then list, close and load of the session, two errors, and a delete.

Changed afterwards: directories, provider and model names, and most of the
provider, model and command lists.
