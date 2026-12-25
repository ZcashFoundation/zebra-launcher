//! The startup sequence without Tauri, from the settings to every actor Zeal runs for its
//! nodes: the app and `zeal-headless` resolve their directories, open their log and take the
//! instance lock first.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
};

use launcher_types::{
    MachineResources, Network, NodeId, PerfSettings, Phase, Settings,
    alerts::AlertSettings,
    peers::{MAX_COMPARED, PeerHistory, PeersQuery, PeersReport},
    perf::PerfView,
    status::{Mode, StatusDoc},
};
#[cfg(target_os = "linux")]
use launcher_types::{NodeKind, ReleaseInfo};
use tokio::sync::{mpsc, watch};

#[cfg(target_os = "linux")]
use crate::releases::{ReleasesConfig, ReleasesHandle};
use crate::{
    alerts::{
        self, AlertsConfig, Forget, NotifierHealth,
        notifier::{self, NotifierConfig, UrlOverride},
    },
    follow::FollowConfig,
    geo::GeoHandle,
    herd::{HerdConfig, HerdHandle},
    http,
    logging::{self, RoutedNote},
    nodes::NodeSpec,
    origins::OriginsHandle,
    p2p::{self, CrawlView, P2pCounters},
    paths::Paths,
    peers::{PeerWatchHandle, PeersError},
    perf::summary::page_since,
    policy::RevivePolicy,
    recorder::{self, RecorderConfig, RecorderHandle, Sources},
    registry::{self, Customize, ProgramResolver, RegistryConfig, RegistryHandle},
    resources::MachineSampler,
    runtime,
    settings::{SettingsHandle, SettingsStore},
};

/// [`start`] failed before the supervisor was running.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error("could not load the launcher settings: {0}")]
    Settings(#[from] crate::settings::SettingsError),
    #[error("could not start the nodes' supervisors: {0}")]
    Supervisor(#[from] std::io::Error),
    #[error("could not start the history recorder: {0}")]
    Recorder(std::io::Error),
    /// `zeal-headless`'s config does not fit `launcher.json`, or a node runs a bundled program.
    #[error("{0}")]
    Config(String),
}

/// Why headless refuses a node's program.
pub const BUNDLED_REFUSED: &str = "bundled zebrad is desktop-only; use a release or a file";

/// The handles of the actors [`start`] started, which the app's state holds.
#[derive(Clone, Debug)]
pub struct Zeal {
    /// The nodes and their runtimes.
    pub registry: RegistryHandle,
    pub settings: SettingsHandle,
    pub machine: watch::Receiver<Option<MachineResources>>,
    pub peers: PeerWatchHandle,
    /// GeoIP: the table PeerWatch places peers with, and its download, which runs only when asked.
    pub geo: GeoHandle,
    /// The crawl's cells and counts, `None` while Network crawling is off.
    pub crawl: watch::Receiver<Arc<CrawlView>>,
    /// The blocks first heard while Network crawling is on.
    pub origins: OriginsHandle,
    /// A row of every node, of Zeal and of the computer every 10 s; the app's exit flow flushes
    /// it once the nodes stopped.
    pub recorder: RecorderHandle,
    pub herd: HerdHandle,
    /// The status document, which the Alerts task builds every 10 s.
    pub status: watch::Receiver<Arc<StatusDoc>>,
    /// Each network's Performance page, which the Alerts task builds with its perf figures.
    pub perf: watch::Receiver<Arc<crate::perf::summary::PerfPages>>,
    /// The webhook's health, with what its outbox holds.
    pub notifier: watch::Receiver<NotifierHealth>,
    #[cfg(target_os = "linux")]
    pub releases: ReleasesHandle,
}

impl Zeal {
    /// `get_peers`: PeerWatch's report for `query` ([`PeerWatchHandle::report`]), whose
    /// Mainnet map, when asked for, also carries the crawl, the only network crawled.
    pub async fn peers_report(&self, query: PeersQuery) -> Result<PeersReport, PeersError> {
        let mainnet = query.network == Network::Mainnet;
        let mut report = self.peers.report(query).await?;
        if let Some(map) = report.map.as_mut().filter(|_| mainnet) {
            map.crawl = Option::clone(&self.crawl.borrow());
        }
        Ok(report)
    }

    /// `get_peer_history`: the peer history of `network`'s Running nodes, the first
    /// [`MAX_COMPARED`] in the list's order ([`RecorderHandle::peer_history`]); `None` when the
    /// Recorder did not answer.
    pub async fn peer_history(
        &self,
        network: Network,
        range_secs: Option<u64>,
        since: Option<u64>,
    ) -> Option<PeerHistory> {
        let nodes: Vec<NodeId> = (self.registry.watch_summaries().borrow().iter())
            .filter(|node| node.phase == Phase::Running && node.info.network == network)
            .take(MAX_COMPARED)
            .map(|node| node.info.id.clone())
            .collect();
        self.recorder.peer_history(nodes, range_secs, since).await
    }

    /// `get_status_doc`: the status document, without its alert list unless `alerts`.
    pub fn status_doc(&self, alerts: bool) -> StatusDoc {
        // The Arc is cloned first, so the watch is not held while the document is.
        let shared = self.status.borrow().clone();
        let mut doc = Arc::unwrap_or_clone(shared);
        if !alerts {
            doc.alerts.clear();
        }
        doc
    }

    /// `get_perf_view`: `network`'s Performance page with only the chart points after `since`
    /// ([`page_since`]).
    pub fn perf_view(&self, network: Network, since: Option<u64>) -> Option<PerfView> {
        // The Arc is cloned first, so the watch is not held while the page is.
        let pages = self.perf.borrow().clone();
        page_since(&pages, network, since)
    }

    /// `list_releases`: the releases of `kind` Zeal offers or keeps, newest first.
    #[cfg(target_os = "linux")]
    pub fn releases_of(&self, kind: NodeKind) -> Vec<ReleaseInfo> {
        let all = self.releases.watch();
        let all = all.borrow();
        all.iter().filter(|r| r.kind == kind).cloned().collect()
    }
}

/// What [`start`] starts Zeal with.
pub struct ZealConfig {
    /// Zeal's directories.
    pub paths: Paths,
    /// The binary each node runs, resolved at every start.
    pub resolver: ProgramResolver,
    /// Applied to every node's supervisor configuration.
    pub customize: Option<Customize>,
    /// zebrad's shared peer cache, which a node saved before Zeal gave each node its own starts
    /// from.
    pub zebra_cache_dir: Option<PathBuf>,
    /// The [`logging`] queue, whose lines the nodes' logs show.
    pub notes: Option<mpsc::Receiver<RoutedNote>>,
    /// `zeal-headless`'s part; `None` on the desktop.
    pub headless: Option<Headless>,
}

/// The networks with their keys in the file.
pub const NETWORKS: [(Network, &str); 2] =
    [(Network::Mainnet, "mainnet"), (Network::Testnet, "testnet")];

/// How `zeal-headless` starts Zeal ([`Mode::Headless`]): the part of its checked config Zeal
/// takes, applied to `launcher.json` before the registry reads it. The node list may be empty
/// and there is no first node, the first run counts as done, and a bundled program is refused.
#[derive(Clone, Debug, Default)]
pub struct Headless {
    /// The name the status document and the webhook's texts give this Zeal.
    pub name: String,
    /// `None`: `launcher.json`'s; `Some(None)`: no status server.
    pub status_addr: Option<Option<SocketAddr>>,
    /// A node that gave up is started again ([`RevivePolicy`]).
    pub revive: bool,
    /// `None`: `launcher.json`'s.
    pub alerts: Option<AlertSettings>,
    /// `None`: `launcher.json`'s.
    pub perf: Option<PerfSettings>,
    /// Network crawling; `None`: `launcher.json`'s.
    pub crawl: Option<bool>,
    /// `$ZEAL_WEBHOOK_URL` and `$ZEAL_HEARTBEAT_URL`, over the file's and `launcher.json`'s,
    /// and never saved.
    pub urls: UrlOverride,
    /// How many of each kind's newest stable releases are offered (Linux only).
    pub keep: usize,
    /// Follow mode, off without a kind (Linux only).
    pub follow: FollowConfig,
    /// The file's nodes, each [`NodeSpec::from_file`].
    pub nodes: Vec<NodeSpec>,
}

impl Headless {
    /// Puts the file's settings and nodes in `launcher.json`'s, without the environment's URLs
    /// ([`Self::urls`]). A node the file names takes its program and the ports it gives; one it
    /// named before and no longer names leaves the list, its data kept; one it never named stays
    /// as it is.
    pub fn reconcile(
        &self,
        settings: &mut Settings,
        saved: &mut Vec<NodeSpec>,
    ) -> Result<(), String> {
        if let Some(addr) = self.status_addr {
            settings.status_addr = addr;
        }
        if let Some(alerts) = &self.alerts {
            settings.alerts = alerts.clone();
        }
        if let Some(perf) = &self.perf {
            settings.perf = perf.clone();
        }
        if let Some(crawl) = self.crawl {
            settings.crawl_network = crawl;
        }
        saved.retain(|old| !old.from_file || self.nodes.iter().any(|node| node.id == old.id));
        for node in &self.nodes {
            let Some(old) = saved.iter_mut().find(|old| old.id == node.id) else {
                saved.push(node.clone());
                continue;
            };
            if (old.kind, old.network, old.prune) != (node.kind, node.network, node.prune) {
                return Err(format!(
                    "node {}: launcher.json has it with another kind, network or prune, which \
                     a node keeps: give it another id",
                    node.id
                ));
            }
            old.program = node.program.clone();
            for port in &node.ports {
                old.ports.retain(|kept| kept.role != port.role);
                old.ports.push(*port);
            }
            // The file's from now on: follow mode no longer touches it.
            (old.from_file, old.followed) = (true, false);
        }
        Ok(())
    }

    /// Refuses a `[perf]` baseline that names no node of its network in `nodes` (those of
    /// `launcher.json`, reconciled), where follow mode makes none: a typo would compare the
    /// network's nodes with its default baseline, and nothing would say so.
    pub fn check_baseline(&self, nodes: &[NodeSpec]) -> Result<(), String> {
        let Some(perf) = &self.perf else {
            return Ok(());
        };
        for (network, key) in NETWORKS {
            let follows = !self.follow.kinds.is_empty() && self.follow.network == network;
            let on = |id: &&NodeId| nodes.iter().any(|n| n.id == **id && n.network == network);
            if let Some(id) = perf.baseline.of(network).filter(|id| !follows && !on(id)) {
                return Err(format!(
                    "[perf] baseline {key} {:?} names no node on {key}",
                    id.as_str()
                ));
            }
        }
        Ok(())
    }
}

/// Rolls back an interrupted config change of the first node, loads the settings and starts the
/// registry and every actor beside it. Runs inside the Tokio runtime, which the registry, its
/// nodes' actors and the settings actor need.
pub async fn start(config: ZealConfig) -> Result<Zeal, StartupError> {
    let ZealConfig {
        paths,
        resolver,
        customize,
        zebra_cache_dir,
        notes,
        headless,
    } = config;
    let (mode, revive) = match &headless {
        Some(h) => (Mode::Headless, h.revive.then(RevivePolicy::default)),
        None => (Mode::Desktop, None),
    };
    // Before the settings are read: migrating a single-node launcher's
    // settings reads the P2P port from the first node's zebrad.toml. The
    // registry checks every node again.
    let recovered = runtime::recover_launcher_node(&paths);
    let settings = SettingsStore::open_in(&paths, zebra_cache_dir.as_deref(), mode);
    // Logged about the node in those files, which the list names, so the
    // line reaches that node's log; logged even when the list is unreadable.
    let nodes = settings.as_ref().map(SettingsHandle::nodes);
    recovered.log(nodes.as_deref().unwrap_or_default());
    let settings = settings?;
    let (name, keep, urls, follow, dropped) = match headless {
        Some(h) => {
            let dropped = reconcile(&settings, &h).await?;
            (h.name, Some(h.keep), h.urls, h.follow, dropped)
        }
        None => Default::default(),
    };

    let mut config = RegistryConfig::with_resolver(paths.clone(), move |spec| resolver(spec));
    config.customize = customize;
    config.revive = revive;
    config.keep_one = mode == Mode::Desktop;
    #[cfg(target_os = "linux")]
    let releases = {
        let mut releases = ReleasesConfig::new(&paths);
        releases.keep = keep.unwrap_or(releases.keep);
        let releases = crate::releases::spawn(releases);
        config.releases = Some(releases.clone());
        releases
    };
    #[cfg(not(target_os = "linux"))]
    let _ = (keep, &follow);
    // Made first, so the registry's hub can tell the recorder of each run's end.
    let (recorder_tx, recorder_rx) = recorder::channel();
    config.recorder = Some(recorder_tx.clone());
    // Made first too: the registry tells the Alerts task of each node it forgets.
    let (forget_tx, forget_rx) = alerts::channel();
    config.alerts = Some(forget_tx.clone());
    // The nodes the config dropped before the registry read the list, which it never removes:
    // at most MAX_NODES, which the channel holds.
    for id in dropped {
        let _ = forget_tx.try_send(Forget::Node(id));
    }
    // And perf's plans, which every node's monitor follows, and its queue of sightings.
    let (perf_link, perf_ends) = crate::perf::link();
    config.perf = Some(perf_link);
    let registry = registry::spawn(config, settings.clone())?;
    if let Some(notes) = notes {
        logging::forward_notes(notes, registry.clone());
    }
    let machine = MachineSampler::spawn(registry.watch_data_dirs());
    let restarts = Arc::<AtomicU64>::default();
    // Zeal's P2P bytes from its start: made here, so turning crawling off and on keeps them.
    let counters = Arc::new(P2pCounters::default());
    let watch = settings.watch();
    let p2p = p2p::start(&paths, watch, &registry, counters.clone(), restarts.clone());
    let (geo, peers, (crawl, origins)) = p2p;
    let recorder = recorder::spawn(
        RecorderConfig::new(paths.clone()),
        (recorder_tx, recorder_rx),
        Sources::of(&registry, machine.clone(), peers.samples.clone(), counters),
    )
    .map_err(StartupError::Recorder)?;
    #[cfg(target_os = "linux")]
    if !follow.kinds.is_empty() {
        let (watch, latest) = (releases.watch(), recorder.latest());
        crate::follow::spawn(
            follow, &paths, &registry, &settings, watch, latest, forget_tx,
        );
    }
    let config = HerdConfig {
        restarts: restarts.clone(),
        ..HerdConfig::default()
    };
    let herd = crate::herd::spawn(&registry, config);
    let (health, notifier) = watch::channel(NotifierHealth::default());
    let sources = alerts::Sources {
        #[cfg(target_os = "linux")]
        releases: releases.watch(),
        notifier: notifier.clone(),
        settings: settings.watch(),
        crawl: crawl.clone(),
        ..alerts::Sources::of(&registry, &herd, &recorder, machine.clone(), &peers)
    };
    let mut config = AlertsConfig::new(paths.clone(), mode, restarts.clone());
    config.name = name.clone();
    let perf = Some((perf_ends, recorder.clone()));
    let (status, raised, pages) = alerts::spawn(config, sources, forget_rx, perf);
    if let Some(addr) = settings.current().status_addr
        && let Err(err) = http::spawn_status(addr, status.clone()).await
    {
        tracing::warn!(%addr, %err, "the status server could not listen; Zeal runs without it");
    }
    let sources = notifier::Sources {
        status: status.clone(),
        latest: recorder.latest(),
        settings: settings.watch(),
    };
    let config = NotifierConfig {
        urls,
        ..NotifierConfig::new(&paths, name, restarts.clone())
    };
    notifier::spawn(config, raised, sources, health);
    Ok(Zeal {
        registry,
        settings,
        machine,
        peers,
        geo,
        crawl,
        origins,
        recorder,
        herd,
        status,
        perf: pages,
        notifier,
        #[cfg(target_os = "linux")]
        releases,
    })
}

/// Applies `zeal-headless`'s config to `launcher.json` before the registry reads it, refusing a
/// bundled program, which only the desktop has. The ids of the nodes it dropped.
async fn reconcile(
    settings: &SettingsHandle,
    headless: &Headless,
) -> Result<Vec<NodeId>, StartupError> {
    let (mut current, mut nodes) = (settings.current(), settings.nodes());
    let mut dropped: Vec<NodeId> = nodes.iter().map(|node| node.id.clone()).collect();
    apply(headless, &mut current, &mut nodes)?;
    dropped.retain(|id| !nodes.iter().any(|node| node.id == *id));
    settings.save_nodes(nodes).await?;
    settings.update(move |settings| *settings = current).await?;
    Ok(dropped)
}

/// Whether a headless start takes `headless` (`zeal-headless check`): applies it to what
/// `launcher.json` holds ([`crate::settings::peek`]) as [`start`] does, checks its baseline,
/// and checks the node list and the settings as their save would, saving nothing. The settings
/// and the nodes the start would have.
pub fn check_headless(
    paths: &Paths,
    headless: &Headless,
) -> Result<(Settings, Vec<NodeSpec>), StartupError> {
    let (mut current, mut nodes) = crate::settings::peek(paths, Mode::Headless)?;
    apply(headless, &mut current, &mut nodes)?;
    let checked = crate::settings::check(&nodes, Mode::Headless);
    checked.map_err(crate::settings::SettingsError::from)?;
    crate::settings::validate(&current)?;
    Ok((current, nodes))
}

/// Applies `headless` to `settings` and `nodes`, refusing a bundled program and a `[perf]`
/// baseline that names no node ([`Headless::check_baseline`]).
fn apply(
    headless: &Headless,
    settings: &mut Settings,
    nodes: &mut Vec<NodeSpec>,
) -> Result<(), StartupError> {
    headless
        .reconcile(settings, nodes)
        .map_err(StartupError::Config)?;
    if let Some(node) = nodes.iter().find(|node| node.program.channel().is_some()) {
        let why = format!("{}: {BUNDLED_REFUSED}", node.id);
        return Err(StartupError::Config(why));
    }
    headless.check_baseline(nodes).map_err(StartupError::Config)
}

#[cfg(test)]
mod tests {
    use launcher_types::Network;

    use super::*;

    #[tokio::test]
    async fn headless_refuses_a_bundled_program() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let headless = Headless {
            name: "bench".into(),
            keep: 2,
            nodes: vec![NodeSpec::first(Network::Mainnet)],
            ..Headless::default()
        };
        let config = ZealConfig {
            paths: Paths::under(dir.path()),
            resolver: Arc::new(|_| Err(std::io::Error::other("no program in this test"))),
            customize: None,
            zebra_cache_dir: None,
            notes: None,
            headless: Some(headless),
        };
        let err = start(config).await.expect_err("a bundled program");
        let why = format!("zebrad-mainnet: {BUNDLED_REFUSED}");
        assert!(
            matches!(&err, StartupError::Config(said) if *said == why),
            "{err}"
        );
    }

    /// A `[perf]` baseline that names no node of its network, which `check` refuses, is
    /// refused by the start too, before anything starts: it went live silently, and the
    /// network's nodes were compared with their default baseline (review wave R53).
    #[tokio::test]
    async fn headless_start_refuses_a_baseline_that_names_no_node() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let baseline = launcher_types::Baselines {
            mainnet: Some(NodeId::new("zebrad-typo").expect("an id")),
            testnet: None,
        };
        let headless = Headless {
            name: "bench".into(),
            perf: Some(PerfSettings {
                enabled: true,
                baseline,
            }),
            ..Headless::default()
        };
        let config = ZealConfig {
            paths: Paths::under(dir.path()),
            resolver: Arc::new(|_| Err(std::io::Error::other("no program in this test"))),
            customize: None,
            zebra_cache_dir: None,
            notes: None,
            headless: Some(headless),
        };
        let Err(err) = start(config).await else {
            panic!("the start was not refused");
        };
        assert!(
            matches!(&err, StartupError::Config(said) if said.contains("names no node on mainnet")),
            "{err}"
        );
    }

    #[test]
    fn check_headless_reads_launcher_json_and_writes_nothing() {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        let paths = Paths::under(dir.path());
        let file = paths.settings_file();
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("it can be made");
        let nodes = [NodeSpec::first(Network::Mainnet)];
        let saved =
            serde_json::json!({ "schema_version": Settings::SCHEMA_VERSION, "nodes": nodes });
        let saved = serde_json::to_vec(&saved).expect("json");
        std::fs::write(&file, &saved).expect("launcher.json can be written");
        // The desktop's bundled node is refused, as a start refuses it.
        let err = check_headless(&paths, &Headless::default()).expect_err("a bundled program");
        assert!(matches!(&err, StartupError::Config(said) if said.contains(BUNDLED_REFUSED)));
        assert_eq!(std::fs::read(&file).expect("still there"), saved);
        // A corrupt file is what a start replaces, and is left where it is.
        std::fs::write(&file, b"{").expect("launcher.json can be written");
        check_headless(&paths, &Headless::default()).expect("a start begins afresh");
        assert_eq!(std::fs::read(&file).expect("not moved aside"), b"{");
    }
}
