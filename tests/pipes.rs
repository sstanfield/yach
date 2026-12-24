//! Alone in its program: other tests start programs too, not all with our lock, and those can
//! hold a pipe of this one.
#![allow(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use yach::process::Process;

/// Programs that start at the same moment do not get each other's pipes. macOS cannot
/// make a pipe that is closed for others from the start.
#[test]
fn pipes_are_not_shared() {
    let command = ["sh", "-c", "exec 0<&-; echo ok; exec sleep 20"].map(String::from);
    let one = || {
        let (process, mut pipes) = Process::start(&command, Path::new("/"), &[]).unwrap();
        pipes.stdout.read_exact(&mut [0; 3]).unwrap();
        (process, pipes)
    };
    let begin = Instant::now();
    let start = || (0..12).map(|_| one()).collect::<Vec<_>>();
    let all: Vec<_> = thread::scope(|scope| {
        let threads: Vec<_> = (0..8).map(|_| scope.spawn(start)).collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    // One that waits for another waits until that ends.
    assert!(begin.elapsed() < Duration::from_secs(15));
    let mut shared = 0;
    for (_, pipes) in &all {
        // Nobody else reads what the process has closed.
        let mut stdin = &pipes.stdin;
        shared += usize::from(stdin.write(b"x").is_ok());
    }
    for (process, _) in all {
        process
            .stop(Duration::ZERO, Duration::from_secs(1))
            .unwrap();
    }
    assert_eq!(shared, 0);
}
