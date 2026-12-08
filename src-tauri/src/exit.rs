//! Quitting stops every node first.
//!
//! On [`RunEvent::ExitRequested`] the exit is prevented, an update install
//! that is replacing the launcher's files is waited for (and none begins any
//! more), every node's supervisor is shut down side by side (graceful stop,
//! then kill after that node's grace period) with an overall cap, and the app
//! exits again with the requested code. The second request
//! passes through because the guard records that the shutdown finished.
//! [`RunEvent::Exit`] is the last resort when the event loop ends without a
//! request we could prevent: it blocks until the shutdown finishes or the cap
//! expires.
//!
//! Closing the main window hides it instead when `close_to_tray` is on and
//! the tray icon exists, so the nodes keep running; without a tray (Linux
//! without libappindicator) closing the window quits as above. The tray's
//! Show item, a second launch and the macOS dock icon show it again. A
//! second launch or a dock click while Zeal is quitting asks for a restart
//! instead ([`on_relaunch`]): Zeal starts again once the nodes stopped.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use launcher_core::updates::UpdaterHandle;
use tauri::{AppHandle, Manager, RunEvent, Runtime, WindowEvent};

use crate::app_state::AppState;

/// Records the progress of the exit flow. Atomics only: the flow runs on the
/// event loop thread and in one task.
#[derive(Debug, Default)]
pub struct ExitGuard {
    started: AtomicBool,
    finished: AtomicBool,
}

/// What launching Zeal again does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relaunch {
    /// Zeal runs: show its window.
    ShowWindow,
    /// Zeal is quitting, so its window is about to go: restart once the
    /// nodes stopped.
    RestartAfterExit,
}

impl ExitGuard {
    /// What launching Zeal again does at this point of the exit flow.
    pub fn relaunch(&self) -> Relaunch {
        if self.started.load(Ordering::SeqCst) {
            Relaunch::RestartAfterExit
        } else {
            Relaunch::ShowWindow
        }
    }
}

/// A second launch (the single-instance plugin's callback) or a click on
/// the macOS dock icon. While Zeal is quitting, showing the window would be
/// lost when the process exits, so this asks for a restart: Tauri records it
/// and restarts on [`RunEvent::Exit`], after the shutdown that runs ends with
/// its own exit, which this request does not cut short.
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
            app.request_restart();
        }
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
            if state.exit.finished.load(Ordering::SeqCst) {
                return;
            }
            api.prevent_exit();
            if state.exit.started.swap(true, Ordering::SeqCst) {
                return;
            }
            let state = state.inner().clone();
            let updater = updater(app);
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                shutdown(&state, updater.as_ref()).await;
                state.exit.finished.store(true, Ordering::SeqCst);
                if code == Some(tauri::RESTART_EXIT_CODE) {
                    app.request_restart();
                } else {
                    app.exit(code.unwrap_or(0));
                }
            });
        }
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } => {
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            let hide = !state.exit.started.load(Ordering::SeqCst)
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
            if state.exit.finished.load(Ordering::SeqCst) {
                return;
            }
            state.exit.started.store(true, Ordering::SeqCst);
            tracing::warn!("exiting without a prior exit request; stopping the nodes");
            // If a shutdown is already running, this waits for the actor to end.
            tauri::async_runtime::block_on(shutdown(state.inner(), updater(app).as_ref()));
            state.exit.finished.store(true, Ordering::SeqCst);
        }
        _ => {}
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launching_again_while_quitting_restarts_after_the_exit() {
        let guard = ExitGuard::default();
        assert_eq!(guard.relaunch(), Relaunch::ShowWindow);
        // Quit from the tray: the exit request is prevented and the nodes stop.
        guard.started.store(true, Ordering::SeqCst);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
        // The nodes stopped and the process is exiting.
        guard.finished.store(true, Ordering::SeqCst);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
    }
}
