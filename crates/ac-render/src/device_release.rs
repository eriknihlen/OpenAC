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

/// What is known of a closed window, for the report of a driver that never
/// lets go of its device: such a hang cannot be brought about at will, so
/// the one that happens has to say what it can.
#[derive(Debug, Clone)]
pub(crate) struct ClosedWindow {
    pub(crate) adapter: wgpu::AdapterInfo,
    pub(crate) open_for: Duration,
    /// Which window of this process it was, from 1.
    pub(crate) number: u32,
}

impl ClosedWindow {
    fn describe(&self, machine_up: Option<Duration>) -> String {
        let wgpu::AdapterInfo {
            name,
            backend,
            driver,
            driver_info,
            ..
        } = &self.adapter;
        let mut text = format!(
            "{name}, {backend}, driver {driver} {driver_info}; window {} of this client, open {} s",
            self.number,
            self.open_for.as_secs()
        );
        if let Some(up) = machine_up {
            text += &format!("; computer up {} h", up.as_secs() / 3600);
        }
        text
    }
}

/// How long the computer has been up, where the system tells it in a file
/// (Linux).
fn machine_up() -> Option<Duration> {
    parse_uptime(&std::fs::read_to_string("/proc/uptime").ok()?)
}

/// The first number of `/proc/uptime`: seconds since the start.
fn parse_uptime(text: &str) -> Option<Duration> {
    let seconds = text.split_whitespace().next()?.parse().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

/// One release under way.
#[derive(Debug)]
struct Release {
    closed: ClosedWindow,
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
    pub(crate) fn start(&mut self, held: impl Send + 'static, closed: ClosedWindow, now: Instant) {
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
                closed,
                ended,
                overdue_at: Some(now + OVERDUE_AFTER),
            });
        }
    }

    /// Forget the releases that finished, and describe the windows of those
    /// that have become overdue (once for each).
    pub(crate) fn take_overdue(&mut self, now: Instant) -> Vec<String> {
        self.running
            .retain(|r| r.ended.try_recv() == Err(TryRecvError::Empty));
        let mut overdue = Vec::new();
        for release in &mut self.running {
            if release.overdue_at.is_some_and(|at| at <= now) {
                release.overdue_at = None;
                overdue.push(release.closed.describe(machine_up()));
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

    fn closed_window() -> ClosedWindow {
        let mut adapter =
            wgpu::AdapterInfo::new(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Vulkan);
        adapter.name = "Card".into();
        adapter.driver = "Maker".into();
        adapter.driver_info = "1.2.3".into();
        ClosedWindow {
            adapter,
            open_for: Duration::from_millis(44_900),
            number: 2,
        }
    }

    #[test]
    fn the_report_names_the_driver_and_the_window() {
        assert_eq!(
            closed_window().describe(parse_uptime("950400.53 11404805.20\n")),
            "Card, vulkan, driver Maker 1.2.3; window 2 of this client, open 44 s; \
             computer up 264 h"
        );
        assert_eq!(
            closed_window().describe(parse_uptime("")),
            "Card, vulkan, driver Maker 1.2.3; window 2 of this client, open 44 s"
        );
        assert_eq!(parse_uptime("-1 0"), None);
    }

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
        releases.start(StuckDevice(stuck), closed_window(), start);
        assert!(releases.take_overdue(start).is_empty());
        assert_eq!(releases.due(), Some(start + OVERDUE_AFTER));
        // Reported once, and the loop is not woken for it again.
        assert_eq!(releases.take_overdue(start + OVERDUE_AFTER).len(), 1);
        assert!(releases.take_overdue(start + OVERDUE_AFTER * 2).is_empty());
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
        releases.start(StuckDevice(stuck), closed_window(), Instant::now());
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
        releases.start(Witness(dropped), closed_window(), start);
        assert_ne!(
            witness.recv_timeout(LONG).unwrap(),
            std::thread::current().id()
        );
        assert!(releases.wait(LONG));
        assert!(releases.take_overdue(start + OVERDUE_AFTER).is_empty());
        assert_eq!(releases.due(), None);
    }
}
