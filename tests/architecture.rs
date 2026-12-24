//! Which module may use which (X1) and where unsafe code may be (X5), see
//! docs/DESIGN.md section 3.
//!
//! This reads the source as text, it does not know macros or `use` aliases. That
//! is enough to catch a mistake, it is not meant to stop someone.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::fs;
use std::path::{Path, PathBuf};

/// The modules of the crate and what each may use from it. A new module needs a
/// line here.
const MODULES: &[(&str, &[&str])] = &[
    ("app", &["*"]),
    ("backend", &["base64", "clock", "model", "process", "rpc"]),
    ("base64", &[]),
    ("cli", &[]),
    ("clock", &["sys"]),
    ("config", &[]),
    ("lib", &[]),
    ("log", &["clock"]),
    ("main", &["*"]),
    ("model", &[]),
    ("process", &["sys"]),
    ("rpc", &["sys"]),
    ("serve", &["backend", "model", "rpc", "sys"]),
    ("sys", &[]),
    ("ui", &["base64", "model"]),
];

/// The dependencies and the modules that may use them.
const CRATES: &[(&str, &[&str])] = &[
    ("libc", &["sys"]),
    ("rustls", &["backend"]),
    ("rustls_graviola", &["backend"]),
    ("serde_json", &["backend", "config", "log", "rpc", "serve"]),
    ("sl_console", &["ui"]),
    ("sl_liner", &["ui"]),
    ("unicode_width", &["ui"]),
    ("webpki_roots", &["backend"]),
];

/// Kinds of agents. None of them may use another one.
const BACKENDS: &[&str] = &["acp", "harness", "script"];

/// The only module with unsafe code.
const UNSAFE_MODULE: &str = "sys";

fn lookup(
    table: &[(&str, &'static [&'static str])],
    name: &str,
) -> Option<&'static [&'static str]> {
    table.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

/// Remove line comments, they may name anything.
fn without_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// What follows each use of word (a whole identifier) in code.
fn after_word<'a>(code: &'a str, word: &str) -> Vec<&'a str> {
    code.match_indices(word)
        .filter(|(at, _)| !code[..*at].ends_with(is_ident))
        .map(|(at, _)| &code[at + word.len()..])
        .filter(|rest| !rest.starts_with(is_ident))
        .collect()
}

/// The names right after each `root::`, also in a group: a and b for
/// `root::{a::x, b}`.
fn names_under(code: &str, root: &str) -> Vec<String> {
    let mut names = Vec::new();
    for rest in after_word(code, root) {
        let Some(rest) = rest.trim_start().strip_prefix("::") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(group) = rest.strip_prefix('{') else {
            names.push(rest.chars().take_while(|c| is_ident(*c)).collect());
            continue;
        };
        let (mut depth, mut name, mut at_start) = (0, String::new(), true);
        for c in group.chars() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => break,
                '}' => depth -= 1,
                ',' if depth == 0 => {
                    names.push(std::mem::take(&mut name));
                    at_start = true;
                }
                c if at_start && is_ident(c) => name.push(c),
                c if c.is_whitespace() && name.is_empty() => {}
                _ => at_start = false,
            }
        }
        names.push(name);
    }
    names.retain(|n| !n.is_empty());
    names
}

/// Everything wrong with one file. path is relative to src.
fn problems(path: &Path, source: &str) -> Vec<String> {
    let first = path.components().next().unwrap();
    let module = Path::new(first.as_os_str()).file_stem().unwrap();
    let module = module.to_str().unwrap();
    let Some(allowed) = lookup(MODULES, module) else {
        return vec![format!("module {module} is not in tests/architecture.rs")];
    };
    let code = without_comments(source);
    let mut problems = Vec::new();

    let mut used = names_under(&code, "crate");
    if module == "main" {
        used.extend(names_under(&code, "yach"));
    }
    // From the top level super is the crate as well. Deeper, only a chain of
    // them gets there, nobody needs that.
    if path.components().count() == 1 || path.ends_with("mod.rs") {
        let modules = names_under(&code, "super").into_iter();
        used.extend(modules.filter(|name| lookup(MODULES, name).is_some()));
    }
    if names_under(&code, "super").iter().any(|n| n == "super") {
        problems.push("super::super, use crate:: instead".into());
    }
    for name in used {
        if lookup(MODULES, &name).is_none() {
            problems.push(format!("crate::{name} is not a known module"));
        } else if name != module && !allowed.contains(&"*") && !allowed.contains(&name.as_str()) {
            problems.push(format!("{module} may not use {name}"));
        }
    }
    for (name, users) in CRATES {
        if !after_word(&code, name).is_empty() && !users.contains(&module) {
            problems.push(format!("{module} may not use the crate {name}"));
        }
    }
    let mut parts = path.components().skip(1);
    let backend = parts
        .next()
        .and_then(|c| Path::new(c.as_os_str()).file_stem());
    if module == "backend"
        && let Some(backend) = backend.and_then(|name| name.to_str())
        && BACKENDS.contains(&backend)
    {
        let uses = |other: &&&str| {
            **other != backend
                && after_word(&code, other)
                    .iter()
                    .any(|rest| rest.trim_start().starts_with("::"))
        };
        let others = BACKENDS.iter().filter(uses);
        problems.extend(others.map(|other| format!("{backend} may not use {other}")));
    }
    if module != UNSAFE_MODULE
        && (code.contains("unsafe_code") || !after_word(&code, "unsafe").is_empty())
    {
        problems.push(format!("unsafe code in {module}"));
    }
    problems
}

fn source_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(source_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
    files
}

#[test]
fn modules_follow_the_design() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = source_files(&src);
    assert!(files.len() >= 3, "found the source: {files:?}");
    let mut all = Vec::new();
    for file in files {
        let path = file.strip_prefix(&src).unwrap();
        for problem in problems(path, &fs::read_to_string(&file).unwrap()) {
            all.push(format!("src/{}: {problem}", path.display()));
        }
    }
    assert!(all.is_empty(), "\n{}", all.join("\n"));
}

#[test]
fn allowed_uses_pass() {
    for (path, source) in [
        (
            "ui/status.rs",
            "use crate::model::Session;\nuse crate::ui::wrap;",
        ),
        ("ui/status.rs", "use super::wrap;\nuse sl_console::color;"),
        (
            "backend/acp/mod.rs",
            "use crate::{model::{Event, ui}, rpc};",
        ),
        ("app.rs", "use crate::{backend, ui};"),
        ("main.rs", "use yach::cli::{self, Action};"),
        (
            "model/mod.rs",
            "// see crate::ui, not unsafe\nmod tests { use super::*; }",
        ),
        (
            "sys.rs",
            "#![allow(unsafe_code)]\nuse libc::kill;\nunsafe { kill(1, 2) }",
        ),
        ("model/mod.rs", "let my_crate = not_unsafe;"),
    ] {
        assert_eq!(
            problems(Path::new(path), source),
            [""; 0],
            "{path}: {source}"
        );
    }
}

#[test]
fn forbidden_uses_are_found() {
    for (path, source, expected) in [
        ("model/mod.rs", "use crate::ui::X;", "model may not use ui"),
        (
            "model/mod.rs",
            "fn f() { crate::rpc::g() }",
            "model may not use rpc",
        ),
        ("model/mod.rs", "use super::ui;", "model may not use ui"),
        ("rpc.rs", "use super::ui;", "rpc may not use ui"),
        (
            "ui/a.rs",
            "use crate::{\n    model::{A, B},\n    backend::C,\n};",
            "ui may not use backend",
        ),
        (
            "ui/a.rs",
            "use super::super::rpc;",
            "super::super, use crate:: instead",
        ),
        (
            "ui/a.rs",
            "use crate::Thing;",
            "crate::Thing is not a known module",
        ),
        (
            "ui/a.rs",
            "let v: serde_json::Value;",
            "ui may not use the crate serde_json",
        ),
        (
            "backend/mod.rs",
            "use sl_console::color;",
            "backend may not use the crate sl_console",
        ),
        (
            "backend/harness/turn.rs",
            "use crate::backend::acp::decode;",
            "harness may not use acp",
        ),
        (
            "backend/acp/mod.rs",
            "use super::harness::model;",
            "acp may not use harness",
        ),
        (
            "process.rs",
            "use libc;",
            "process may not use the crate libc",
        ),
        ("ui/a.rs", "unsafe { x() }", "unsafe code in ui"),
        ("ui/a.rs", "#![allow(unsafe_code)]", "unsafe code in ui"),
        (
            "extra/mod.rs",
            "",
            "module extra is not in tests/architecture.rs",
        ),
    ] {
        assert_eq!(
            problems(Path::new(path), source),
            [expected],
            "{path}: {source}"
        );
    }
}
