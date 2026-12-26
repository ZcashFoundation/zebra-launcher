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

/// What the run-event handler does with an exit request from the event loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitRequestAction {
    /// The flow finished: let Zeal exit.
    Allow,
    /// Prevent it: the flow is running and exits once the nodes stopped.
    Prevent,
    /// Prevent it and run the flow, which exits with `code` once the nodes stopped.
    PreventAndRunFlow {
        /// The requested exit code, 0 when the request carried none.
        code: i32,
    },
    /// A restart asked of Tauri directly, which Tauri does not let be prevented: the event
    /// loop ends now, and its end stops the nodes.
    CannotPrevent,
}

/// What an exit request from the event loop with `code` does: `restart_code` is Tauri's
/// `RESTART_EXIT_CODE`, which marks a restart request.
pub fn on_exit_request(
    guard: &ExitGuard,
    code: Option<i32>,
    restart_code: i32,
) -> ExitRequestAction {
    match guard.exit_requested(code == Some(restart_code)) {
        OnExitRequest::Allow => ExitRequestAction::Allow,
        OnExitRequest::Prevent => ExitRequestAction::Prevent,
        OnExitRequest::PreventAndStart => ExitRequestAction::PreventAndRunFlow {
            code: code.unwrap_or(0),
        },
        OnExitRequest::CannotPrevent => ExitRequestAction::CannotPrevent,
    }
}

/// Where the exit flow ends once the nodes stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowEnd {
    /// In the exit flow's task, which was asked to exit with `code`.
    Task {
        /// The exit code the flow was asked for.
        code: i32,
    },
    /// At the end of the event loop, after which Tauri exits by itself.
    LoopEnd,
}

/// What is asked of Tauri once the nodes stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterShutdown {
    /// Ask for a restart.
    Restart,
    /// Exit with `code`.
    Exit {
        /// The exit code.
        code: i32,
    },
    /// Nothing: the event loop ended, and Tauri exits once the handler returns.
    Nothing,
}

/// What `ending` asks of Tauri where the flow ends (`at`).
///
/// A restart asked of the guard alone (an update installed, then the loop ended before the
/// exit flow asked Tauri) is asked of Tauri at the loop's end too: Tauri restarts after the
/// handler returns, or at once when the loop can take no exit request.
pub fn after_shutdown(ending: Ending, at: FlowEnd) -> AfterShutdown {
    match (ending, at) {
        (Ending::Restart, _) => AfterShutdown::Restart,
        (Ending::Exit, FlowEnd::Task { code }) => AfterShutdown::Exit { code },
        (Ending::Exit, FlowEnd::LoopEnd) => AfterShutdown::Nothing,
    }
}

/// Whether closing the main window hides it instead of quitting: only before the exit flow
/// started, with a tray icon to show it again, and when the settings ask for it.
pub fn close_hides(guard: &ExitGuard, tray_ready: bool, close_to_tray: bool) -> bool {
    !guard.started() && tray_ready && close_to_tray
}

/// SIGTERM (a logout, a shutdown, `kill`), SIGINT and SIGHUP, which end a process at once
/// unless it handles them: the desktop app quits through its exit flow at each instead, so its
/// nodes stop gracefully and the history is written. SIGINT and SIGHUP that Zeal was started
/// with ignored (`nohup zeal &`, or a shell's background job) stay ignored, so closing the
/// terminal does not quit it. Must be made inside a Tokio runtime. Nothing on Windows.
pub struct QuitSignals {
    #[cfg(unix)]
    signals: [(Option<tokio::signal::unix::Signal>, &'static str); 3],
}

/// Whether `signal` is ignored now, as a process started with it ignored inherits it.
#[cfg(unix)]
fn ignored(signal: nix::libc::c_int) -> bool {
    // SAFETY: `sigaction` with no new action only writes the current one into `old`, a
    // plain C struct for which all zeroes is a valid value.
    unsafe {
        let mut old: nix::libc::sigaction = std::mem::zeroed();
        nix::libc::sigaction(signal, std::ptr::null(), &raw mut old) == 0
            && old.sa_sigaction == nix::libc::SIG_IGN
    }
}

impl QuitSignals {
    /// Handles the signals from now on.
    pub fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            // Handling a signal replaces the ignoring Zeal inherited, for good.
            let unless_ignored = |kind: SignalKind| {
                (!ignored(kind.as_raw_value()))
                    .then(|| signal(kind))
                    .transpose()
            };
            Ok(Self {
                signals: [
                    (Some(signal(SignalKind::terminate())?), "SIGTERM"),
                    (unless_ignored(SignalKind::interrupt())?, "SIGINT"),
                    (unless_ignored(SignalKind::hangup())?, "SIGHUP"),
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
                Some(()) = recv(term) => Some(*a),
                Some(()) = recv(int) => Some(*b),
                Some(()) = recv(hup) => Some(*c),
                else => None,
            }
        }
        #[cfg(not(unix))]
        None
    }
}

/// The next of a signal that is handled, or `None` at once for one left ignored.
#[cfg(unix)]
async fn recv(signal: &mut Option<tokio::signal::unix::Signal>) -> Option<()> {
    signal.as_mut()?.recv().await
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

    /// A SIGHUP Zeal was started with ignored (`nohup zeal &`) stays ignored, so closing the
    /// terminal does not quit it (review wave R11), while SIGTERM still asks for the exit. The
    /// check runs in a child process, as a signal's disposition is the whole process's.
    #[cfg(unix)]
    #[test]
    fn an_inherited_ignored_sighup_stays_ignored() {
        const CHILD: &str = "ZEAL_TEST_IGNORED_SIGHUP_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("the test"))
                .args([
                    "--exact",
                    "exit::tests::an_inherited_ignored_sighup_stays_ignored",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .status()
                .expect("the child runs");
            assert!(status.success(), "the child's checks: {status}");
            return;
        }
        use nix::sys::signal::{SigHandler, Signal, raise, signal};

        // SAFETY: ignoring a signal installs no handler code; this child runs no other test.
        unsafe { signal(Signal::SIGHUP, SigHandler::SigIgn) }.expect("ignored");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        runtime.block_on(async {
            let mut signals = QuitSignals::new().expect("handled");
            raise(Signal::SIGHUP).expect("raised");
            let next = tokio::time::timeout(std::time::Duration::from_millis(500), signals.next());
            assert_eq!(next.await.ok(), None, "the SIGHUP is not seen");
            raise(Signal::SIGTERM).expect("raised");
            let next = tokio::time::timeout(std::time::Duration::from_secs(10), signals.next());
            assert_eq!(next.await.expect("in time"), Some("SIGTERM"));
        });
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

    /// Tauri's `RESTART_EXIT_CODE`.
    const RESTART: i32 = i32::MAX;

    /// Each point of the exit flow an exit request can find the guard at.
    const STATES: [&str; 5] = [
        "fresh",
        "quitting",
        "restarting after an update",
        "restarting without a prevention",
        "finished",
    ];

    /// A new guard at `state`, one of [`STATES`].
    fn guard_at(state: &str) -> ExitGuard {
        let guard = ExitGuard::default();
        match state {
            "fresh" => {}
            "quitting" => {
                guard.exit_requested(false);
            }
            "restarting after an update" => {
                guard.request_restart();
            }
            "restarting without a prevention" => {
                guard.exit_requested(true);
            }
            "finished" => {
                guard.exit_requested(false);
                guard.finish();
            }
            _ => unreachable!("not one of STATES: {state}"),
        }
        guard
    }

    #[test]
    fn every_exit_request_code_in_every_state_of_the_flow() {
        use ExitRequestAction::*;
        let codes = [None, Some(0), Some(3), Some(RESTART)];
        let expected: [(&str, [ExitRequestAction; 4]); 5] = [
            (
                "fresh",
                [
                    PreventAndRunFlow { code: 0 },
                    PreventAndRunFlow { code: 0 },
                    PreventAndRunFlow { code: 3 },
                    CannotPrevent,
                ],
            ),
            ("quitting", [Prevent, Prevent, Prevent, CannotPrevent]),
            (
                "restarting after an update",
                [Prevent, Prevent, Prevent, CannotPrevent],
            ),
            (
                "restarting without a prevention",
                [Prevent, Prevent, Prevent, CannotPrevent],
            ),
            ("finished", [Allow, Allow, Allow, Allow]),
        ];
        for (state, (name, actions)) in STATES.into_iter().zip(expected) {
            assert_eq!(state, name);
            for (code, action) in codes.into_iter().zip(actions) {
                // A new guard each time: a request changes the state it finds.
                let guard = guard_at(state);
                assert_eq!(
                    on_exit_request(&guard, code, RESTART),
                    action,
                    "{state}, code {code:?}"
                );
            }
        }
    }

    #[test]
    fn every_ending_in_each_place_the_flow_ends() {
        assert_eq!(
            after_shutdown(Ending::Exit, FlowEnd::Task { code: 3 }),
            AfterShutdown::Exit { code: 3 }
        );
        assert_eq!(
            after_shutdown(Ending::Restart, FlowEnd::Task { code: 3 }),
            AfterShutdown::Restart
        );
        // Tauri exits by itself once the loop's end is handled.
        assert_eq!(
            after_shutdown(Ending::Exit, FlowEnd::LoopEnd),
            AfterShutdown::Nothing
        );
        assert_eq!(
            after_shutdown(Ending::Restart, FlowEnd::LoopEnd),
            AfterShutdown::Restart
        );
    }

    /// Commit 1f4b09be: an update installed, then Cmd+Q ended the event loop before the exit
    /// flow asked Tauri for the restart; the loop's end must ask for it, or the new version
    /// does not start.
    #[test]
    fn a_loop_end_during_an_update_restart_still_restarts() {
        let guard = ExitGuard::default();
        assert_eq!(guard.request_restart(), OnRestart::StartFlow);
        assert_eq!(guard.loop_ended(), OnLoopEnd::WaitForShutdown);
        assert_eq!(
            after_shutdown(guard.finish(), FlowEnd::LoopEnd),
            AfterShutdown::Restart
        );
        // The flow's task, finishing later, asks for the same restart.
        assert_eq!(
            after_shutdown(guard.finish(), FlowEnd::Task { code: 0 }),
            AfterShutdown::Restart
        );
    }

    #[test]
    fn a_second_quit_while_ending_waits_for_the_same_flow() {
        let guard = ExitGuard::default();
        assert_eq!(
            on_exit_request(&guard, Some(2), RESTART),
            ExitRequestAction::PreventAndRunFlow { code: 2 }
        );
        // The tray's Quit again, or a signal: prevented, and no second flow.
        assert_eq!(
            on_exit_request(&guard, None, RESTART),
            ExitRequestAction::Prevent
        );
        assert_eq!(
            after_shutdown(guard.finish(), FlowEnd::Task { code: 2 }),
            AfterShutdown::Exit { code: 2 }
        );
        // The flow's own exit passes through, and so does the loop's end.
        assert_eq!(
            on_exit_request(&guard, Some(2), RESTART),
            ExitRequestAction::Allow
        );
        assert_eq!(guard.loop_ended(), OnLoopEnd::Done);
    }

    #[test]
    fn a_restart_tauri_cannot_prevent_restarts_at_the_loop_end() {
        let guard = ExitGuard::default();
        assert_eq!(
            on_exit_request(&guard, Some(RESTART), RESTART),
            ExitRequestAction::CannotPrevent
        );
        assert_eq!(guard.loop_ended(), OnLoopEnd::WaitForShutdown);
        assert_eq!(
            after_shutdown(guard.finish(), FlowEnd::LoopEnd),
            AfterShutdown::Restart
        );
    }

    #[test]
    fn a_loop_end_nobody_asked_for_exits_once_the_nodes_stopped() {
        let guard = ExitGuard::default();
        assert_eq!(guard.loop_ended(), OnLoopEnd::Unexpected);
        assert_eq!(
            after_shutdown(guard.finish(), FlowEnd::LoopEnd),
            AfterShutdown::Nothing
        );
    }

    #[test]
    fn closing_the_window_hides_it_only_before_quitting_with_a_tray_and_the_setting() {
        for state in STATES {
            let guard = guard_at(state);
            for tray_ready in [false, true] {
                for close_to_tray in [false, true] {
                    let hides = state == "fresh" && tray_ready && close_to_tray;
                    assert_eq!(
                        close_hides(&guard, tray_ready, close_to_tray),
                        hides,
                        "{state}, tray {tray_ready}, setting {close_to_tray}"
                    );
                }
            }
        }
    }
}
