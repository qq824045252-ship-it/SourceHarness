//! One bounded-wait file lock, shared by every place that takes a lock.
//!
//! Every lock in the session layer used to be a bare `File::try_lock`, which
//! means "refuse instantly if anyone holds it". That is the wrong contract for
//! all of them, because every holder releases within milliseconds: a merge
//! finishes in tens of ms, and a session that is being reopened in the same
//! process has already dropped its guard by the time the next `open` runs. A
//! bare `try_lock` turned those ordinary overlaps into hard errors, and the
//! race only ever fired under CI's parallel test runner (Linux flock, one
//! `working_set_preloads_*` reopen, 1 in ~20 full-suite runs).
//!
//! So the wait is bounded and explicit: a short poll loop turns, say, a
//! concurrent fan-in merge into a transparent queue, while a genuine second
//! interactive session still fails with its original message once the bound
//! expires. Callers keep their own wording, because "workspace already has an
//! open session" and "worker workspace is locked" are different user contracts.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a caller is willing to queue behind the current holder.
pub(super) const LOCK_POLL: Duration = Duration::from_millis(25);

/// Holding the workspace lock is what *defines* an open session, so a second
/// `open` must outlast only the teardown of a session that just dropped. Two
/// seconds is far longer than a field-drop and far shorter than a human
/// deciding to retype a command.
pub(super) const SESSION_WAIT: Duration = Duration::from_secs(2);

/// Merges hold the workspace lock across a manifest capture, then release it
/// before running checks, so the wait only has to cover other merges.
pub(super) const MERGE_WAIT: Duration = Duration::from_secs(5);

/// The journal lock is a backstop behind the workspace lock, never contended on
/// its own, so it only has to cover that same teardown window.
pub(super) const JOURNAL_WAIT: Duration = Duration::from_secs(2);

/// Reclaiming blobs holds the workspace lock across mark-and-sweep, so no
/// session can write content into the set it is deleting against. A CLI caller
/// only has to queue behind a teardown; a live session is a refusal, not a wait.
pub(super) const GC_WAIT: Duration = Duration::from_millis(1500);

#[derive(Debug)]
pub(super) enum LockError {
    /// Someone held it for the whole wait.
    Busy(Duration),
    /// The lock could not be taken for a reason polling will not fix.
    Io(io::Error),
}

impl LockError {
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Busy(wait) => format!(
                "lock acquisition failed because the operation would block and stayed blocked for {}s",
                wait.as_millis() as f64 / 1000.0
            ),
            Self::Io(error) => error.to_string(),
        }
    }
}

/// Open (creating if needed) and exclusively lock `path`, polling until `wait`
/// expires. The returned `File` owns the lock: dropping it releases.
pub(super) fn acquire(path: &Path, wait: Duration) -> Result<File, LockError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(LockError::Io)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(LockError::Io)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(LockError::Busy(wait));
                }
                std::thread::sleep(LOCK_POLL);
            }
            Err(fs::TryLockError::Error(error)) => return Err(LockError::Io(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_holder_is_waited_out_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sourceharness/workspace.lock");
        let guard = acquire(&path, SESSION_WAIT).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(guard);
        });
        let started = Instant::now();
        let taken = acquire(&path, SESSION_WAIT).expect("a released lock must be acquired");
        assert!(started.elapsed() >= Duration::from_millis(100), "{:?}", started.elapsed());
        drop(taken);
        release.join().unwrap();
    }

    #[test]
    fn a_holder_that_outlasts_the_wait_reports_busy_not_io() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.lock");
        let _guard = acquire(&path, SESSION_WAIT).unwrap();
        let error = acquire(&path, Duration::from_millis(60)).expect_err("still held");
        assert!(matches!(error, LockError::Busy(_)), "{error:?}");
        assert!(error.describe().contains("would block"), "{}", error.describe());
    }

    #[test]
    fn a_lock_is_free_the_instant_its_guard_is_dropped() {
        // The exact shape of the CI flake: close a session, immediately reopen.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.lock");
        drop(acquire(&path, SESSION_WAIT).unwrap());
        drop(acquire(&path, SESSION_WAIT).expect("a dropped guard must not leave the lock held"));
    }
}
