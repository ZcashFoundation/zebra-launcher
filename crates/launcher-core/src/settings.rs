//! The launcher's own settings, `launcher.json`, owned by an actor task.
//!
//! One task holds the settings and the node list and is the only writer of
//! the file, so updates from the UI, the tray and the node registry are
//! applied one at a time without locks. Readers get the current values from
//! `watch` channels.
//!
//! The file holds the launcher's settings at the top level and the nodes in
//! a `nodes` list ([`NodeSpec`]); the node registry (`crate::registry`) owns
//! that list and saves it here with [`SettingsHandle::save_nodes`].

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use launcher_types::{
    DEFAULT_STOP_GRACE_SECS, Network, PortRole, Settings,
    alerts::{AlertSettings, is_webhook_url},
    is_loopback_http_url,
    status::Mode,
};
pub use launcher_types::{MAX_STOP_GRACE_SECS, MIN_STOP_GRACE_SECS, STOP_GRACE_SECS};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    config, fsutil, herd,
    http::DEFAULT_ADDR,
    nodes::{self, NodeListError, NodeSpec, PeerCache},
    paths::Paths,
};

/// Loading, validating or saving settings failed.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// The Grafana URL is not `http://127.0.0.1` or `http://localhost`.
    #[error("the Grafana URL {0:?} must start with http://127.0.0.1 or http://localhost")]
    InvalidGrafanaUrl(String),
    /// A webhook or heartbeat URL is not one Zeal sends to; the URL, a secret, is not named.
    #[error("the webhook and heartbeat URLs must be http:// or https:// URLs of at most 2 KiB")]
    InvalidWebhookUrl,
    /// The settings file could not be read or written.
    #[error("settings file I/O failed: {0}")]
    Io(#[from] io::Error),
    /// The settings could not be serialised.
    #[error("settings could not be encoded: {0}")]
    Json(#[from] serde_json::Error),
    /// The node list breaks a rule every saved list keeps.
    #[error("the node list cannot be saved: {0}")]
    Nodes(#[from] NodeListError),
    /// `launcher.json` was written by a newer Zeal, whose nodes this one may not know how to
    /// run: the file is left as it is.
    #[error(
        "{} was written by a newer Zeal (schema version {found}; this one reads up to {}), \
         and was left as it is: open it with the newer Zeal, or move it aside to start afresh",
        .path.display(),
        Settings::SCHEMA_VERSION
    )]
    Newer { path: PathBuf, found: u64 },
    /// The settings task has stopped.
    #[error("the settings store has stopped")]
    Closed,
}

/// Checks settings before they are saved: a loopback Grafana URL, and webhook and heartbeat
/// URLs Zeal can send to. (A node's stop grace period is checked with the node list, see
/// [`nodes::check_list`].)
pub fn validate(settings: &Settings) -> Result<(), SettingsError> {
    if let Some(url) = &settings.grafana_url
        && !is_loopback_http_url(url)
    {
        return Err(SettingsError::InvalidGrafanaUrl(url.clone()));
    }
    let alerts = &settings.alerts;
    let mut urls = [&alerts.webhook_url, &alerts.heartbeat_url]
        .into_iter()
        .flatten();
    if !urls.all(|url| sendable(url)) {
        return Err(SettingsError::InvalidWebhookUrl);
    }
    Ok(())
}

/// Whether Zeal can send to `url`, a webhook or heartbeat URL.
pub fn sendable(url: &str) -> bool {
    is_webhook_url(url) && reqwest::Url::parse(url).is_ok_and(|url| url.has_host())
}

/// Replaces `current` with settings sent by the UI (`set_settings`), keeping
/// the fields the UI may not set directly: `first_run_done` (only
/// `complete_first_run` sets it) and `schema_version` (always the version this
/// launcher writes, so a stale copy cannot undo the migration marker).
pub fn apply_from_ui(current: &mut Settings, mut incoming: Settings) {
    incoming.first_run_done = current.first_run_done;
    incoming.schema_version = Settings::SCHEMA_VERSION;
    *current = incoming;
}

type Edit = Box<dyn FnOnce(&mut Settings) + Send>;

enum Msg {
    Update {
        edit: Edit,
        reply: oneshot::Sender<Result<Settings, SettingsError>>,
    },
    SaveNodes {
        nodes: Vec<NodeSpec>,
        reply: oneshot::Sender<Result<(), SettingsError>>,
    },
}

/// `launcher.json` as it is written: the settings, then the nodes.
#[derive(Serialize)]
struct FileOut<'a> {
    #[serde(flatten)]
    settings: &'a Settings,
    nodes: &'a [NodeSpec],
}

/// `launcher.json` as it is read. A file older than schema version 3 has no
/// `nodes`; its single node's settings are at the top level ([`LegacyNode`]).
#[derive(Deserialize)]
struct FileIn {
    #[serde(flatten)]
    settings: Settings,
    #[serde(default)]
    nodes: Vec<NodeSpec>,
}

/// The single node's settings as a file older than schema version 3 kept
/// them, at the top level; the defaults are those of that launcher.
#[derive(Deserialize)]
#[serde(default)]
struct LegacyNode {
    network: Network,
    data_dir: Option<String>,
    start_node_on_launch: bool,
    stop_grace_secs: u64,
}

impl Default for LegacyNode {
    fn default() -> Self {
        Self {
            network: Network::Mainnet,
            data_dir: None,
            start_node_on_launch: true,
            stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
        }
    }
}

impl LegacyNode {
    /// The first node of a launcher that ran one: `zebrad-<network>`, with
    /// its files where they have always been (the same `zebrad.toml`, the
    /// same state folder) and the same ports, the P2P one as `zebrad.toml`
    /// gives it to zebrad. Its peer cache is decided from the same file.
    fn into_first_node(self, paths: &Paths) -> NodeSpec {
        let mut node = NodeSpec::first(self.network);
        node.peer_cache = PeerCache::Undecided;
        node.data_dir = self.data_dir;
        node.autostart = self.start_node_on_launch;
        node.stop_grace_secs = if STOP_GRACE_SECS.contains(&self.stop_grace_secs) {
            self.stop_grace_secs
        } else {
            DEFAULT_STOP_GRACE_SECS
        };
        let p2p = config::read_p2p_port(&node.paths(paths), self.network);
        for port in &mut node.ports {
            if port.role == PortRole::P2p {
                port.port = p2p;
            }
        }
        node
    }
}

/// What a fresh install starts with: the default settings and the first node
/// on Mainnet, which the first run may move to Testnet. Headless has no first
/// node and no first run, and serves its status document at [`DEFAULT_ADDR`].
fn fresh(mode: Mode) -> (Settings, Vec<NodeSpec>) {
    match mode {
        Mode::Desktop => (Settings::default(), vec![NodeSpec::first(Network::Mainnet)]),
        Mode::Headless => {
            let settings = Settings {
                first_run_done: true,
                alerts: AlertSettings::for_mode(mode),
                status_addr: Some(DEFAULT_ADDR),
                ..Settings::default()
            };
            (settings, Vec::new())
        }
    }
}

/// [`nodes::check_list`], which takes an empty list in headless.
pub(crate) fn check(nodes: &[NodeSpec], mode: Mode) -> Result<(), NodeListError> {
    if nodes.is_empty() && mode == Mode::Headless {
        return Ok(());
    }
    nodes::check_list(nodes)
}

/// Starts the settings actor.
pub struct SettingsStore;

impl SettingsStore {
    /// Loads `launcher.json` and starts the actor task. Must be called inside a
    /// Tokio runtime.
    ///
    /// A missing file gives the defaults and the first node, on Mainnet (none in
    /// headless, see [`Self::open_in`]). A leading UTF-8 byte order mark, which
    /// some Windows editors save, is skipped. A file
    /// from a newer Zeal ([`Settings::SCHEMA_VERSION`] below its own) is
    /// refused with [`SettingsError::Newer`] and left as it is. A corrupt file
    /// (one that does not parse, or whose node list breaks the rules of
    /// [`nodes::check_list`] once a port given twice is dropped for the registry
    /// to replace) is logged, moved to `launcher.json.corrupt`
    /// (replacing an older backup) and replaced by the defaults on the next
    /// update.
    ///
    /// A file older than schema version 2 (or without a `schema_version`) was
    /// written by a launcher that had no first-run flow: it is migrated by
    /// setting `first_run_done`, so upgrading users are not sent through the
    /// first run again. A file older than version 3 ran a single node: its
    /// network, data directory, start at launch and stop grace become the
    /// first node ([`NodeSpec::first`]), whose files stay where they are.
    /// A migrated file is written back; if the write fails the migrated
    /// settings are still used and saved on the next update. Every file of an
    /// older schema version is first kept as it was, as `launcher.json.v<version>`,
    /// for going back to the Zeal that wrote it.
    ///
    /// The file holds the webhook and heartbeat URLs, so on Unix it, its temporary
    /// file and these copies are owner-only ([`fsutil::write_private`]): a save of
    /// a `launcher.json` that gives others access makes it 0600, and says so once.
    ///
    /// A node saved before Zeal set its `network.cache_dir` gets a peer cache
    /// of its own, or keeps the value its `zebrad.toml` gives
    /// ([`herd::peers::adopt`]); [`Self::open_in`] also copies zebrad's
    /// shared peer file into the node's own folder.
    pub fn open(paths: &Paths) -> Result<SettingsHandle, SettingsError> {
        Self::open_in(paths, None, Mode::Desktop)
    }

    /// Like [`Self::open`], in `mode`, with zebrad's default cache folder
    /// (`firstrun::LegacyLocations::zebra_cache_dir`), whose shared peer file a node moving to a
    /// peer cache of its own starts from. In headless a missing file gives no node, a list may be
    /// empty, and the first run counts as done ([`fresh`]).
    pub fn open_in(
        paths: &Paths,
        zebra_cache_dir: Option<&Path>,
        mode: Mode,
    ) -> Result<SettingsHandle, SettingsError> {
        let path = paths.settings_file();
        let (settings, nodes, migrated) = load(paths, zebra_cache_dir, mode)?;
        if migrated {
            match encode(&settings, &nodes) {
                Ok(json) => match fsutil::write_private(&path, &json) {
                    Ok(()) => tracing::info!(
                        schema_version = settings.schema_version,
                        "migrated launcher.json"
                    ),
                    Err(err) => {
                        tracing::warn!(%err, "could not write the migrated launcher.json")
                    }
                },
                Err(err) => tracing::warn!(%err, "could not encode the migrated launcher.json"),
            }
        }
        let (watch_tx, watch_rx) = watch::channel(settings);
        let (nodes_tx, nodes_rx) = watch::channel(nodes);
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(run(path, rx, watch_tx, nodes_tx, mode));
        Ok(SettingsHandle {
            tx,
            watch: watch_rx,
            nodes: nodes_rx,
        })
    }
}

/// Reads and updates the settings. Cheap to clone; the actor stops when the
/// last handle is dropped.
#[derive(Clone, Debug)]
pub struct SettingsHandle {
    tx: mpsc::Sender<Msg>,
    watch: watch::Receiver<Settings>,
    nodes: watch::Receiver<Vec<NodeSpec>>,
}

impl SettingsHandle {
    /// The current settings.
    pub fn current(&self) -> Settings {
        self.watch.borrow().clone()
    }

    /// A receiver that sees every saved change.
    pub fn watch(&self) -> watch::Receiver<Settings> {
        self.watch.clone()
    }

    /// Applies `f` to the current settings, validates the result and saves it.
    ///
    /// Updates are applied in the order they reach the actor, each on top of the
    /// previous one. On error nothing is saved or published.
    pub async fn update(
        &self,
        f: impl FnOnce(&mut Settings) + Send + 'static,
    ) -> Result<Settings, SettingsError> {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(Msg::Update {
                edit: Box::new(f),
                reply,
            })
            .await
            .map_err(|_| SettingsError::Closed)?;
        response.await.map_err(|_| SettingsError::Closed)?
    }

    /// The node list, as loaded or last saved.
    pub fn nodes(&self) -> Vec<NodeSpec> {
        self.nodes.borrow().clone()
    }

    /// Saves `nodes` as the node list, next to the current settings. Refused
    /// unless the list keeps the rules of [`nodes::check_list`]; on error
    /// nothing is saved.
    pub async fn save_nodes(&self, nodes: Vec<NodeSpec>) -> Result<(), SettingsError> {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(Msg::SaveNodes { nodes, reply })
            .await
            .map_err(|_| SettingsError::Closed)?;
        response.await.map_err(|_| SettingsError::Closed)?
    }
}

async fn run(
    path: PathBuf,
    mut rx: mpsc::Receiver<Msg>,
    watch: watch::Sender<Settings>,
    nodes_watch: watch::Sender<Vec<NodeSpec>>,
    mode: Mode,
) {
    while let Some(msg) = rx.recv().await {
        // The caller may have given up waiting; a change is saved regardless.
        match msg {
            Msg::Update { edit, reply } => {
                let mut next = watch.borrow().clone();
                edit(&mut next);
                let nodes = nodes_watch.borrow().clone();
                let result = save(&path, &next, &nodes).await.map(|()| {
                    watch.send_replace(next.clone());
                    next
                });
                let _ = reply.send(result);
            }
            Msg::SaveNodes { nodes, reply } => {
                let settings = watch.borrow().clone();
                let result = match check(&nodes, mode) {
                    Ok(()) => save(&path, &settings, &nodes).await.map(|()| {
                        nodes_watch.send_replace(nodes);
                    }),
                    Err(err) => Err(err.into()),
                };
                let _ = reply.send(result);
            }
        }
    }
}

/// The file's bytes for `settings` and `nodes`.
fn encode(settings: &Settings, nodes: &[NodeSpec]) -> Result<Vec<u8>, serde_json::Error> {
    let mut json = serde_json::to_vec_pretty(&FileOut { settings, nodes })?;
    json.push(b'\n');
    Ok(json)
}

async fn save(
    path: &std::path::Path,
    settings: &Settings,
    nodes: &[NodeSpec],
) -> Result<(), SettingsError> {
    validate(settings)?;
    let json = encode(settings, nodes)?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fsutil::write_private(&path, &json)
    })
    .await
    .map_err(io::Error::other)??;
    Ok(())
}

/// `bytes` without a leading UTF-8 byte order mark, which serde_json does not skip: a file
/// hand-edited on Windows may start with one.
fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// The schema version a `launcher.json` was written with; files from before
/// `schema_version` existed count as version 0. `Settings` cannot tell, as a
/// missing field takes the current version.
fn stored_schema_version(bytes: &[u8]) -> u64 {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|value| value.get("schema_version")?.as_u64())
        .unwrap_or(0)
}

/// Reads a file's settings and nodes and brings them up to
/// [`Settings::SCHEMA_VERSION`]. Returns whether anything changed, or why the
/// file counts as corrupt.
fn parse(
    bytes: &[u8],
    paths: &Paths,
    zebra_cache_dir: Option<&Path>,
    mode: Mode,
) -> Result<(Settings, Vec<NodeSpec>, bool), Box<dyn std::error::Error>> {
    let stored_version = stored_schema_version(bytes);
    let FileIn {
        mut settings,
        mut nodes,
    } = serde_json::from_slice(bytes)?;
    sanitize(&mut settings);
    let mut migrated = false;
    if stored_version < 2 {
        // Version 1 predates the first-run flow: whoever wrote the file has
        // already been using the launcher.
        settings.first_run_done = true;
        migrated = true;
    }
    // Headless has no first run.
    settings.first_run_done |= mode == Mode::Headless;
    if stored_version < 3 {
        // Up to version 2 the launcher ran one node, whose settings were the
        // launcher's.
        let legacy: LegacyNode = serde_json::from_slice(bytes)?;
        nodes = vec![legacy.into_first_node(paths)];
        migrated = true;
    } else {
        for node in &mut nodes {
            sanitize_node(node);
        }
        if nodes.is_empty() && mode == Mode::Desktop {
            tracing::warn!("launcher.json lists no nodes; adding the first one");
            nodes = fresh(mode).1;
            migrated = true;
        }
    }
    drop_bad_ports(&mut nodes);
    check(&nodes, mode)?;
    for node in &mut nodes {
        let decided = herd::peers::adopt(node, paths, zebra_cache_dir);
        if decided != node.peer_cache {
            node.peer_cache = decided;
            migrated = true;
        }
    }
    // The next save is this build's, which may hold a program an older Zeal does not know:
    // marked with this build's version, such a Zeal refuses it rather than reset it.
    settings.schema_version = Settings::SCHEMA_VERSION;
    Ok((settings, nodes, migrated))
}

/// The settings and nodes [`SettingsStore::open_in`] starts from, read without writing,
/// migrating or moving anything aside: a missing or corrupt `launcher.json` gives the defaults,
/// as a start does, and a newer Zeal's is refused.
pub fn peek(paths: &Paths, mode: Mode) -> Result<(Settings, Vec<NodeSpec>), SettingsError> {
    let path = paths.settings_file();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(fresh(mode)),
        Err(err) => return Err(err.into()),
    };
    let json = without_bom(&bytes);
    let found = stored_schema_version(json);
    if found > u64::from(Settings::SCHEMA_VERSION) {
        return Err(SettingsError::Newer { path, found });
    }
    let parsed = parse(json, paths, None, mode).ok();
    Ok(parsed.map_or_else(|| fresh(mode), |(settings, nodes, _)| (settings, nodes)))
}

/// The settings and nodes in `launcher.json` and whether they were migrated.
fn load(
    paths: &Paths,
    zebra_cache_dir: Option<&Path>,
    mode: Mode,
) -> Result<(Settings, Vec<NodeSpec>, bool), SettingsError> {
    let path = paths.settings_file();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let (settings, nodes) = fresh(mode);
            return Ok((settings, nodes, false));
        }
        Err(err) => return Err(err.into()),
    };
    let json = without_bom(&bytes);
    let found = stored_schema_version(json);
    if found > u64::from(Settings::SCHEMA_VERSION) {
        return Err(SettingsError::Newer { path, found });
    }
    match parse(json, paths, zebra_cache_dir, mode) {
        Ok(loaded) => {
            if found < u64::from(Settings::SCHEMA_VERSION) {
                keep_older(&path, found, &bytes);
            }
            Ok(loaded)
        }
        Err(err) => {
            let backup = corrupt_path(&path);
            tracing::warn!(
                %err,
                backup = %backup.display(),
                "launcher.json is corrupt; using default settings"
            );
            // A backup from an earlier corruption is replaced; renaming over
            // an existing file fails on Windows. If the file cannot be moved
            // aside, the defaults are still used and the next update
            // overwrites it. The backup may still hold a webhook URL: it is
            // made owner-only, as a save makes `launcher.json`.
            match fsutil::remove_if_exists(&backup).and_then(|()| fs::rename(&path, &backup)) {
                Ok(()) => {
                    if let Err(err) = fsutil::make_private(&backup) {
                        tracing::warn!(
                            %err,
                            backup = %backup.display(),
                            "could not make the corrupt launcher.json owner-only"
                        );
                    }
                }
                Err(err) => tracing::warn!(
                    %err,
                    backup = %backup.display(),
                    "could not move the corrupt launcher.json aside"
                ),
            }
            let (settings, nodes) = fresh(mode);
            Ok((settings, nodes, false))
        }
    }
}

/// Replaces the values of a loaded node that [`nodes::check_list`] would
/// refuse with their defaults, so a hand-edited file still loads.
fn sanitize_node(node: &mut NodeSpec) {
    if !STOP_GRACE_SECS.contains(&node.stop_grace_secs) {
        tracing::warn!(
            node = %node.id,
            secs = node.stop_grace_secs,
            "launcher.json has a stop grace period out of range; using the default"
        );
        node.stop_grace_secs = DEFAULT_STOP_GRACE_SECS;
    }
    if node.name.trim().is_empty() {
        tracing::warn!(node = %node.id, "launcher.json has a node without a name; using the default");
        node.name = launcher_types::NodeInfo::default_name(node.kind, node.network);
    }
}

/// Drops every port of a loaded node that an earlier node, or an earlier role of its own,
/// already gives, so a list with a port given twice still loads: a hand edit, or a migrated
/// node whose `zebrad.toml` puts P2P on another role's default (8080, the health port's). The
/// registry gives each role left without a port a free one ([`nodes::add_missing_ports`]) and
/// saves the list; a save of a list with a port given twice is still refused. A port of a
/// role the node's kind does not listen on, or of a role it has a port for already, goes too.
fn drop_bad_ports(nodes: &mut [NodeSpec]) {
    let mut seen = Vec::new();
    for node in nodes {
        let mut kept = Vec::new();
        for port in std::mem::take(&mut node.ports) {
            let bad = (port.port == 0)
                .then_some("it is 0")
                .or_else(|| nodes::role_problem(node.kind, &kept, port.role))
                .or(seen.contains(&port.port).then_some("it is given twice"));
            if let Some(why) = bad {
                tracing::warn!(
                    node = %node.id,
                    role = ?port.role,
                    port = port.port,
                    "launcher.json gives a port that cannot be used ({why}); dropping it"
                );
            } else {
                seen.push(port.port);
                kept.push(port);
            }
        }
        node.ports = kept;
    }
}

/// Replaces the values of a loaded file that [`validate`] would refuse with
/// their defaults, so a hand-edited or older `launcher.json` still loads.
fn sanitize(settings: &mut Settings) {
    if let Some(url) = &settings.grafana_url
        && !is_loopback_http_url(url)
    {
        // The URL is not logged: a refused one may hold a password, and the
        // log goes into the diagnostics bundle.
        tracing::warn!(
            "launcher.json has a Grafana URL that is not http://127.0.0.1 or http://localhost \
             without a user name or password; ignoring it"
        );
        settings.grafana_url = None;
    }
    let alerts = &mut settings.alerts;
    for url in [&mut alerts.webhook_url, &mut alerts.heartbeat_url] {
        if url.as_deref().is_some_and(|url| !sendable(url)) {
            tracing::warn!(
                "launcher.json has a webhook or heartbeat URL Zeal cannot send to; ignoring it"
            );
            *url = None;
        }
    }
}

fn corrupt_path(path: &std::path::Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".corrupt");
    PathBuf::from(name)
}

/// Keeps `bytes`, a file of the older schema version `found`, as `launcher.json.v<found>`
/// before this build writes its own version over it: an older Zeal reads values this build
/// adds as corrupt (and one from before [`SettingsError::Newer`] resets the node list), so
/// going back to one needs the file as it was. A copy from an earlier upgrade from the same
/// version is replaced. A copy that cannot be written is logged and the load goes on.
fn keep_older(path: &Path, found: u64, bytes: &[u8]) {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".v{found}"));
    let copy = PathBuf::from(name);
    match fsutil::write_private(&copy, bytes) {
        Ok(()) => tracing::info!(copy = %copy.display(), "kept the older launcher.json"),
        Err(err) => tracing::warn!(
            %err,
            copy = %copy.display(),
            "could not keep a copy of the older launcher.json"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use launcher_types::{NodeKind, UpdateMode, node_ports};
    use tokio::time::timeout;

    use super::*;
    use crate::{config::ManagedKeys, nodes::NodeLayout};

    const T: Duration = Duration::from_secs(10);

    fn paths() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        (dir, paths)
    }

    #[test]
    fn ui_settings_keep_the_first_run_marker_and_schema_version() {
        let mut current = Settings {
            first_run_done: true,
            ..Settings::default()
        };
        let stale = Settings {
            schema_version: 0,
            first_run_done: false,
            close_to_tray: false,
            ..Settings::default()
        };
        apply_from_ui(&mut current, stale);
        assert!(current.first_run_done);
        assert_eq!(current.schema_version, Settings::SCHEMA_VERSION);
        assert!(!current.close_to_tray);
    }

    #[tokio::test]
    async fn an_out_of_range_stop_grace_in_a_version_2_file_loads_as_the_default() {
        let (_dir, paths) = paths();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let edited = br#"{ "schema_version": 2, "stop_grace_secs": 18446744073709551615, "network": "testnet" }"#;
        fs::write(paths.settings_file(), edited).expect("write");
        let store = SettingsStore::open(&paths).expect("open");
        let [node] = store.nodes().try_into().expect("one node");
        assert_eq!(node.stop_grace_secs, DEFAULT_STOP_GRACE_SECS);
        assert_eq!(node.network, Network::Testnet, "the rest is kept");
    }

    #[tokio::test]
    async fn defaults_when_missing() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.current(), Settings::default());
        assert!(!paths.settings_file().exists());
    }

    #[tokio::test]
    async fn headless_has_no_first_node_and_no_first_run() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open_in(&paths, None, Mode::Headless).expect("open");
        assert!(store.nodes().is_empty(), "no first node");
        let current = store.current();
        assert!(current.first_run_done);
        assert_eq!(current.status_addr, Some(crate::http::DEFAULT_ADDR));
        assert!(current.alerts.unreachable);
        timeout(T, store.save_nodes(Vec::new()))
            .await
            .expect("in time")
            .expect("an empty list is saved in headless");
        timeout(T, store.update(|s| s.first_run_done = false))
            .await
            .expect("in time")
            .expect("save a setting");
        drop(store);
        // A file without nodes keeps none, and the first run counts as done whatever it says.
        let reopened = SettingsStore::open_in(&paths, None, Mode::Headless).expect("reopen");
        assert!(reopened.nodes().is_empty());
        assert!(reopened.current().first_run_done);
    }

    #[tokio::test]
    async fn round_trip() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        let mut watch = store.watch();
        let saved = timeout(
            T,
            store.update(|s| {
                s.close_to_tray = false;
                s.update_mode = UpdateMode::Notify;
                s.grafana_url = Some("http://127.0.0.1:3000/d/zebra".into());
                s.crawl_network = true;
            }),
        )
        .await
        .expect("in time")
        .expect("update");
        assert_eq!(saved.update_mode, UpdateMode::Notify);
        assert!(saved.crawl_network);
        timeout(T, watch.changed())
            .await
            .expect("in time")
            .expect("changed");
        assert_eq!(*watch.borrow(), saved);
        assert_eq!(store.current(), saved);
        drop(store);

        let reopened = SettingsStore::open(&paths).expect("reopen");
        assert_eq!(reopened.current(), saved);
    }

    #[tokio::test]
    async fn files_before_schema_2_are_migrated() {
        for old in [
            &br#"{ "schema_version": 1, "start_node_on_launch": true, "network": "testnet" }"#[..],
            &br#"{ "start_node_on_launch": true, "network": "testnet" }"#[..],
        ] {
            let (_dir, paths) = paths();
            fs::create_dir_all(paths.config_dir()).expect("mkdir");
            fs::write(paths.settings_file(), old).expect("write");
            let store = SettingsStore::open(&paths).expect("open");
            let current = store.current();
            assert!(current.first_run_done, "upgrading users skip the first run");
            assert!(store.nodes()[0].autostart);
            assert_eq!(store.nodes()[0].network, Network::Testnet);
            assert_eq!(current.schema_version, Settings::SCHEMA_VERSION);
            let written = fs::read(paths.settings_file()).expect("read");
            let on_disk: Settings = serde_json::from_slice(&written).expect("json");
            assert_eq!(on_disk, current, "the migration is written back");
            assert_eq!(
                stored_schema_version(&written),
                u64::from(Settings::SCHEMA_VERSION)
            );
            assert_eq!(store.nodes().len(), 1);
            assert_eq!(store.nodes()[0].id.as_str(), "zebrad-testnet");
        }
    }

    #[tokio::test]
    async fn schema_2_files_and_new_installs_keep_the_first_run() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        assert!(!store.current().first_run_done);
        assert!(!paths.settings_file().exists(), "nothing to migrate");
        // A fresh install starts with the first node, on Mainnet.
        assert_eq!(store.nodes(), [NodeSpec::first(Network::Mainnet)]);
        drop(store);

        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let current = br#"{ "schema_version": 2, "first_run_done": false }"#;
        fs::write(paths.settings_file(), current).expect("write");
        let store = SettingsStore::open(&paths).expect("open");
        assert!(
            !store.current().first_run_done,
            "the first run is still due"
        );
        let written = fs::read(paths.settings_file()).expect("read");
        assert_eq!(
            stored_schema_version(&written),
            u64::from(Settings::SCHEMA_VERSION),
            "but the file has the node list"
        );
    }

    /// Development builds kept the public services in a `public` section, which Zeal no
    /// longer has: such a file still loads, and the next save leaves the section out.
    #[tokio::test]
    async fn a_file_with_the_old_public_section_loads_and_drops_it_on_save() {
        let (_dir, paths) = paths();
        let node = serde_json::to_value(NodeSpec::first(Network::Mainnet)).expect("json");
        let old = serde_json::json!({
            "schema_version": 3,
            "first_run_done": true,
            "close_to_tray": false,
            "public": {"services": [{
                "service": "light_server",
                "node": "zebrad-mainnet",
                "network": "mainnet",
                "switch_on": true,
                "name": "example.duckdns.org",
                "external_port": 443
            }]},
            "nodes": [node]
        })
        .to_string();
        version_2_install(&paths, &old, None);
        let store = SettingsStore::open(&paths).expect("open");
        assert!(paths.settings_file().exists(), "not moved aside as corrupt");
        assert!(store.current().first_run_done);
        assert!(
            !store.current().close_to_tray,
            "the rest of the file is kept"
        );
        assert_eq!(store.nodes(), [NodeSpec::first(Network::Mainnet)]);

        timeout(T, store.update(|s| s.close_to_tray = true))
            .await
            .expect("in time")
            .expect("saved");
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(paths.settings_file()).expect("read")).expect("json");
        assert_eq!(written["close_to_tray"], true);
        assert!(written.get("public").is_none(), "{written}");
    }

    /// A version 2 `launcher.json`, and the `zebrad.toml` the launcher that
    /// wrote it kept up to date, under `paths`.
    fn version_2_install(paths: &Paths, launcher_json: &str, zebrad_toml: Option<&str>) {
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        fs::write(paths.settings_file(), launcher_json).expect("write launcher.json");
        if let Some(text) = zebrad_toml {
            fs::write(paths.launcher_node().zebrad_config(), text).expect("write zebrad.toml");
        }
    }

    #[tokio::test]
    async fn a_version_2_file_becomes_one_node_that_keeps_its_files_and_ports() {
        let (dir, paths) = paths();
        let chosen = dir.path().join("big disk");
        // What a version 2 launcher wrote for a Testnet node in a chosen folder.
        let keys = ManagedKeys::defaults(
            Network::Testnet,
            &paths.launcher_node(),
            chosen.join("state"),
        );
        let zebrad_toml = config::render_minimal(&keys).expect("render");
        let launcher_json = serde_json::json!({
            "schema_version": 2,
            "update_mode": "notify",
            "close_to_tray": false,
            "start_node_on_launch": false,
            "grafana_url": null,
            "data_dir": chosen.to_str().expect("utf-8"),
            "network": "testnet",
            "stop_grace_secs": 90,
            "first_run_done": true,
            "theme": "dark"
        })
        .to_string();
        version_2_install(&paths, &launcher_json, Some(&zebrad_toml));

        let store = SettingsStore::open(&paths).expect("open");
        let settings = store.current();
        assert_eq!(settings.schema_version, Settings::SCHEMA_VERSION);
        assert_eq!(settings.update_mode, UpdateMode::Notify);
        assert!(!settings.close_to_tray);
        assert!(settings.first_run_done);
        let [node] = store.nodes().try_into().expect("one node");
        assert_eq!(node.id.as_str(), "zebrad-testnet");
        assert_eq!(node.name, "Zebra · Testnet");
        assert_eq!(node.network, Network::Testnet);
        assert_eq!(node.layout, NodeLayout::Launcher);
        assert!(!node.autostart);
        assert_eq!(node.stop_grace_secs, 90);
        assert_eq!(node.data_dir.as_deref(), chosen.to_str());
        assert_eq!(
            node.ports,
            NodeKind::Zebrad.default_ports(Network::Testnet),
            "the ports a single Testnet node has always used"
        );
        // The same files: zebrad.toml, cookie, pid file and log stay where
        // they are, and the state is in the chosen folder.
        assert_eq!(node.paths(&paths), paths.launcher_node());
        assert_eq!(node.state_dir(&paths), chosen.join("state"));
        // The managed keys are the ones zebrad.toml has, and the node gets a
        // peer cache of its own: that key is the only change.
        assert_eq!(node.peer_cache, PeerCache::Own);
        let own_cache = paths.data_dir().to_path_buf();
        assert_eq!(
            node.managed_keys(&paths),
            ManagedKeys {
                peer_cache_dir: Some(own_cache.clone()),
                ..keys
            }
        );
        config::ensure(&node.paths(&paths), &node.managed_keys(&paths)).expect("ensure");
        let written_toml = fs::read_to_string(paths.launcher_node().zebrad_config()).expect("read");
        let mut doc: toml_edit::DocumentMut = written_toml.parse().expect("toml");
        assert_eq!(doc["network"]["cache_dir"].as_str(), own_cache.to_str());
        doc["network"]
            .as_table_like_mut()
            .expect("table")
            .remove("cache_dir");
        assert_eq!(doc.to_string(), zebrad_toml, "nothing else changes");
        // The migration is written back once, as this build's version.
        let written = fs::read(paths.settings_file()).expect("read");
        assert_eq!(
            stored_schema_version(&written),
            u64::from(Settings::SCHEMA_VERSION)
        );
        drop(store);
        let reopened = SettingsStore::open(&paths).expect("reopen");
        assert_eq!(reopened.nodes(), [node]);
        assert_eq!(
            fs::read(paths.settings_file()).expect("read"),
            written,
            "a file of this version is read as it is"
        );
    }

    #[tokio::test]
    async fn the_migrated_node_keeps_the_p2p_port_its_zebrad_toml_sets() {
        let (_dir, paths) = paths();
        version_2_install(
            &paths,
            r#"{ "schema_version": 2, "first_run_done": true }"#,
            Some("[network]\nnetwork = \"Mainnet\"\nlisten_addr = \"0.0.0.0:28233\"\n"),
        );
        let store = SettingsStore::open(&paths).expect("open");
        let [node] = store.nodes().try_into().expect("one node");
        assert_eq!(node.id.as_str(), "zebrad-mainnet");
        assert_eq!(node.port(PortRole::P2p), Some(28233));
        assert_eq!(node.port(PortRole::Rpc), Some(8232));
        assert_eq!(node.port(PortRole::Metrics), Some(9999));
        assert!(
            node.autostart,
            "a version 2 file without the key started the node"
        );
    }

    /// A version 2 `zebrad.toml` with P2P on 8080, the health port's default, migrated into a
    /// node with 8080 twice, which broke the list's rules: the whole file was reset, the first
    /// run included. The health port is dropped instead, and the registry gives it another.
    #[tokio::test]
    async fn a_port_given_twice_at_load_is_given_again_not_a_reset() {
        let (_dir, paths) = paths();
        version_2_install(
            &paths,
            r#"{ "schema_version": 2, "first_run_done": true, "update_mode": "notify" }"#,
            Some("[network]\nnetwork = \"Mainnet\"\nlisten_addr = \"0.0.0.0:8080\"\n"),
        );
        let store = SettingsStore::open(&paths).expect("open");
        assert!(store.current().first_run_done, "not reset");
        assert_eq!(store.current().update_mode, UpdateMode::Notify);
        assert!(!corrupt_path(&paths.settings_file()).exists());
        let mut nodes = store.nodes();
        assert_eq!(nodes[0].port(PortRole::P2p), Some(8080));
        assert_eq!(nodes[0].port(PortRole::Health), None);
        assert!(nodes::add_missing_ports(&mut nodes, &|_, _| false));
        assert_eq!(nodes[0].port(PortRole::Health), Some(28080));
        assert_eq!(nodes::check_list(&nodes), Ok(()));
    }

    #[tokio::test]
    async fn nodes_saved_before_get_their_own_peer_cache_unless_their_file_says_otherwise() {
        let (dir, paths) = paths();
        let shared = dir.path().join("cache/zebra");
        let shared_file = herd::peers::peer_file(&shared, Network::Mainnet);
        fs::create_dir_all(shared_file.parent().expect("parent")).expect("mkdir");
        fs::write(&shared_file, "[\"192.0.2.7:8233\"]").expect("shared peers");
        // A version 2 node whose zebrad.toml turns the peer cache off keeps it off.
        let off = "[network]\nnetwork = \"Mainnet\"\ncache_dir = false\n";
        version_2_install(
            &paths,
            r#"{ "schema_version": 2, "first_run_done": true }"#,
            Some(off),
        );
        let store = SettingsStore::open_in(&paths, Some(&shared), Mode::Desktop).expect("open");
        let [node] = store.nodes().try_into().expect("one node");
        assert_eq!(node.peer_cache, PeerCache::Kept);
        assert_eq!(node.managed_keys(&paths).peer_cache_dir, None);
        config::ensure(&node.paths(&paths), &node.managed_keys(&paths)).expect("ensure");
        assert_eq!(
            config::read_peer_cache(&paths.launcher_node()).expect("read"),
            config::PeerCacheKey::Off,
            "the key stays the user's"
        );
        drop(store);

        // A version 3 list from before the key: the second node's file sets
        // nothing, so it moves to its own folder with a copy of the shared file.
        let second = NodeSpec {
            id: launcher_types::NodeId::new("zebrad-mainnet-2").expect("id"),
            name: "Zebra · Mainnet 2".into(),
            layout: NodeLayout::Folder,
            ports: node_ports(
                NodeKind::Zebrad,
                Network::Mainnet,
                &[8233, 8232, 9999, 8080],
            ),
            ..NodeSpec::first(Network::Mainnet)
        };
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(paths.settings_file()).expect("read")).expect("json");
        let mut listed = serde_json::to_value(&second).expect("node");
        listed.as_object_mut().expect("object").remove("peer_cache");
        json["nodes"].as_array_mut().expect("nodes").push(listed);
        fs::write(paths.settings_file(), json.to_string()).expect("write");
        let store = SettingsStore::open_in(&paths, Some(&shared), Mode::Desktop).expect("reopen");
        let nodes = store.nodes();
        assert_eq!(nodes[0].peer_cache, PeerCache::Kept);
        assert_eq!(nodes[1].peer_cache, PeerCache::Own);
        let folder = paths.node_folder(&second.id).data_dir().to_path_buf();
        assert_eq!(
            nodes[1].managed_keys(&paths).peer_cache_dir.as_deref(),
            Some(folder.as_path())
        );
        assert_eq!(
            fs::read_to_string(herd::peers::peer_file(&folder, Network::Mainnet)).expect("copied"),
            "[\"192.0.2.7:8233\"]"
        );
        // The decision is written back, so it is made once.
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(paths.settings_file()).expect("read")).expect("json");
        assert_eq!(written["nodes"][1]["peer_cache"], "own");
    }

    #[tokio::test]
    async fn the_node_list_and_the_settings_are_saved_together() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        let mut nodes = store.nodes();
        nodes.push(NodeSpec {
            id: launcher_types::NodeId::new("zebrad-testnet").expect("id"),
            layout: NodeLayout::Folder,
            ports: node_ports(NodeKind::Zebrad, Network::Testnet, &[9999]),
            ..NodeSpec::first(Network::Testnet)
        });
        timeout(T, store.save_nodes(nodes.clone()))
            .await
            .expect("in time")
            .expect("save the nodes");
        timeout(T, store.update(|s| s.close_to_tray = false))
            .await
            .expect("in time")
            .expect("save a setting");
        assert_eq!(store.nodes(), nodes, "a settings update keeps the nodes");
        // A list that breaks the rules is refused and nothing changes.
        let mut twice = nodes.clone();
        twice.push(nodes[1].clone());
        let err = timeout(T, store.save_nodes(twice))
            .await
            .expect("in time")
            .expect_err("a duplicate id");
        assert!(matches!(err, SettingsError::Nodes(_)), "{err:?}");
        let err = timeout(T, store.save_nodes(Vec::new()))
            .await
            .expect("in time")
            .expect_err("no nodes");
        assert!(
            matches!(err, SettingsError::Nodes(NodeListError::Empty)),
            "{err:?}"
        );
        drop(store);

        let reopened = SettingsStore::open(&paths).expect("reopen");
        assert_eq!(reopened.nodes(), nodes);
        assert!(!reopened.current().close_to_tray);
    }

    #[tokio::test]
    async fn a_node_list_that_breaks_the_rules_counts_as_corrupt() {
        let (_dir, paths) = paths();
        let node = serde_json::to_value(NodeSpec::first(Network::Mainnet)).expect("json");
        let twice = serde_json::json!({
            "schema_version": 3,
            "first_run_done": true,
            "nodes": [node, node]
        })
        .to_string();
        version_2_install(&paths, &twice, None);
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.current(), Settings::default());
        assert_eq!(store.nodes(), [NodeSpec::first(Network::Mainnet)]);
        assert_eq!(
            fs::read_to_string(corrupt_path(&paths.settings_file())).expect("backup"),
            twice
        );
        drop(store);

        // An empty list gets the first node back, and a hand-edited stop grace
        // out of range loads as the default.
        let empty = serde_json::json!({ "schema_version": 3, "nodes": [] }).to_string();
        version_2_install(&paths, &empty, None);
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.nodes(), [NodeSpec::first(Network::Mainnet)]);
        drop(store);
        let mut hasty = serde_json::to_value(NodeSpec::first(Network::Testnet)).expect("json");
        hasty["stop_grace_secs"] = serde_json::json!(1);
        let edited = serde_json::json!({ "schema_version": 3, "nodes": [hasty] }).to_string();
        version_2_install(&paths, &edited, None);
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.nodes()[0].stop_grace_secs, DEFAULT_STOP_GRACE_SECS);
        assert_eq!(
            store.nodes()[0].network,
            Network::Testnet,
            "the rest is kept"
        );
        drop(store);

        // M4 review: a port of a role the node's kind does not listen on, or a second port of
        // a role, is dropped: the registry probed it before each start and kept it from others.
        let mut extra = NodeSpec::first(Network::Testnet);
        let ports = extra.ports.clone();
        (extra.ports).extend(
            [(PortRole::Quic, 18234), (PortRole::P2p, 30000)]
                .map(|(role, port)| launcher_types::NodePort { role, port }),
        );
        let nodes = [serde_json::to_value(extra).expect("json")];
        let edited = serde_json::json!({ "schema_version": 3, "nodes": nodes }).to_string();
        version_2_install(&paths, &edited, None);
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.nodes()[0].network, Network::Testnet, "not reset");
        assert_eq!(store.nodes()[0].ports, ports);
    }

    /// Row 3 / seed 6: a Zakura node whose program is the bundled zebrad loaded, and ran
    /// zebrad under Zakura's name. It breaks a rule, so the file counts as corrupt.
    #[tokio::test]
    async fn a_zakura_node_with_a_bundled_program_is_refused_at_load() {
        let (_dir, paths) = paths();
        let mut node = serde_json::to_value(NodeSpec::first(Network::Mainnet)).expect("json");
        node["kind"] = serde_json::json!("zakura");
        node["id"] = serde_json::json!("zakura-mainnet");
        let zakura = serde_json::json!({ "schema_version": 3, "nodes": [node] }).to_string();
        version_2_install(&paths, &zakura, None);
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.nodes(), [NodeSpec::first(Network::Mainnet)]);
        assert_eq!(
            fs::read_to_string(corrupt_path(&paths.settings_file())).expect("backup"),
            zakura
        );
    }

    /// Seed 2: a file from a newer Zeal, with a program this build does not know, did not
    /// parse, so it went to `launcher.json.corrupt` and the node list was reset. It is refused
    /// and left where it is, and the error says why.
    #[tokio::test]
    async fn a_launcher_json_from_a_newer_zeal_is_refused_and_kept() {
        let (_dir, paths) = paths();
        let mut node = serde_json::to_value(NodeSpec::first(Network::Mainnet)).expect("json");
        node["program"] = serde_json::json!({"from": "a_later_kind"});
        let newer = serde_json::json!({
            "schema_version": Settings::SCHEMA_VERSION + 1,
            "first_run_done": true,
            "nodes": [node]
        })
        .to_string();
        version_2_install(&paths, &newer, None);
        let err = SettingsStore::open(&paths).expect_err("a newer file");
        assert!(
            matches!(&err, SettingsError::Newer { found, .. }
                if *found == u64::from(Settings::SCHEMA_VERSION) + 1),
            "{err:?}"
        );
        assert!(err.to_string().contains("newer Zeal"), "{err}");
        assert_eq!(
            fs::read_to_string(paths.settings_file()).expect("kept"),
            newer
        );
        assert!(!corrupt_path(&paths.settings_file()).exists());
    }

    /// A file of version 4, the last without the health port every node now gets: an older
    /// Zeal cannot read the file once this build has saved its nodes, so it is kept as it was,
    /// as `launcher.json.v4`. A file of this build's version gets no copy.
    #[tokio::test]
    async fn a_launcher_json_from_an_older_zeal_is_kept_before_it_is_written_over() {
        let (_dir, paths) = paths();
        let mut node = NodeSpec::first(Network::Mainnet);
        node.ports.retain(|port| port.role != PortRole::Health);
        let older =
            serde_json::json!({ "schema_version": 4, "first_run_done": true, "nodes": [node] })
                .to_string();
        version_2_install(&paths, &older, None);
        let store = SettingsStore::open(&paths).expect("open");
        let copy = paths.config_dir().join("launcher.json.v4");
        assert_eq!(fs::read_to_string(&copy).expect("the copy"), older);
        timeout(T, store.save_nodes(vec![NodeSpec::first(Network::Mainnet)]))
            .await
            .expect("in time")
            .expect("save");
        drop(store);
        SettingsStore::open(&paths).expect("reopen");
        let copies = fs::read_dir(paths.config_dir())
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name.to_string_lossy().starts_with("launcher.json.v"))
            .count();
        assert_eq!(copies, 1, "only the older file is kept");
        assert_eq!(fs::read_to_string(&copy).expect("the copy"), older);
    }

    #[tokio::test]
    async fn corrupt_file_is_backed_up() {
        let (_dir, paths) = paths();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        fs::write(paths.settings_file(), b"{ not json").expect("write");
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.current(), Settings::default());
        assert_eq!(store.nodes(), [NodeSpec::first(Network::Mainnet)]);
        assert!(!paths.settings_file().exists());
        assert_eq!(
            fs::read(corrupt_path(&paths.settings_file())).expect("backup"),
            b"{ not json"
        );
        timeout(T, store.update(|s| s.close_to_tray = false))
            .await
            .expect("in time")
            .expect("update");
        assert!(paths.settings_file().exists());
    }

    /// A file hand-edited on Windows and saved with a UTF-8 byte order mark (Windows
    /// PowerShell 5.1's `Set-Content -Encoding UTF8`, Notepad's "UTF-8 with BOM") did not
    /// parse, so it went to `launcher.json.corrupt`, the node list was reset and the first
    /// run came back. It loads as the file it is.
    #[tokio::test]
    async fn a_launcher_json_saved_with_a_byte_order_mark_loads() {
        let (_dir, paths) = paths();
        let nodes = vec![
            NodeSpec::first(Network::Mainnet),
            NodeSpec {
                id: launcher_types::NodeId::new("zebrad-testnet").expect("id"),
                layout: NodeLayout::Folder,
                ports: node_ports(NodeKind::Zebrad, Network::Testnet, &[9999]),
                ..NodeSpec::first(Network::Testnet)
            },
        ];
        let settings = Settings {
            first_run_done: true,
            ..Settings::default()
        };
        let mut edited = "\u{feff}".as_bytes().to_vec();
        edited.extend(encode(&settings, &nodes).expect("json"));
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        fs::write(paths.settings_file(), &edited).expect("write");
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.nodes(), nodes);
        assert!(store.current().first_run_done, "no first run again");
        assert!(!corrupt_path(&paths.settings_file()).exists());
        assert_eq!(fs::read(paths.settings_file()).expect("kept"), edited);
    }

    /// A newer Zeal's file with a byte order mark read as version 0, so it was not refused
    /// but moved aside as corrupt.
    #[tokio::test]
    async fn a_newer_launcher_json_with_a_byte_order_mark_is_refused_and_kept() {
        let (_dir, paths) = paths();
        let newer = format!(
            "\u{feff}{}",
            serde_json::json!({ "schema_version": Settings::SCHEMA_VERSION + 1 })
        );
        version_2_install(&paths, &newer, None);
        let err = SettingsStore::open(&paths).expect_err("a newer file");
        assert!(matches!(err, SettingsError::Newer { .. }), "{err:?}");
        assert_eq!(
            fs::read_to_string(paths.settings_file()).expect("kept"),
            newer
        );
    }

    /// `zeal-headless check` and `notify-test` read `launcher.json` with `peek`, which did not
    /// skip the mark: such a file read as the defaults, with no node and no webhook, and a
    /// newer one was not refused. They read it as a start does.
    #[test]
    fn peek_reads_a_launcher_json_with_a_byte_order_mark() {
        let (_dir, paths) = paths();
        let nodes = vec![NodeSpec::first(Network::Testnet)];
        let settings = Settings {
            first_run_done: true,
            alerts: launcher_types::alerts::AlertSettings {
                webhook_url: Some("https://hooks.example/T0/x".into()),
                ..launcher_types::alerts::AlertSettings::for_mode(Mode::Headless)
            },
            ..Settings::default()
        };
        let mut edited = "\u{feff}".as_bytes().to_vec();
        edited.extend(encode(&settings, &nodes).expect("json"));
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        fs::write(paths.settings_file(), &edited).expect("write");
        let (read, read_nodes) = peek(&paths, Mode::Headless).expect("read");
        assert_eq!(read_nodes, nodes);
        assert_eq!(read.alerts, settings.alerts);

        let newer = format!(
            "\u{feff}{}",
            serde_json::json!({ "schema_version": Settings::SCHEMA_VERSION + 1 })
        );
        fs::write(paths.settings_file(), newer).expect("write");
        let err = peek(&paths, Mode::Headless).expect_err("a newer file");
        assert!(matches!(err, SettingsError::Newer { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn repeated_corruption_replaces_the_backup() {
        let (_dir, paths) = paths();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let backup = corrupt_path(&paths.settings_file());
        for content in [&b"{ first"[..], &b"{ second"[..]] {
            fs::write(paths.settings_file(), content).expect("write");
            let store = SettingsStore::open(&paths).expect("open");
            assert_eq!(store.current(), Settings::default());
            assert!(!paths.settings_file().exists());
            assert_eq!(fs::read(&backup).expect("backup"), content);
        }
    }

    #[tokio::test]
    async fn corrupt_file_that_cannot_be_moved_still_gives_defaults() {
        let (_dir, paths) = paths();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        // A non-empty directory where the backup goes cannot be removed or
        // renamed over.
        let backup = corrupt_path(&paths.settings_file());
        fs::create_dir(&backup).expect("mkdir backup");
        fs::write(backup.join("inner"), b"x").expect("write inner");
        fs::write(paths.settings_file(), b"{ not json").expect("write");
        let store = SettingsStore::open(&paths).expect("open");
        assert_eq!(store.current(), Settings::default());
        timeout(T, store.update(|s| s.close_to_tray = false))
            .await
            .expect("in time")
            .expect("update replaces the corrupt file");
        assert!(
            !fs::read_to_string(paths.settings_file())
                .expect("read")
                .contains("not json")
        );
    }

    #[tokio::test]
    async fn invalid_grafana_url_is_rejected() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        let err = timeout(
            T,
            store.update(|s| s.grafana_url = Some("http://grafana.example.com".into())),
        )
        .await
        .expect("in time")
        .expect_err("non-loopback URL");
        assert!(
            matches!(err, SettingsError::InvalidGrafanaUrl(_)),
            "{err:?}"
        );
        assert_eq!(store.current(), Settings::default());
        assert!(!paths.settings_file().exists());
    }

    /// Every event `f` logs on this thread, with all its fields, as the
    /// launcher log writes them.
    fn logged(f: impl FnOnce()) -> Vec<String> {
        struct Capture(std::sync::mpsc::Sender<String>);

        struct Fields(String);

        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {}={value:?}", field.name()));
            }
        }

        impl tracing::Subscriber for Capture {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }

            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

            fn event(&self, event: &tracing::Event<'_>) {
                let mut fields = Fields(event.metadata().level().to_string());
                event.record(&mut fields);
                let _ = self.0.send(fields.0);
            }

            fn enter(&self, _: &tracing::span::Id) {}

            fn exit(&self, _: &tracing::span::Id) {}
        }

        let (tx, rx) = std::sync::mpsc::channel();
        tracing::subscriber::with_default(Capture(tx), f);
        rx.try_iter().collect()
    }

    #[test]
    fn a_hand_edited_grafana_url_with_a_password_is_dropped_without_logging_it() {
        let (_dir, paths) = paths();
        let edited = br#"{ "schema_version": 2, "grafana_url": "http://admin:s3cret@127.0.0.1:3000/d/zebra" }"#;
        let mut parsed = None;
        let lines =
            logged(|| parsed = Some(parse(edited, &paths, None, Mode::Desktop).expect("parse")));
        let (settings, _, _) = parsed.expect("parsed");
        assert_eq!(settings.grafana_url, None);
        assert!(
            lines.iter().any(|line| line.contains("Grafana URL")),
            "the refusal is logged: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("s3cret")),
            "the password is not: {lines:?}"
        );
    }

    /// A webhook or heartbeat URL that is not http or https, or is over 2 KiB, is refused
    /// without being named; one in a hand-edited file is dropped without being logged.
    #[tokio::test]
    async fn a_webhook_url_zeal_cannot_send_to_is_refused_without_naming_it() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        let long = format!("https://hooks.example/{}", "s3cret".repeat(400));
        for url in ["ftp://hooks.example/s3cret", "https://s3cret here", &long] {
            let (webhook, heartbeat) = (Some(url.to_owned()), Some(url.to_owned()));
            for edit in [(webhook, None), (None, heartbeat)] {
                let err = timeout(
                    T,
                    store.update(move |s| {
                        (s.alerts.webhook_url, s.alerts.heartbeat_url) = edit;
                    }),
                )
                .await
                .expect("in time")
                .expect_err("not sendable");
                assert!(matches!(err, SettingsError::InvalidWebhookUrl), "{err:?}");
                assert!(!err.to_string().contains("s3cret"), "{err}");
            }
        }
        let url = "https://hooks.example/T0/s3cret";
        let saved = timeout(T, store.update(|s| s.alerts.webhook_url = Some(url.into())));
        let saved = saved.await.expect("in time").expect("an https URL");
        assert_eq!(saved.alerts.webhook_url.as_deref(), Some(url));

        let edited = br#"{ "schema_version": 5, "alerts": { "webhook_url": "gopher://s3cret" } }"#;
        let mut parsed = None;
        let lines =
            logged(|| parsed = Some(parse(edited, &paths, None, Mode::Desktop).expect("parse")));
        let (settings, _, _) = parsed.expect("parsed");
        assert_eq!(settings.alerts.webhook_url, None);
        assert!(
            lines.iter().any(|line| line.contains("webhook")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("s3cret")),
            "{lines:?}"
        );
    }

    /// The port of the Grafana URL, as a counter for [`concurrent_updates_serialise`].
    fn grafana_port(settings: &Settings) -> u16 {
        settings
            .grafana_url
            .as_deref()
            .and_then(|url| url.rsplit(':').next()?.parse().ok())
            .unwrap_or(3000)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_updates_serialise() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        let mut tasks = Vec::new();
        for _ in 0..50 {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .update(|s| {
                        let next = grafana_port(s) + 1;
                        s.grafana_url = Some(format!("http://127.0.0.1:{next}"));
                    })
                    .await
            }));
        }
        for task in tasks {
            timeout(T, task)
                .await
                .expect("in time")
                .expect("task")
                .expect("update");
        }
        assert_eq!(grafana_port(&store.current()), 3050);
        let on_disk: Settings =
            serde_json::from_slice(&fs::read(paths.settings_file()).expect("read")).expect("json");
        assert_eq!(grafana_port(&on_disk), 3050);
        let names: Vec<_> = fs::read_dir(paths.config_dir())
            .expect("list")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("launcher.json")]);
    }

    /// The mode bits of the file at `path`.
    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).expect("stat").permissions().mode() & 0o7777
    }

    /// Sets the mode bits of the file at `path`.
    #[cfg(unix)]
    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    /// `launcher.json` holds the webhook and heartbeat URLs, which often carry a token: a new
    /// one is owner-only, whatever the umask.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_launcher_json_is_owner_only() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        let url = "https://hooks.example/T0/s3cret";
        timeout(T, store.update(|s| s.alerts.webhook_url = Some(url.into())))
            .await
            .expect("in time")
            .expect("saved");
        assert_eq!(mode(&paths.settings_file()), 0o600);
    }

    /// A `launcher.json` that others can read, as Zeal created it before, is made owner-only by
    /// the next save; a mode that gives others nothing, such as the user's read-only 0400, is
    /// kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_makes_launcher_json_owner_only_and_keeps_a_stricter_mode() {
        let (_dir, paths) = paths();
        let store = SettingsStore::open(&paths).expect("open");
        let file = paths.settings_file();
        let save = || async {
            timeout(T, store.update(|s| s.close_to_tray = !s.close_to_tray))
                .await
                .expect("in time")
                .expect("saved");
        };
        save().await;
        let cases = [
            (0o644, 0o600),
            (0o664, 0o600),
            (0o640, 0o600),
            (0o604, 0o600),
            (0o600, 0o600),
            (0o400, 0o400),
        ];
        for (was, now) in cases {
            chmod(&file, was);
            save().await;
            assert_eq!(mode(&file), now, "{was:o}");
        }
    }

    /// The first save of an older `launcher.json` that others can read, the migration's, makes it
    /// owner-only and says so once, naming the file and not the URL it holds; the copy kept for
    /// the older Zeal is owner-only too.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_migration_makes_a_launcher_json_others_can_read_owner_only() {
        let (_dir, paths) = paths();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let file = paths.settings_file();
        let url = "https://hooks.example/T0/s3cret";
        let old = serde_json::json!({
            "schema_version": 1,
            "network": "testnet",
            "alerts": { "webhook_url": url },
        });
        fs::write(&file, old.to_string()).expect("write");
        chmod(&file, 0o644);
        let mut store = None;
        let lines = logged(|| store = Some(SettingsStore::open(&paths).expect("open")));
        let store = store.expect("opened");
        assert_eq!(store.current().alerts.webhook_url.as_deref(), Some(url));
        assert_eq!(mode(&file), 0o600, "the migration's save");
        let copy = PathBuf::from(format!("{}.v1", file.display()));
        assert_eq!(mode(&copy), 0o600, "the copy for the older Zeal");
        let said: Vec<_> = lines.iter().filter(|l| l.contains("owner-only")).collect();
        assert_eq!(said.len(), 1, "{lines:?}");
        assert!(said[0].contains("launcher.json"), "{said:?}");
        assert!(!lines.iter().any(|l| l.contains("s3cret")), "{lines:?}");
    }

    /// A corrupt `launcher.json` that others can read, which may still hold a URL, is moved
    /// aside owner-only.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_corrupt_launcher_json_is_moved_aside_owner_only() {
        let (_dir, paths) = paths();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let file = paths.settings_file();
        let corrupt = br#"{ "alerts": { "webhook_url": "https://hooks.example/T0/s3cret" "#;
        fs::write(&file, corrupt).expect("write");
        chmod(&file, 0o644);
        let _store = SettingsStore::open(&paths).expect("open");
        let backup = corrupt_path(&file);
        assert_eq!(fs::read(&backup).expect("moved aside"), corrupt);
        assert_eq!(mode(&backup), 0o600);
    }
}
