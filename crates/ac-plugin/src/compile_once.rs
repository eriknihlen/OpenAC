//! One client process compiles a plugin while the others wait for the
//! result, and it compiles in a process of its own.
//!
//! After a plugin or client update every client on the computer misses the
//! module cache ([`crate::ModuleCache`]) at the same moment. Each used to
//! compile every plugin itself, and to keep the compiler's memory and its
//! threads (one per core) for as long as it ran: neither the allocator nor
//! the thread pool gives them back. So the client that comes first takes
//! the module's lock file, a [`TurnLock`], and has the module compiled by a
//! short-lived child ([`run`]); the others look for the finished files.
//!
//! None of it is needed to be right, only to be quick: whatever goes wrong
//! (no locks on this volume, a folder that cannot be written, a child that
//! fails or takes too long) the client compiles the module itself. The lock
//! guards no data. The system releases it when its process ends, however it
//! ends.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long a client that is starting waits for a module another process
/// compiles. It has not connected yet, so nothing but its start waits.
pub const STARTING_WAIT: Duration = Duration::from_secs(60);

/// The same for a session that is running (`/plugin reload`): well within
/// the time after which a silent client is taken for hung.
pub const RUNNING_WAIT: Duration = Duration::from_secs(10);

/// How often a waiting client looks again.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// The command that compiles the `.wasm` file (first path) into a module
/// cache folder (second path) and exits, by calling
/// [`crate::PluginEngine::compile_to_cache`].
pub type CompilerCommand = fn(&Path, &Path) -> std::io::Result<Command>;

/// A module's lock file, locked. Dropping it lets the next client in; the
/// empty file stays, since removing it could split the clients waiting on
/// it from those that come later.
#[derive(Debug)]
pub(crate) struct TurnLock(#[allow(dead_code)] File);

/// What came of asking for a module's lock.
#[derive(Debug)]
pub(crate) enum Asked {
    /// It is this client's turn.
    Locked(TurnLock),
    /// Another holds it.
    Busy,
    /// There are no locks to be had here.
    Unavailable,
}

/// Asks for the lock file at `path`, without waiting.
pub(crate) fn ask(path: &Path) -> Asked {
    let opened = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    let Ok(file) = opened else {
        return Asked::Unavailable;
    };
    match file.try_lock() {
        Ok(()) => Asked::Locked(TurnLock(file)),
        Err(TryLockError::WouldBlock) => Asked::Busy,
        Err(TryLockError::Error(_)) => Asked::Unavailable,
    }
}

/// How a compiling child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// It says it compiled the module.
    Done,
    /// It did not start, or failed.
    Failed,
    /// It was still running at the deadline and was stopped.
    TooLong,
}

/// Runs `compiler` on `wasm` until it ends, at most until `deadline`.
pub(crate) fn run(
    compiler: CompilerCommand,
    wasm: &Path,
    cache: &Path,
    deadline: Instant,
) -> Ended {
    let child = compiler(wasm, cache).and_then(|mut command| {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            // CREATE_NO_WINDOW: no console flashes up.
            command.creation_flags(0x0800_0000);
        }
        command.spawn()
    });
    let Ok(mut child) = child else {
        return Ended::Failed;
    };
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ended::Done,
            Ok(Some(_)) => return Ended::Failed,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => break Ended::TooLong,
            Err(_) => break Ended::Failed,
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    ended
}
