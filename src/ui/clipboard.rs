//! Copy to the clipboard: with OSC 52 through the terminal, which also works over
//! ssh, and with a program when the session is local. Terminals do not say whether
//! they took it.

use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;

/// Many terminals ignore longer texts.
const MAX_OSC52: usize = 100_000;

/// What to do to copy a text.
#[derive(Debug, PartialEq, Eq)]
pub struct Copy {
    /// To write to the terminal.
    pub sequence: Option<String>,
    /// To start with the text on stdin.
    program: Option<&'static [&'static str]>,
    /// For the user.
    pub message: String,
}

impl Copy {
    pub fn new(text: &str) -> Self {
        Self::with(
            text,
            program(&|name| std::env::var_os(name).is_some_and(|value| !value.is_empty())),
        )
    }

    fn with(text: &str, program: Option<&'static [&'static str]>) -> Self {
        let count = text.chars().count();
        let sequence =
            (text.len() <= MAX_OSC52).then(|| format!("\x1b]52;c;{}\x07", base64(text.as_bytes())));
        let message = match (&sequence, program) {
            (None, None) => format!("too long for the terminal's clipboard: {count} characters"),
            (None, Some([name, ..])) => format!("copied {count} characters with {name}"),
            _ if count == 1 => "copied 1 character".into(),
            _ => format!("copied {count} characters"),
        };
        Self {
            sequence,
            program,
            message,
        }
    }

    /// Start the program, if there is one. It gets the text from another thread.
    pub fn run_program(&self, text: String) {
        let Some((name, args)) = self.program.and_then(|p| p.split_first()) else {
            return;
        };
        let mut command = Command::new(name);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        thread::spawn(move || {
            // Without the program the terminal is what is left.
            let Ok(mut child) = command.spawn() else {
                return;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        });
    }
}

/// The program for the clipboard of this computer. Over ssh that is the wrong one.
fn program(is_set: &dyn Fn(&str) -> bool) -> Option<&'static [&'static str]> {
    if is_set("SSH_CONNECTION") || is_set("SSH_TTY") {
        None
    } else if cfg!(target_os = "macos") {
        Some(&["pbcopy"])
    } else if is_set("WAYLAND_DISPLAY") {
        Some(&["wl-copy"])
    } else if is_set("DISPLAY") {
        Some(&["xclip", "-selection", "clipboard"])
    } else {
        None
    }
}

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let byte = |i| u32::from(chunk.get(i).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            let digit = DIGITS.get((bits >> (18 - 6 * i) & 63) as usize);
            // Two digits for one byte, three for two.
            let digit = digit.filter(|_| i <= chunk.len());
            out.push(digit.map_or('=', |d| char::from(*d)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_digits() {
        // From RFC 4648.
        for (text, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(text.as_bytes()), expected);
        }
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }

    #[test]
    fn ways_to_copy() {
        let long = "x".repeat(MAX_OSC52 + 1);
        let copy = Copy::with("漢", None);
        assert_eq!(copy.sequence.as_deref(), Some("\x1b]52;c;5ryi\x07"));
        assert_eq!(copy.message, "copied 1 character");
        let copy = Copy::with(&long, Some(&["pbcopy"]));
        assert_eq!(copy.sequence, None);
        assert!(copy.message.ends_with("with pbcopy"));
        assert!(Copy::with(&long, None).message.starts_with("too long"));
        assert_eq!(program(&|name| name == "SSH_TTY"), None);
    }
}
