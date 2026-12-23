//! Files that yach writes about itself: the log, and the protocol log that the user
//! has to ask for. Only the user can read them.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// A log that is larger when yach starts is put aside, and one run does not write
/// more than this.
const MAX_LOG: u64 = 4 * 1024 * 1024;

/// Make a new file that only the user can read. Fails if there is one.
pub fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600).open(path)
}

/// The log. Without a file it does nothing.
#[derive(Debug, Default)]
pub struct Log {
    file: Option<File>,
    written: u64,
}

impl Log {
    /// Go on with the log in this directory.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join("log");
        if fs::metadata(&path).is_ok_and(|data| data.len() > MAX_LOG) {
            fs::rename(&path, dir.join("log.old"))?;
        }
        let mut options = OpenOptions::new();
        let file = options.append(true).create(true).mode(0o600).open(&path)?;
        Ok(Self {
            file: Some(file),
            written: 0,
        })
    }

    /// Write one line. A log that cannot be written must not stop the work.
    pub fn line(&mut self, text: &str) {
        let Some(file) = &mut self.file else {
            return;
        };
        let line = format!(
            "{} {} {}\n",
            utc(SystemTime::now()),
            std::process::id(),
            one_line(text)
        );
        self.written += line.len() as u64;
        // One write, other yachs may write to the same file.
        if self.written > MAX_LOG {
            let _ = file.write_all(b"The log of this run is full, nothing more is written.\n");
            self.file = None;
        } else if file.write_all(line.as_bytes()).is_err() {
            self.file = None;
        }
    }
}

/// The text can come from an agent: no control characters and no second line that
/// looks like one of ours.
fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// A file with every message between yach and an agent, in the form of
/// `tests/fixtures`.
#[derive(Debug)]
pub struct ProtocolLog {
    file: File,
    pub path: PathBuf,
}

impl ProtocolLog {
    pub fn create(dir: &Path) -> io::Result<Self> {
        let path = dir.join(format!("protocol-{}.jsonl", unique()));
        let file = create_private(&path)?;
        Ok(Self { file, path })
    }

    /// Write a message, to the agent or from it.
    pub fn message(&self, to_agent: bool, line: &[u8]) {
        let message = serde_json::from_slice(line)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(line).into_owned()));
        let entry = json!({"dir": if to_agent { "out" } else { "in" }, "message": message});
        let _ = (&self.file).write_all(format!("{entry}\n").as_bytes());
    }
}

/// A part of a file name that no other yach uses.
pub fn unique() -> String {
    let time = utc(SystemTime::now()).replace(['-', ':'], "");
    format!("{time}-{}", std::process::id())
}

/// The time as 2026-12-23T01:02:03Z.
fn utc(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let (days, seconds) = (since.as_secs() / 86_400, since.as_secs() % 86_400);
    // From days to a date, with years that start in March: then the odd day of a
    // leap year is the last one.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    let mut out = String::new();
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let _ = write!(
        out,
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn dates() {
        // Compared with `date -u -r`.
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_399, "2000-02-28T23:59:59Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (951_868_800, "2000-03-01T00:00:00Z"),
            (1_797_986_912, "2026-12-23T00:48:32Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(utc(UNIX_EPOCH + Duration::from_secs(seconds)), expected);
        }
    }

    /// Requirement S4.
    #[test]
    fn only_for_the_user() {
        let dir = std::env::temp_dir().join(format!("yach-log-{}", unique()));
        fs::create_dir(&dir).unwrap();
        let mut log = Log::open(&dir).unwrap();
        log.line("one\n2026 forged \x1b[2J");
        Log::open(&dir).unwrap().line("two");
        let text = fs::read_to_string(dir.join("log")).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains(r"one\n2026 forged \u{1b}[2J"), "{text}");
        assert_eq!(mode(&dir.join("log")), 0o600);

        let protocol = ProtocolLog::create(&dir).unwrap();
        protocol.message(true, br#"{"id":1}"#);
        protocol.message(false, b"not json");
        let text = fs::read_to_string(&protocol.path).unwrap();
        let expected = "{\"dir\":\"out\",\"message\":{\"id\":1}}\n\
                        {\"dir\":\"in\",\"message\":\"not json\"}\n";
        assert_eq!(text, expected);
        assert_eq!(mode(&protocol.path), 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_log_has_an_end() {
        let dir = std::env::temp_dir().join(format!("yach-big-log-{}", unique()));
        fs::create_dir(&dir).unwrap();
        let mut log = Log::open(&dir).unwrap();
        let line = "x".repeat(1024 * 1024);
        for _ in 0..10 {
            log.line(&line);
        }
        drop(log);
        let size = || fs::metadata(dir.join("log")).unwrap().len();
        assert!(size() <= MAX_LOG + 100);
        let text = fs::read_to_string(dir.join("log")).unwrap();
        assert!(text.ends_with("nothing more is written.\n"), "it says so");
        fs::write(dir.join("log"), vec![b'x'; MAX_LOG as usize + 1]).unwrap();
        Log::open(&dir).unwrap().line("new");
        assert!(size() < 100);
        assert!(dir.join("log.old").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
