//! The progress of the app's exit flow, which stops every node before Zeal
//! quits.

use std::sync::atomic::{AtomicBool, Ordering};

/// Records the progress of the exit flow. Atomics only: the flow runs on the
/// event loop thread and in one task.
///
/// Tauri lets an exit request be prevented, so the app prevents the first
/// one and runs the flow: stop the nodes, then exit again, which this guard
/// lets through. A restart request (`RESTART_EXIT_CODE`) cannot be
/// prevented: the event loop ends at once. So a restart is asked of this
/// guard instead ([`ExitGuard::request_restart`]), and the flow asks Tauri
/// for it once the nodes stopped.
#[derive(Debug, Default)]
pub struct ExitGuard {
    /// An exit or a restart was asked for: the nodes are being stopped.
    started: AtomicBool,
    /// The nodes stopped (or their cap ran out): Zeal exits now.
    finished: AtomicBool,
    /// The flow ends with a restart instead of an exit.
    restart: AtomicBool,
}

/// What launching Zeal again does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relaunch {
    /// Zeal runs: show its window.
    ShowWindow,
    /// Zeal is quitting, so its window is about to go: restart once the
    /// nodes stopped.
    RestartAfterExit,
    /// Zeal has no app state, so no exit guard: startup is still making it
    /// (the window shows already), or failed. Then the window is hidden
    /// behind the error dialog, which ends Zeal once answered, and stays so:
    /// every command in it needs the app state and would fail, and closing
    /// it would end Zeal before the dialog was read.
    LeaveWindow,
}

impl Relaunch {
    /// What launching Zeal again does: `guard` is the app state's exit
    /// guard, `None` while startup has made no app state, or failed.
    pub fn of(guard: Option<&ExitGuard>) -> Self {
        guard.map_or(Self::LeaveWindow, ExitGuard::relaunch)
    }
}

/// What an exit request from the event loop does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnExitRequest {
    /// The flow finished: let Zeal exit.
    Allow,
    /// Prevent it and start the flow, which exits again with the requested
    /// code once the nodes stopped.
    PreventAndStart,
    /// Prevent it: the flow is running and exits once the nodes stopped.
    Prevent,
    /// A restart asked of Tauri directly, which Tauri does not let be
    /// prevented: the event loop ends now, and its end stops the nodes
    /// ([`ExitGuard::loop_ended`]).
    CannotPrevent,
}

/// What asking for a restart does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnRestart {
    /// Start the flow; it ends with the restart.
    StartFlow,
    /// The running flow ends with the restart.
    AtTheEnd,
    /// The flow finished: ask Tauri for the restart now.
    Now,
}

/// How the flow ends once the nodes stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// Exit with the requested code.
    Exit,
    /// Ask Tauri for a restart.
    Restart,
}

/// What the end of the event loop does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnLoopEnd {
    /// The flow finished.
    Done,
    /// An exit was asked for, but the loop ended before the nodes stopped:
    /// wait for them here.
    WaitForShutdown,
    /// Nothing asked for an exit: stop the nodes here, and say so.
    Unexpected,
}

impl ExitGuard {
    /// Whether an exit or a restart was asked for.
    pub fn started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    /// What launching Zeal again does at this point of the exit flow.
    pub fn relaunch(&self) -> Relaunch {
        if self.started() {
            Relaunch::RestartAfterExit
        } else {
            Relaunch::ShowWindow
        }
    }

    /// An exit request from the event loop; `restart` when it carries
    /// Tauri's restart code.
    pub fn exit_requested(&self, restart: bool) -> OnExitRequest {
        if self.finished.load(Ordering::SeqCst) {
            OnExitRequest::Allow
        } else if restart {
            self.restart.store(true, Ordering::SeqCst);
            self.started.store(true, Ordering::SeqCst);
            OnExitRequest::CannotPrevent
        } else if self.started.swap(true, Ordering::SeqCst) {
            OnExitRequest::Prevent
        } else {
            OnExitRequest::PreventAndStart
        }
    }

    /// Asks for a restart once the nodes stopped: the updater after an
    /// install, or a second launch while Zeal is quitting.
    ///
    /// Racing [`ExitGuard::finish`]: each stores its flag before it reads
    /// the other's, so at least one of them sees both and asks Tauri for the
    /// restart.
    pub fn request_restart(&self) -> OnRestart {
        self.restart.store(true, Ordering::SeqCst);
        if self.finished.load(Ordering::SeqCst) {
            OnRestart::Now
        } else if self.started.swap(true, Ordering::SeqCst) {
            OnRestart::AtTheEnd
        } else {
            OnRestart::StartFlow
        }
    }

    /// The nodes stopped: how the flow ends.
    pub fn finish(&self) -> Ending {
        self.finished.store(true, Ordering::SeqCst);
        if self.restart.load(Ordering::SeqCst) {
            Ending::Restart
        } else {
            Ending::Exit
        }
    }

    /// The event loop ended.
    pub fn loop_ended(&self) -> OnLoopEnd {
        if self.finished.load(Ordering::SeqCst) {
            OnLoopEnd::Done
        } else if self.started.swap(true, Ordering::SeqCst) {
            OnLoopEnd::WaitForShutdown
        } else {
            OnLoopEnd::Unexpected
        }
    }
}

/// SIGTERM (a logout, a shutdown, `kill`), SIGINT and SIGHUP, which end a process at once
/// unless it handles them: the desktop app quits through its exit flow at each instead, so its
/// nodes stop gracefully and the history is written. Must be made inside a Tokio runtime.
/// Nothing on Windows.
pub struct QuitSignals {
    #[cfg(unix)]
    signals: [(tokio::signal::unix::Signal, &'static str); 3],
}

impl QuitSignals {
    /// Handles the signals from now on.
    pub fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                signals: [
                    (signal(SignalKind::terminate())?, "SIGTERM"),
                    (signal(SignalKind::interrupt())?, "SIGINT"),
                    (signal(SignalKind::hangup())?, "SIGHUP"),
                ],
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    /// The name of the next signal; None when none can come.
    pub async fn next(&mut self) -> Option<&'static str> {
        #[cfg(unix)]
        {
            let [(term, a), (int, b), (hup, c)] = &mut self.signals;
            tokio::select! {
                Some(()) = term.recv() => Some(*a),
                Some(()) = int.recv() => Some(*b),
                Some(()) = hup.recv() => Some(*c),
                else => None,
            }
        }
        #[cfg(not(unix))]
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn each_quit_signal_is_named_instead_of_ending_the_process() {
        use nix::sys::signal::{Signal, raise};

        let mut signals = QuitSignals::new().expect("handled");
        for (signal, name) in [
            (Signal::SIGHUP, "SIGHUP"),
            (Signal::SIGTERM, "SIGTERM"),
            (Signal::SIGINT, "SIGINT"),
        ] {
            raise(signal).expect("raised");
            let next = tokio::time::timeout(std::time::Duration::from_secs(10), signals.next());
            assert_eq!(next.await.expect("in time"), Some(name));
        }
    }

    #[test]
    fn launching_again_while_quitting_restarts_after_the_exit() {
        let guard = ExitGuard::default();
        assert_eq!(guard.relaunch(), Relaunch::ShowWindow);
        // Quit from the tray: the exit request is prevented and the nodes stop.
        assert_eq!(guard.exit_requested(false), OnExitRequest::PreventAndStart);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
        // The second launch asks for a restart, which waits for the nodes.
        assert_eq!(guard.request_restart(), OnRestart::AtTheEnd);
        // The nodes stopped: the flow ends with the restart.
        assert_eq!(guard.finish(), Ending::Restart);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
        assert_eq!(guard.exit_requested(true), OnExitRequest::Allow);
        assert_eq!(guard.loop_ended(), OnLoopEnd::Done);
    }

    #[test]
    fn launching_again_after_a_failed_startup_leaves_the_window_hidden() {
        // Startup failed, so no app state holds a guard: its error dialog
        // shows, and the window hidden behind it stays so.
        assert_eq!(Relaunch::of(None), Relaunch::LeaveWindow);
        // Once startup made the app state, its guard decides.
        let guard = ExitGuard::default();
        assert_eq!(Relaunch::of(Some(&guard)), Relaunch::ShowWindow);
        assert_eq!(guard.exit_requested(false), OnExitRequest::PreventAndStart);
        assert_eq!(Relaunch::of(Some(&guard)), Relaunch::RestartAfterExit);
    }

    #[test]
    fn an_update_restart_stops_the_nodes_before_tauri_restarts() {
        let guard = ExitGuard::default();
        // The updater installed an update: the exit flow stops the nodes
        // first, since Tauri does not let its restart request be prevented.
        assert_eq!(guard.request_restart(), OnRestart::StartFlow);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
        // A quit meanwhile waits for the same flow.
        assert_eq!(guard.exit_requested(false), OnExitRequest::Prevent);
        // The nodes stopped: the flow asks Tauri for the restart, whose exit
        // request and loop end pass through, with no second shutdown.
        assert_eq!(guard.finish(), Ending::Restart);
        assert_eq!(guard.exit_requested(true), OnExitRequest::Allow);
        assert_eq!(guard.loop_ended(), OnLoopEnd::Done);
    }

    #[test]
    fn a_quit_runs_the_exit_flow_once_then_exits() {
        let guard = ExitGuard::default();
        assert_eq!(guard.exit_requested(false), OnExitRequest::PreventAndStart);
        assert_eq!(guard.exit_requested(false), OnExitRequest::Prevent);
        assert_eq!(guard.finish(), Ending::Exit);
        assert_eq!(guard.exit_requested(false), OnExitRequest::Allow);
        assert_eq!(guard.loop_ended(), OnLoopEnd::Done);
        // A restart asked for after the flow ended cannot wait for it.
        assert_eq!(guard.request_restart(), OnRestart::Now);
    }

    #[test]
    fn a_restart_that_cannot_be_prevented_stops_the_nodes_when_the_loop_ends() {
        let guard = ExitGuard::default();
        // Someone asked Tauri for a restart directly: the loop ends at once.
        assert_eq!(guard.exit_requested(true), OnExitRequest::CannotPrevent);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
        // An exit was asked for, so this is no surprise.
        assert_eq!(guard.loop_ended(), OnLoopEnd::WaitForShutdown);
    }

    #[test]
    fn a_loop_end_nobody_asked_for_stops_the_nodes() {
        let guard = ExitGuard::default();
        assert_eq!(guard.loop_ended(), OnLoopEnd::Unexpected);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
        guard.finish();
        assert_eq!(guard.loop_ended(), OnLoopEnd::Done);
    }
}
