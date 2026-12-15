//! The startup sequence without Tauri, from the settings to every actor Zeal runs for its
//! nodes: the app resolves its directories, opens its log and takes the instance lock first.

use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
};

use launcher_types::{
    MachineResources,
    peers::PEERS_EVERY,
    status::{Mode, StatusDoc},
};
use tokio::sync::{mpsc, watch};

#[cfg(target_os = "linux")]
use crate::releases::{ReleasesConfig, ReleasesHandle};
use crate::{
    alerts::{
        self, AlertsConfig, NotifierHealth,
        notifier::{self, NotifierConfig},
    },
    firstrun::SizeCache,
    herd::{HerdConfig, HerdHandle},
    http,
    logging::{self, RoutedNote},
    paths::Paths,
    peers::{self, PeerWatchHandle},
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
}

/// The handles of the actors [`start`] started, which the app's state holds.
#[derive(Clone, Debug)]
pub struct Zeal {
    pub registry: RegistryHandle,
    pub settings: SettingsHandle,
    pub machine: watch::Receiver<Option<MachineResources>>,
    pub peers: PeerWatchHandle,
    pub recorder: RecorderHandle,
    pub herd: HerdHandle,
    /// The status document, which the Alerts task builds every 10 s.
    pub status: watch::Receiver<Arc<StatusDoc>>,
    /// The restarts of Zeal's tasks after a panic (the herds', PeerWatch's, the Alerts task's
    /// and the Notifier's), which raise ZEAL ERROR.
    pub restarts: Arc<AtomicU64>,
    pub sizes: Arc<SizeCache>,
    #[cfg(target_os = "linux")]
    pub releases: ReleasesHandle,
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
    /// When a node that gave up is started again: `None` on the desktop, set in headless.
    pub revive: Option<RevivePolicy>,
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
        revive,
    } = config;
    // Before the settings are read: migrating a single-node launcher's
    // settings reads the P2P port from the first node's zebrad.toml. The
    // registry checks every node again.
    let recovered = runtime::recover_launcher_node(&paths);

    // A node saved before Zeal gave each node its own peer cache starts from
    // a copy of zebrad's shared one.
    let settings = SettingsStore::open_with(&paths, zebra_cache_dir.as_deref());
    // Logged about the node in those files, which the list names, so the
    // line reaches that node's log; logged even when the list is unreadable.
    let nodes = settings.as_ref().map(SettingsHandle::nodes);
    recovered.log(nodes.as_deref().unwrap_or_default());
    let settings = settings?;

    let sizes = Arc::new(SizeCache::default());
    let mut config = RegistryConfig::with_resolver(paths.clone(), move |spec| resolver(spec));
    config.customize = customize;
    config.revive = revive;
    config.sizes = sizes.clone();
    // Zebra's and Zakura's releases, which nodes run once downloaded and verified.
    #[cfg(target_os = "linux")]
    let releases = {
        let releases = crate::releases::spawn(ReleasesConfig::new(&paths));
        config.releases = Some(releases.clone());
        releases
    };
    // Made first, so the registry's hub can tell the recorder of each run's end.
    let (recorder_tx, recorder_rx) = recorder::channel();
    config.recorder = Some(recorder_tx.clone());
    // Made first too: the registry tells the Alerts task of each node it forgets.
    let (forget_tx, forget_rx) = alerts::channel();
    config.alerts = Some(forget_tx);
    let registry = registry::spawn(config, settings.clone())?;
    // From here on the launcher's own events show in the Logs tab too.
    if let Some(notes) = notes {
        logging::forward_notes(notes, registry.clone());
    }
    // The registry's ResourceHub samples every node's process tree and Zeal's
    // own in one pass; the MachineSampler samples the computer and the volumes
    // of the nodes' data folders.
    let machine = MachineSampler::spawn(registry.watch_data_dirs());
    // PeerWatch, the herds, the Alerts task and the Notifier count their restarts after a panic
    // here.
    let restarts = Arc::<AtomicU64>::default();
    // Each Running node's peers, asked once a minute through its own RPC.
    let peers = peers::spawn(&registry, PEERS_EVERY, restarts.clone());
    // A row of every node, of Zeal and of the computer every 10 s, on disk, with each node's
    // peer counts from PeerWatch.
    let recorder = recorder::spawn(
        RecorderConfig::new(paths.clone()),
        (recorder_tx, recorder_rx),
        Sources::of(&registry, machine.clone(), peers.samples.clone()),
    )
    .map_err(StartupError::Recorder)?;
    // Each network's herd compares its nodes' chains through their own RPC.
    let config = HerdConfig {
        restarts: restarts.clone(),
        ..HerdConfig::default()
    };
    let herd = crate::herd::spawn(&registry, config);
    // The alerts and the status document, from what the others publish, with no node request.
    let (health, notifier) = watch::channel(NotifierHealth::default());
    let sources = alerts::Sources {
        #[cfg(target_os = "linux")]
        releases: releases.watch(),
        notifier,
        ..alerts::Sources::of(&registry, &herd, &recorder, machine.clone(), &peers)
    };
    let config = AlertsConfig::new(paths.clone(), Mode::Desktop, restarts.clone());
    let name = config.name.clone();
    let (status, raised) = alerts::spawn(config, sources, forget_rx);
    // The status server, on the desktop only when the settings give it an address.
    if let Some(addr) = settings.current().status_addr
        && let Err(err) = http::spawn_status(addr, status.clone()).await
    {
        tracing::warn!(%addr, %err, "the status server could not listen; Zeal runs without it");
    }
    // The webhook, its heartbeat and the daily digest, as the settings ask.
    let sources = notifier::Sources {
        status: status.clone(),
        latest: recorder.latest(),
        settings: settings.watch(),
    };
    let config = NotifierConfig::new(&paths, name, restarts.clone());
    notifier::spawn(config, raised, sources, health);
    Ok(Zeal {
        registry,
        settings,
        machine,
        peers,
        recorder,
        herd,
        status,
        restarts,
        sizes,
        #[cfg(target_os = "linux")]
        releases,
    })
}
