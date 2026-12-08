//! One Zeal per user.
//!
//! A second Zeal on the same directories would run the same nodes: it reads
//! the same `launcher.json`, finds the first one's zebrad behind each pid
//! file and offers to stop it as left over from an earlier run, and the two
//! overwrite each other's settings. The desktop app's single-instance plugin
//! hands a second launch to the first Zeal, but on Linux it needs a session
//! D-Bus and lets the second one run when there is none (WSL without systemd,
//! a session started without dbus). So Zeal also takes an exclusive lock on
//! [`Paths::instance_lock`] before it reads anything, and holds it for as
//! long as it runs. The operating system releases the lock when the process
//! ends, however it ends.

use std::{
    fs::{File, OpenOptions},
    io,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use crate::paths::Paths;

/// How long [`claim`] waits for another Zeal to let go when the app claims
/// at startup: a restart (after an update, or a relaunch asked for while
/// quitting) starts the new Zeal just before the old one exits.
pub const HANDOFF: Duration = Duration::from_secs(5);

/// The lock this Zeal holds; dropping the last clone releases it.
#[derive(Clone, Debug)]
pub struct InstanceLock {
    _file: Arc<File>,
}

/// The lock could not be taken.
#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    /// Another Zeal holds the lock.
    #[error("another Zeal is already running for this user (it holds {})", path.display())]
    AlreadyRunning {
        /// The lock file.
        path: PathBuf,
    },
    /// The lock file could not be opened or locked.
    #[error("could not lock {}: {source}", path.display())]
    Io {
        /// The lock file.
        path: PathBuf,
        /// The filesystem error.
        #[source]
        source: io::Error,
    },
}

/// How often [`claim`] tries again while another Zeal holds the lock.
const RETRY: Duration = Duration::from_millis(100);

/// Takes the lock on [`Paths::instance_lock`], waiting up to `wait` for
/// another Zeal to release it.
///
/// The lock is the operating system's whole-file lock on an open file
/// (`flock` on Unix, `LockFileEx` on Windows), so it is per open file, not
/// per process: a second claim in the same process is refused too. The
/// file is opened close-on-exec, so the zebrads Zeal starts never hold it.
pub async fn claim(paths: &Paths, wait: Duration) -> Result<InstanceLock, ClaimError> {
    let path = paths.instance_lock();
    let file = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(source) => return Err(ClaimError::Io { path, source }),
    };
    // A wait too long to add to the clock has no end.
    let deadline = tokio::time::Instant::now().checked_add(wait);
    loop {
        match file.try_lock() {
            Ok(()) => {
                return Ok(InstanceLock {
                    _file: Arc::new(file),
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    return Err(ClaimError::AlreadyRunning { path });
                }
                tokio::time::sleep(RETRY).await;
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(ClaimError::Io { path, source });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(dir: &tempfile::TempDir) -> Paths {
        let paths = Paths::under(dir.path());
        paths
            .ensure_dirs()
            .expect("a fresh temporary directory is writable");
        paths
    }

    #[tokio::test]
    async fn a_second_zeal_on_the_same_directories_is_refused() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = paths(&dir);
        let first = claim(&paths, Duration::ZERO)
            .await
            .expect("nothing else holds the lock");
        let second = claim(&paths, Duration::ZERO).await;
        assert!(
            matches!(&second, Err(ClaimError::AlreadyRunning { path }) if *path == paths.instance_lock()),
            "{second:?}"
        );
        // Every clone holds it.
        let kept = first.clone();
        drop(first);
        assert!(claim(&paths, Duration::ZERO).await.is_err());
        drop(kept);
        claim(&paths, Duration::ZERO)
            .await
            .expect("the first Zeal let go of the lock");
    }

    #[tokio::test]
    async fn a_restart_waits_for_the_old_zeal_to_exit() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = paths(&dir);
        let old = claim(&paths, Duration::ZERO)
            .await
            .expect("nothing else holds the lock");
        let exiting = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(old);
        });
        claim(&paths, HANDOFF)
            .await
            .expect("the old Zeal let go within the handoff");
        exiting.await.expect("the task only sleeps and drops");
    }

    #[test]
    fn the_lock_is_beside_the_settings() {
        let paths = Paths::under("/root");
        assert_eq!(
            paths.instance_lock().parent(),
            paths.settings_file().parent()
        );
    }
}
