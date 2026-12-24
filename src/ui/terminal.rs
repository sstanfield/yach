//! The terminal: its modes, what it can do, and the keys and mouse.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use sl_console::console::{Conout, ConsoleRead, con_init, conin, conout};
use sl_console::event::{Event, Key, KeyCode, KeyMod};
use sl_console::raw::{RawModeExt, RawTerminal};

use super::line::Look;

/// How often the input thread looks whether it should stop.
const POLL: Duration = Duration::from_millis(100);

/// How long the rest may take after an Esc that comes alone. It may be the key, which
/// waits this long.
const ESCAPE: Duration = Duration::from_millis(150);
/// The same with the kitty protocol. It sends the key as a sequence, so Esc alone is
/// always the start of one, and no key waits.
const ESCAPE_KITTY: Duration = Duration::from_millis(500);

/// Alternate screen, bracketed paste, the mouse, and the question which kitty
/// keyboard flags are on. A terminal without that protocol does not answer.
const ENTER: &str = "\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[?u";
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
/// Tell keys apart that look the same otherwise. Terminals keep this for each
/// screen, so it is set after entering the alternate one and removed before
/// leaving it.
const KITTY_ON: &str = "\x1b[>1u";
const KITTY_OFF: &str = "\x1b[<u";
const LEAVE: &str = "\x1b[0m\x1b[?7h\x1b[?2004l\x1b[?25h\x1b[?1049l";

/// Input that arrived together.
#[derive(Debug)]
pub struct Input(pub(super) Vec<Item>);

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Item {
    pub event: Event,
    pub raw: Vec<u8>,
}

/// The terminal in full-screen mode. Everything is undone when this is dropped.
pub struct Terminal {
    out: Option<RawTerminal<Conout>>,
    input: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    kitty: bool,
}

impl Terminal {
    /// Take over the terminal. Input goes to sink, from another thread; `None`
    /// means there is no more.
    pub fn start(mut sink: impl FnMut(Option<Input>) + Send + 'static) -> io::Result<Self> {
        con_init()?;
        let mut terminal = Self {
            out: Some(conout().into_raw_mode()?),
            input: None,
            stop: Arc::new(AtomicBool::new(false)),
            kitty: false,
        };
        terminal.write(ENTER)?;
        terminal.write(MOUSE_ON)?;
        conin().set_escape_timeout(Some(ESCAPE));
        let stop = Arc::clone(&terminal.stop);
        terminal.input = Some(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match read() {
                    Ok(items) if items.is_empty() => {}
                    Ok(items) => {
                        // Here and not in use_kitty: this thread holds the lock most
                        // of the time, the main thread would wait for it.
                        if items.iter().any(|item| is_kitty_answer(&item.raw)) {
                            conin().set_escape_timeout(Some(ESCAPE_KITTY));
                        }
                        sink(Some(Input(items)));
                    }
                    Err(()) => {
                        sink(None);
                        return;
                    }
                }
            }
        }));
        Ok(terminal)
    }

    /// Columns and rows.
    pub fn size(&self) -> (usize, usize) {
        // Without an answer the usual size is better than nothing.
        let (columns, rows) = sl_console::terminal_size().unwrap_or((80, 24));
        (columns.into(), rows.into())
    }

    pub fn write(&mut self, text: &str) -> io::Result<()> {
        let Some(out) = &mut self.out else {
            return Ok(());
        };
        out.write_all(text.as_bytes())?;
        out.flush()
    }

    /// The terminal said that it has the kitty keyboard protocol.
    pub fn use_kitty(&mut self) -> io::Result<()> {
        if !self.kitty {
            self.kitty = true;
            self.write(KITTY_ON)?;
        }
        Ok(())
    }

    /// Read no more keys. True when that is so: until then the input thread may wait for
    /// somebody to take what it has.
    pub fn stop_reading(&mut self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        self.input.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Give the terminal back. `start` takes it again.
    pub fn leave(&mut self) {
        // First the input thread: sl-console needs its lock to leave raw mode.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(input) = self.input.take() {
            let _ = input.join();
        }
        // There is nobody to tell about errors, and the rest should happen.
        let _ = self.write(leave_sequence(self.kitty));
        let _ = self.write(LEAVE);
        self.out = None;
    }
}

fn leave_sequence(kitty: bool) -> &'static str {
    const BOTH: &str = "\x1b[<u\x1b[?1006l\x1b[?1002l\x1b[?1000l";
    debug_assert!(BOTH.starts_with(KITTY_OFF) && BOTH.ends_with(MOUSE_OFF));
    if kitty { BOTH } else { MOUSE_OFF }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Wait a moment for input and take all that is there. An error means the end.
fn read() -> Result<Vec<Item>, ()> {
    /// Enough for a fast mouse, and not too much for one batch.
    const MOST: usize = 256;
    /// After an Enter: what follows shows whether it is one of a paste without marks. Only
    /// after many keys at once, or it would take the next key of a fast script with it.
    const MORE: Duration = Duration::from_millis(1);
    const MANY: usize = 32;
    let mut input = conin();
    let mut items = Vec::new();
    let mut timeout = POLL;
    let is_enter = |item: &Item| item.raw == b"\r";
    while items.len() < MOST || items.last().is_some_and(is_enter) {
        match input.get_event_and_raw(Some(timeout)) {
            Some(Ok((event, raw))) => items.push(Item { event, raw }),
            Some(Err(err)) if err.kind() == io::ErrorKind::WouldBlock => break,
            Some(Err(err)) if err.kind() == io::ErrorKind::Interrupted => {}
            Some(Err(_)) | None if items.is_empty() => return Err(()),
            Some(Err(_)) | None => break,
        }
        timeout = match items.last() {
            Some(item) if is_enter(item) && items.len() > MANY => MORE,
            _ => Duration::ZERO,
        };
    }
    Ok(items)
}

/// Whether this is the answer about the kitty keyboard protocol: `CSI ? flags u`.
pub(super) fn is_kitty_answer(raw: &[u8]) -> bool {
    let flags = raw
        .strip_prefix(b"\x1b[?")
        .and_then(|rest| rest.strip_suffix(b"u"));
    flags.is_some_and(|flags| !flags.is_empty() && flags.iter().all(u8::is_ascii_digit))
}

/// Make keys the same with and without the kitty protocol.
pub(super) fn normal_key(key: Key, raw: &[u8]) -> Key {
    let new = |code, mods| Key { code, mods };
    match (key.code, key.mods) {
        // Vi users type it for Esc.
        (KeyCode::Char('['), Some(KeyMod::Ctrl)) => new(KeyCode::Esc, None),
        (KeyCode::Char('\t'), Some(KeyMod::Shift)) => new(KeyCode::BackTab, None),
        // Every way to ask for a new line is Alt-Enter for sl-liner. Ctrl-J sends a
        // newline where Enter sends a carriage return.
        (KeyCode::Char('\n'), Some(_)) | (KeyCode::Char('j'), Some(KeyMod::Ctrl)) => {
            new(KeyCode::Char('\n'), Some(KeyMod::Alt))
        }
        (KeyCode::Char('\n'), None) if raw == b"\n" => new(KeyCode::Char('\n'), Some(KeyMod::Alt)),
        // The protocol reports the key and Shift.
        (KeyCode::Char(c), Some(KeyMod::Shift)) => {
            let mut upper = c.to_uppercase();
            let c = upper.next().filter(|_| upper.next().is_none()).unwrap_or(c);
            new(KeyCode::Char(c), None)
        }
        _ => key,
    }
}

/// What the terminal can show, from the environment.
pub fn look() -> Look {
    let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let locale = set("LC_ALL").or(set("LC_CTYPE")).or(set("LANG"));
    look_for(set("NO_COLOR").is_some(), locale.as_deref())
}

fn look_for(no_color: bool, locale: Option<&str>) -> Look {
    let locale = locale.unwrap_or_default().to_ascii_lowercase();
    Look {
        color: !no_color,
        unicode: locale.contains("utf-8") || locale.contains("utf8"),
    }
}

/// Why the terminal cannot show the interface, if it cannot.
pub fn missing() -> Option<&'static str> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Some("stdin and stdout are not a terminal");
    }
    match std::env::var("TERM") {
        Ok(term) if term == "dumb" => Some("this terminal cannot move the cursor (TERM=dumb)"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sl_console::event::parse_event;

    /// The key for bytes from the terminal, as yach sees it.
    fn key(raw: &[u8]) -> (KeyCode, Option<KeyMod>) {
        let mut rest = raw[1..].iter().map(|b| Ok(*b));
        match parse_event(raw[0], &mut rest).unwrap() {
            Event::Key(key) => {
                let key = normal_key(key, raw);
                (key.code, key.mods)
            }
            other => panic!("{other:?}"),
        }
    }

    /// Requirement M6: the same keys with and without the protocol, also with Caps
    /// Lock (64) and Num Lock (128).
    #[test]
    fn keys_are_the_same_everywhere() {
        let newline = (KeyCode::Char('\n'), Some(KeyMod::Alt));
        let ctrl = |c| (KeyCode::Char(c), Some(KeyMod::Ctrl));
        for (sequences, expected) in [
            (
                &[&b"\x03"[..], b"\x1b[99;5u", b"\x1b[99;133u", b"\x1b[99;69u"][..],
                ctrl('c'),
            ),
            (&[b"\x0f", b"\x1b[111;5u", b"\x1b[111;197u"], ctrl('o')),
            (
                &[
                    b"\n",
                    b"\x1b\r",
                    b"\x1b[13;2u",
                    b"\x1b[13;3u",
                    b"\x1b[106;5u",
                ],
                newline,
            ),
            (&[b"\r"], (KeyCode::Char('\n'), None)),
            (&[b"\x1b[27u", b"\x1b[91;5u"], (KeyCode::Esc, None)),
            (&[b"\x1b[Z", b"\x1b[9;2u"], (KeyCode::BackTab, None)),
            (&[b"A", b"\x1b[97;2u"], (KeyCode::Char('A'), None)),
        ] {
            for raw in sequences {
                assert_eq!(key(raw), expected, "{:?}", raw.escape_ascii().to_string());
            }
        }
    }

    #[test]
    fn kitty_answer() {
        assert!(is_kitty_answer(b"\x1b[?0u"));
        assert!(is_kitty_answer(b"\x1b[?31u"));
        for other in [&b"\x1b[?u"[..], b"\x1b[?62;c", b"\x1b[97u", b"u"] {
            assert!(!is_kitty_answer(other));
        }
    }

    /// Requirement T3: what was turned on is turned off, on the same screen.
    #[test]
    fn modes_are_undone() {
        for mode in ["1049", "2004", "1000", "1002", "1006"] {
            let all_on = format!("{ENTER}{MOUSE_ON}");
            assert!(all_on.contains(&format!("\x1b[?{mode}h")), "{mode}");
            for kitty in [false, true] {
                let off = format!("{}{LEAVE}", leave_sequence(kitty));
                assert!(off.contains(&format!("\x1b[?{mode}l")), "{mode}");
                assert_eq!(off.contains(KITTY_OFF), kitty);
                assert!(off.ends_with("\x1b[?1049l"));
            }
        }
    }

    #[test]
    fn looks() {
        let look = |locale| look_for(false, locale).unicode;
        assert!(look(Some("de_DE.UTF-8")) && look(Some("C.utf8")));
        assert!(!look(Some("C")) && !look(None));
        assert!(!look_for(true, None).color);
    }
}
