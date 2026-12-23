//! Typed wrappers around the backend commands and events. Each one goes to Tauri when the page
//! runs in the Tauri webview, to the website's server ([`web`]) on a page zeal-headless served,
//! and to the [mock](crate::mock) backend otherwise. On the website the browser handles a few
//! itself: the visibility and the log's stream (polls), the pickers (a path on the server),
//! `open_path` (its pages on the web), and the first-run and update answers (from the session).

use std::{cell::Cell, fmt};

use launcher_types::{
    ApplyError, ApplyErrorKind, ApplyOutcome, ConfigDocument, FirstRunInfo, ImportOutcome, LogLine,
    Network, NodeDataDirChoice, NodeDocs, NodeDraft, NodeEvent, NodeId, NodeInfo, NodeKind,
    NodeUpdate, OpenTarget, PeerInfo, ReleaseInfo, Settings, StaleProcessInfo, Status, Tick,
    UpdateHealthFailure, UpdateInfo, UpdateState, events,
    herd::HerdView,
    history::{CompareReply, SeriesKind, SeriesReply, Span},
    map::{GeoCmd, Origins},
    peers::{PeerHistory, PeersQuery, PeersReport},
    perf::PerfView,
    status::StatusDoc,
};
use serde::{Serialize, de::DeserializeOwned};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::{
    backend::{is_mock, is_web},
    mock, tauri, web,
};

#[wasm_bindgen]
extern "C" {
    /// `window.__TAURI__.core.convertFileSrc(path)`: an absolute resource path as a webview URL;
    /// of `""`, the asset protocol's root ([`asset_url`]).
    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "core"], js_name = convertFileSrc)]
    fn convert_file_src(path: &str) -> String;
}

/// A failed command, with a message for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError(pub String);

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<JsValue> for ApiError {
    /// Commands reject with a string, an object with a `message`, or a deserialization error.
    fn from(value: JsValue) -> Self {
        if let Some(text) = value.as_string() {
            return ApiError(text);
        }
        if let Some(error) = value.dyn_ref::<js_sys::Error>() {
            return ApiError(error.message().into());
        }
        if let Some(message) = js_sys::Reflect::get(&value, &JsValue::from_str("message"))
            .ok()
            .and_then(|message| message.as_string())
        {
            return ApiError(message);
        }
        ApiError(
            js_sys::JSON::stringify(&value)
                .ok()
                .and_then(|text| text.as_string())
                .unwrap_or_else(|| format!("{value:?}")),
        )
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Sends a mock value through the same JSON (de)serialization as a Tauri payload, so the mock
/// exercises the real `launcher-types` wire shapes (`SystemTime` as
/// `{secs_since_epoch, nanos_since_epoch}`, `SocketAddr` as a string, tagged enums).
fn wire<T: Serialize + DeserializeOwned>(value: T) -> Result<T, JsValue> {
    tauri::from_js(tauri::to_js(&value)?)
}

/// Wraps a mock event handler so its payloads take the [`wire`] round trip, with failures
/// reported like those of a Tauri event.
fn mock_handler<T: Serialize + DeserializeOwned>(
    source: &'static str,
    handler: impl Fn(T) + 'static,
    on_error: impl Fn(String) + 'static,
) -> impl Fn(T) + 'static {
    let reported = Cell::new(false);
    move |value| match wire(value) {
        Ok(value) => handler(value),
        Err(error) => tauri::bad_payload(source, &error, &reported, &on_error),
    }
}

/// The arguments of a command about one node.
#[derive(Serialize)]
struct NodeArgs<'a> {
    node: &'a NodeId,
}

/// The nodes, in the backend's order.
pub async fn list_nodes() -> ApiResult<Vec<NodeInfo>> {
    if is_mock() {
        return Ok(wire(mock::nodes::list_nodes().await)?);
    }
    Ok(tauri::invoke0("list_nodes").await?)
}

/// Calls `on_nodes` with the node list whenever it changes (`nodes`).
pub async fn on_nodes(
    on_nodes: impl Fn(Vec<NodeInfo>) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        mock::nodes::on_nodes(mock_handler("`nodes` event", on_nodes, on_error));
        return Ok(());
    }
    Ok(tauri::listen(events::NODES, on_nodes, on_error).await?)
}

#[derive(Serialize)]
struct AddNodeArgs<'a> {
    draft: &'a NodeDraft,
}

/// Adds a node, stopped, and returns it as the backend set it up: the backend checks the
/// draft and fills in what it leaves out (the id, the ports, the data folder).
pub async fn add_node(draft: NodeDraft) -> ApiResult<NodeInfo> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::add_node(wire(draft)?)
                .await
                .map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("add_node", &AddNodeArgs { draft: &draft }).await?)
}

#[derive(Serialize)]
struct UpdateNodeArgs<'a> {
    node: &'a NodeId,
    update: &'a NodeUpdate,
}

/// Changes a node's name, start at launch, stop grace period, network, ports or program, and
/// returns it. New ports and a new program take effect at the node's next start.
pub async fn update_node(node: &NodeId, update: NodeUpdate) -> ApiResult<NodeInfo> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::update_node(node, wire(update)?)
                .await
                .map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke(
        "update_node",
        &UpdateNodeArgs {
            node,
            update: &update,
        },
    )
    .await?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoveNodeArgs<'a> {
    node: &'a NodeId,
    delete_data: bool,
}

/// Stops and removes a node, deleting its chain state with `delete_data`, and returns the
/// bytes freed (0 when kept or unknown). Refused for the last node.
pub async fn remove_node(node: &NodeId, delete_data: bool) -> ApiResult<u64> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::remove_node(node, delete_data)
                .await
                .map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("remove_node", &RemoveNodeArgs { node, delete_data }).await?)
}

pub async fn get_status(node: &NodeId) -> ApiResult<Status> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::get_status(node).await.map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("get_status", &NodeArgs { node }).await?)
}

/// Starts a node. Fails when a zebrad from an earlier launcher run is still alive
/// (`status.stale`).
pub async fn start_node(node: &NodeId) -> ApiResult<()> {
    if is_mock() {
        return mock::nodes::start_node(node).await.map_err(ApiError);
    }
    Ok(tauri::invoke("start_node", &NodeArgs { node }).await?)
}

/// Terminates the zebrad left behind by an earlier launcher run of a node, then starts it.
pub async fn start_node_killing_stale(node: &NodeId) -> ApiResult<()> {
    if is_mock() {
        return mock::nodes::start_node_killing_stale(node)
            .await
            .map_err(ApiError);
    }
    Ok(tauri::invoke("start_node_killing_stale", &NodeArgs { node }).await?)
}

pub async fn stop_node(node: &NodeId) -> ApiResult<()> {
    if is_mock() {
        return mock::nodes::stop_node(node).await.map_err(ApiError);
    }
    Ok(tauri::invoke("stop_node", &NodeArgs { node }).await?)
}

pub async fn restart_node(node: &NodeId) -> ApiResult<()> {
    if is_mock() {
        return mock::nodes::restart_node(node).await.map_err(ApiError);
    }
    Ok(tauri::invoke("restart_node", &NodeArgs { node }).await?)
}

/// Calls `on_status` with every `status` event, of every node, for the rest of the page's
/// life. `on_error` gets a message the first time a payload does not deserialize.
pub async fn on_status(
    on_status: impl Fn(NodeEvent<Status>) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        mock::nodes::on_status(mock_handler("`status` event", on_status, on_error));
        return Ok(());
    }
    Ok(tauri::listen(events::STATUS, on_status, on_error).await?)
}

/// Calls `on_stale` when the backend reports, at launch, that a zebrad from an earlier launcher
/// run of a node is still alive. It may fire before the UI listens, so `get_status().stale` is
/// read too.
pub async fn on_stale_process(
    on_stale: impl Fn(NodeEvent<StaleProcessInfo>) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        // The mock reports a stale process through `status.stale` only.
        return Ok(());
    }
    Ok(tauri::listen(events::STALE_PROCESS, on_stale, on_error).await?)
}

/// Calls `on_tick` with every `tick` event for the rest of the page's life: every 5 s, what
/// changed of each node's statistics, details, metrics and resources, and of the computer's
/// resources, when anything did.
pub async fn on_tick(
    on_tick: impl Fn(Tick) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        mock::nodes::on_tick(mock_handler("`tick` event", on_tick, on_error));
        return Ok(());
    }
    Ok(tauri::listen(events::TICK, on_tick, on_error).await?)
}

/// Calls `on_view` with every `herd` event: one network's herd, whenever it changes.
pub async fn on_herd(
    on_view: impl Fn(HerdView) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        mock::agreement::on_herd(mock_handler("`herd` event", on_view, on_error));
        return Ok(());
    }
    Ok(tauri::listen(events::HERD, on_view, on_error).await?)
}

/// Calls `on_shown` with every `window_shown` event: Zeal itself hid (`false`) or showed
/// (`true`) its window, which a webview may not report to the page. The mock's window is the
/// browser tab, whose `visibilitychange` says it all, so it sends none.
pub async fn on_window_shown(
    on_shown: impl Fn(bool) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        return Ok(());
    }
    Ok(tauri::listen(events::WINDOW_SHOWN, on_shown, on_error).await?)
}

/// Each network's herd now, Mainnet first.
pub async fn get_herd() -> ApiResult<Vec<HerdView>> {
    if is_mock() {
        return Ok(wire(mock::agreement::get_herd().await)?);
    }
    Ok(tauri::invoke0("get_herd").await?)
}

#[derive(Serialize)]
struct StatusDocArgs {
    alerts: bool,
}

/// The status document (docs/ALERTS.md), which the backend builds every 10 s: without its alert
/// list unless `alerts`. No event brings it.
pub async fn get_status_doc(alerts: bool) -> ApiResult<StatusDoc> {
    if is_mock() {
        return Ok(wire(mock::nodes::get_status_doc(alerts).await)?);
    }
    Ok(tauri::invoke("get_status_doc", &StatusDocArgs { alerts }).await?)
}

#[derive(Serialize)]
struct PerfViewArgs {
    network: Network,
    since: Option<u64>,
}

/// `network`'s Performance page ([`PerfView`]) with only the chart points after `since` (a
/// point's `seq`; when the page's `rev` changes, ask again without one); `None` without a record.
pub async fn get_perf_view(network: Network, since: Option<u64>) -> ApiResult<Option<PerfView>> {
    if is_mock() {
        return Ok(wire(mock::perf::get_perf_view(network, since).await)?);
    }
    Ok(tauri::invoke("get_perf_view", &PerfViewArgs { network, since }).await?)
}

#[derive(Serialize)]
struct VisibleArgs {
    visible: bool,
}

/// Tells the backend whether the page is shown. While it is hidden no `tick` comes and the
/// `herd` events wait; each call that says shown brings a `tick` with every current value at
/// once, and the latest `herd` of a network that changed meanwhile. The mock ignores it.
pub async fn set_ui_visible(visible: bool) -> ApiResult<()> {
    if is_mock() {
        mock::set_ui_visible(visible);
        return Ok(());
    }
    if is_web() {
        web::set_shown(visible);
        return Ok(());
    }
    Ok(tauri::invoke("set_ui_visible", &VisibleArgs { visible }).await?)
}

/// Streams a node's log batches to `on_batch`: its retained lines (at most 2,000) from `since`
/// on, the page holding those before (all of them without), then live ones, until the page
/// subscribes again, to any node, or calls [`unsubscribe_logs`]: the window streams one node's
/// log. When the backend fell behind, a gap marker (`LogLine::gap_marker`, with `dropped` set)
/// takes the place of those lines, which [`log_history`] returns while the backend keeps them.
pub async fn subscribe_logs(
    node: &NodeId,
    since: Option<u64>,
    on_batch: impl Fn(Vec<LogLine>) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        return mock::nodes::subscribe_logs(
            node,
            since,
            mock_handler("log batch", on_batch, on_error),
        )
        .map_err(ApiError);
    }
    if is_web() {
        let handler = tauri::handler("log batch", on_batch, on_error);
        web::stream_logs(Some((node.clone(), since.unwrap_or(0), handler)));
        return Ok(());
    }
    let channel = tauri::channel("log batch", on_batch, on_error);
    let args = js_sys::Object::new();
    js_sys::Reflect::set(&args, &JsValue::from_str("node"), &tauri::to_js(node)?)?;
    js_sys::Reflect::set(&args, &JsValue::from_str("since"), &tauri::to_js(&since)?)?;
    js_sys::Reflect::set(&args, &JsValue::from_str("channel"), &channel)?;
    tauri::invoke_js("subscribe_logs", &args).await?;
    Ok(())
}

/// Ends the page's log subscription: it shows no node's log.
pub async fn unsubscribe_logs() -> ApiResult<()> {
    if is_mock() {
        mock::nodes::unsubscribe_logs();
        return Ok(());
    }
    if is_web() {
        web::stream_logs(None);
        return Ok(());
    }
    Ok(tauri::invoke0("unsubscribe_logs").await?)
}

#[derive(Serialize)]
pub(crate) struct HistoryArgs<'a> {
    pub(crate) node: &'a NodeId,
    pub(crate) since: u64,
}

/// The lines the backend keeps of a node's log with `seq >= since`, oldest first: what a gap
/// marker stood for, while it keeps them.
pub async fn log_history(node: &NodeId, since: u64) -> ApiResult<Vec<LogLine>> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::log_history(node, since)
                .await
                .map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("log_history", &HistoryArgs { node, since }).await?)
}

/// The offline book, configuration reference and release notes for a node's fixed Zebra channel.
/// Tauri returns absolute resource paths; the iframe needs webview URLs for those same files.
pub async fn get_node_docs(node: &NodeId) -> ApiResult<NodeDocs> {
    if is_mock() {
        return Ok(wire(
            mock::docs::get_node_docs(node).await.map_err(ApiError)?,
        )?);
    }
    let docs: NodeDocs = tauri::invoke("get_node_docs", &NodeArgs { node }).await?;
    let base = convert_file_src("");
    Ok(NodeDocs {
        channel: docs.channel,
        book: asset_url(&base, &docs.book),
        config: asset_url(&base, &docs.config),
        changes: asset_url(&base, &docs.changes),
    })
}

/// The webview URL of the file at the absolute `path`, under `base`, Tauri's asset protocol
/// root (`convertFileSrc("")`), which serves the URL's path percent-decoded. Each segment is
/// encoded on its own: `convertFileSrc(path)` encodes the separators too, making the path one
/// segment, so the book's relative links (its styles, scripts and chapters) led out of it. A
/// Unix path's leading `/` stays in the first segment (`%2F`); a Windows path loses its `\\?\`
/// prefix and takes `/` as its separator, which the protocol's scope check resolves back.
fn asset_url(base: &str, path: &str) -> String {
    let path = path
        .strip_prefix(r"\\?\")
        .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(path)
        .replace('\\', "/");
    let (lead, rest) = match path.strip_prefix('/') {
        Some(rest) => ("%2F", rest),
        None => ("", path.as_str()),
    };
    let segments: Vec<String> = rest.split('/').map(encode_component).collect();
    format!("{base}{lead}{}", segments.join("/"))
}

/// `s` as JavaScript's `encodeURIComponent` encodes it.
fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub async fn read_config(node: &NodeId) -> ApiResult<ConfigDocument> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::read_config(node).await.map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("read_config", &NodeArgs { node }).await?)
}

#[derive(Serialize)]
struct ApplyConfigArgs<'a> {
    node: &'a NodeId,
    text: &'a str,
    token: &'a str,
}

/// Writes a node's config and restarts it. `Err` means the file is as it was: nothing was
/// written, or (`not_started`) the restart was refused before zebrad ran, the previous file
/// was put back, and zebrad is left stopped.
pub async fn apply_config(
    node: &NodeId,
    text: String,
    token: String,
) -> Result<ApplyOutcome, ApplyError> {
    if is_mock() {
        return match mock::nodes::apply_config(node, text, token).await {
            Ok(outcome) => wire(outcome).map_err(apply_error),
            Err(error) => Err(wire(error).unwrap_or_else(apply_error)),
        };
    }
    let args = ApplyConfigArgs {
        node,
        text: &text,
        token: &token,
    };
    match tauri::invoke("apply_config", &args).await {
        Ok(outcome) => Ok(outcome),
        Err(error) => Err(apply_error(error)),
    }
}

/// Reads an `ApplyError` rejection. Anything else (the IPC call itself failed, or the payload
/// did not deserialize) is reported as kind `internal`, which the page shows as a plain failure.
fn apply_error(error: JsValue) -> ApplyError {
    tauri::from_js::<ApplyError>(error.clone()).unwrap_or_else(|_| ApplyError {
        kind: ApplyErrorKind::Internal,
        message: ApiError::from(error).0,
    })
}

/// Replaces a node's `zebrad.toml` with the minimal managed file, keeping the old one as
/// `zebrad.toml.before-reset`, and returns the new file. Only while the node is stopped or failed.
pub async fn reset_config(node: &NodeId) -> ApiResult<ConfigDocument> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::reset_config(node).await.map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("reset_config", &NodeArgs { node }).await?)
}

pub async fn get_settings() -> ApiResult<Settings> {
    if is_mock() {
        return Ok(wire(mock::get_settings().await)?);
    }
    Ok(tauri::invoke0("get_settings").await?)
}

#[derive(Serialize)]
struct SetSettingsArgs<'a> {
    settings: &'a Settings,
}

/// Saves the settings and returns them as stored.
pub async fn set_settings(settings: Settings) -> ApiResult<Settings> {
    if is_mock() {
        return Ok(wire(mock::set_settings(wire(settings)?).await)?);
    }
    Ok(tauri::invoke(
        "set_settings",
        &SetSettingsArgs {
            settings: &settings,
        },
    )
    .await?)
}

/// A node's latest peers, from the backend's PeerWatch, which asks each Running node once a
/// minute: `None` while it does not run and before its first list. No event brings them.
pub async fn get_node_peers(node: &NodeId) -> ApiResult<Option<Vec<PeerInfo>>> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::get_node_peers(node).await.map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("get_node_peers", &NodeArgs { node }).await?)
}

#[derive(Serialize)]
struct PeersArgs {
    query: PeersQuery,
}

/// The connected sets or the address books of `query.network`'s Running nodes, the first 8 in
/// node order, compared by IP, from what the backend's PeerWatch holds: no node is asked. A
/// book a node has not listed yet is `Waiting`: asking for it starts its fetch.
pub async fn get_peers(query: PeersQuery) -> ApiResult<PeersReport> {
    if is_mock() {
        return Ok(wire(mock::peers::get_peers(query).await)?);
    }
    Ok(tauri::invoke("get_peers", &PeersArgs { query }).await?)
}

#[derive(Serialize)]
struct GeoipArgs {
    action: GeoCmd,
}

/// Starts the GeoIP download, or cancels it: the map's `geo` in [`get_peers`] shows how it goes.
pub async fn geoip(action: GeoCmd) -> ApiResult<()> {
    if is_mock() {
        mock::peers::geoip(action);
        return Ok(());
    }
    Ok(tauri::invoke("geoip", &GeoipArgs { action }).await?)
}

#[derive(Serialize)]
struct OriginsArgs {
    network: Network,
    since: u64,
}

/// `network`'s block origins added after `since`, an earlier answer's `at` (0 for all), from the
/// backend's Origins: no node is asked. Empty while Network crawling is off.
pub async fn get_origins(network: Network, since: u64) -> ApiResult<Origins> {
    if is_mock() {
        return Ok(wire(mock::peers::get_origins(network, since).await)?);
    }
    Ok(tauri::invoke("get_origins", &OriginsArgs { network, since }).await?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PeerHistoryArgs {
    network: Network,
    range_secs: Option<u64>,
    since: Option<u64>,
}

/// The peer history of `network`'s Running nodes, the first 8 in node order, from the stored
/// rows: each node's address book and the peers that joined and left, in at most 60 columns,
/// over `range_secs` back from the newest row, or over all of it without. `since` is as
/// [`get_series`] takes it.
pub async fn get_peer_history(
    network: Network,
    range_secs: Option<u64>,
    since: Option<u64>,
) -> ApiResult<PeerHistory> {
    if is_mock() {
        return Ok(wire(
            mock::peers::get_peer_history(network, range_secs, since).await,
        )?);
    }
    let args = PeerHistoryArgs {
        network,
        range_secs,
        since,
    };
    Ok(tauri::invoke("get_peer_history", &args).await?)
}

#[derive(Serialize)]
struct SeriesArgs<'a> {
    nodes: &'a [String],
    kind: SeriesKind,
    span: Span,
    since: Option<u64>,
}

/// The chart series of `nodes` from the backend's stored history: each a node's id, `zeal`
/// for Zeal's own processes or `machine` for the computer; a name with no history gets none.
/// Each has at most 720 points, a gap where nothing was recorded. The answer's `at` is the
/// time of the newest row: a chart that refreshes passes it as the next `since` (Unix
/// seconds) and gets only the points of rows taken after it, which it adds to its own, or,
/// when the answer's `since` is empty (the clock stepped back), the whole span, which
/// replaces them ([`SeriesReply`]).
pub async fn get_series(
    nodes: &[String],
    kind: SeriesKind,
    span: Span,
    since: Option<u64>,
) -> ApiResult<SeriesReply> {
    if is_mock() {
        return Ok(wire(mock::get_series(nodes, kind, span, since).await)?);
    }
    let args = SeriesArgs {
        nodes,
        kind,
        span,
        since,
    };
    Ok(tauri::invoke("get_series", &args).await?)
}

#[derive(Serialize)]
struct CompareArgs<'a> {
    nodes: &'a [String],
}

/// `nodes` (ids) compared over the block range they all synced, from the stored history
/// ([`CompareReply`]); no figures over fewer than 10,000 blocks. Only on demand, never on a
/// timer: it reads every stored row of each node's chain.
pub async fn compare_nodes(nodes: &[String]) -> ApiResult<CompareReply> {
    if is_mock() {
        return Ok(wire(mock::compare_nodes(nodes).await)?);
    }
    Ok(tauri::invoke("compare_nodes", &CompareArgs { nodes }).await?)
}

/// What the first-run flow shows: the default data directory, its free space and any alpha.4
/// leftovers. Sizing the leftovers can take a moment.
pub async fn get_first_run_info() -> ApiResult<FirstRunInfo> {
    if is_mock() {
        return Ok(wire(mock::get_first_run_info().await)?);
    }
    if is_web() {
        return Ok(web::first_run_info());
    }
    Ok(tauri::invoke0("get_first_run_info").await?)
}

/// Opens the system's folder picker. `None` when the user cancelled.
pub async fn pick_data_dir() -> ApiResult<Option<String>> {
    if is_mock() {
        return Ok(wire(mock::pick_data_dir().await)?);
    }
    if is_web() {
        return Ok(web::ask_path("The data folder's path on the server"));
    }
    Ok(tauri::invoke0("pick_data_dir").await?)
}

/// Whether this computer can run the releases Zeal downloads: Linux only, where Zebra and Zakura
/// publish binaries (the backend refuses them elsewhere too). The webview runs on the backend's
/// computer, so its platform is the backend's; the website's session says the server's; the
/// mock plays Linux unless `?os=` says otherwise.
pub fn releases_offered() -> bool {
    if is_mock() {
        return mock::nodes::releases_offered();
    }
    if is_web() {
        return web::releases_offered();
    }
    web_sys::window()
        .and_then(|window| window.navigator().platform().ok())
        .is_some_and(|platform| platform.contains("Linux"))
}

/// Opens the system's file picker for a node's program. `None` when the user cancelled.
pub async fn pick_program() -> ApiResult<Option<String>> {
    if is_mock() {
        return Ok(wire(mock::nodes::pick_program().await)?);
    }
    if is_web() {
        return Ok(web::ask_path("The program's path on the server"));
    }
    Ok(tauri::invoke0("pick_program").await?)
}

#[derive(Serialize)]
struct CheckProgramArgs<'a> {
    kind: NodeKind,
    path: &'a str,
}

/// Runs a picked file with `--version`, as the backend does before a node of `kind` takes it:
/// the version it gives, or why it is refused ("this is zebrad, not zakurad").
pub async fn check_program(kind: NodeKind, path: String) -> ApiResult<String> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::check_program(kind, path)
                .await
                .map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("check_program", &CheckProgramArgs { kind, path: &path }).await?)
}

#[derive(Serialize)]
struct ReleaseArgs<'a> {
    kind: NodeKind,
    tag: Option<&'a str>,
}

/// The releases of `kind` Zeal offers or keeps, each with its state, newest first (none off
/// Linux).
pub async fn list_releases(kind: NodeKind) -> ApiResult<Vec<ReleaseInfo>> {
    if is_mock() {
        return Ok(wire(mock::nodes::list_releases(kind))?);
    }
    Ok(tauri::invoke("list_releases", &ReleaseArgs { kind, tag: None }).await?)
}

/// Downloads and verifies `kind`'s release `tag` unless Zeal keeps it unchanged.
pub async fn fetch_release(kind: NodeKind, tag: String) -> ApiResult<()> {
    if is_mock() {
        return mock::nodes::fetch_release(kind, tag)
            .await
            .map_err(ApiError);
    }
    let args = ReleaseArgs {
        kind,
        tag: Some(&tag),
    };
    Ok(tauri::invoke("fetch_release", &args).await?)
}

/// Fetches the release lists from GitHub now, failing with each kind whose list was not fetched
/// and why.
pub async fn refresh_releases() -> ApiResult<()> {
    if is_mock() {
        mock::nodes::refresh_releases().await;
        return Ok(());
    }
    Ok(tauri::invoke0("refresh_releases").await?)
}

#[derive(Serialize)]
struct ChooseDataDirArgs<'a> {
    node: &'a NodeId,
    path: &'a str,
}

/// Makes `path` a node's data folder (only while it is stopped or failed) and returns the node
/// with the free space there. State in the old location stays where it is.
pub async fn choose_data_dir(node: &NodeId, path: String) -> ApiResult<NodeDataDirChoice> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::choose_data_dir(node, path)
                .await
                .map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("choose_data_dir", &ChooseDataDirArgs { node, path: &path }).await?)
}

#[derive(Serialize)]
struct FreeSpaceArgs<'a> {
    path: &'a str,
}

/// The free space at `path` (or its nearest existing ancestor). Read-only: nothing is created
/// or saved. `None` when it cannot be read.
pub async fn free_space(path: String) -> ApiResult<Option<u64>> {
    if is_mock() {
        return Ok(wire(mock::free_space(path).await)?);
    }
    Ok(tauri::invoke("free_space", &FreeSpaceArgs { path: &path }).await?)
}

/// The ids whose folder is in Zeal's data folder (`<data>/nodes/<id>`): the backend gives a new
/// node none of them, so a removed node's kept folder holds its id back. Read-only.
pub async fn node_ids_with_files() -> ApiResult<Vec<NodeId>> {
    if is_mock() {
        return Ok(wire(mock::nodes::node_ids_with_files().await)?);
    }
    Ok(tauri::invoke0("node_ids_with_files").await?)
}

/// Moves the alpha.4 state into the current state directory: a rename on the same volume,
/// only while zebrad is stopped or failed.
pub async fn import_legacy_state() -> ApiResult<ImportOutcome> {
    if is_mock() {
        return Ok(wire(mock::import_legacy_state().await.map_err(ApiError)?)?);
    }
    Ok(tauri::invoke0("import_legacy_state").await?)
}

/// Deletes the alpha.4 chain state in zebrad's default cache directory and returns the bytes
/// freed (0 when unknown). Only while zebrad is stopped or failed.
pub async fn delete_legacy_state() -> ApiResult<u64> {
    if is_mock() {
        return Ok(wire(mock::delete_legacy_state().await.map_err(ApiError)?)?);
    }
    Ok(tauri::invoke0("delete_legacy_state").await?)
}

/// Deletes a node's chain state and returns the bytes freed (0 when unknown). Only while it is
/// stopped or failed.
pub async fn delete_node_data(node: &NodeId) -> ApiResult<u64> {
    if is_mock() {
        return Ok(wire(
            mock::nodes::delete_node_data(node)
                .await
                .map_err(ApiError)?,
        )?);
    }
    Ok(tauri::invoke("delete_node_data", &NodeArgs { node }).await?)
}

/// The diagnostics text for a bug report.
pub async fn copy_diagnostics() -> ApiResult<String> {
    if is_mock() {
        return Ok(wire(mock::copy_diagnostics().await)?);
    }
    Ok(tauri::invoke0("copy_diagnostics").await?)
}

/// Records that the first-run flow is done; zebrad starts at launch from now on.
pub async fn complete_first_run() -> ApiResult<()> {
    if is_mock() {
        return Ok(wire(mock::complete_first_run().await)?);
    }
    Ok(tauri::invoke0("complete_first_run").await?)
}

/// Everything the UI shows about launcher updates.
pub async fn get_update_info() -> ApiResult<UpdateInfo> {
    if is_mock() {
        return Ok(wire(mock::get_update_info().await)?);
    }
    if is_web() {
        return Ok(web::update_info());
    }
    Ok(tauri::invoke0("get_update_info").await?)
}

/// Checks for a launcher update now, in every update mode (Off included), and returns the
/// resulting state.
pub async fn check_for_update() -> ApiResult<UpdateState> {
    if is_mock() {
        return Ok(wire(mock::check_for_update().await)?);
    }
    Ok(tauri::invoke0("check_for_update").await?)
}

/// Starts installing the available update; progress arrives as `update_state` events.
pub async fn install_update() -> ApiResult<()> {
    if is_mock() {
        return Ok(wire(mock::install_update().await.map_err(ApiError)?)?);
    }
    Ok(tauri::invoke0("install_update").await?)
}

/// Cancels an update check, a download, or an automatic-install countdown.
pub async fn cancel_update() -> ApiResult<()> {
    if is_mock() {
        return Ok(wire(mock::cancel_update().await)?);
    }
    Ok(tauri::invoke0("cancel_update").await?)
}

/// Calls `on_state` with every `update_state` event (each change of the updater's state).
pub async fn on_update_state(
    on_state: impl Fn(UpdateState) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        mock::on_update_state(mock_handler("`update_state` event", on_state, on_error));
        return Ok(());
    }
    Ok(tauri::listen(events::UPDATE_STATE, on_state, on_error).await?)
}

/// Calls `on_info` with every `update_info` event (any change of what the UI shows about
/// updates, the state included).
pub async fn on_update_info(
    on_info: impl Fn(UpdateInfo) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        mock::on_update_info(mock_handler("`update_info` event", on_info, on_error));
        return Ok(());
    }
    Ok(tauri::listen(events::UPDATE_INFO, on_info, on_error).await?)
}

/// Calls `on_failure` when the launcher did not come back healthy after an update. It may fire
/// before the UI listens, so `get_update_info().health_failure` is read too.
pub async fn on_update_health_failed(
    on_failure: impl Fn(UpdateHealthFailure) + 'static,
    on_error: impl Fn(String) + 'static,
) -> ApiResult<()> {
    if is_mock() {
        mock::on_update_health_failed(mock_handler(
            "`update_health_failed` event",
            on_failure,
            on_error,
        ));
        return Ok(());
    }
    Ok(tauri::listen(events::UPDATE_HEALTH_FAILED, on_failure, on_error).await?)
}

#[derive(Serialize)]
struct OpenPathArgs<'a> {
    target: OpenTarget,
    node: Option<&'a NodeId>,
}

/// Opens one of the backend's fixed locations with the system's default handler. The folder
/// of a node's `zebrad.toml`, its data folder and its metrics page are those of `node`, or of
/// the first node without one.
pub async fn open_path(target: OpenTarget, node: Option<&NodeId>) -> ApiResult<()> {
    if is_mock() {
        mock::open_path(target, node).await;
        return Ok(());
    }
    if is_web() {
        return web::open(target).map_err(ApiError);
    }
    Ok(tauri::invoke("open_path", &OpenPathArgs { target, node }).await?)
}

#[cfg(test)]
mod tests {
    use super::asset_url;

    /// Where a link of the page at `url` to `relative` leads: the URL's last segment replaced,
    /// with `..` going up a segment, as a browser resolves it.
    fn resolve(url: &str, relative: &str) -> String {
        let (origin, path) = url.split_at(url.find("://").expect("a scheme") + 3);
        let (host, path) = path.split_at(path.find('/').expect("a path"));
        let mut segments: Vec<&str> = path[1..].split('/').collect();
        segments.pop();
        for part in relative.split('/') {
            match part {
                ".." => {
                    segments.pop();
                }
                part => segments.push(part),
            }
        }
        format!("{origin}{host}/{}", segments.join("/"))
    }

    /// The file Tauri's asset protocol serves for `url`: its path without the leading `/`,
    /// percent-decoded.
    fn served(url: &str) -> String {
        let path = &url[url.find("://").expect("a scheme") + 3..];
        let path = &path[path.find('/').expect("a path") + 1..];
        let mut bytes = Vec::new();
        let mut rest = path.as_bytes();
        while let [first, tail @ ..] = rest {
            if *first == b'%' {
                let hex = std::str::from_utf8(&tail[..2]).expect("ascii");
                bytes.push(u8::from_str_radix(hex, 16).expect("hex"));
                rest = &tail[2..];
            } else {
                bytes.push(*first);
                rest = tail;
            }
        }
        String::from_utf8(bytes).expect("utf-8")
    }

    #[test]
    fn a_books_relative_links_stay_in_the_book() {
        let base = "asset://localhost/";
        let index = asset_url(base, "/opt/Zeal Docs/zebra-docs/stable/book/index.html");
        assert_eq!(
            served(&index),
            "/opt/Zeal Docs/zebra-docs/stable/book/index.html"
        );
        assert_eq!(
            served(&resolve(&index, "css/general.css")),
            "/opt/Zeal Docs/zebra-docs/stable/book/css/general.css"
        );
        let chapter = resolve(&index, "dev/overview.html");
        assert_eq!(
            served(&resolve(&chapter, "../introduction.html")),
            "/opt/Zeal Docs/zebra-docs/stable/book/introduction.html"
        );
    }

    #[test]
    fn a_windows_path_is_served_with_forward_slashes() {
        let base = "http://asset.localhost/";
        let index = asset_url(
            base,
            r"\\?\C:\Program Files\Zeal\zebra-docs\beta\book\index.html",
        );
        assert_eq!(
            served(&index),
            "C:/Program Files/Zeal/zebra-docs/beta/book/index.html"
        );
        assert_eq!(
            served(&resolve(&index, "css/general.css")),
            "C:/Program Files/Zeal/zebra-docs/beta/book/css/general.css"
        );
        // Characters a URL gives a meaning stay in their segment.
        let odd = asset_url(base, r"C:\a#b?c%d\index.html");
        assert_eq!(served(&odd), "C:/a#b?c%d/index.html");
        assert!(!odd.contains('#') && !odd.contains('?'), "{odd}");
    }
}
