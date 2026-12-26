//! Quitting stops every node first.
//!
//! On [`RunEvent::ExitRequested`] the exit is prevented, an update install
//! that is replacing the launcher's files is waited for (and none begins any
//! more), every node's supervisor is shut down side by side (graceful stop,
//! then kill after that node's grace period) with an overall cap, the history
//! recorder writes and syncs its files, and the app exits again with the
//! requested code. The second request
//! passes through because the guard records that the shutdown finished.
//! [`RunEvent::Exit`] is the last resort when the event loop ends before
//! that (on macOS, Cmd+Q and the Dock's Quit always do): it blocks the main
//! thread until the shutdown finishes or the caps expire, with a short wait
//! for an install on macOS ([`LOOP_END_INSTALL_CAP`]).
//!
//! SIGTERM (a logout, a shutdown, `kill`), SIGINT and SIGHUP ask for an exit as the tray's
//! Quit does ([`crate::quit_on_signals`]), so they run the same flow instead of ending Zeal
//! at once.
//!
//! Tauri does not let a restart request be prevented, so a restart (the
//! updater's after an install, or a second launch while quitting) goes
//! through [`restart`]: the same flow, which asks Tauri for the restart once
//! the nodes stopped.
//!
//! Closing the main window hides it instead when `close_to_tray` is on and
//! the tray icon exists, so the nodes keep running; without a tray (Linux
//! without libappindicator) closing the window quits as above, and so it does
//! on Linux without a session D-Bus, where the desktop may draw no icon and a
//! second launch cannot reach this Zeal to show the window. The tray's
//! Show item, a second launch and the macOS dock icon show it again. Each
//! hide and show is also noted for the ticks and the herd events
//! ([`crate::window_shown`]), which wait while the window is hidden. A
//! second launch or a dock click while Zeal is quitting asks for a restart
//! instead ([`on_relaunch`]): Zeal starts again once the nodes stopped. On
//! Linux without a session D-Bus the second launch runs instead, and waits at
//! the instance lock for this Zeal's exit, which the shutdown marks there
//! ([`launcher_core::instance::InstanceLock::mark_quitting`]). One after a
//! failed startup leaves the window hidden behind the error dialog: every
//! command in it would fail without the app state.

use std::{sync::atomic::Ordering, time::Duration};

use launcher_core::{
    exit::{Ending, ExitGuard, OnExitRequest, OnLoopEnd, OnRestart, Relaunch},
    recorder,
    updates::UpdaterHandle,
};
use tauri::{AppHandle, Manager, RunEvent, Runtime, WindowEvent};

use crate::app_state::AppState;

/// A second launch (the single-instance plugin's callback) or a click on
/// the macOS dock icon. While Zeal is quitting, showing the window would be
/// lost when the process exits, so this asks for a restart, which the exit
/// flow carries out once the nodes stopped. Once startup failed, the window
/// stays hidden behind the error dialog ([`Relaunch::LeaveWindow`]).
pub fn on_relaunch<R: Runtime>(app: &AppHandle<R>) {
    let state = app.try_state::<AppState>();
    match Relaunch::of(state.as_ref().map(|state| &*state.exit)) {
        Relaunch::ShowWindow => crate::show_main_window(app),
        Relaunch::RestartAfterExit => {
            tracing::info!(
                "Zeal was launched again while quitting; it starts again once the nodes stopped"
            );
            restart(app);
        }
        Relaunch::LeaveWindow => tracing::info!(
            "Zeal was launched again before its startup finished, or after it failed; the window is left as it is"
        ),
    }
}

/// Restarts Zeal once the nodes stopped. Asking Tauri directly would end
/// the event loop at once, since its restart request cannot be prevented.
pub fn restart<R: Runtime>(app: &AppHandle<R>) {
    // Without state, startup failed and there is nothing to stop.
    let Some(state) = app.try_state::<AppState>() else {
        app.request_restart();
        return;
    };
    match state.exit.request_restart() {
        OnRestart::StartFlow => run_exit_flow(app, state.inner().clone(), 0),
        OnRestart::AtTheEnd => {}
        OnRestart::Now => app.request_restart(),
    }
}

/// The `App::run` callback.
pub fn on_run_event<R: Runtime>(app: &AppHandle<R>, event: RunEvent) {
    match event {
        RunEvent::ExitRequested { api, code, .. } => {
            // Without state, startup failed and there is nothing to stop.
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            match on_exit_request(&state.exit, code, tauri::RESTART_EXIT_CODE) {
                ExitRequestAction::Allow => {}
                ExitRequestAction::Prevent => api.prevent_exit(),
                ExitRequestAction::PreventAndRunFlow { code } => {
                    api.prevent_exit();
                    run_exit_flow(app, state.inner().clone(), code);
                }
                ExitRequestAction::CannotPrevent => {
                    tracing::info!("Zeal is restarting; the nodes stop first");
                }
            }
        }
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } => {
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            let hide = close_hides(
                &state.exit,
                state.tray_ready.load(Ordering::SeqCst),
                state.settings.current().close_to_tray,
            );
            if hide && let Some(window) = app.get_webview_window(&label) {
                api.prevent_close();
                match window.hide() {
                    Ok(()) => {
                        crate::window_shown(app, false);
                        tracing::info!("window hidden to the tray; the nodes keep running");
                    }
                    Err(err) => tracing::warn!(%err, "could not hide the window"),
                }
            }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => on_relaunch(app),
        RunEvent::Exit => {
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            match state.exit.loop_ended() {
                OnLoopEnd::Done => return,
                OnLoopEnd::WaitForShutdown => {
                    tracing::info!(
                        "the event loop ended before the nodes stopped; waiting for them"
                    );
                }
                OnLoopEnd::Unexpected => {
                    tracing::warn!("exiting without a prior exit request; stopping the nodes");
                }
            }
            // If a shutdown is already running, this waits for the actor to end.
            tauri::async_runtime::block_on(shutdown(
                state.inner(),
                updater(app).as_ref(),
                LOOP_END_INSTALL_CAP,
            ));
            match after_shutdown(state.exit.finish(), FlowEnd::LoopEnd) {
                AfterShutdown::Restart => app.request_restart(),
                AfterShutdown::Exit { code } => app.exit(code),
                AfterShutdown::Nothing => {}
            }
        }
        _ => {}
    }
}

/// Stops the nodes in a task, then exits with `code`, or restarts if a
/// restart was asked for meanwhile.
fn run_exit_flow<R: Runtime>(app: &AppHandle<R>, state: AppState, code: i32) {
    let updater = updater(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        shutdown(&state, updater.as_ref(), UPDATE_INSTALL_CAP).await;
        match after_shutdown(state.exit.finish(), FlowEnd::Task { code }) {
            AfterShutdown::Restart => app.request_restart(),
            AfterShutdown::Exit { code } => app.exit(code),
            AfterShutdown::Nothing => {}
        }
    });
}

/// How long a quit waits for an update install that is replacing the
/// launcher's files: writing a few hundred MB, even to a slow disk.
const UPDATE_INSTALL_CAP: Duration = Duration::from_secs(120);

/// How long the shutdown at the end of the event loop waits for an update
/// install. It blocks the main thread, which on macOS an install that needs
/// admin rights to replace the app waits for (tauri-plugin-updater runs its
/// AppleScript there): a longer wait would only freeze Zeal, and the end of
/// the event loop is how Cmd+Q and the Dock's Quit end Zeal on macOS (tao
/// handles `applicationWillTerminate` only, so they skip
/// [`RunEvent::ExitRequested`]). A few seconds still let an install that
/// needs no admin rights finish its renames, which swap the bundles in one
/// step where the file system can. Elsewhere no part of an install needs the
/// main thread.
#[cfg(target_os = "macos")]
const LOOP_END_INSTALL_CAP: Duration = Duration::from_secs(5);
#[cfg(not(target_os = "macos"))]
const LOOP_END_INSTALL_CAP: Duration = UPDATE_INSTALL_CAP;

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

/// The updater, once startup started it.
fn updater<R: Runtime>(app: &AppHandle<R>) -> Option<UpdaterHandle> {
    app.try_state::<UpdaterHandle>()
        .map(|updater| updater.inner().clone())
}

/// Waits for an update install under way, up to `install_cap`, and keeps any
/// other from beginning, then stops every node and its supervisor, giving up
/// after the nodes' cap, then has the history recorder take its last rows and
/// write and sync its files ([`recorder::RecorderHandle::flush`], at most
/// [`recorder::FLUSH_WAIT`]). When this runs twice (the end of the event loop
/// waits for the exit flow's), the second flush finds the first done.
///
/// First it notes in the instance lock that Zeal is quitting, with the sum
/// of those caps, so a launch the single-instance plugin lets run meanwhile
/// (Linux without a session D-Bus) starts after the exit instead of being
/// refused.
///
/// The nodes' cap is the longest of the supervisors' (they stop side by
/// side): each grace is fixed at launch, while the settings may have changed
/// since.
async fn shutdown(state: &AppState, updater: Option<&UpdaterHandle>, install_cap: Duration) {
    if let Some(instance) = &state.instance {
        let within = install_cap
            .saturating_add(state.registry.shutdown_cap())
            .saturating_add(recorder::FLUSH_WAIT);
        if let Err(err) = instance.mark_quitting(within) {
            tracing::warn!(%err, "could not note in the instance lock that Zeal is quitting");
        }
    }
    if let Some(updater) = updater
        && tokio::time::timeout(install_cap, updater.close_for_exit())
            .await
            .is_err()
    {
        tracing::error!(
            cap_secs = install_cap.as_secs(),
            "the update install did not finish in time; exiting anyway"
        );
    }
    let cap = state.registry.shutdown_cap();
    tracing::info!(cap_secs = cap.as_secs(), "stopping the nodes before exit");
    match tokio::time::timeout(cap, state.registry.shutdown()).await {
        Ok(()) => tracing::info!("the nodes stopped; exiting"),
        Err(_) => tracing::error!(
            cap_secs = cap.as_secs(),
            "the nodes did not stop in time; exiting anyway"
        ),
    }
    // After the nodes, so their runs' ends are in the history.
    if !state.recorder.flush().await {
        tracing::warn!(
            wait_secs = recorder::FLUSH_WAIT.as_secs(),
            "the history recorder did not write its files in time; up to 5 minutes of history may be lost"
        );
    }
}
