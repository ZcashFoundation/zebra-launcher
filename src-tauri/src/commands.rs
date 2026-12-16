//! The IPC commands the UI calls through `window.__TAURI__.core.invoke`.
//!
//! Argument names are camelCase on the JavaScript side, as Tauri converts
//! them; payloads are the `launcher-types` structs. Errors are strings,
//! except for `apply_config`, which rejects with an [`ApplyError`].
//!
//! A command about one node takes its id as `node`. Its work runs in a
//! tracing span with the node's id, so the launcher lines it logs join that
//! node's log stream only ([`crate::logging`]).

use std::{
    fmt::Display,
    future::Future,
    path::{Path, PathBuf},
};

use launcher_core::{
    apply,
    config::{self, ConfigEditError},
    diagnostics,
    firstrun::{self, LegacyLocations},
    impls,
    perf::summary::page_since,
    registry::{NodeHandle, StartError},
    supervisor::StartOptions,
    tick::Visibility,
};
use launcher_types::{
    ApplyError, ApplyErrorKind, ApplyOutcome, ConfigDocument, FirstRunInfo, ImportOutcome, LogLine,
    Network, NodeDataDirChoice, NodeDocs, NodeDraft, NodeId, NodeInfo, NodeKind, NodeUpdate,
    OpenTarget, PeerInfo, Phase, ReleaseInfo, Settings, Status, ZebradChannel,
    herd::HerdView,
    history::{CompareReply, SeriesKind, SeriesReply, Span},
    map::{GeoCmd, Origins},
    peers::{MAX_COMPARED, PeerHistory, PeersQuery, PeersReport},
    perf::PerfView,
    status::StatusDoc,
};
use tauri::{AppHandle, Runtime, State, ipc::Channel};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use tokio::sync::{mpsc::error::TrySendError, oneshot};
use tracing::Instrument;

use crate::{
    app_state::{AppState, legacy_cache_dir},
    bridge, docs, logging, sidecar,
};

/// The page `open_path` opens for [`OpenTarget::ReleasesPage`].
pub const RELEASES_URL: &str = "https://github.com/ZcashFoundation/zebra-launcher/releases";

fn message(err: impl Display) -> String {
    err.to_string()
}

/// Runs blocking filesystem work off the async runtime, in the caller's
/// tracing span.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let span = tracing::Span::current();
    tauri::async_runtime::spawn_blocking(move || span.in_scope(f))
        .await
        .map_err(message)
}

/// `work` in the span of `node`: what it logs goes to that node's log.
fn on_node<F: Future>(node: &NodeId, work: F) -> tracing::instrument::Instrumented<F> {
    work.instrument(tracing::info_span!("node", node = %node))
}

/// The nodes, in the list's order. Every change is also sent as the `nodes`
/// event.
#[tauri::command]
pub fn list_nodes(state: State<'_, AppState>) -> Vec<NodeInfo> {
    state.registry.infos()
}

/// Adds the node `draft` describes, stopped, and returns it: at most eight
/// nodes, a program of its kind (a picked one is run first), a name and id no
/// other node has, ports no other node has and no other program holds, and a
/// data folder that is not another node's
/// ([`launcher_core::registry::RegistryHandle::add`]).
#[tauri::command]
pub async fn add_node(state: State<'_, AppState>, draft: NodeDraft) -> Result<NodeInfo, String> {
    state.registry.add(draft).await.map_err(message)
}

/// Changes a node's name, start at launch, stop grace period or network
/// ([`launcher_core::registry::RegistryHandle::update`]) and returns it.
#[tauri::command]
pub async fn update_node(
    state: State<'_, AppState>,
    node: NodeId,
    update: NodeUpdate,
) -> Result<NodeInfo, String> {
    on_node(&node, state.registry.update(&node, update))
        .await
        .map_err(message)
}

/// Removes a node: stops it, takes it off the list, and then deletes its
/// chain state when `delete_data` is set (with the rules of
/// `delete_node_data`). Refused for the last node. Returns the bytes freed (0
/// for unknown or kept); an error once the node has left the list names what
/// could not be deleted.
#[tauri::command]
pub async fn remove_node(
    state: State<'_, AppState>,
    node: NodeId,
    delete_data: bool,
) -> Result<u64, String> {
    on_node(&node, state.registry.remove(&node, delete_data))
        .await
        .map_err(message)
}

/// The node's supervisor status.
#[tauri::command]
pub fn get_status(state: State<'_, AppState>, node: NodeId) -> Result<Status, String> {
    Ok(state.node(&node)?.supervisor.status())
}

/// Streams the node's output to `channel`: first the retained history (at
/// most 2,000 lines, the supervisor's ring) from `since` on, the lines the UI
/// does not hold yet ([`launcher_core::supervisor::LogSubscription::from_seq`];
/// all of it without), then live lines in batches, each sent 100 ms after its
/// first line or once it holds 1,000
/// ([`launcher_core::stream::pump_logs`]). The window streams one node's log:
/// a newer subscription, to any node, ends this one, and so does
/// `unsubscribe_logs`. The subscription before this one ends even when this
/// one fails: the UI no longer shows that node.
#[tauri::command]
pub async fn subscribe_logs(
    state: State<'_, AppState>,
    node: NodeId,
    since: Option<u64>,
    channel: Channel<Vec<LogLine>>,
) -> Result<(), String> {
    let turn = state.registry.new_log_subscription();
    let node = state.node(&node)?;
    let mut subscription = node.supervisor.subscribe().await.map_err(message)?;
    if let Some(since) = since {
        subscription = subscription.from_seq(since);
    }
    bridge::forward_logs(subscription, channel, turn);
    Ok(())
}

/// Ends the window's log subscription: the UI shows no node's log (no
/// Dashboard or Logs page, or a hidden window).
#[tauri::command]
pub fn unsubscribe_logs(state: State<'_, AppState>) {
    state.registry.end_log_subscription();
}

/// The node's retained log lines with `seq >= since`, oldest first.
#[tauri::command]
pub async fn log_history(
    state: State<'_, AppState>,
    node: NodeId,
    since: u64,
) -> Result<Vec<LogLine>, String> {
    let lines = state
        .node(&node)?
        .supervisor
        .history_since(since)
        .await
        .map_err(message)?;
    Ok(lines.iter().map(|line| LogLine::clone(line)).collect())
}

/// Starts the node and waits until zebrad's RPC answers (phase `Running`), or
/// at most `START_REPLY_WAIT` (30 s) with zebrad still `Starting`; a stop sent
/// meanwhile ends the wait, and the start returns `Ok`. Fails
/// when a zebrad from an earlier launcher run is still alive (see
/// `status.stale`); `start_node_killing_stale` handles that case. Fails
/// before the first run is done ([`firstrun::start_allowed`]).
#[tauri::command]
pub async fn start_node(state: State<'_, AppState>, node: NodeId) -> Result<(), String> {
    let handle = state.node(&node)?;
    let settings = state.settings.current();
    on_node(&node, handle.start(&settings, StartOptions::default()))
        .await
        .map_err(message)
}

/// Terminates a zebrad left behind by an earlier launcher run of the node,
/// then starts it. Fails before the first run is done, without terminating
/// anything.
#[tauri::command]
pub async fn start_node_killing_stale(
    state: State<'_, AppState>,
    node: NodeId,
) -> Result<(), String> {
    let handle = state.node(&node)?;
    let settings = state.settings.current();
    on_node(
        &node,
        handle.start(
            &settings,
            StartOptions {
                kill_stale: true,
                ..StartOptions::default()
            },
        ),
    )
    .await
    .map_err(message)
}

/// Stops the node and waits until zebrad exited.
#[tauri::command]
pub async fn stop_node(state: State<'_, AppState>, node: NodeId) -> Result<(), String> {
    let handle = state.node(&node)?;
    on_node(&node, handle.supervisor.stop())
        .await
        .map_err(message)
}

/// Stops the node, then starts it again. Like `start_node`, fails before the
/// first run is done.
#[tauri::command]
pub async fn restart_node(state: State<'_, AppState>, node: NodeId) -> Result<(), String> {
    let handle = state.node(&node)?;
    let settings = state.settings.current();
    on_node(&node, handle.restart(&settings))
        .await
        .map_err(message)
}

/// The node's managed `zebrad.toml` with its compare-and-swap token.
#[tauri::command]
pub async fn read_config(
    state: State<'_, AppState>,
    node: NodeId,
) -> Result<ConfigDocument, String> {
    let paths = state.node(&node)?.paths;
    blocking(move || config::read(&paths))
        .await?
        .map_err(message)
}

/// Replaces the node's `zebrad.toml` with a fresh minimal file holding only
/// the managed keys, keeping the old file as `zebrad.toml.before-reset`, and
/// returns the new document ([`launcher_core::registry::RegistryHandle::reset_config`]).
/// Only while the node is stopped or failed: it holds the same gate as the
/// data changes, so zebrad cannot start in the middle, and refuses while a
/// configuration change is being applied.
#[tauri::command]
pub async fn reset_config(
    state: State<'_, AppState>,
    node: NodeId,
) -> Result<ConfigDocument, String> {
    on_node(&node, state.registry.reset_config(&node))
        .await
        // The UI says what failed ("Could not reset the config"), so only the cause here.
        .map_err(message)
}

/// An [`ApplyError`] of `kind` saying `message`.
pub fn apply_error(kind: ApplyErrorKind, message: impl Display) -> ApplyError {
    ApplyError {
        kind,
        message: message.to_string(),
    }
}

/// Saves `text` as the node's `zebrad.toml` and, if the node was running,
/// restarts it with the new file: [`apply::apply_and_restart`], behind the
/// node's permits.
///
/// `token` is the one `read_config` returned. When the node is not running
/// (stopped, or failed and waiting for the user) the file is saved and the
/// outcome is `applied`; zebrad reads it on its next start. While zebrad is
/// stopping the save is refused (`busy`). Otherwise zebrad is restarted: if
/// it refuses the file as a configuration error, the previous file is
/// restored, zebrad is started with it, and the outcome is `rolled_back` with
/// zebrad's message. A launcher exit during the restart restores the previous
/// file too, keeping the new one as `zebrad.toml.abandoned` (error `closed`).
/// A start refused before anything ran (a port taken, a stale zebrad, a spawn
/// that failed) restores the previous file and leaves zebrad stopped (error
/// `not_started`). The save waits for the restart until zebrad's RPC
/// answers, or at most `START_REPLY_WAIT` (30 s) with zebrad still starting:
/// both are `applied`. Any other start failure keeps the new file (zebrad got
/// past loading it): the outcome is `not_started`, and the status shows the
/// rest. Rejections leave the file unchanged. A running node's program saved since it started
/// is given to its supervisor first ([`launcher_core::registry::NodeHandle::program_for_restart`]), so the restart runs
/// it: one that cannot be had (a release that does not download) refuses the save (error
/// `busy`, "the node's program is not ready, so nothing was saved: <why>") and leaves the node
/// running. The node's status names a release it downloads meanwhile; a node that stops,
/// exits or fails meanwhile ends that wait, and the save goes on as for such a node.
#[tauri::command]
pub async fn apply_config(
    state: State<'_, AppState>,
    node: NodeId,
    text: String,
    token: String,
) -> Result<ApplyOutcome, ApplyError> {
    let handle = state
        .node(&node)
        .map_err(|err| apply_error(ApplyErrorKind::Internal, err))?;
    on_node(&node, apply_gated(handle, text, token)).await
}

/// `apply_config` for the node `handle`, in the caller's span: the node's
/// config gate ([`ApplyErrorKind::ApplyInProgress`] while another apply
/// runs), its start permit and the program for the restart (both
/// [`ApplyErrorKind::Busy`]), then [`apply::apply_and_restart`].
pub async fn apply_gated(
    handle: NodeHandle,
    text: String,
    token: String,
) -> Result<ApplyOutcome, ApplyError> {
    let _config = handle
        .gates
        .config_writer
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            apply_error(
                ApplyErrorKind::ApplyInProgress,
                ConfigEditError::ApplyInProgress,
            )
        })?;
    // Held across the stop and the start, so the node data cannot change
    // while zebrad is briefly stopped. Taken before anything is written, so
    // a refusal leaves the file unchanged.
    let _start = handle.gates.start_permit().map_err(|_| {
        apply_error(
            ApplyErrorKind::Busy,
            "the node data is being changed; apply the configuration when that has finished",
        )
    })?;

    // The restart runs a program saved while the node ran, or nothing is written.
    handle.program_for_restart().await.map_err(|err| {
        // The reason alone: "nothing was saved" takes the place of "nothing was stopped".
        let err = match err {
            StartError::ProgramNotReady(why) => why,
            err => err.to_string(),
        };
        let why = format!("the node's program is not ready, so nothing was saved: {err}");
        apply_error(ApplyErrorKind::Busy, why)
    })?;
    let keys = handle.managed_keys();
    apply::apply_and_restart(&handle.paths, &handle.supervisor, text, token, &keys).await
}

/// The launcher settings.
#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Settings {
    state.settings.current()
}

/// Validates and saves `settings`, returning what was saved. They are the
/// launcher's own (updates, appearance, the tray, Grafana); a node's settings
/// change with `update_node` and `choose_data_dir`. `first_run_done` is kept
/// as it is: only `complete_first_run` sets it.
#[tauri::command]
pub async fn set_settings(
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<Settings, String> {
    state
        .settings
        .update(move |current| launcher_core::settings::apply_from_ui(current, settings))
        .await
        .map_err(message)
}

/// The node's latest peer list from PeerWatch, which asks each Running node
/// once a minute (`getpeerinfo`): this asks the node nothing. `None` while the
/// node is not running and before its run's first list; an error naming the
/// failure's kind once 3 polls in a row failed.
#[tauri::command]
pub async fn get_node_peers(
    state: State<'_, AppState>,
    node: NodeId,
) -> Result<Option<Vec<PeerInfo>>, String> {
    state.node(&node)?;
    state.peers.node_peers(&node).await.map_err(message)
}

/// The connected sets or the address books of `query.network`'s Running nodes,
/// the first 8 in the list's order, compared by IP, from what PeerWatch holds:
/// a connected report asks no node, and a book report starts the
/// `getnodeaddresses` fetches that are due without waiting for them. An unknown
/// network is refused. Mainnet's map, when asked for, also carries the crawl,
/// the only network crawled.
#[tauri::command]
pub async fn get_peers(
    state: State<'_, AppState>,
    query: PeersQuery,
) -> Result<PeersReport, String> {
    let mainnet = query.network == Network::Mainnet;
    let mut report = state.peers.report(query).await.map_err(message)?;
    if let Some(map) = report.map.as_mut().filter(|_| mainnet) {
        map.crawl = Option::clone(&state.crawl.borrow());
    }
    Ok(report)
}

/// `network`'s block origins added after `since`, an earlier answer's `at` (0
/// for all), with their counts, from Origins' view: nothing is asked. Empty
/// while Network crawling is off.
#[tauri::command]
pub fn get_origins(state: State<'_, AppState>, network: Network, since: u64) -> Origins {
    state.origins.view.borrow().origins(network, since)
}

/// Starts the GeoIP download, or cancels it; `get_peers`' map shows how it
/// goes. Desktop only: the download is 84 MB.
#[tauri::command]
pub fn geoip(state: State<'_, AppState>, action: GeoCmd) -> Result<(), String> {
    match state.geo.cmds.try_send(action) {
        Err(TrySendError::Closed(_)) => Err("the GeoIP task has stopped".into()),
        // Full only while the table builds, which drops the commands sent meanwhile.
        Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
    }
}

/// The offline book, configuration and changes pages for the node's bundled
/// zebrad channel, as absolute paths for the sandboxed docs iframe. A node on
/// a release or a picked file has none.
#[tauri::command]
pub async fn get_node_docs<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    node: NodeId,
) -> Result<NodeDocs, String> {
    let channel = state
        .node(&node)?
        .spec()
        .program
        .channel()
        .ok_or("Zeal has offline documentation for its bundled zebrad only")?;
    on_node(&node, blocking(move || docs::load(&app, channel))).await?
}

/// The chart series of `nodes` from the stored history: each a node's id,
/// `zeal` for Zeal's own processes or `machine` for the computer; a name
/// with no history gets none. `span` reads the last 6 h of 10 s rows (1 h,
/// 6 h), the minute rows (1 and 7 days) or the 10-minute rows (30 days,
/// all), back from the newest row, whose time the answer carries (`at`).
/// With `since` (Unix seconds), the `at` of the answer before, only the
/// points of rows taken after it, so a chart that refreshes gets a few; a
/// `since` past `at` (the clock stepped back) gets the whole span, and the
/// answer's `since` is then empty. A node's height, blocks behind and
/// by-height series hold only the rows taken since its network last changed
/// (`node.json`'s `network`), and a `since` from before that change also
/// gets the whole span, with the answer's `since` empty.
#[tauri::command]
pub async fn get_series(
    state: State<'_, AppState>,
    nodes: Vec<String>,
    kind: SeriesKind,
    span: Span,
    since: Option<u64>,
) -> Result<SeriesReply, String> {
    state
        .recorder
        .series(nodes, kind, span, since)
        .await
        .ok_or_else(|| "the history recorder did not answer".to_owned())
}

/// `nodes` (ids; the first 10, each once, an unknown one left out) compared
/// over the block range they all synced on their chain now
/// (`history::CompareReply`); no figures over fewer than 10,000 blocks. Only
/// on demand: it reads every stored row of each node's chain.
#[tauri::command]
pub async fn compare_nodes(
    state: State<'_, AppState>,
    nodes: Vec<String>,
) -> Result<CompareReply, String> {
    (state.recorder.compare(nodes).await)
        .ok_or_else(|| "the history recorder did not answer".to_owned())
}

/// The peer history of `network`'s Running nodes, the first 8 in the list's order: each
/// node's address book and the peers that joined and left it, in at most 60 columns, from
/// its stored minute rows over `range_secs` back from the newest row (15 min, 1 h and 4 h),
/// or from all of its 10-minute rows without it. `since` is as `get_series` takes it.
#[tauri::command]
pub async fn get_peer_history(
    state: State<'_, AppState>,
    network: Network,
    range_secs: Option<u64>,
    since: Option<u64>,
) -> Result<PeerHistory, String> {
    let nodes: Vec<NodeId> = (state.registry.watch_summaries().borrow().iter())
        .filter(|node| node.phase == Phase::Running && node.info.network == network)
        .take(MAX_COMPARED)
        .map(|node| node.info.id.clone())
        .collect();
    (state.recorder.peer_history(nodes, range_secs, since).await)
        .ok_or_else(|| "the history recorder did not answer".to_owned())
}

/// Each network's herd now, Mainnet first. Every change is also sent as the
/// `herd` event, one network at a time.
#[tauri::command]
pub fn get_herd(state: State<'_, AppState>) -> Vec<HerdView> {
    state.herd.views()
}

/// The status document (docs/ALERTS.md), which the Alerts task builds every
/// 10 s, as `GET /status` serves it: without its alert list unless `alerts`.
#[tauri::command]
pub fn get_status_doc(state: State<'_, AppState>, alerts: bool) -> StatusDoc {
    // The Arc is cloned first, so the watch is not held while the document is.
    let shared = state.status.borrow().clone();
    let mut doc = StatusDoc::clone(&shared);
    if !alerts {
        doc.alerts.clear();
    }
    doc
}

/// `network`'s Performance page (docs/PERF.md) with only the chart points
/// after `since` (a point's `seq`, which counts within the page's `rev`);
/// `None` while the network has no perf record.
#[tauri::command]
pub fn get_perf_view(
    state: State<'_, AppState>,
    network: Network,
    since: Option<u64>,
) -> Option<PerfView> {
    // The Arc is cloned first, so the watch is not held while the page is.
    let pages = state.perf.borrow().clone();
    page_since(&pages, network, since)
}

/// Whether the UI's page is shown, from its `visibilitychange` events and
/// once as it starts ([`Visibility`]). While it is hidden no `tick` is built
/// and the `herd` events wait; each call that says shown brings a `tick` with
/// every current value at once and the latest `herd` of a network that
/// changed while hidden.
#[tauri::command]
pub fn set_ui_visible(visibility: State<'_, Visibility>, visible: bool) {
    visibility.set(visible);
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The launcher's source repository, where the observability stack the
/// Grafana tab's setup card describes lives (`docs/observability/`).
const REPO_URL: &str = "https://github.com/ZcashFoundation/zebra-launcher";
/// What the map's attribution links to: DB-IP, and its data's licence.
const DB_IP_URL: &str = "https://db-ip.com";
const CC_BY_URL: &str = "https://creativecommons.org/licenses/by/4.0/";

/// Opens one of a fixed set of locations ([`OpenTarget`]) with the system's
/// default handler. A `target` outside the set is refused by Tauri before
/// this runs. The folder of a node's `zebrad.toml`, its data folder and its
/// metrics page are those of `node`, or of the first node without one. The
/// log folder is the one with `node`'s `zebrad.log`, or the launcher's own
/// without one.
#[tauri::command]
pub fn open_path<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    target: OpenTarget,
    node: Option<NodeId>,
) -> Result<(), String> {
    let opener = app.opener();
    let node_or_first = || match &node {
        Some(id) => state.node(id),
        None => state.first_node(),
    };
    let result = match target {
        OpenTarget::ConfigDir => {
            opener.open_path(path_arg(node_or_first()?.paths.config_dir()), None::<&str>)
        }
        OpenTarget::DataDir => {
            opener.open_path(path_arg(&node_or_first()?.data_dir()), None::<&str>)
        }
        OpenTarget::LogDir => {
            let of = node.as_ref().map(|id| state.node(id)).transpose()?;
            let dir = state.paths.log_folder(of.as_ref().map(|of| &of.paths));
            opener.open_path(path_arg(dir), None::<&str>)
        }
        OpenTarget::ReleasesPage => opener.open_url(RELEASES_URL, None::<&str>),
        OpenTarget::Repo => opener.open_url(REPO_URL, None::<&str>),
        OpenTarget::DbIp => opener.open_url(DB_IP_URL, None::<&str>),
        OpenTarget::CcBy => opener.open_url(CC_BY_URL, None::<&str>),
        // Validated as a loopback http URL when it was saved (`is_loopback_http_url`).
        OpenTarget::Grafana => match state.settings.current().grafana_url {
            Some(url) => opener.open_url(url, None::<&str>),
            None => return Err("no Grafana URL is set".into()),
        },
        // The address zebrad logged as opened in this run; cleared when it exits.
        OpenTarget::MetricsEndpoint => match node_or_first()?.supervisor.status().metrics_addr {
            Some(addr) => opener.open_url(format!("http://{addr}/metrics"), None::<&str>),
            None => return Err("zebrad is not running, so its metrics page is closed".into()),
        },
    };
    result.map_err(message)
}

/// What the first-run flow shows: whether it is due, the default data
/// directory with its free space, and any alpha.4 leftovers. The alpha.4
/// state is measured on the first call only (see [`AppState::sizes`]).
#[tauri::command]
pub async fn get_first_run_info(state: State<'_, AppState>) -> Result<FirstRunInfo, String> {
    let paths = state.paths.clone();
    let settings = state.settings.current();
    let sizes = state.sizes.clone();
    let state_dir = state.first_node()?.state_dir();
    blocking(move || {
        let legacy = firstrun::detect_legacy(&LegacyLocations::current(), &state_dir, &sizes);
        firstrun::first_run_info(&paths, &settings, legacy)
    })
    .await
}

/// The free space, in bytes, on the volume that holds `path` (as given, not
/// trimmed), or of its closest existing ancestor when `path` does not exist
/// yet. Read-only: it creates nothing and saves nothing. `None` when `path`
/// is empty or not absolute, when none of it exists, or when the space
/// cannot be read.
#[tauri::command]
pub async fn free_space(path: String) -> Result<Option<u64>, String> {
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Ok(None);
    }
    blocking(move || firstrun::free_space(&path).ok()).await
}

/// The ids whose folder is in `<app data>/nodes`, which `add_node` gives no
/// new node: the add-node dialog shows the id and folder a new node gets
/// ([`launcher_core::nodes::ids_with_files`]). Read-only.
#[tauri::command]
pub async fn node_ids_with_files(state: State<'_, AppState>) -> Result<Vec<NodeId>, String> {
    let paths = state.paths.clone();
    blocking(move || launcher_core::nodes::ids_with_files(&paths)).await
}

/// Opens the system's folder picker for the data directory. `None` when
/// the user cancelled.
#[tauri::command]
pub async fn pick_data_dir<R: Runtime>(app: AppHandle<R>) -> Result<Option<String>, String> {
    let (tx, rx) = oneshot::channel();
    app.dialog()
        .file()
        .set_title("Choose where Zeal keeps the chain state")
        .set_can_create_directories(true)
        .pick_folder(move |folder| {
            let _ = tx.send(folder);
        });
    let folder = rx.await.map_err(message)?;
    folder
        .map(|folder| {
            folder
                .into_path()
                .map(|path| path.display().to_string())
                .map_err(message)
        })
        .transpose()
}

/// Opens the system's file picker for a node's program. `None` when the user cancelled.
#[tauri::command]
pub async fn pick_program<R: Runtime>(app: AppHandle<R>) -> Result<Option<String>, String> {
    let (tx, rx) = oneshot::channel();
    app.dialog()
        .file()
        .set_title("Choose the program the node runs")
        .pick_file(move |file| {
            let _ = tx.send(file);
        });
    let file = rx.await.map_err(message)?;
    file.map(|file| {
        file.into_path()
            .map(|path| path.display().to_string())
            .map_err(message)
    })
    .transpose()
}

/// Checks a file picked as the program of a node of `kind` by running it with `--version`
/// ([`impls::check_program`]): the version it gives, or why a node cannot take it.
#[tauri::command]
pub async fn check_program(kind: NodeKind, path: String) -> Result<String, String> {
    impls::check_program(kind, PathBuf::from(path), impls::VERSION_LIMIT).await
}

/// The releases of `kind` Zeal offers (its window) or keeps, each with its state, newest first.
/// None off Linux, where neither project publishes binaries.
#[tauri::command]
pub fn list_releases(state: State<'_, AppState>, kind: NodeKind) -> Vec<ReleaseInfo> {
    #[cfg(target_os = "linux")]
    {
        (state.releases.watch().borrow().iter())
            .filter(|release| release.kind == kind)
            .cloned()
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state, kind);
        Vec::new()
    }
}

/// Downloads and verifies `kind`'s release `tag` unless Zeal keeps it unchanged; its progress
/// shows in `list_releases`. Any tag that verifies is fetched, a Zebra beta too.
#[tauri::command]
pub async fn fetch_release(
    state: State<'_, AppState>,
    kind: NodeKind,
    tag: String,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        state
            .releases
            .fetch(kind, &tag)
            .await
            .map(drop)
            .map_err(message)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state, kind, tag);
        Err(launcher_core::nodes::NodeError::ProgramNotOffered.to_string())
    }
}

/// Fetches the release lists from GitHub now, failing with each kind whose
/// list was not fetched and why.
#[tauri::command]
pub async fn refresh_releases(state: State<'_, AppState>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    state.releases.refresh().await.map_err(message)?;
    #[cfg(not(target_os = "linux"))]
    let _ = state;
    Ok(())
}

/// Makes `path`, as the folder picker gave it (not trimmed: a folder's name
/// may end in whitespace), the node's data folder: its chain state then lives
/// in `<path>/state`. The folder is created if needed and must be writable,
/// and may not be another node's; choosing the node's default folder
/// restores the default.
///
/// Only while the node is stopped. The managed `state.cache_dir` in its
/// `zebrad.toml` is updated right away. State in the previous location is
/// left where it is. Returns the node and the free space at `path`; warning
/// about too little space is up to the UI.
#[tauri::command]
pub async fn choose_data_dir(
    state: State<'_, AppState>,
    node: NodeId,
    path: String,
) -> Result<NodeDataDirChoice, String> {
    let (node, free_bytes) = on_node(&node, state.registry.choose_data_dir(&node, &path))
        .await
        .map_err(message)?;
    Ok(NodeDataDirChoice { node, free_bytes })
}

/// Moves the alpha.4 chain state from zebrad's default cache directory into
/// the first node's state directory. Only while that node is stopped; fails
/// without copying anything when the two are on different volumes.
#[tauri::command]
pub async fn import_legacy_state(state: State<'_, AppState>) -> Result<ImportOutcome, String> {
    let first = state.first_node()?;
    let _data = first.gates.data_change_permit()?;
    let state_dir = first.state_dir();
    on_node(
        &first.id,
        blocking(move || {
            let legacy = legacy_cache_dir()?;
            firstrun::import_legacy_state(&legacy, &state_dir).map_err(message)
        }),
    )
    .await?
}

/// Deletes the alpha.4 chain state in zebrad's default cache directory
/// (`dirs::cache_dir()/zebra/state`; the peer cache next to it stays) and
/// returns the bytes freed, from the size `get_first_run_info` measured, or 0
/// (unknown). Only while the first node is stopped; refuses when a node's
/// own state directory is inside the zebra cache directory. The UI asks for
/// confirmation first.
#[tauri::command]
pub async fn delete_legacy_state(state: State<'_, AppState>) -> Result<u64, String> {
    let first = state.first_node()?;
    let _data = first.gates.data_change_permit()?;
    let state_dirs: Vec<PathBuf> = state
        .registry
        .nodes()
        .iter()
        .map(|node| node.state_dir())
        .collect();
    let sizes = state.sizes.clone();
    blocking(move || {
        let legacy = legacy_cache_dir()?;
        let state_dirs: Vec<&Path> = state_dirs.iter().map(PathBuf::as_path).collect();
        firstrun::delete_legacy_state(&legacy, &state_dirs, &sizes).map_err(message)
    })
    .await?
}

/// Deletes the node's chain state and returns the bytes freed
/// ([`launcher_core::registry::RegistryHandle::delete_data`]). Only while the
/// node is stopped; the UI asks for confirmation first.
#[tauri::command]
pub async fn delete_node_data(state: State<'_, AppState>, node: NodeId) -> Result<u64, String> {
    on_node(&node, state.registry.delete_data(&node))
        .await
        .map_err(message)
}

/// The diagnostics text for a bug report ([`diagnostics::bundle`]): versions,
/// OS, the stable zebrad binary, the settings, the updater's records and the
/// launcher log, then for each node its spec, resolved channel binary, stop grace, status,
/// statistics, RPC problem, newest process tree sample, `zebrad.toml` and the last lines
/// of its log, and the computer's newest sample ([`diagnostics::machine_section`]).
/// The UI copies it to the clipboard.
#[tauri::command]
pub async fn copy_diagnostics(state: State<'_, AppState>) -> Result<String, String> {
    let paths = state.paths.clone();
    let settings = state.settings.current();
    let nodes: Vec<_> = state
        .registry
        .nodes()
        .iter()
        .map(|node| {
            (
                node.info(),
                node.paths.clone(),
                node.supervisor.status(),
                node.stats.borrow().clone(),
                node.rpc_error.borrow().clone(),
                node.resources.borrow().clone(),
                node.supervisor.stop_grace(),
            )
        })
        .collect();
    let machine = state.machine.borrow().clone();
    blocking(move || {
        let sidecar = sidecar::resolve(&paths, ZebradChannel::Stable);
        let reports: Vec<diagnostics::NodeReport<'_>> = nodes
            .iter()
            .map(
                |(info, files, status, stats, rpc_error, resources, stop_grace)| {
                    diagnostics::NodeReport {
                        info,
                        paths: files,
                        sidecar: info
                            .program
                            .channel()
                            .map(|channel| sidecar::resolve(&paths, channel)),
                        status,
                        stats: stats.as_ref(),
                        rpc_error: rpc_error.as_ref(),
                        resources: resources.as_ref(),
                        stop_grace: *stop_grace,
                    }
                },
            )
            .collect();
        let mut text = diagnostics::bundle(
            &paths,
            &settings,
            &reports,
            Some(&sidecar),
            logging::launcher_log_written(),
        );
        text.push_str(&diagnostics::machine_section(machine.as_ref()));
        text
    })
    .await
}

/// Records that the first-run flow is done, so it is not shown again and the
/// nodes that start at launch do from now on.
#[tauri::command]
pub async fn complete_first_run(state: State<'_, AppState>) -> Result<(), String> {
    state
        .settings
        .update(|settings| settings.first_run_done = true)
        .await
        .map(|_| ())
        .map_err(message)
}

/// What the launcher's updater is doing.
#[tauri::command]
pub fn get_update_state(
    updater: State<'_, launcher_core::updates::UpdaterHandle>,
) -> launcher_types::UpdateState {
    updater.state()
}

/// Everything the UI shows about launcher updates: the state, the mode, the
/// stale-check warning, whether this install can update itself, and a
/// post-update health failure.
#[tauri::command]
pub fn get_update_info(
    updater: State<'_, launcher_core::updates::UpdaterHandle>,
) -> launcher_types::UpdateInfo {
    updater.info()
}

/// Checks for a launcher update now and returns the resulting state. Allowed
/// in every update mode, Off included, because the user asked.
#[tauri::command]
pub async fn check_for_update(
    updater: State<'_, launcher_core::updates::UpdaterHandle>,
) -> Result<launcher_types::UpdateState, String> {
    updater.check().await.map_err(message)
}

/// Starts installing the available update: download (if needed), signature
/// check, a graceful stop of every node, install, relaunch. Returns once it
/// started; progress arrives as `update_state` events.
#[tauri::command]
pub async fn install_update(
    updater: State<'_, launcher_core::updates::UpdaterHandle>,
) -> Result<(), String> {
    updater.install().await.map_err(message)
}

/// Cancels an update check, a download, or an automatic-install countdown.
#[tauri::command]
pub async fn cancel_update(
    updater: State<'_, launcher_core::updates::UpdaterHandle>,
) -> Result<(), String> {
    updater.cancel().await.map_err(message)
}
