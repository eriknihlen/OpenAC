//! Letting go of a closed window's GPU device away from the event loop.
//!
//! Some graphics drivers now and then never return from destroying a
//! device. On the event loop's thread that would stop the whole window
//! host: no command, no ping answered, no later window. So the device's
//! last handles are dropped on a thread of their own, and the host only
//! watches whether that thread finished.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use crate::RenderError;

/// How long a release may take before the owner hears of it. A working
/// driver needs well under a second.
const OVERDUE_AFTER: Duration = Duration::from_secs(10);

/// How long the end of the window host waits for releases still running: the
/// process must not exit under a driver that is busy, nor wait on one that
/// is stuck.
pub(crate) const EXIT_PATIENCE: Duration = Duration::from_secs(5);

/// How long a new window waits for the last one's device to go before it is
/// refused: a driver is not asked to make a device while it destroys another.
pub(crate) const OPEN_PATIENCE: Duration = Duration::from_secs(5);

/// One release under way.
#[derive(Debug)]
struct Release {
    /// Never sent to: it disconnects once everything is dropped.
    ended: Receiver<()>,
    /// When the owner is told that it has not finished; `None` once told.
    overdue_at: Option<Instant>,
}

/// The releases that have not finished yet.
#[derive(Debug, Default)]
pub(crate) struct DeviceReleases {
    running: Vec<Release>,
}

impl DeviceReleases {
    /// Drop `held` (a device's last handles) on a thread of its own.
    pub(crate) fn start(&mut self, held: impl Send + 'static, now: Instant) {
        let (running, ended) = mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("gpu-release".into())
            .spawn(move || {
                // Declared first, so dropped last, also when `held` panics.
                let _running = running;
                drop(held);
            });
        // Without a thread, `held` was dropped here with the closure.
        if spawned.is_ok() {
            self.running.push(Release {
                ended,
                overdue_at: Some(now + OVERDUE_AFTER),
            });
        }
    }

    /// Forget the releases that finished, and say whether one has become
    /// overdue (once for each).
    pub(crate) fn take_overdue(&mut self, now: Instant) -> bool {
        self.running
            .retain(|r| r.ended.try_recv() == Err(TryRecvError::Empty));
        let mut overdue = false;
        for release in &mut self.running {
            if release.overdue_at.is_some_and(|at| at <= now) {
                release.overdue_at = None;
                overdue = true;
            }
        }
        overdue
    }

    /// When to look again.
    pub(crate) fn due(&self) -> Option<Instant> {
        self.running.iter().filter_map(|r| r.overdue_at).min()
    }

    /// Wait for what still runs, `patience` in all; whether all finished.
    pub(crate) fn wait(&mut self, patience: Duration) -> bool {
        let until = Instant::now() + patience;
        self.running.retain(|r| {
            let left = until.saturating_duration_since(Instant::now());
            r.ended.recv_timeout(left) == Err(RecvTimeoutError::Timeout)
        });
        self.running.is_empty()
    }

    /// Wait up to `patience` for the driver to be free to make a new device;
    /// the error a window is refused with when it is not. A release that
    /// finishes later frees it again.
    pub(crate) fn settle(&mut self, patience: Duration) -> Result<(), RenderError> {
        if self.wait(patience) {
            Ok(())
        } else {
            Err(RenderError::DeviceStuck)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Sender;
    use std::thread::ThreadId;

    const LONG: Duration = Duration::from_secs(30);

    /// A device whose driver returns from destroying it only once the test
    /// lets it (or is over).
    struct StuckDevice(Receiver<()>);

    impl Drop for StuckDevice {
        fn drop(&mut self) {
            let _ = self.0.recv();
        }
    }

    /// Says which thread dropped it.
    struct Witness(Sender<ThreadId>);

    impl Drop for Witness {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    #[test]
    fn a_driver_that_never_returns_does_not_hold_the_caller() {
        let mut releases = DeviceReleases::default();
        let (let_go, stuck) = mpsc::channel();
        let start = Instant::now();
        // Returns although the drop does not.
        releases.start(StuckDevice(stuck), start);
        assert!(!releases.take_overdue(start));
        assert_eq!(releases.due(), Some(start + OVERDUE_AFTER));
        // Reported once, and the loop is not woken for it again.
        assert!(releases.take_overdue(start + OVERDUE_AFTER));
        assert!(!releases.take_overdue(start + OVERDUE_AFTER * 2));
        assert_eq!(releases.due(), None);
        // The exit does not wait for it forever either.
        assert!(!releases.wait(Duration::from_millis(20)));
        drop(let_go);
        assert!(releases.wait(LONG));
    }

    #[test]
    fn a_window_is_refused_only_while_a_release_is_stuck() {
        let mut releases = DeviceReleases::default();
        // Nothing to wait for before the first window.
        assert!(releases.settle(Duration::ZERO).is_ok());
        let (let_go, stuck) = mpsc::channel();
        releases.start(StuckDevice(stuck), Instant::now());
        for _ in 0..2 {
            assert!(matches!(
                releases.settle(Duration::from_millis(20)),
                Err(RenderError::DeviceStuck)
            ));
        }
        // The driver came back after all: windows open again.
        drop(let_go);
        assert!(releases.settle(LONG).is_ok());
    }

    #[test]
    fn a_finished_release_is_never_overdue() {
        let mut releases = DeviceReleases::default();
        let (dropped, witness) = mpsc::channel();
        let start = Instant::now();
        releases.start(Witness(dropped), start);
        assert_ne!(
            witness.recv_timeout(LONG).unwrap(),
            std::thread::current().id()
        );
        assert!(releases.wait(LONG));
        assert!(!releases.take_overdue(start + OVERDUE_AFTER));
        assert_eq!(releases.due(), None);
    }
}
