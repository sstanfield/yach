//! Puts the commit into the version, see "Version" in docs/DESIGN.md. The idea and most of
//! it are from slosh.
#![allow(clippy::print_stdout, reason = "this is how cargo is told")]

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // Not the whole directory, as cargo does by default: target is in it. So the + can be out
    // of date after a change of something that is not in the program.
    for path in ["build.rs", "src", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let var = |name: &str| env::var(name).unwrap_or_default();
    let dir = PathBuf::from(var("CARGO_MANIFEST_DIR"));
    let commit = Git::of(&dir).and_then(|git| {
        for path in git.files() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
        git.commit()
    });

    let version = var("CARGO_PKG_VERSION");
    let build = format!(
        "{} build, {} [{}], {} UTC [{}]",
        var("PROFILE"),
        var("CARGO_CFG_TARGET_OS"),
        var("CARGO_CFG_TARGET_ARCH"),
        build_date(),
        output(&dir, &var("RUSTC"), &["--version"]).unwrap_or_else(|| "rustc unknown".into()),
    );
    let (short, long) = match commit {
        Some(commit) => (
            format!("{version} ({commit})"),
            format!("{version} ({commit}, {build})"),
        ),
        None => (version.clone(), format!("{version} ({build})")),
    };
    println!("cargo:rustc-env=YACH_VERSION={short}");
    println!("cargo:rustc-env=YACH_VERSION_LONG={long}");
}

/// What a program says, on one line. `None` if it cannot run or fails.
fn output(dir: &Path, program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next().unwrap_or_default().trim();
    output.status.success().then(|| line.to_string())
}

/// The repository of these sources.
struct Git<'a>(&'a Path);

impl<'a> Git<'a> {
    /// `None` without git, for an archive of the sources, and if they are only somewhere
    /// inside of another repository: its commit says nothing about them.
    fn of(dir: &'a Path) -> Option<Self> {
        let git = Self(dir);
        let top = PathBuf::from(git.run(&["rev-parse", "--show-toplevel"])?);
        (top.canonicalize().ok()? == dir.canonicalize().ok()?).then_some(git)
    }

    fn run(&self, args: &[&str]) -> Option<String> {
        output(self.0, "git", args)
    }

    fn branch(&self) -> Option<String> {
        self.run(&["symbolic-ref", "-q", "--short", "HEAD"])
    }

    /// Those that change with the commit or the branch. Only the ones that are there: for
    /// others cargo would build again each time.
    fn files(&self) -> Vec<PathBuf> {
        let mut names = vec!["HEAD".to_string(), "packed-refs".into()];
        names.extend(self.branch().map(|branch| format!("refs/heads/{branch}")));
        let path = |name: &String| self.run(&["rev-parse", "--git-path", name]);
        let paths = names.iter().filter_map(path).map(|path| self.0.join(path));
        paths.filter(|path| path.exists()).collect()
    }

    /// `main:1a2b3c4`, with a + if there are changes, and only the commit without a branch.
    fn commit(&self) -> Option<String> {
        let hash = self.run(&["log", "-1", "--format=%h"])?;
        let is_clean = self.run(&["diff", "--quiet", "HEAD", "--"]).is_some();
        let branch = self.branch().map(|name| name + ":").unwrap_or_default();
        Some(format!("{branch}{hash}{}", if is_clean { "" } else { "+" }))
    }
}

/// "Dec 12 2026, 14:03:05" in UTC: now, or what SOURCE_DATE_EPOCH says, for a build that can
/// be repeated.
fn build_date() -> String {
    let given = env::var("SOURCE_DATE_EPOCH").ok();
    let given = given.and_then(|secs| secs.trim().parse::<u64>().ok());
    let now = || SystemTime::now().duration_since(UNIX_EPOCH);
    let secs = given.unwrap_or_else(|| now().map_or(0, |since| since.as_secs()));
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (days, time) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a date (Howard Hinnant's civil_from_days).
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let month = MONTHS.get(month as usize - 1).unwrap_or(&"?");
    let (hour, minute, second) = (time / 3_600, time / 60 % 60, time % 60);
    format!("{month} {day:02} {year}, {hour:02}:{minute:02}:{second:02}")
}
