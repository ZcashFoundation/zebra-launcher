//! The state shared by commands, bridges and the exit flow.
//!
//! Everything here is a cheap, cloneable handle: the actors own the mutable
//! state, so there are no locks. Each node's own handles (supervisor,
//! monitors, gates) are in the registry, found by id.

use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

#[cfg(target_os = "linux")]
use launcher_core::releases::ReleasesHandle;
use launcher_core::{
    exit::ExitGuard,
    firstrun::{LegacyLocations, SizeCache},
    geo::GeoHandle,
    herd::HerdHandle,
    instance::InstanceLock,
    origins::OriginsHandle,
    p2p::CrawlView,
    paths::Paths,
    peers::PeerWatchHandle,
    recorder::RecorderHandle,
    registry::{NodeHandle, RegistryHandle},
    settings::SettingsHandle,
};
use launcher_types::{MachineResources, NodeId, NodeResources};
use tokio::sync::watch;

/// Managed with `app.manage` once startup succeeds.
#[derive(Clone, Debug)]
pub struct AppState {
    /// The launcher's file layout.
    pub paths: Paths,
    /// The nodes and their runtimes.
    pub registry: RegistryHandle,
    /// The launcher settings actor.
    pub settings: SettingsHandle,
    /// The newest sample of the computer's CPU and memory, `None` until the
    /// first reading and on a platform that is not measured yet. Each node's
    /// process tree is in the registry, with its other handles.
    pub machine: watch::Receiver<Option<MachineResources>>,
    /// Zeal's own row from the ResourceHub
    /// ([`HubHandle::zeal`](launcher_core::resources::HubHandle::zeal)), for
    /// the bridge's ticks.
    pub zeal: watch::Receiver<Option<NodeResources>>,
    /// Each network's herd: whether the nodes agree on one chain.
    pub herd: HerdHandle,
    /// Each Running node's peers, polled once a minute: `get_node_peers` answers from it.
    pub peers: PeerWatchHandle,
    /// GeoIP: the table PeerWatch places peers with, and its download, which runs only when asked.
    pub geo: GeoHandle,
    /// The crawl's cells and counts, `None` while Network crawling is off: `get_peers` puts it
    /// on Mainnet's map.
    pub crawl: watch::Receiver<Arc<CrawlView>>,
    /// The blocks first heard while Network crawling is on: `get_origins` reads its view.
    pub origins: OriginsHandle,
    /// The history recorder: a row of every node, of Zeal and of the computer every 10 s.
    /// The exit flow flushes it once the nodes stopped.
    pub recorder: RecorderHandle,
    /// Makes the exit flow run once.
    pub exit: Arc<ExitGuard>,
    /// Set once the tray icon exists and a second launch can reach this Zeal
    /// (on Linux, over the session D-Bus), so closing the window may hide it
    /// instead of quitting: the window can come back even where the desktop
    /// draws no icon.
    pub tray_ready: Arc<AtomicBool>,
    /// The alpha.4 state size, measured once per launcher session by
    /// `get_first_run_info` and reused by `delete_legacy_state`; the registry
    /// shares it for removals and `delete_node_data`.
    pub sizes: Arc<SizeCache>,
    /// Held for as long as Zeal runs, so a second Zeal refuses to start;
    /// `None` when the lock file could not be used.
    pub instance: Option<InstanceLock>,
    /// Zebra's and Zakura's releases, which nodes run once downloaded and verified.
    #[cfg(target_os = "linux")]
    pub releases: ReleasesHandle,
}

impl AppState {
    /// Bundles the handles. Zeal's row comes from the registry's hub.
    // One argument per handle `start` makes, in the order it makes them.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        paths: Paths,
        registry: RegistryHandle,
        settings: SettingsHandle,
        sizes: Arc<SizeCache>,
        machine: watch::Receiver<Option<MachineResources>>,
        herd: HerdHandle,
        peers: PeerWatchHandle,
        geo: GeoHandle,
        (crawl, origins): (watch::Receiver<Arc<CrawlView>>, OriginsHandle),
        recorder: RecorderHandle,
        instance: Option<InstanceLock>,
        #[cfg(target_os = "linux")] releases: ReleasesHandle,
    ) -> Self {
        let zeal = registry.hub().zeal();
        Self {
            paths,
            registry,
            settings,
            machine,
            zeal,
            herd,
            peers,
            geo,
            crawl,
            origins,
            recorder,
            exit: Arc::new(ExitGuard::default()),
            tray_ready: Arc::new(AtomicBool::new(false)),
            sizes,
            instance,
            #[cfg(target_os = "linux")]
            releases,
        }
    }

    /// The node with `id`, or the message for the UI.
    pub fn node(&self, id: &NodeId) -> Result<NodeHandle, String> {
        self.registry.node(id).map_err(|err| err.to_string())
    }

    /// The first node: the one the first run sets up.
    pub fn first_node(&self) -> Result<NodeHandle, String> {
        self.registry
            .first()
            .ok_or_else(|| "Zeal has no node".to_string())
    }
}

/// zebrad's default cache directory, where an alpha.4 launcher (or a zebrad
/// run by hand) kept its chain state.
pub fn legacy_cache_dir() -> Result<PathBuf, String> {
    LegacyLocations::current()
        .zebra_cache_dir
        .ok_or_else(|| "this system has no default cache directory".to_string())
}
