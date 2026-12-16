//! Keeps PipeWire from making a thread of the client realtime.
//!
//! On Linux the sound device is usually PipeWire's ALSA plugin, which runs
//! in the client's own process. It asks rtkit for a realtime thread and, for
//! that, gives the whole process a limit of 200 ms of realtime work
//! (`RLIMIT_RTTIME`, soft and hard alike). Past it the kernel kills the
//! client outright, and an unprivileged process cannot raise the limit
//! again. At normal priority the worst that can happen is a gap in the sound.

/// PipeWire uses neither rtkit nor the desktop portal, and sets no limit for
/// them, when this variable is present, whatever its value.
#[cfg(target_os = "linux")]
const DISABLE_RTKIT: &str = "DISABLE_RTKIT";

/// Opts this process, and those it starts, out of rtkit. A value the player
/// set stays as it is. Must be called before any thread is started.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn refuse_realtime_audio() {
    if std::env::var_os(DISABLE_RTKIT).is_none() {
        // SAFETY: the caller has started no thread yet, so nothing can read
        // or write the environment at the same time.
        unsafe { std::env::set_var(DISABLE_RTKIT, "1") };
    }
}

/// Only Linux has rtkit.
#[cfg(not(target_os = "linux"))]
pub(crate) fn refuse_realtime_audio() {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// What the child is to find after the call; unset in an ordinary run.
    const EXPECTED: &str = "OPENAC_TEST_EXPECTED_RTKIT";

    /// Runs in a process of its own (see the test below): the environment
    /// is shared by every test of this one.
    #[test]
    fn child_refuses_realtime_audio() {
        let Some(expected) = std::env::var_os(EXPECTED) else {
            return;
        };
        refuse_realtime_audio();
        assert_eq!(std::env::var_os(DISABLE_RTKIT), Some(expected));
    }

    #[test]
    fn rtkit_is_refused_and_a_value_already_set_is_kept() {
        for (set, expected) in [(None, "1"), (Some("player"), "player")] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "realtime::tests::child_refuses_realtime_audio",
                    "--exact",
                    "--test-threads=1",
                ])
                .env_remove(DISABLE_RTKIT)
                .env(EXPECTED, expected);
            if let Some(value) = set {
                child.env(DISABLE_RTKIT, value);
            }
            let output = child.output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{text}");
            assert!(text.contains("1 passed"), "the child ran no test: {text}");
        }
    }
}
