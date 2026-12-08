//! Quitting stops every node first.
//!
//! On [`RunEvent::ExitRequested`] the exit is prevented, an update install
//! that is replacing the launcher's files is waited for (and none begins any
//! more), every node's supervisor is shut down side by side (graceful stop,
//! then kill after that node's grace period) with an overall cap, and the app
//! exits again with the requested code. The second request
//! passes through because the guard records that the shutdown finished.
//! [`RunEvent::Exit`] is the last resort when the event loop ends before
//! that: it blocks until the shutdown finishes or the cap expires.
//!
//! Tauri does not let a restart request be prevented, so a restart (the
//! updater's after an install, or a second launch while quitting) goes
//! through [`restart`]: the same flow, which asks Tauri for the restart once
//! the nodes stopped.
//!
//! Closing the main window hides it instead when `close_to_tray` is on and
//! the tray icon exists, so the nodes keep running; without a tray (Linux
//! without libappindicator) closing the window quits as above. The tray's
//! Show item, a second launch and the macOS dock icon show it again. A
//! second launch or a dock click while Zeal is quitting asks for a restart
//! instead ([`on_relaunch`]): Zeal starts again once the nodes stopped.

use std::{sync::atomic::Ordering, time::Duration};

use launcher_core::{
    exit::{Ending, OnExitRequest, OnLoopEnd, OnRestart, Relaunch},
    updates::UpdaterHandle,
};
use tauri::{AppHandle, Manager, RunEvent, Runtime, WindowEvent};

use crate::app_state::AppState;

/// A second launch (the single-instance plugin's callback) or a click on
/// the macOS dock icon. While Zeal is quitting, showing the window would be
/// lost when the process exits, so this asks for a restart, which the exit
/// flow carries out once the nodes stopped.
pub fn on_relaunch<R: Runtime>(app: &AppHandle<R>) {
    let relaunch = app
        .try_state::<AppState>()
        .map_or(Relaunch::ShowWindow, |state| state.exit.relaunch());
    match relaunch {
        Relaunch::ShowWindow => crate::show_main_window(app),
        Relaunch::RestartAfterExit => {
            tracing::info!(
                "Zeal was launched again while quitting; it starts again once the nodes stopped"
            );
            restart(app);
        }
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
            match state
                .exit
                .exit_requested(code == Some(tauri::RESTART_EXIT_CODE))
            {
                OnExitRequest::Allow => {}
                OnExitRequest::Prevent => api.prevent_exit(),
                OnExitRequest::PreventAndStart => {
                    api.prevent_exit();
                    run_exit_flow(app, state.inner().clone(), code.unwrap_or(0));
                }
                OnExitRequest::CannotPrevent => {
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
            let hide = !state.exit.started()
                && state.tray_ready.load(Ordering::SeqCst)
                && state.settings.current().close_to_tray;
            if hide && let Some(window) = app.get_webview_window(&label) {
                api.prevent_close();
                if let Err(err) = window.hide() {
                    tracing::warn!(%err, "could not hide the window");
                }
                tracing::info!("window hidden to the tray; the nodes keep running");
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
            tauri::async_runtime::block_on(shutdown(state.inner(), updater(app).as_ref()));
            // Tauri restarts by itself if a restart was asked of it.
            state.exit.finish();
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
        shutdown(&state, updater.as_ref()).await;
        match state.exit.finish() {
            Ending::Restart => app.request_restart(),
            Ending::Exit => app.exit(code),
        }
    });
}

/// How long a quit waits for an update install that is replacing the
/// launcher's files: writing a few hundred MB, even to a slow disk.
const UPDATE_INSTALL_CAP: Duration = Duration::from_secs(120);

/// The updater, once startup started it.
fn updater<R: Runtime>(app: &AppHandle<R>) -> Option<UpdaterHandle> {
    app.try_state::<UpdaterHandle>()
        .map(|updater| updater.inner().clone())
}

/// Waits for an update install under way and keeps any other from
/// beginning, then stops every node and its supervisor, giving up after the
/// caps.
///
/// The nodes' cap is the longest of the supervisors' (they stop side by
/// side): each grace is fixed at launch, while the settings may have changed
/// since.
async fn shutdown(state: &AppState, updater: Option<&UpdaterHandle>) {
    if let Some(updater) = updater
        && tokio::time::timeout(UPDATE_INSTALL_CAP, updater.close_for_exit())
            .await
            .is_err()
    {
        tracing::error!(
            cap_secs = UPDATE_INSTALL_CAP.as_secs(),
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
}
