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

/// How long [`relaunch_reaches_this_zeal`] waits for the session D-Bus.
#[cfg(target_os = "linux")]
const SESSION_BUS_WAIT: Duration = Duration::from_secs(5);

/// Whether launching Zeal again reaches this Zeal, which then shows its
/// window: the app's single-instance plugin hands the launch over. On Linux
/// it does so over the session D-Bus, so without one (WSL without systemd, a
/// session started without dbus) the second launch runs instead and [`claim`]
/// refuses it. Elsewhere the plugin needs nothing. Gives up after 5 s.
pub async fn relaunch_reaches_this_zeal() -> bool {
    #[cfg(target_os = "linux")]
    {
        session_bus_answers(zbus::connection::Builder::session(), SESSION_BUS_WAIT).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Whether a connection made with `bus` connects, authenticates and has its
/// Hello answered within `wait`, as the single-instance plugin's does.
#[cfg(target_os = "linux")]
async fn session_bus_answers(
    bus: zbus::Result<zbus::connection::Builder<'_>>,
    wait: Duration,
) -> bool {
    let answer = match bus {
        Ok(bus) => tokio::time::timeout(wait, bus.build()).await,
        Err(err) => Ok(Err(err)),
    };
    match answer {
        Ok(Ok(_connection)) => true,
        Ok(Err(err)) => {
            tracing::info!(%err, "no session D-Bus: a second launch cannot reach this Zeal");
            false
        }
        Err(_) => {
            tracing::warn!(
                secs = wait.as_secs(),
                "the session D-Bus did not answer: a second launch may not reach this Zeal"
            );
            false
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
    fn the_relaunch_check_can_run_in_a_task() {
        fn spawnable(_: impl Future<Output = bool> + Send + 'static) {}
        spawnable(relaunch_reaches_this_zeal());
    }

    #[cfg(target_os = "linux")]
    mod session_bus {
        use std::os::unix::net::UnixStream;

        use zbus::{Guid, connection::Builder};

        use super::super::*;

        /// Answers the Hello that a bus connection starts with, as a session bus does.
        struct Bus;

        #[zbus::interface(name = "org.freedesktop.DBus")]
        impl Bus {
            fn hello(&self) -> String {
                ":1.1".to_owned()
            }
        }

        #[tokio::test]
        async fn a_relaunch_reaches_a_zeal_on_a_session_bus() {
            let (zeal, bus) = UnixStream::pair().expect("a socket pair can be made");
            let bus = Builder::async_io_unix_stream(bus)
                .server(Guid::generate())
                .expect("a generated guid is valid")
                .p2p()
                .serve_at("/org/freedesktop/DBus", Bus)
                .expect("the bus's path is valid")
                .build();
            // The handshake needs both ends at once.
            let (bus, answered) = tokio::join!(
                bus,
                session_bus_answers(Ok(Builder::async_io_unix_stream(zeal)), SESSION_BUS_WAIT)
            );
            let _bus = bus.expect("the client is this user");
            assert!(answered);
        }

        /// WSL without systemd: no bus behind the address.
        #[tokio::test]
        async fn no_relaunch_reaches_a_zeal_without_a_session_bus() {
            let dir = tempfile::tempdir().expect("the temporary directory can be created");
            let address = format!("unix:path={}", dir.path().join("bus").display());
            assert!(
                !session_bus_answers(Builder::address(address.as_str()), SESSION_BUS_WAIT).await
            );
            assert!(!session_bus_answers(Builder::address("no address"), SESSION_BUS_WAIT).await);
        }

        #[tokio::test]
        async fn a_session_bus_that_never_answers_is_given_up_on() {
            let dir = tempfile::tempdir().expect("the temporary directory can be created");
            let path = dir.path().join("bus");
            // Connections wait in its backlog, unanswered.
            let _listener = std::os::unix::net::UnixListener::bind(&path)
                .expect("a fresh temporary directory takes a socket");
            let address = format!("unix:path={}", path.display());
            assert!(
                !session_bus_answers(
                    Builder::address(address.as_str()),
                    Duration::from_millis(200)
                )
                .await
            );
        }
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
