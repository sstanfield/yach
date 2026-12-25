//! Calls to the operating system that std does not have. This is the only module
//! with unsafe code.
#![allow(
    unsafe_code,
    reason = "system calls, see AGENTS.md: unsafe stays in this module"
)]

use std::io::{self, PipeReader};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};

pub use libc::{SIGHUP, SIGINT, SIGKILL, SIGTERM, SIGWINCH};

/// Make the command start in a session of its own.
///
/// Everything it starts keeps that session id, also when it is orphaned or in
/// another process group, so [`session_members`] finds it. It has no terminal
/// either: a tool that asks for a password fails at once, it does not take keys
/// from the user interface.
pub fn new_session(command: &mut Command) {
    // SAFETY: the closure runs in the child between fork and exec. setsid is
    // async-signal-safe, and nothing else happens there (last_os_error only
    // reads errno).
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The number of the user that we are.
pub fn user() -> u32 {
    // SAFETY: it has no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Seconds that the clock on the wall is ahead of UTC at this time.
pub fn utc_offset(seconds: i64) -> i64 {
    // SAFETY: tm is plain data, all zeroes is a valid value.
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call. It writes only to local.
    let found = unsafe { libc::localtime_r(&raw const seconds, &raw mut local) };
    if found.is_null() { 0 } else { local.tm_gmtoff }
}

/// Wait until a child has exited and leave it for `Child::wait`. Until that is
/// called the system does not give its id to another process.
pub fn wait_for_exit(pid: u32) -> io::Result<()> {
    loop {
        // SAFETY: siginfo_t is plain data, all zeroes is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOWAIT;
        // SAFETY: info is valid for the call, which only writes to it.
        if unsafe { libc::waitid(libc::P_PID, pid, &raw mut info, flags) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Send a signal to every process in a session. Returns how many there were.
pub fn signal_session(session: u32, signal: i32) -> usize {
    let members = session_members(session);
    for pid in &members {
        // SAFETY: kill has no memory effects. The process may be gone, that is an
        // error to ignore.
        unsafe { libc::kill(*pid, signal) };
    }
    members.len()
}

/// The modes of the terminal that stdin is.
pub struct TerminalModes(libc::termios);

impl TerminalModes {
    pub fn now() -> io::Result<Self> {
        // SAFETY: termios is plain data, all zeroes is a valid value.
        let mut modes: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: modes is valid for the call, which only writes to it.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &raw mut modes) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(modes))
    }

    pub fn restore(&self) -> io::Result<()> {
        // SAFETY: the modes came from tcgetattr, and are only read.
        let done =
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw const self.0) };
        if done == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Ask a child to end. It must not have been waited for, or this could be somebody else.
pub fn terminate(child: &std::process::Child) {
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: kill has no memory effects.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

/// The processes in a session, without those that have exited.
pub fn session_members(session: u32) -> Vec<i32> {
    let Ok(session) = i32::try_from(session) else {
        return Vec::new();
    };
    // 0 and 1 are the kernel and init, they are never ours.
    if session <= 1 {
        return Vec::new();
    }
    members(session)
}

#[cfg(target_os = "linux")]
fn members(session: i32) -> Vec<i32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|entry| {
        let pid: i32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // "pid (name) state ppid pgrp session ...", the name may have anything.
        let end = stat.iter().rposition(|b| *b == b')')?;
        let rest = std::str::from_utf8(stat.get(end + 1..)?).ok()?;
        let mut fields = rest.split_ascii_whitespace();
        let state = fields.next()?;
        let its_session: i32 = fields.nth(2)?.parse().ok()?;
        (its_session == session && !matches!(state, "Z" | "X")).then_some(pid)
    })
    .collect()
}

#[cfg(target_os = "macos")]
fn members(session: i32) -> Vec<i32> {
    let mut pids: Vec<i32> = Vec::new();
    loop {
        // SAFETY: a null buffer asks for the number of processes.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let Ok(count) = usize::try_from(count) else {
            return Vec::new();
        };
        // Room for processes that start in between.
        pids.resize(count + 64, 0);
        let Ok(bytes) = i32::try_from(size_of_val(pids.as_slice())) else {
            return Vec::new();
        };
        // SAFETY: the buffer is valid for that many bytes.
        let found = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let Ok(found) = usize::try_from(found) else {
            return Vec::new();
        };
        if found < pids.len() {
            pids.truncate(found);
            break;
        }
    }
    // SAFETY: getsid has no memory effects. It fails for a process that is gone
    // or has exited.
    pids.retain(|pid| *pid > 1 && unsafe { libc::getsid(*pid) } == session);
    pids
}

/// The write end of the pipe the signal handler writes to.
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: libc::c_int) {
    // Only async-signal-safe calls here, and errno stays as it was.
    let fd: RawFd = SIGNAL_PIPE.load(Ordering::Relaxed);
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe and byte is valid. The pipe is never
    // closed and does not block: when it is full there is enough to read.
    unsafe {
        let errno = errno();
        let saved = *errno;
        libc::write(fd, (&raw const byte).cast(), 1);
        *errno = saved;
    }
}

/// The address of errno.
unsafe fn errno() -> *mut libc::c_int {
    #[cfg(target_os = "macos")]
    // SAFETY: always valid for the calling thread.
    unsafe {
        libc::__error()
    }
    #[cfg(target_os = "linux")]
    // SAFETY: always valid for the calling thread.
    unsafe {
        libc::__errno_location()
    }
}

/// Handle these signals from now on. Each one can be read from the returned pipe
/// as a byte with its number. Works once; after an error nothing is changed.
///
/// Signals are not blocked: a child inherits that, and the agent would then
/// ignore `SIGTERM`. A handler is reset in a child.
pub fn catch_signals(signals: &[i32]) -> io::Result<PipeReader> {
    let (reader, writer) = io::pipe()?;
    let fd = writer.as_raw_fd();
    // SAFETY: fd is the open pipe, F_GETFL and F_SETFL take and return flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags == -1 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    if SIGNAL_PIPE
        .compare_exchange(-1, fd, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return Err(io::Error::other("signals are already handled"));
    }
    for (index, signal) in signals.iter().enumerate() {
        // SAFETY: sigaction is plain data and all zeroes is valid. on_signal only
        // does what a signal handler may.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut action.sa_mask);
            if libc::sigaction(*signal, &raw const action, std::ptr::null_mut()) == -1 {
                let err = io::Error::last_os_error();
                for signal in signals.iter().take(index) {
                    libc::signal(*signal, libc::SIG_DFL);
                }
                // The pipe closes only after no handler is left to write to it.
                SIGNAL_PIPE.store(-1, Ordering::Relaxed);
                return Err(err);
            }
        }
    }
    // The handler has it now, for as long as the process runs.
    let _ = writer.into_raw_fd();
    Ok(reader)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn session_members_are_found_and_signalled() {
        let mut command = Command::new("sh");
        // The second one is in a process group of its own (set -m).
        command.args(["-c", "sleep 60 & set -m; sleep 60 & wait"]);
        new_session(&mut command);
        let mut child = command.spawn().unwrap();
        let start = std::time::Instant::now();
        while session_members(child.id()).len() < 3 {
            assert!(start.elapsed().as_secs() < 10, "the processes started");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(signal_session(child.id(), SIGKILL), 3);
        wait_for_exit(child.id()).unwrap();
        // Still there to wait for.
        assert!(!child.wait().unwrap().success());
        let start = std::time::Instant::now();
        while !session_members(child.id()).is_empty() {
            assert!(start.elapsed().as_secs() < 10, "the processes are gone");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn never_signals_init_or_everything() {
        for session in [0, 1, u32::MAX] {
            assert!(session_members(session).is_empty());
        }
    }

    #[test]
    fn signals_arrive_on_the_pipe() {
        // The only test that may call it, there is one pipe for the process.
        // Nobody can handle SIGKILL. What was done before that is undone.
        assert!(catch_signals(&[libc::SIGUSR1, libc::SIGKILL]).is_err());
        assert_eq!(SIGNAL_PIPE.load(Ordering::Relaxed), -1);
        // SAFETY: this only asks which handler there is.
        unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGUSR1, std::ptr::null(), &raw mut now);
            assert_eq!(now.sa_sigaction, libc::SIG_DFL);
        }
        let mut pipe = catch_signals(&[libc::SIGUSR1]).unwrap();
        // SAFETY: the handler for it is installed.
        unsafe { libc::raise(libc::SIGUSR1) };
        let mut byte = [0];
        pipe.read_exact(&mut byte).unwrap();
        assert_eq!(i32::from(byte[0]), libc::SIGUSR1);
        assert!(catch_signals(&[]).is_err(), "only once");
    }
}
