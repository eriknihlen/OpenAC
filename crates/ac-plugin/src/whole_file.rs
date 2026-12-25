//! Files that appear whole or not at all, and the clearing of what a
//! process that was stopped while writing one left behind.
//!
//! A file is written under a temporary name and renamed into place. The
//! writer holds a lock on the temporary file, which the system releases
//! when the process ends, however it ends: a temporary file whose lock is
//! free, and that is not brand new, belongs to no one.

use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The end of a temporary file's name.
const SUFFIX: &str = ".tmp";

/// How long a temporary file must have been left alone before it counts as
/// left behind. A writer has its file for a moment before it has the lock,
/// and again between closing and renaming it.
const LEFT_ALONE: Duration = Duration::from_secs(60);

/// Puts a file at `path` through a temporary file renamed into place, so a
/// reader never sees half of one and one already open keeps its content.
/// The temporary file is this call's alone: two sessions of one process may
/// be loading the same plugin, and writing on into a file the other just
/// renamed would change it under its readers.
pub(crate) fn write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_extension(format!(
        "{}-{}{SUFFIX}",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    // One a crashed process with this id left behind.
    let _ = std::fs::remove_file(&temporary);
    let written = File::create_new(&temporary)
        .and_then(|mut file| {
            match file.try_lock() {
                // Without locks here nothing is ever cleared either.
                Ok(()) | Err(TryLockError::Error(_)) => {}
                // It is being cleared away.
                Err(TryLockError::WouldBlock) => {
                    return Err(std::io::ErrorKind::WouldBlock.into());
                }
            }
            file.write_all(content)
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Removes the temporary files in `directory` that a stopped process left:
/// those of process `ended`, which is known to have ended, and those left
/// alone for a while. Never one whose lock is held, or cannot be asked for.
pub(crate) fn clear_leftovers(directory: &Path, ended: Option<u32>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(writer) = entry.file_name().to_str().and_then(writer_of) else {
            continue;
        };
        let left_alone = || {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= LEFT_ALONE))
        };
        if ended != Some(writer) && !left_alone() {
            continue;
        }
        let path = entry.path();
        // Held until the file is gone, so that no writer takes it.
        if let Ok(file) = File::open(&path)
            && file.try_lock().is_ok()
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The id of the process that made the temporary file called `name`;
/// `None` for any other file.
fn writer_of(name: &str) -> Option<u32> {
    let (_, tag) = name.strip_suffix(SUFFIX)?.rsplit_once('.')?;
    let (process, count) = tag.split_once('-')?;
    count.parse::<u64>().ok()?;
    process.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    /// Only a file of ours that nobody holds goes, and only once it is old
    /// or its writer is known to have ended.
    #[test]
    fn only_what_nobody_is_writing_is_cleared() {
        let root = std::env::temp_dir().join(format!("openac-leftovers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let old = SystemTime::now() - LEFT_ALONE * 2;
        let make = |name: &str, modified: Option<SystemTime>| {
            let file = File::create_new(root.join(name)).unwrap();
            if let Some(modified) = modified {
                file.set_modified(modified).unwrap();
            }
            file
        };
        make("aa.11-0.tmp", Some(old));
        make("aa.22-0.tmp", None);
        make("aa.33-0.tmp", None);
        make("notes.tmp", Some(old));
        make("aa.index", Some(old));
        let writing_old = make("bb.44-0.tmp", Some(old));
        writing_old.try_lock().unwrap();
        let writing_ended = make("bb.33-1.tmp", None);
        writing_ended.try_lock().unwrap();
        let left = || {
            let mut names: Vec<String> = std::fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };

        clear_leftovers(&root, Some(33));
        assert_eq!(
            left(),
            [
                "aa.22-0.tmp",
                "aa.index",
                "bb.33-1.tmp",
                "bb.44-0.tmp",
                "notes.tmp"
            ]
        );

        // Their writers end.
        drop((writing_old, writing_ended));
        clear_leftovers(&root, None);
        assert_eq!(
            left(),
            ["aa.22-0.tmp", "aa.index", "bb.33-1.tmp", "notes.tmp"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
