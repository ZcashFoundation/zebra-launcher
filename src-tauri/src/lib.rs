//! Zeal: a thin Tauri 2 layer over `launcher-core`.
//!
//! Startup (in [`run`]'s setup hook): resolve the per-user directories,
//! start the launcher log, make sure no other Zeal runs on them
//! ([`launcher_core::instance`]), roll back an interrupted config change of the
//! first node, load the settings and the node list, start the node registry
//! (each node's supervisor, RPC monitor and metrics poller, with its managed
//! `zebrad.toml` keys brought up to date, and one ResourceHub that samples
//! every node's process tree), the computer's sampler, GeoIP, PeerWatch, the
//! crawler and Origins ([`p2p::start`]) and the history
//! recorder, forward their state to the UI (each change of the node list and
//! of a node's status at once, the other values in a tick every 5 s; see
//! [`bridge`]), and start the nodes that start at launch. Quitting stops
//! every node first; see [`exit`].

pub mod app_state;
pub mod bridge;
pub mod commands;
pub mod docs;
pub mod exit;
pub mod logging;
pub mod paths;
pub mod sidecar;
pub mod tray;
pub mod updater;

use std::{sync::Arc, time::Duration};

#[cfg(target_os = "linux")]
use launcher_core::releases::ReleasesConfig;
use launcher_core::{
    firstrun::{self, LegacyLocations, SizeCache},
    herd::HerdConfig,
    instance::{self, ClaimError},
    p2p::{self, P2pCounters},
    pidfile::StaleProcess,
    recorder::{self, RecorderConfig, Sources},
    registry::{self, NodeHandle, RegistryConfig, StartError},
    resources::MachineSampler,
    runtime,
    settings::{SettingsHandle, SettingsStore},
    supervisor::{StartOptions, SupervisorError},
    tick::Visibility,
};
use launcher_types::{NodeEvent, NodeId, NodeInfo, StaleProcessInfo, events};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tracing::Instrument;

use crate::app_state::AppState;

/// Set to `1` to run zebrad with `--shutdown-on-stdin-close`, for testing
/// with a zebrad that has the upstream change.
const STDIN_CLOSE_ENV: &str = "LAUNCHER_STDIN_CLOSE";

/// Startup failed before the supervisor was running.
#[derive(Debug, thiserror::Error)]
enum StartupError {
    #[error(transparent)]
    Paths(#[from] paths::PathsError),
    #[error(transparent)]
    AlreadyRunning(ClaimError),
    #[error("could not load the launcher settings: {0}")]
    Settings(#[from] launcher_core::settings::SettingsError),
    #[error("could not start the nodes' supervisors: {0}")]
    Supervisor(#[from] std::io::Error),
    #[error("could not start the history recorder: {0}")]
    Recorder(std::io::Error),
}

impl StartupError {
    /// Whether the launcher log was opened before the error: the
    /// directories come first, so a path error is in no log.
    fn after_the_log_opened(&self) -> bool {
        !matches!(self, Self::Paths(_))
    }
}

/// Builds and runs the app. Returns when the app exits.
pub fn run() {
    // Whether the window is shown, for the ticks and the herd events. Managed
    // from the start: `set_ui_visible` and the window's hides and shows reach it whether startup
    // succeeded or not.
    let visibility = Visibility::default();
    let app = tauri::Builder::default()
        // Must be the first plugin: a second launch focuses this window and exits.
        // Without a session D-Bus on Linux it lets the second launch run, and the
        // instance lock taken in `start` refuses it instead.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            exit::on_relaunch(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        // Rust-side only: the UI gets no updater permissions; see updater.rs.
        .plugin(tauri_plugin_updater::Builder::new().build())
        // build.rs fails the build unless this list, its COMMANDS and the
        // allow-* permissions in capabilities/main.json agree.
        .invoke_handler(tauri::generate_handler![
            commands::list_nodes,
            commands::add_node,
            commands::update_node,
            commands::remove_node,
            commands::get_status,
            commands::subscribe_logs,
            commands::unsubscribe_logs,
            commands::log_history,
            commands::start_node,
            commands::start_node_killing_stale,
            commands::stop_node,
            commands::restart_node,
            commands::read_config,
            commands::apply_config,
            commands::reset_config,
            commands::get_settings,
            commands::set_settings,
            commands::get_node_peers,
            commands::get_peers,
            commands::get_origins,
            commands::geoip,
            commands::get_node_docs,
            commands::get_series,
            commands::get_peer_history,
            commands::get_herd,
            commands::set_ui_visible,
            commands::open_path,
            commands::get_first_run_info,
            commands::pick_data_dir,
            commands::choose_data_dir,
            commands::pick_program,
            commands::check_program,
            commands::list_releases,
            commands::fetch_release,
            commands::refresh_releases,
            commands::free_space,
            commands::node_ids_with_files,
            commands::import_legacy_state,
            commands::delete_node_data,
            commands::delete_legacy_state,
            commands::copy_diagnostics,
            commands::complete_first_run,
            commands::get_update_state,
            commands::get_update_info,
            commands::check_for_update,
            commands::install_update,
            commands::cancel_update,
        ])
        .manage(visibility.clone())
        .setup(move |app| {
            setup(app.handle(), &visibility);
            Ok(())
        })
        .build(tauri::generate_context!());
    match app {
        Ok(app) => app.run(exit::on_run_event),
        Err(err) => {
            tracing::error!(%err, "could not build the app");
            eprintln!("Zeal could not start: {err}");
            std::process::exit(1);
        }
    }
}

/// Shows, unminimises and focuses the main window: from the tray, a second
/// launch, or the macOS dock.
pub(crate) fn show_main_window<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        window_shown(app, true);
    }
}

/// Notes that Zeal itself showed or hid the main window, for the ticks and
/// the herd events ([`Visibility`]), and tells the UI
/// ([`events::WINDOW_SHOWN`]), whose own asks on a timer (the Dashboard's
/// peer lists), log subscription and 1 Hz clock wait while it is hidden: a
/// webview may not report it to the page.
pub(crate) fn window_shown<R: tauri::Runtime>(app: &AppHandle<R>, shown: bool) {
    if let Some(visibility) = app.try_state::<Visibility>() {
        visibility.set(shown);
    }
    if let Err(err) = app.emit(events::WINDOW_SHOWN, shown) {
        tracing::warn!(%err, "could not emit window_shown");
    }
}

/// The app state, once startup succeeded.
pub(crate) fn try_state<R: tauri::Runtime>(app: &AppHandle<R>) -> Option<AppState> {
    app.try_state::<AppState>()
        .map(|state| state.inner().clone())
}

/// Starts everything. A failure is logged, shown in an error dialog, and ends
/// the app with exit code 1 rather than panicking inside the event loop.
fn setup(app: &AppHandle, visibility: &Visibility) {
    match tauri::async_runtime::block_on(start(app)) {
        Ok(state) => {
            app.manage(state.clone());
            // One snapshot of the settings and the nodes decides who starts
            // which node at launch.
            let plan = launch_plan(&state.settings.current(), &state.registry.infos());
            app.manage(updater::start(app, &state, &plan));
            bridge::forward_nodes(app.clone(), state.registry.clone());
            bridge::forward_ticks(app.clone(), &state, visibility);
            bridge::forward_herd(app.clone(), &state.herd, visibility);
            tray::install(app, &state);
            for id in &plan.start_now {
                if let Ok(node) = state.node(id) {
                    tauri::async_runtime::spawn(start_in_background(
                        app.clone(),
                        state.clone(),
                        node,
                    ));
                }
            }
        }
        Err(err) => {
            tracing::error!(%err, "Zeal could not start");
            eprintln!("Zeal could not start: {err}");
            show_startup_error(app, &err);
        }
    }
}

/// How long the startup error dialog may stay unanswered before the launcher
/// exits anyway, so a dialog that never appeared cannot leave a hidden
/// process behind.
const STARTUP_ERROR_DIALOG_TIMEOUT: Duration = Duration::from_secs(60);

/// Tells the user why startup failed and, once the log was opened, where it
/// is, then exits with code 1 once the dialog is dismissed. The dialog is not modal to the event
/// loop: `setup` runs on the main thread, where a blocking dialog must not.
///
/// The process also exits with code 1 if the dialog plugin drops the
/// callback without calling it (the dialog could not be shown), or if no
/// answer arrives within [`STARTUP_ERROR_DIALOG_TIMEOUT`].
fn show_startup_error(app: &AppHandle, err: &StartupError) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
        window_shown(app, false);
    }
    let log_hint = match app.path().app_log_dir() {
        Ok(dir) if err.after_the_log_opened() => {
            format!("\n\nThe launcher log is in {}.", dir.display())
        }
        _ => String::new(),
    };
    let (answered, answer) = std::sync::mpsc::channel::<()>();
    let handle = app.clone();
    let watchdog = std::thread::Builder::new()
        .name("startup-error-dialog".into())
        .spawn(move || {
            match answer.recv_timeout(STARTUP_ERROR_DIALOG_TIMEOUT) {
                Ok(()) => {
                    tracing::info!("startup error dialog dismissed; exiting");
                    handle.exit(1);
                    return;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    tracing::error!("the startup error dialog could not be shown; exiting");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => tracing::error!(
                    secs = STARTUP_ERROR_DIALOG_TIMEOUT.as_secs(),
                    "the startup error dialog got no answer; exiting"
                ),
            }
            // The event loop may be what keeps the dialog from showing.
            std::process::exit(1);
        });
    if let Err(err) = watchdog {
        tracing::error!(%err, "could not watch the startup error dialog; exiting");
        std::process::exit(1);
    }
    app.dialog()
        .message(format!("Zeal could not start:\n\n{err}{log_hint}"))
        .title("Zeal")
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::Ok)
        .show(move |_| {
            let _ = answered.send(());
        });
}

/// The startup sequence up to a running registry. Runs inside the Tokio
/// runtime, which the registry, its nodes' actors and the settings actor
/// need.
async fn start(app: &AppHandle) -> Result<AppState, StartupError> {
    let paths = paths::resolve(app)?;
    // Panics go to the log; with no log, the hook still keeps quiet the expected ones and those
    // of the P2P threads, whose messages may hold a peer's IP.
    launcher_core::panics::install_hook();
    let notes = match logging::init(&paths.launcher_log()) {
        Ok(notes) => Some(notes),
        Err(err) => {
            eprintln!("Zeal is running without a log file: {err}");
            None
        }
    };
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        config_dir = %paths.config_dir().display(),
        data_dir = %paths.data_dir().display(),
        log_dir = %paths.log_dir().display(),
        "Zeal starting"
    );

    // Before anything is read: a second Zeal would run the same nodes.
    let instance = match instance::claim(&paths, instance::HANDOFF).await {
        Ok(lock) => Some(lock),
        Err(err @ ClaimError::AlreadyRunning { .. }) => {
            return Err(StartupError::AlreadyRunning(err));
        }
        Err(err) => {
            tracing::warn!(%err, "could not make sure no other Zeal is running");
            None
        }
    };

    // Before the settings are read: migrating a single-node launcher's
    // settings reads the P2P port from the first node's zebrad.toml. The
    // registry checks every node again.
    let recovered = runtime::recover_launcher_node(&paths);

    // A node saved before Zeal gave each node its own peer cache starts from
    // a copy of zebrad's shared one.
    let settings = SettingsStore::open_with(
        &paths,
        LegacyLocations::current().zebra_cache_dir.as_deref(),
    );
    // Logged about the node in those files, which the list names, so the
    // line reaches that node's log; logged even when the list is unreadable.
    let nodes = settings.as_ref().map(SettingsHandle::nodes);
    recovered.log(nodes.as_deref().unwrap_or_default());
    let settings = settings?;

    let sizes = Arc::new(SizeCache::default());
    let stdin_close = std::env::var_os(STDIN_CLOSE_ENV).is_some_and(|v| v == "1");
    let sidecar_paths = paths.clone();
    let mut config = RegistryConfig::with_resolver(paths.clone(), move |spec| {
        registry::resolve_program(spec, |channel| sidecar::resolve(&sidecar_paths, channel))
    });
    config.customize = Some(Arc::new(move |_node, supervisor| {
        supervisor.command.shutdown_on_stdin_close = stdin_close;
    }));
    config.sizes = sizes.clone();
    // Zebra's and Zakura's releases, which nodes run once downloaded and verified.
    #[cfg(target_os = "linux")]
    let releases = {
        let releases = launcher_core::releases::spawn(ReleasesConfig::new(&paths));
        config.releases = Some(releases.clone());
        releases
    };
    // Made first, so the registry's hub can tell the recorder of each run's end.
    let (recorder_tx, recorder_rx) = recorder::channel();
    config.recorder = Some(recorder_tx.clone());
    let registry = registry::spawn(config, settings.clone())?;
    // From here on the launcher's own events show in the Logs tab too.
    if let Some(notes) = notes {
        logging::forward_notes(notes, registry.clone());
    }
    // The registry's ResourceHub samples every node's process tree and Zeal's
    // own in one pass; the MachineSampler samples the computer and the volumes
    // of the nodes' data folders.
    let machine = MachineSampler::spawn(registry.watch_data_dirs());
    // Zeal's P2P bytes from its start: made here, so turning crawling off and on keeps them.
    let counters = Arc::new(P2pCounters::default());
    // GeoIP, idle until the map asks for its download; each Running node's peers, asked once a
    // minute through its own RPC and placed with GeoIP's table; and while Network crawling is
    // on, the crawler, and Origins, which confirms its first sightings.
    let (geo, peers, map) = p2p::start(&paths, settings.watch(), &registry, Arc::clone(&counters));
    // A row of every node, of Zeal and of the computer every 10 s, on disk, with each node's
    // peer counts from PeerWatch and Zeal's P2P bytes.
    let recorder = recorder::spawn(
        RecorderConfig::new(paths.clone()),
        (recorder_tx, recorder_rx),
        Sources::of(&registry, machine.clone(), peers.samples.clone(), counters),
    )
    .map_err(StartupError::Recorder)?;
    // Each network's herd compares its nodes' chains through their own RPC.
    let herd = launcher_core::herd::spawn(&registry, HerdConfig::default());
    Ok(AppState::new(
        paths,
        registry,
        settings,
        sizes,
        machine,
        herd,
        peers,
        geo,
        map,
        recorder,
        instance,
        #[cfg(target_os = "linux")]
        releases,
    ))
}

/// Who starts which node at launch. Decided once, from one snapshot of the
/// settings and the nodes, so the two paths that can start a node cannot
/// read different ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchPlan {
    /// The nodes `setup` starts right away: those that start at launch,
    /// once the first run is done. Until then the user has not chosen where
    /// the chain state goes, so every node waits for them.
    pub start_now: Vec<NodeId>,
}

impl LaunchPlan {
    /// Whether the post-update health gate may start `node` when the update
    /// stopped it: only when the launcher does not start it anyway, so a
    /// node is never started twice.
    pub fn gate_may_start(&self, node: &NodeId) -> bool {
        !self.start_now.contains(node)
    }
}

/// The [`LaunchPlan`] for `settings` and `nodes`.
pub(crate) fn launch_plan(settings: &launcher_types::Settings, nodes: &[NodeInfo]) -> LaunchPlan {
    let allowed = firstrun::start_allowed(settings).is_ok();
    LaunchPlan {
        start_now: nodes
            .iter()
            .filter(|node| allowed && node.autostart)
            .map(|node| node.id.clone())
            .collect(),
    }
}

/// Starts `node` the way every start without a UI request waiting for the
/// result does: not before the first run is done
/// ([`firstrun::start_allowed`]), not while the node's data is being changed
/// ([`NodeGates::start_permit`](launcher_core::gates::NodeGates::start_permit)),
/// and with a zebrad left by an earlier run reported to the UI with
/// [`events::STALE_PROCESS`]. The error is the message for the log or the
/// caller.
pub(crate) async fn start_node<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    node: &NodeHandle,
) -> Result<(), String> {
    let settings = state.settings.current();
    let started = node
        .start(&settings, StartOptions::default())
        .instrument(tracing::info_span!("node", node = %node.id))
        .await;
    match started {
        Ok(()) => Ok(()),
        Err(StartError::Supervisor(SupervisorError::StaleProcess(stale))) => {
            report_stale_process(app, &node.id, &stale);
            Err(SupervisorError::StaleProcess(stale).to_string())
        }
        Err(err) => Err(err.to_string()),
    }
}

/// [`start_node`] for the places that only log a failure: at launch for
/// the nodes in [`LaunchPlan::start_now`], and from the tray.
pub(crate) async fn start_in_background(app: AppHandle, state: AppState, node: NodeHandle) {
    if let Err(err) = start_node(&app, &state, &node).await {
        tracing::warn!(node = %node.id, %err, "zebrad was not started");
    }
}

/// Tells the UI with [`events::STALE_PROCESS`] that a zebrad from an earlier
/// launcher run of `node` is still alive.
pub(crate) fn report_stale_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    node: &NodeId,
    stale: &StaleProcess,
) {
    tracing::warn!(
        node = %node,
        pid = stale.pid,
        "a zebrad from an earlier launcher run is still running"
    );
    let info = NodeEvent {
        node: node.clone(),
        value: StaleProcessInfo::from(stale),
    };
    if let Err(err) = app.emit(events::STALE_PROCESS, info) {
        tracing::warn!(%err, "could not emit stale_process");
    }
}

#[cfg(test)]
mod tests {
    use launcher_core::{nodes::NodeSpec, paths::Paths};
    use launcher_types::{Network, Settings};

    use super::{StartupError, launch_plan, paths::PathsError};

    #[test]
    fn a_startup_error_points_at_the_log_only_once_it_was_opened() {
        let paths = StartupError::Paths(PathsError::Create {
            dir: "/home/me/.config/org.zfnd.zeal".into(),
            source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        });
        assert!(!paths.after_the_log_opened());
        let supervisor = StartupError::Supervisor(std::io::Error::other("no"));
        assert!(supervisor.after_the_log_opened());
    }

    #[test]
    fn launch_plan_starts_each_node_once_at_most() {
        let paths = Paths::under("/root");
        let main = NodeSpec::first(Network::Mainnet).info(&paths);
        let manual = launcher_types::NodeInfo {
            id: launcher_types::NodeId::new("zebrad-testnet").unwrap(),
            autostart: false,
            ..NodeSpec::first(Network::Testnet).info(&paths)
        };
        let nodes = [main.clone(), manual.clone()];
        // A fresh install: every node waits for the first run, and the gate
        // could start any (none ran before an update anyway).
        let fresh = launch_plan(&Settings::default(), &nodes);
        assert!(fresh.start_now.is_empty());
        assert!(fresh.gate_may_start(&main.id));
        // The first run is done: setup starts the node that starts at
        // launch, the gate only the one that does not.
        let done = Settings {
            first_run_done: true,
            ..Settings::default()
        };
        let plan = launch_plan(&done, &nodes);
        assert_eq!(plan.start_now, std::slice::from_ref(&main.id));
        assert!(!plan.gate_may_start(&main.id));
        assert!(plan.gate_may_start(&manual.id));
    }
}
