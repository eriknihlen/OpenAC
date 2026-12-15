//! How a client's process ended (its exit code, or the signal that killed
//! it), what the launcher can cheaply see of the cause, and the note of both
//! kept in the session's folder.

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use ac_host_core::ExitCode;

/// How a client's process ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LauncherSessionEnding {
    /// The process's own exit code; `None` when a signal killed it.
    pub code: Option<i32>,
    /// The signal that killed it (Unix).
    pub signal: Option<i32>,
    /// What else was seen that may explain it, one sentence each.
    pub hints: Vec<String>,
}

impl LauncherSessionEnding {
    /// `exit code 6`, `killed by SIGKILL (9)`, or `no exit code`.
    pub fn describe(&self) -> String {
        match (self.signal, self.code) {
            (Some(signal), _) => format!("killed by {}", signal_text(signal)),
            (None, Some(code)) => format!("exit code {code}"),
            (None, None) => "no exit code".to_owned(),
        }
    }

    /// It did not end through one of the client's own exits: a signal, or a
    /// code the client never returns (a crash).
    pub(super) fn is_abnormal(&self) -> bool {
        const OWN_EXITS: [ExitCode; 6] = [
            ExitCode::Success,
            ExitCode::Usage,
            ExitCode::Configuration,
            ExitCode::Credential,
            ExitCode::Connection,
            ExitCode::Runtime,
        ];
        self.signal.is_some()
            || self
                .code
                .is_some_and(|code| !OWN_EXITS.iter().any(|own| i32::from(own.code()) == code))
    }
}

/// `SIGKILL (9)`, or `signal 34` for one without a name.
pub(super) fn signal_text(signal: i32) -> String {
    #[cfg(unix)]
    if let Ok(known) = nix::sys::signal::Signal::try_from(signal) {
        return format!("{} ({signal})", known.as_str());
    }
    format!("signal {signal}")
}

/// Writes the note of `ending` to `path`, replacing an earlier one.
pub(super) fn write_note(
    path: &Path,
    ending: &LauncherSessionEnding,
    process_id: Option<u32>,
    at: SystemTime,
) -> std::io::Result<()> {
    let mut text = format!(
        "{} The client's process ended: {}.\n",
        crate::time::format_utc(at),
        ending.describe()
    );
    if let Some(id) = process_id {
        text.push_str(&format!("Process id: {id}\n"));
    }
    for hint in &ending.hints {
        text.push_str(hint);
        text.push('\n');
    }
    std::fs::write(path, text)
}

/// How long the client's last output may take to reach its log.
const LOG_SETTLE: Duration = Duration::from_secs(1);
/// How much of the log's end is searched for the closing line.
const LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Says when the client log has no closing line (`[<session id>] ended:`),
/// which a client that shuts down by itself always writes. May wait for
/// [`LOG_SETTLE`]. A log that cannot be read says nothing.
pub(super) fn log_hint(log: &Path, session_id: &str) -> Option<String> {
    let closing = format!("[{session_id}] ended: ");
    let deadline = Instant::now() + LOG_SETTLE;
    loop {
        let tail = read_tail(log);
        if tail.as_ref().is_ok_and(|tail| tail.contains(&closing)) {
            return None;
        }
        if Instant::now() >= deadline {
            return tail
                .is_ok()
                .then(|| "The client log stops without a clean shutdown.".to_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read_tail(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(LOG_TAIL_BYTES)))?;
    let mut bytes = Vec::new();
    file.take(LOG_TAIL_BYTES).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// What the system journal says about a process the system may have killed
/// itself; nothing when the journal cannot be read (the player may lack the
/// right to) or for a signal the system does not enforce its limits with.
#[cfg(target_os = "linux")]
pub(super) fn journal_hint(signal: i32, process_id: u32, since: SystemTime) -> Option<String> {
    use nix::sys::signal::Signal;
    if signal != Signal::SIGKILL as i32 && signal != Signal::SIGXCPU as i32 {
        return None;
    }
    explain_journal(&read_journal(since)?, process_id)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn journal_hint(_signal: i32, _process_id: u32, _since: SystemTime) -> Option<String> {
    None
}

/// The kernel's and rtkit's journal messages since `since`.
#[cfg(target_os = "linux")]
fn read_journal(since: SystemTime) -> Option<String> {
    use std::process::{Command, Stdio};
    const TIMEOUT: Duration = Duration::from_secs(5);
    const MOST_BYTES: u64 = 8 * 1024 * 1024;
    let since = since.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
    let mut child = Command::new("journalctl")
        .args(["--quiet", "--no-pager", "--output=cat"])
        .arg(format!("--since=@{since}"))
        .args(["_TRANSPORT=kernel", "+", "_COMM=rtkit-daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let reader = child.stdout.take().and_then(|stdout| {
        std::thread::Builder::new()
            .name("launcher-journal".into())
            .spawn(move || {
                let mut bytes = Vec::new();
                let _ = stdout.take(MOST_BYTES).read_to_end(&mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            })
            .ok()
    });
    let deadline = Instant::now() + TIMEOUT;
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Does nothing to one that already ended.
    let _ = child.kill();
    let _ = child.wait();
    reader?.join().ok()
}

/// The likely cause `journal` (one message a line) names for `process_id`.
#[cfg(any(target_os = "linux", test))]
fn explain_journal(journal: &str, process_id: u32) -> Option<String> {
    let out_of_memory = format!("Killed process {process_id} ");
    if journal.lines().any(|line| line.contains(&out_of_memory)) {
        return Some(
            "Likely cause: the system ran out of memory, and the kernel killed the client.".into(),
        );
    }
    let realtime = format!(" of process {process_id} ");
    journal
        .lines()
        .any(|line| line.starts_with("Successfully made thread ") && line.contains(&realtime))
        .then(|| {
            "Possible cause: the system gave the client a realtime thread (rtkit), and the kernel \
             kills a process whose realtime thread runs past its time limit (RLIMIT_RTTIME)."
                .into()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ending(code: Option<i32>, signal: Option<i32>) -> LauncherSessionEnding {
        LauncherSessionEnding {
            code,
            signal,
            hints: Vec::new(),
        }
    }

    #[test]
    fn an_ending_names_its_code_or_its_signal() {
        assert_eq!(ending(Some(6), None).describe(), "exit code 6");
        assert_eq!(ending(None, None).describe(), "no exit code");
        #[cfg(unix)]
        assert_eq!(ending(None, Some(9)).describe(), "killed by SIGKILL (9)");
        assert_eq!(ending(None, Some(60)).describe(), "killed by signal 60");
    }

    #[test]
    fn only_a_signal_or_a_foreign_code_is_abnormal() {
        for code in [0, 2, 3, 4, 5, 6] {
            assert!(!ending(Some(code), None).is_abnormal(), "{code}");
        }
        assert!(ending(Some(101), None).is_abnormal());
        assert!(ending(Some(-1), None).is_abnormal());
        assert!(ending(None, Some(9)).is_abnormal());
    }

    #[test]
    fn the_journal_names_a_cause_only_for_this_process() {
        let rtkit = "Successfully made thread 4321 of process 1234 owned by '1000' RT at \
                     priority 20.";
        let memory = "Out of memory: Killed process 1234 (openac) total-vm:1kB, anon-rss:1kB";
        assert!(
            explain_journal(rtkit, 1234)
                .unwrap()
                .contains("RLIMIT_RTTIME")
        );
        assert!(
            explain_journal(&format!("{rtkit}\n{memory}"), 1234)
                .unwrap()
                .contains("out of memory")
        );
        // Another process, a longer id, and the thread's own id.
        for id in [1, 123, 12345, 4321] {
            assert_eq!(explain_journal(&format!("{rtkit}\n{memory}"), id), None);
        }
    }

    #[test]
    fn a_log_without_its_closing_line_is_told() {
        let folder = std::env::temp_dir().join(format!(
            "openac-ending-tests-{}",
            crate::ids::unique_hex32()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let log = folder.join("client.log");
        assert_eq!(log_hint(&log, "s1"), None);
        std::fs::write(&log, "[s1] entered the world\n[s1] cut of").unwrap();
        assert!(log_hint(&log, "s1").is_some());
        std::fs::write(&log, "[s1] ended: logged out (3 objects)\n").unwrap();
        assert_eq!(log_hint(&log, "s1"), None);
        let _ = std::fs::remove_dir_all(&folder);
    }
}
