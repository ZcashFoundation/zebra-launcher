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
//! ends, however it ends. A Zeal that is quitting says so in the lock file,
//! and a launch meanwhile waits for it to exit and then starts: the restart
//! that the plugin's handover gives where it works.

use std::{
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use tokio::sync::watch;

use crate::paths::Paths;

/// How long [`claim`] waits for another Zeal to let go when the app claims
/// at startup: a restart (after an update, or a relaunch asked for while
/// quitting) starts the new Zeal just before the old one exits. A Zeal that
/// is quitting may ask for longer ([`InstanceLock::mark_quitting`]).
pub const HANDOFF: Duration = Duration::from_secs(5);

/// The lock this Zeal holds; dropping the last clone releases it.
#[derive(Clone, Debug)]
pub struct InstanceLock {
    file: Arc<Held>,
}

/// The locked lock file, unlocked when the last clone of its [`InstanceLock`] drops.
#[derive(Debug)]
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        // Closing the file would release the lock only once every copy of its descriptor is
        // closed, and a process that another thread is starting holds a copy until it execs.
        let _ = self.0.unlock();
    }
}

/// What a quitting Zeal writes into the lock file, before the seconds its
/// exit may still take ([`InstanceLock::mark_quitting`]).
const QUITTING: &str = "quitting ";

/// The longest a quitting Zeal's mark holds a launch: longer than any exit
/// takes (120 s for an update install, an hour and 10 s for the longest stop
/// grace, 10 s for the history's flush), so a garbled mark cannot hold one
/// for good.
const QUITTING_WAIT_MAX: Duration = Duration::from_secs(2 * 60 * 60);

impl InstanceLock {
    /// Notes in the lock file that this Zeal is quitting, and may take up
    /// to `within` to exit: a launch meanwhile waits that long for the lock
    /// ([`claim`]), not only [`HANDOFF`], so it starts once this Zeal exits.
    /// Such a launch reaches [`claim`] only where the single-instance plugin
    /// lets it run, on Linux without a session D-Bus; elsewhere the plugin
    /// hands it to this Zeal, which restarts after its exit.
    ///
    /// The mark is written over the one before and then cut to its length,
    /// so a launch waiting on it never reads an empty file while the exit
    /// marks again: an empty file means another Zeal took the lock.
    pub fn mark_quitting(&self, within: Duration) -> io::Result<()> {
        let mark = format!("{QUITTING}{}", within.as_secs());
        let mut file = &self.file.0;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(mark.as_bytes())?;
        file.set_len(mark.len() as u64)
    }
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
/// another Zeal to release it, and then, if that Zeal is quitting, as long as
/// it said its exit may still take ([`InstanceLock::mark_quitting`]), for as
/// long as its mark is there. The Zeal that takes the lock when it exits
/// empties the file, so a second launch meanwhile is refused then.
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
    let mut deadline = tokio::time::Instant::now().checked_add(wait);
    let mut waited_for_a_quit = false;
    loop {
        match file.try_lock() {
            Ok(()) => {
                // A mark left there is an earlier Zeal's.
                if let Err(err) = file.set_len(0) {
                    tracing::warn!(%err, path = %path.display(), "could not clear the instance lock file");
                }
                return Ok(InstanceLock {
                    file: Arc::new(Held(file)),
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = tokio::time::Instant::now();
                let out_of_time = deadline.is_some_and(|deadline| now >= deadline);
                if waited_for_a_quit {
                    // With the mark gone, the Zeal that took the lock when the
                    // quitting one exited runs.
                    if out_of_time || quitting_within(&path).is_none() {
                        return Err(ClaimError::AlreadyRunning { path });
                    }
                } else if out_of_time {
                    match quitting_within(&path) {
                        Some(within) => {
                            tracing::info!(
                                secs = within.as_secs(),
                                "another Zeal is quitting; this one starts once it exits"
                            );
                            waited_for_a_quit = true;
                            deadline = now.checked_add(within);
                        }
                        None => return Err(ClaimError::AlreadyRunning { path }),
                    }
                }
                tokio::time::sleep(RETRY).await;
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(ClaimError::Io { path, source });
            }
        }
    }
}

/// [`claim`], given up once `quit` holds true: the user quit (a signal, say) while this Zeal
/// waited for another one to exit, which may take up to [`QUITTING_WAIT_MAX`]. `None` then, and
/// nothing is claimed. A `quit` whose sender is gone gives nothing up.
pub async fn claim_unless_quit(
    paths: &Paths,
    wait: Duration,
    mut quit: watch::Receiver<bool>,
) -> Option<Result<InstanceLock, ClaimError>> {
    tokio::select! {
        claimed = claim(paths, wait) => Some(claimed),
        Ok(_) = quit.wait_for(|quit| *quit) => None,
    }
}

/// How long the Zeal holding the lock on `path` said its exit may still
/// take, at most [`QUITTING_WAIT_MAX`], or `None` when it is not quitting.
/// On Windows the lock keeps other handles from reading the file, so this is
/// `None` there; the single-instance plugin hands a launch to the quitting
/// Zeal anyway.
fn quitting_within(path: &std::path::Path) -> Option<Duration> {
    let mark = std::fs::read_to_string(path).ok()?;
    let secs = mark.strip_prefix(QUITTING)?.parse().ok()?;
    Some(Duration::from_secs(secs).min(QUITTING_WAIT_MAX))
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

    /// A quit while the launch waits for a quitting Zeal ends the wait at once, with nothing
    /// claimed: the desktop's startup ran the wait on its blocked event loop, so a Ctrl-C
    /// then did nothing for up to 2 h, and the nodes started before the quit (review wave
    /// R55). A quit asked before the wait ends it too.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_quit_ends_the_wait_for_a_quitting_zeal() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = paths(&dir);
        let old = claim(&paths, Duration::ZERO)
            .await
            .expect("nothing else holds the lock");
        old.mark_quitting(QUITTING_WAIT_MAX)
            .expect("the lock file is writable");
        let (quit, quitting) = watch::channel(false);
        let asked = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            quit.send_replace(true);
            quit
        });
        let started = tokio::time::Instant::now();
        let claimed = claim_unless_quit(&paths, HANDOFF, quitting.clone()).await;
        assert!(claimed.is_none(), "{claimed:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        let _quit = asked.await.expect("the task only sleeps and sends");
        assert!(claim_unless_quit(&paths, HANDOFF, quitting).await.is_none());
        // Without a quit, the wait is as long as it was.
        let (_quit, never) = watch::channel(false);
        drop(old);
        claim_unless_quit(&paths, HANDOFF, never)
            .await
            .expect("not quit")
            .expect("the old Zeal exited");
    }

    /// Linux without a session D-Bus: the single-instance plugin lets a
    /// launch run while Zeal quits, and it meets the lock. On Windows the
    /// lock keeps another handle from reading the mark.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_launch_while_zeal_quits_starts_once_it_exits() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = paths(&dir);
        let old = claim(&paths, Duration::ZERO)
            .await
            .expect("nothing else holds the lock");
        // Quit: the nodes take 8 s to stop, within the 80 s the old Zeal gives.
        old.mark_quitting(Duration::from_secs(80))
            .expect("the lock file is writable");
        let exiting = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(8)).await;
            drop(old);
        });
        let new = claim(&paths, HANDOFF)
            .await
            .expect("the launch waits for the quitting Zeal to exit");
        exiting.await.expect("the task only sleeps and drops");
        // The mark was the old Zeal's: a launch while the new one runs is
        // refused after the handoff.
        let start = tokio::time::Instant::now();
        assert!(matches!(
            claim(&paths, HANDOFF).await,
            Err(ClaimError::AlreadyRunning { .. })
        ));
        assert_eq!(start.elapsed(), HANDOFF);
        drop(new);
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_quitting_zeal_holds_a_launch_only_as_long_as_it_said() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = paths(&dir);
        let old = claim(&paths, Duration::ZERO)
            .await
            .expect("nothing else holds the lock");
        old.mark_quitting(Duration::from_secs(20))
            .expect("the lock file is writable");
        // Its exit hangs: the launch gives up after the handoff and the 20 s.
        let start = tokio::time::Instant::now();
        assert!(matches!(
            claim(&paths, HANDOFF).await,
            Err(ClaimError::AlreadyRunning { .. })
        ));
        let waited = start.elapsed();
        assert!(
            waited >= HANDOFF + Duration::from_secs(20)
                && waited <= HANDOFF + Duration::from_secs(21),
            "{waited:?}"
        );
        drop(old);
    }

    /// Two launches while Zeal quits (its blank window invites a second
    /// click): one starts once the old Zeal exits, and the other is refused
    /// then, not when the old Zeal's mark runs out.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_launch_that_loses_the_race_for_a_quitting_zeal_is_refused_once_it_exits() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = paths(&dir);
        let old = claim(&paths, Duration::ZERO)
            .await
            .expect("nothing else holds the lock");
        old.mark_quitting(Duration::from_secs(80))
            .expect("the lock file is writable");
        let exit = Duration::from_secs(8);
        let exiting = tokio::spawn(async move {
            tokio::time::sleep(exit).await;
            drop(old);
        });
        let start = tokio::time::Instant::now();
        let launch = || async {
            let claimed = claim(&paths, HANDOFF).await;
            (claimed, start.elapsed())
        };
        let ((first, first_waited), (second, second_waited)) = tokio::join!(launch(), launch());
        exiting.await.expect("the task only sleeps and drops");
        let (started, refused, refused_after) = match (first, second) {
            (Ok(started), Err(refused)) => (started, refused, second_waited),
            (Err(refused), Ok(started)) => (started, refused, first_waited),
            (first, second) => panic!("exactly one launch starts: {first:?}, {second:?}"),
        };
        assert!(
            matches!(refused, ClaimError::AlreadyRunning { .. }),
            "{refused:?}"
        );
        assert!(
            refused_after >= exit && refused_after <= exit + Duration::from_secs(1),
            "the other launch is refused once the old Zeal exits, after {refused_after:?}"
        );
        drop(started);
    }

    /// The shutdown at the end of the event loop marks again, on macOS with
    /// a shorter install cap. Windows keeps a locked file from being read by
    /// other handles.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_mark_replaces_the_first() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = paths(&dir);
        let old = claim(&paths, Duration::ZERO)
            .await
            .expect("nothing else holds the lock");
        old.mark_quitting(Duration::from_secs(1000))
            .expect("the lock file is writable");
        old.mark_quitting(Duration::from_secs(20))
            .expect("the lock file is writable");
        assert_eq!(
            quitting_within(&paths.instance_lock()),
            Some(Duration::from_secs(20))
        );
        drop(old);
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
