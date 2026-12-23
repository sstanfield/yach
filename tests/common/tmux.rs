//! A terminal for tests: a tmux server of its own, without the user's
//! configuration.

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub const LIMIT: Duration = Duration::from_secs(20);

pub struct Tmux {
    socket: String,
}

impl Tmux {
    /// Run a shell command in a window of this size.
    pub fn new((width, height): (usize, usize), command: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmux = Self {
            socket: format!("yach-test-{}-{number}", std::process::id()),
        };
        let (width, height) = (width.to_string(), height.to_string());
        // As over ssh: never the clipboard of the person who runs the tests.
        tmux.run(&[
            "new-session",
            "-d",
            "-x",
            &width,
            "-y",
            &height,
            "-e",
            "SSH_CONNECTION=test",
            "-e",
            "LC_ALL=en_US.UTF-8",
            "-e",
            "NO_COLOR=",
            command,
            ";",
            "set",
            "-s",
            "set-clipboard",
            "on",
            ";",
            "set",
            "-g",
            "remain-on-exit",
            "on",
            ";",
            "set",
            "-g",
            "status",
            "off",
            ";",
            "set",
            "-g",
            "window-size",
            "manual",
        ]);
        tmux
    }

    /// The demo agent, ready for a prompt.
    pub fn demo(size: (usize, usize)) -> Self {
        let tmux = Self::new(size, &demo_path());
        tmux.wait_for("idle");
        tmux
    }

    pub fn run(&self, args: &[&str]) -> String {
        let mut command = Command::new("tmux");
        command
            .args(["-u", "-L", &self.socket, "-f", "/dev/null"])
            .args(args);
        let out = command.output().expect("tmux is needed for these tests");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "tmux {args:?}: {error}");
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn screen(&self) -> String {
        self.run(&["capture-pane", "-p"])
    }

    pub fn wait_for(&self, text: &str) -> String {
        self.wait(text, |screen| screen.contains(text))
    }

    /// Wait until the screen is as it should be.
    pub fn wait(&self, what: &str, is_it: impl Fn(&str) -> bool) -> String {
        let start = Instant::now();
        loop {
            let screen = self.screen();
            if is_it(&screen) {
                return screen;
            }
            assert!(start.elapsed() < LIMIT, "no {what:?} in:\n{screen}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wait until nothing changes any more.
    pub fn settled(&self) -> String {
        let mut last = self.screen();
        let mut since = Instant::now();
        let start = Instant::now();
        while since.elapsed() < Duration::from_millis(150) {
            assert!(start.elapsed() < LIMIT, "it does not stop:\n{last}");
            std::thread::sleep(Duration::from_millis(20));
            let screen = self.screen();
            if screen != last {
                last = screen;
                since = Instant::now();
            }
        }
        last
    }

    /// Keys by their tmux names.
    pub fn keys(&self, keys: &[&str]) {
        self.run(&[&["send-keys"], keys].concat());
    }

    pub fn typed(&self, text: &str) {
        self.run(&["send-keys", "-l", text]);
    }

    /// A prompt and Enter.
    pub fn prompt(&self, text: &str) {
        self.typed(text);
        // Together with the text it would look like pasted.
        std::thread::sleep(Duration::from_millis(30));
        self.keys(&["Enter"]);
    }

    /// Bytes as the terminal sends them.
    pub fn bytes(&self, bytes: &[u8]) {
        let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let hex: Vec<&str> = hex.iter().map(String::as_str).collect();
        self.run(&[&["send-keys", "-H"], &hex[..]].concat());
    }

    /// A mouse event at a column and row that count from 0. The kind is M or m.
    pub fn mouse(&self, button: u8, (x, y): (usize, usize), kind: char) {
        self.bytes(format!("\x1b[<{button};{};{}{kind}", x + 1, y + 1).as_bytes());
    }

    pub fn click(&self, at: (usize, usize)) {
        self.mouse(0, at, 'M');
        self.mouse(0, at, 'm');
    }

    pub fn drag(&self, from: (usize, usize), to: (usize, usize)) {
        self.mouse(0, from, 'M');
        self.mouse(32, to, 'M');
        self.mouse(0, to, 'm');
    }

    /// A tmux variable, such as `mouse_any_flag`.
    pub fn variable(&self, name: &str) -> String {
        let format = format!("#{{{name}}}");
        self.run(&["display-message", "-p", &format])
            .trim_end()
            .to_string()
    }

    /// What was copied with OSC 52.
    pub fn clipboard(&self) -> String {
        self.run(&["show-buffer"])
    }

    pub fn resize(&self, (width, height): (usize, usize)) {
        let (width, height) = (width.to_string(), height.to_string());
        self.run(&["resize-window", "-x", &width, "-y", &height]);
    }
}

impl Drop for Tmux {
    fn drop(&mut self) {
        let mut command = Command::new("tmux");
        let _ = command.args(["-L", &self.socket, "kill-server"]).output();
    }
}

pub fn demo_path() -> String {
    super::example("demo")
}
