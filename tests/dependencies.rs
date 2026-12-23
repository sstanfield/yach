//! Limits on the dependencies (X3), see AGENTS.md for how to add one.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::collections::BTreeSet;
use std::process::Command;

/// The approved dependencies, build and dev ones included.
const APPROVED: &[&str] = &[
    "libc",
    "rustls",
    "rustls-graviola",
    "serde_json",
    "sl-console",
    "sl-liner",
    "unicode-width",
    "webpki-roots",
];

/// Crates in the program, without yach. And what the feature `tls` may add.
const MAX_CRATES: usize = 20;
const MAX_TLS_CRATES: usize = 12;

/// Package lines ("name version ...") from cargo tree, without yach itself.
fn tree(args: &[&str]) -> BTreeSet<String> {
    let out = Command::new(env!("CARGO"))
        .args(["tree", "--locked", "--prefix", "none", "--no-dedupe"])
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with("yach "))
        .map(str::to_string)
        .collect()
}

fn name(package: &str) -> &str {
    package.split(' ').next().unwrap()
}

#[test]
fn only_approved_dependencies() {
    let direct = tree(&[
        "--depth",
        "1",
        "--edges",
        "normal,build,dev",
        "--target",
        "all",
    ]);
    let others: Vec<_> = direct
        .iter()
        .filter(|p| !APPROVED.contains(&name(p)))
        .collect();
    assert!(others.is_empty(), "not approved: {others:#?}");
}

#[test]
fn few_crates_and_one_console() {
    let least = tree(&["--edges", "normal", "--no-default-features"]);
    let all = tree(&["--edges", "normal"]);
    for (crates, most) in [(&least, MAX_CRATES), (&all, least.len() + MAX_TLS_CRATES)] {
        let count = crates.len();
        assert!(
            count <= most,
            "{count} crates, the limit is {most}: {crates:#?}"
        );
    }
    assert!(!least.iter().any(|p| name(p).contains("tls")), "{least:#?}");
    // Two copies would have separate locks and types that do not match.
    let consoles = all.iter().filter(|p| name(p) == "sl-console").count();
    assert!(consoles <= 1, "{consoles} copies of sl-console: {all:#?}");
}
