//! The node registry: one actor owns the node list and a runtime per node.
//!
//! ```text
//!   RegistryHandle ──Cmd──▶ registry actor ──▶ watch<Arc<Vec<NodeHandle>>>  (lookups by id)
//!        │                    │   ▲        ──▶ watch<Vec<NodeSummary>>      (the list, phases)
//!        │                    │   └── phase changes, finished removals
//!        │                    ▼
//!        │          SettingsHandle::save_nodes (launcher.json)
//!        ▼
//!   NodeHandle ──▶ the node's supervisor, RPC monitor (and its client of
//!                  the run), metrics poller, request counter, gates, and its
//!                  samples from the ResourceHub
//! ```
//!
//! Each node runs on its own actors, as the single node did: its supervisor
//! (with its log ring, log file, pid file and restart policy), its RPC
//! monitor and its metrics poller, created from the node's spec. One
//! ResourceHub, shared by every node, reads the process trees of the
//! supervisors' runs, and one spawner thread spawns every node's zebrad, so
//! each node's parent-death signal follows that thread, which lives as long as
//! the registry (another starts while a spawn hangs: [`Spawner`]). The
//! registry actor only changes the list and saves it; starting, stopping and
//! the node's files go straight to the node's actors through its
//! [`NodeHandle`], which callers look up by id in the published list without
//! a round trip. Long work (a removal that stops the node and deletes its
//! chain state, the check of a data folder the user chose for a new node,
//! the shutdown at quit) runs in a task that reports back, so one of them
//! never holds up the others. No locks.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use launcher_types::{
    ConfigDocument, LogCounts, MAX_NODES, MetricsSnapshot, NodeDetails, NodeDraft, NodeId,
    NodeInfo, NodeKind, NodePort, NodeProgram, NodeResources, NodeStats, NodeUpdate, Phase,
    PortRole, RpcProblem, Settings, ZebradChannel,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::JoinSet,
};
use tracing::Instrument;

use crate::{
    alerts::Forget,
    config,
    firstrun::{self, SizeCache},
    gates::NodeGates,
    impls,
    monitor::Cadence,
    nodes::{self, NodeError, NodeLayout, NodeSpec, PeerCache},
    paths::{NodePaths, Paths},
    perf::PerfLink,
    pidfile,
    policy::RevivePolicy,
    process::Spawner,
    recorder::{self, RecorderSender, store::SeriesFiles},
    resources::{self, HubHandle, Reader},
    rpc::RpcClient,
    runtime::{self, NodeActors},
    settings::SettingsHandle,
    supervisor::{self, Listener, Note, Refusal, StartOptions, SupervisorConfig, SupervisorError},
    updates::EosStats,
};
#[cfg(target_os = "linux")]
use {
    crate::releases::{InUse, ReleaseError, ReleasesHandle},
    launcher_types::ExitClass::EosHalt,
};

/// Why a node cannot have a port, `(role, port)`, if it cannot: another program holds it, or the
/// system refuses it.
pub type PortProbe = Arc<dyn Fn(PortRole, u16) -> Option<Refusal> + Send + Sync>;

/// The binary a node's program runs, resolved at every start ([`NodeHandle::start`]), or why
/// there is none.
pub type ProgramResolver = Arc<dyn Fn(&NodeSpec) -> io::Result<PathBuf> + Send + Sync>;

/// A last word on each node's supervisor configuration before it starts: the
/// app sets the stdin-close mode, tests a fake zebrad's mode and fast timings.
pub type Customize = Arc<dyn Fn(&NodeSpec, &mut SupervisorConfig) + Send + Sync>;

/// A path with its links resolved, for the data folder checks
/// ([`firstrun::resolve`]).
pub type LinkResolver = Arc<dyn Fn(&Path) -> PathBuf + Send + Sync>;

/// How long a check of a data folder the user chose waits for the folders it
/// compares, read with links resolved, before it refuses the folder. Another
/// node's folder on a network mount that dropped can block every read of it.
pub const FOLDER_READ_LIMIT: Duration = Duration::from_secs(10);

/// How the registry runs its nodes.
#[derive(Clone)]
pub struct RegistryConfig {
    /// The launcher's directories.
    pub paths: Paths,
    /// The binary each node runs, resolved at every start.
    resolver: ProgramResolver,
    /// Applied to every node's supervisor configuration.
    pub customize: Option<Customize>,
    /// When a node that gave up is started again ([`SupervisorConfig::revive`]): headless only.
    pub revive: Option<RevivePolicy>,
    /// The last node cannot be removed: true but in headless, whose list may be empty.
    pub keep_one: bool,
    /// How often each node's RPC monitor polls each of its tiers.
    pub monitor_cadence: Cadence,
    /// How often each node's metrics page is read.
    pub metrics_interval: Duration,
    /// How often the hub [`spawn`] starts reads the nodes' process trees.
    pub resource_interval: Duration,
    /// What the hub [`spawn`] starts reads the trees with: this platform's reader
    /// ([`resources::platform_reader`]), or a test's.
    pub reader: Arc<dyn Reader>,
    /// The history Recorder's sender ([`crate::recorder::channel`]), which the hub [`spawn`] starts
    /// tells of each node's closed runs and of the memory it reads. `None` records nothing.
    pub recorder: Option<RecorderSender>,
    /// The Alerts task's sender ([`crate::alerts::channel`]), told of each node removed, whose
    /// data is deleted or whose network changes, so its next start is a first start for the
    /// alerts.
    pub alerts: Option<mpsc::Sender<Forget>>,
    /// The perf plans and Alerts' queue of sightings, for each node's monitor
    /// ([`crate::perf`]); `None` probes no node.
    pub perf: Option<PerfLink>,
    /// Whether another program holds a port, or the system refuses it, for the ports a node is
    /// given or changed to.
    pub port_in_use: PortProbe,
    /// The sizes measured this session, so a deleted state reports what it held.
    pub sizes: Arc<SizeCache>,
    /// Resolves the links in a folder for the data folder checks.
    pub resolve_links: LinkResolver,
    /// How long the data folder checks wait for the folders they resolve.
    pub folder_read_limit: Duration,
    /// Downloads and verifies the releases the nodes run; with none, a release does not start
    /// (tests). Linux only.
    #[cfg(target_os = "linux")]
    pub releases: Option<ReleasesHandle>,
}

impl RegistryConfig {
    /// Every node runs `zebrad`, whatever its program, with zebrad's polling
    /// intervals, a hub of its own that reads this platform's trees every
    /// [`resources::INTERVAL`], a port counts as in use when binding it fails
    /// ([`port_refusal`]), and folders are resolved with [`firstrun::resolve`]
    /// within [`FOLDER_READ_LIMIT`]. [`Self::with_resolver`] resolves each
    /// node's program.
    pub fn new(paths: Paths, zebrad: impl Into<PathBuf>) -> Self {
        let zebrad = zebrad.into();
        Self::with_resolver(paths, move |_| Ok(zebrad.clone()))
    }

    /// The defaults of [`Self::new`], with each node's binary resolved from
    /// its spec by `resolver` at every start ([`resolve_program`] for the
    /// app's rules).
    pub fn with_resolver(
        paths: Paths,
        resolver: impl Fn(&NodeSpec) -> io::Result<PathBuf> + Send + Sync + 'static,
    ) -> Self {
        Self {
            paths,
            resolver: Arc::new(resolver),
            customize: None,
            revive: None,
            keep_one: true,
            monitor_cadence: Cadence::default(),
            metrics_interval: launcher_types::metrics::METRICS_INTERVAL,
            resource_interval: resources::INTERVAL,
            reader: resources::platform_reader(),
            recorder: None,
            alerts: None,
            perf: None,
            port_in_use: Arc::new(port_refusal),
            sizes: Arc::new(SizeCache::default()),
            resolve_links: Arc::new(firstrun::resolve),
            folder_read_limit: FOLDER_READ_LIMIT,
            #[cfg(target_os = "linux")]
            releases: None,
        }
    }
}

/// The binary `spec`'s program runs: the bundled zebrad of its channel, which
/// `bundled` finds, or a picked file as it is. A release comes from
/// [`RegistryConfig::releases`] (Linux only), so here it fails the start with the reason.
pub fn resolve_program(
    spec: &NodeSpec,
    bundled: impl Fn(ZebradChannel) -> PathBuf,
) -> io::Result<PathBuf> {
    match (&spec.program, spec.program.channel()) {
        (_, Some(channel)) => Ok(bundled(channel)),
        (NodeProgram::File { path }, None) => Ok(PathBuf::from(path)),
        (_, None) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("release not downloaded: {}", NodeError::ProgramNotOffered),
        )),
    }
}

/// Refuses a picked file that [`impls::check_program`] does not accept for a node of `kind`,
/// with its sentence. It runs before the add or update reaches the registry actor, which goes
/// on meanwhile.
async fn check_picked(kind: NodeKind, program: &NodeProgram) -> Result<(), NodeError> {
    let NodeProgram::File { path } = program else {
        return Ok(());
    };
    impls::check_program(kind, PathBuf::from(path), impls::VERSION_LIMIT)
        .await
        .map(drop)
        .map_err(NodeError::ProgramRefused)
}

/// Where zebrad listens on `port` for `role`, for a check that binds it:
/// every address for P2P and QUIC, loopback for the rest.
pub fn listen_addr(role: PortRole, port: u16) -> SocketAddr {
    let ip = match role {
        PortRole::P2p | PortRole::Quic => Ipv4Addr::UNSPECIFIED,
        _ => Ipv4Addr::LOCALHOST,
    };
    SocketAddr::from((ip, port))
}

/// Whether another program holds `port`, or the system keeps it from the
/// node: binding [`listen_addr`] fails as the node's own would
/// ([`supervisor::refusal`], which never listens and probes P2P on `[::]` too).
pub fn port_refusal(role: PortRole, port: u16) -> Option<Refusal> {
    let addr = listen_addr(role, port);
    supervisor::refusal(&Listener { role, addr })
}

/// The addresses zebrad listens on with `spec`'s ports: those a spawn checks and its run
/// records ([`runtime`]).
pub(crate) fn listeners(spec: &NodeSpec) -> Vec<Listener> {
    spec.ports
        .iter()
        .map(|port| Listener {
            role: port.role,
            addr: listen_addr(port.role, port.port),
        })
        .collect()
}

/// A node and what it is doing: the tray's and the UI's list.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeSummary {
    pub info: NodeInfo,
    pub phase: Phase,
    /// A start downloads the node's release first ([`launcher_types::Status::downloading`]).
    pub downloading: bool,
    /// A zebrad from an earlier launcher run still holds the node, so its starts are refused
    /// until that zebrad exits ([`launcher_types::Status::stale`]).
    pub stale: bool,
}

/// The phases of the nodes that run a bundled zebrad as one, for the updater,
/// which replaces that zebrad: `Failed { EosHalt }` when a node halted at its
/// end of support, else `Running` while any node runs or will without the user
/// ([`Phase::is_active`]), else `Stopped`.
pub fn herd_phase<'a>(phases: impl IntoIterator<Item = &'a Phase>) -> Phase {
    let mut active = false;
    for phase in phases {
        if matches!(
            phase,
            Phase::Failed {
                class: launcher_types::ExitClass::EosHalt
            }
        ) {
            return phase.clone();
        }
        active |= phase.is_active();
    }
    if active {
        Phase::Running
    } else {
        Phase::Stopped
    }
}

/// What [`RegistryHandle::eos_stats`] publishes for the statistics of the
/// Mainnet zebrad nodes, `sources`: none means no node is on Mainnet.
fn eos_of(sources: &[watch::Receiver<Option<NodeStats>>]) -> EosStats {
    if sources.is_empty() {
        EosStats::NoMainnetNode
    } else {
        EosStats::Mainnet(earliest_eos(sources).map(Box::new))
    }
}

/// Of the nodes' statistics, those whose end of support comes first, else
/// the first a node reports, for [`RegistryHandle::eos_stats`]. A node whose
/// monitor ended reports none.
fn earliest_eos(sources: &[watch::Receiver<Option<NodeStats>>]) -> Option<NodeStats> {
    sources
        .iter()
        .filter(|source| source.has_changed().is_ok())
        .filter_map(|source| source.borrow().clone())
        .min_by_key(|stats| {
            // `None` sorts first: put a node without an end of support last.
            stats
                .eos
                .as_ref()
                .map_or((1, None), |eos| (0, Some(eos.estimated_time)))
        })
}

/// One node's runtime: cheap to clone, every part a handle to the node's own
/// actors or a channel.
#[derive(Clone, Debug)]
pub struct NodeHandle {
    /// The node's id when this handle was published. A node's id changes only
    /// while the first run is not done (its network then gives it its id),
    /// and then the registry publishes a new handle.
    pub id: NodeId,
    /// A number no other handle of this registry has had, so a node removed
    /// and added again under the same id is told apart.
    pub serial: u64,
    spec: watch::Receiver<NodeSpec>,
    launcher: Paths,
    /// The node's files.
    pub paths: NodePaths,
    /// The node's zebrad supervisor.
    pub supervisor: supervisor::SupervisorHandle,
    /// The latest RPC poll, `None` while the node is not running.
    pub stats: watch::Receiver<Option<NodeStats>>,
    /// The details behind [`NodeHandle::stats`], from the same polls.
    pub details: watch::Receiver<Option<NodeDetails>>,
    /// Zeal's RPC calls to the node are failing: set by the first failure,
    /// before the first statistics too, and cleared by the next answer of the
    /// tip. `None` while they succeed or the node is not running.
    pub rpc_error: watch::Receiver<Option<RpcProblem>>,
    /// The RPC client the monitor made for the node's current run, `None`
    /// while it is not running. Its clones share its cookie, its connections
    /// and [`NodeHandle::requests`].
    pub rpc: watch::Receiver<Option<RpcClient>>,
    /// What the node's probers saw ([`crate::perf::ProbeTip`]).
    pub probe: watch::Receiver<crate::perf::ProbeTip>,
    /// Every request Zeal sent to the node, over RPC and to its metrics page,
    /// since the node's runtime started: kept across its runs.
    pub requests: Arc<AtomicU64>,
    /// The latest read of the node's metrics page.
    pub metrics: watch::Receiver<Option<MetricsSnapshot>>,
    /// The newest sample of the node's process tree, `None` while it has no
    /// run or on a platform without a resource reader.
    pub resources: watch::Receiver<Option<NodeResources>>,
    /// The last sample of the node's newest run whose sample was withdrawn:
    /// on Linux its final reading, which `resources` turns into `None`
    /// milliseconds later (`ended`, [`resources::HubHandle::track`]).
    pub ended: watch::Receiver<Option<NodeResources>>,
    /// How many WARN, ERROR and stderr lines the node's current run logged, and WARN and ERROR
    /// lines all its runs logged, from its supervisor
    /// ([`supervisor::SupervisorHandle::watch_log_counts`]).
    pub log_counts: watch::Receiver<LogCounts>,
    /// Keeps the node's starts, data changes and config writes apart.
    pub gates: NodeGates,
    /// Resolves the node's program at every start.
    resolver: Resolver,
    /// [`RegistryConfig::releases`].
    #[cfg(target_os = "linux")]
    releases: Option<ReleasesHandle>,
}

/// [`RegistryConfig`]'s program resolver, as a node's handle keeps it.
#[derive(Clone)]
struct Resolver(ProgramResolver);

impl std::fmt::Debug for Resolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Resolver")
    }
}

/// Why a node did not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// The first run is not done, or the node's data is being changed.
    #[error("{0}")]
    Refused(String),
    /// The supervisor could not start zebrad; a stale zebrad from an earlier
    /// launcher run is [`SupervisorError::StaleProcess`].
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
    /// A restart's or a config apply's program does not resolve (a release that does not
    /// download or verify), so it ended before it stopped anything: the node runs on, if it
    /// ran, with the program it has (`NodeHandle::set_program`'s `keep`). It holds the reason.
    #[error("the node's program is not ready, so nothing was stopped: {0}")]
    ProgramNotReady(String),
}

impl NodeHandle {
    /// The node's spec as it is now.
    pub fn spec(&self) -> NodeSpec {
        self.spec.borrow().clone()
    }

    /// The node's spec, following its changes (a rename, or a first run that moves the
    /// network).
    pub fn watch_spec(&self) -> watch::Receiver<NodeSpec> {
        self.spec.clone()
    }

    /// The node as the UI sees it.
    pub fn info(&self) -> NodeInfo {
        self.spec.borrow().info(&self.launcher)
    }

    /// The node's data folder.
    pub fn data_dir(&self) -> PathBuf {
        self.spec.borrow().data_dir(&self.launcher)
    }

    /// The node's chain state folder.
    pub fn state_dir(&self) -> PathBuf {
        self.spec.borrow().state_dir(&self.launcher)
    }

    /// The `zebrad.toml` keys the launcher manages for the node now.
    pub fn managed_keys(&self) -> config::ManagedKeys {
        self.spec.borrow().managed_keys(&self.launcher)
    }

    /// The folders a deletion of the node's state may happen in: only this
    /// node's own folder (`NodePaths::data_dir`) and its chosen data folder,
    /// never another node's folder.
    pub fn data_roots(&self) -> Vec<PathBuf> {
        let own = self.paths.data_dir().to_path_buf();
        let active = self.data_dir();
        if active == own {
            vec![own]
        } else {
            vec![own, active]
        }
    }

    /// Directories inside `data_roots` that belong to other nodes, verified releases, or Zeal's
    /// own state when this node uses `NodeLayout::Launcher`.
    pub(crate) fn forbidden_data_roots(&self) -> Vec<PathBuf> {
        if self.paths.data_dir() == self.launcher.data_dir() {
            vec![
                self.launcher.nodes_dir(),
                self.launcher.programs_dir(),
                self.launcher.data_dir().join("zeal"),
            ]
        } else {
            Vec::new()
        }
    }

    /// Starts the node the way every start does: not before the first run is
    /// done ([`firstrun::start_allowed`]) and not while its data is being
    /// changed, holding a start permit until zebrad's RPC answered, or at most
    /// [`supervisor::START_REPLY_WAIT`], after [`Self::prepare`]. A stop sent meanwhile ends
    /// the start, which then returns `Ok` ([`unless_cancelled`]), also while its release is
    /// still downloading: the permit goes with it.
    pub async fn start(
        &self,
        settings: &Settings,
        options: StartOptions,
    ) -> Result<(), StartError> {
        firstrun::start_allowed(settings).map_err(StartError::Refused)?;
        let _permit = self.gates.start_permit().map_err(StartError::Refused)?;
        let seen = *self.supervisor.stops().borrow();
        if !self.prepare(seen, false).await? {
            return Ok(());
        }
        let options = StartOptions {
            stops_seen: Some(seen),
            ..options
        };
        unless_cancelled(self.supervisor.start_with(options).await)
    }

    /// What every start does first, refused while a config apply holds the node's config
    /// permit: it resolves the node's program, which its supervisor runs from its next spawn
    /// on, crash restarts included ([`Self::set_program`], `keep` as there). False when a stop
    /// was sent first, after the `seen` ones ([`supervisor::SupervisorHandle::stops`]): the
    /// start ends, and a download goes on without it. The managed keys of `zebrad.toml` are
    /// written again right before each spawn ([`runtime::spawn`]), which skips them while the
    /// permit is held, so it is not held here.
    /// The status names a release it downloads first ([`Status::downloading`]).
    async fn prepare(&self, seen: u64, keep: bool) -> Result<bool, StartError> {
        drop(
            self.gates
                .try_config_permit()
                .map_err(StartError::Refused)?,
        );
        let downloading = self.downloading();
        if downloading.is_some() {
            self.supervisor.set_downloading(downloading.clone()).await?;
        }
        let mut stops = self.supervisor.stops();
        let prepared = tokio::select! {
            set = self.set_program(keep) => set.map(|()| true),
            Ok(_) = stops.wait_for(|stops| *stops != seen) => Ok(false),
        };
        if downloading.is_some() {
            self.supervisor.set_downloading(None).await?;
        }
        if let Ok(true) = prepared {
            // Re-check that no `apply_config` took `config_writer` while a release downloaded.
            drop(
                self.gates
                    .try_config_permit()
                    .map_err(StartError::Refused)?,
            );
        }
        prepared
    }

    /// The node's release, when it is not kept yet: a start downloads it first.
    #[cfg(target_os = "linux")]
    fn downloading(&self) -> Option<String> {
        let spec = self.spec.borrow();
        let (NodeProgram::Release { tag }, Some(releases)) = (&spec.program, &self.releases) else {
            return None;
        };
        releases
            .cached(spec.kind, tag)
            .is_none()
            .then(|| tag.clone())
    }

    /// Off Linux no release is downloaded.
    #[cfg(not(target_os = "linux"))]
    fn downloading(&self) -> Option<String> {
        None
    }

    /// Resolves the node's program and gives it to its supervisor, which runs it from its next
    /// spawn on, crash restarts included: a release is downloaded first unless it is kept
    /// ([`Self::release`]). A program that does not resolve is given as its reason, which fails
    /// the next spawn as `SpawnFailed`, unless `keep`: then the supervisor keeps the program it
    /// has and the reason is the error ([`StartError::ProgramNotReady`]), so a restart or an
    /// update does not cost a running node its program. A start's call and an update's may run
    /// at once, so one that resolved an older spec can send after the other: it then resolves
    /// and sends again, until the spec it sent for is still the node's.
    async fn set_program(&self, keep: bool) -> Result<(), StartError> {
        loop {
            let spec = self.spec();
            let (binary, lease) = match self.release(&spec).await {
                Some(Ok((binary, lease))) => (Ok(binary), Some(lease)),
                Some(Err(why)) => (Err(why), None),
                None => {
                    let resolver = self.resolver.0.clone();
                    let resolved = spec.clone();
                    let resolved =
                        blocking(move || Ok(resolver(&resolved).map_err(|err| err.to_string())))
                            .await
                            .map_err(SupervisorError::Spawn)?;
                    (resolved, None)
                }
            };
            let unresolved = match binary.map(|binary| (binary, spec.program.clone())) {
                Err(why) if keep => Some(why),
                program => {
                    self.supervisor.set_command_leased(program, lease).await?;
                    None
                }
            };
            if *self.spec.borrow() == spec {
                return match unresolved {
                    None => Ok(()),
                    Some(why) => Err(StartError::ProgramNotReady(why)),
                };
            }
        }
    }

    /// The program of `spec`'s release, downloaded and verified first unless it is kept, or why
    /// it does not run: "release failed verification: <why>" for one rejected, "release not
    /// downloaded: <why>" for the rest. The supervisor checks it against its `verified.json`
    /// before each spawn. `None` for another program, or without [`RegistryConfig::releases`]:
    /// the resolver's.
    #[cfg(target_os = "linux")]
    async fn release(
        &self,
        spec: &NodeSpec,
    ) -> Option<Result<(PathBuf, Arc<dyn std::any::Any + Send + Sync>), String>> {
        let (NodeProgram::Release { tag }, Some(releases)) = (&spec.program, &self.releases) else {
            return None;
        };
        let fetched = releases.fetch_leased(spec.kind, tag).await;
        Some(
            fetched
                .map(|(path, lease)| {
                    let lease: Arc<dyn std::any::Any + Send + Sync> = Arc::new(lease);
                    (path, lease)
                })
                .map_err(|err| match err {
                    ReleaseError::Rejected(why) => format!("release failed verification: {why}"),
                    err => format!("release not downloaded: {err}"),
                }),
        )
    }

    /// Off Linux no release runs: [`resolve_program`] says why.
    #[cfg(not(target_os = "linux"))]
    async fn release(
        &self,
        _: &NodeSpec,
    ) -> Option<Result<(PathBuf, Arc<dyn std::any::Any + Send + Sync>), String>> {
        None
    }

    /// Before a config apply restarts the node, which goes through its supervisor and not
    /// [`Self::start`]: while it runs, gives the supervisor the node's program, so the restart
    /// runs the one saved since it started, a release downloaded first. One that cannot be had
    /// is the error ([`StartError::ProgramNotReady`]), and the supervisor keeps the program it
    /// runs. The caller holds the node's start permit. The status names a release it downloads,
    /// as a start's ([`Self::prepare`]), until the node leaves its active phase: a stop, an exit
    /// of its own or a failure then ends the wait with `Ok`, as the apply restarts no such node,
    /// and the download goes on without it.
    pub async fn program_for_restart(&self) -> Result<(), StartError> {
        if !self.supervisor.status().phase.is_active() {
            return Ok(());
        }
        let downloading = self.downloading();
        if downloading.is_some() {
            self.supervisor.set_downloading(downloading.clone()).await?;
        }
        let set = tokio::select! {
            set = self.set_program(true) => set,
            Ok(_) = self.supervisor.wait_until(|status| !status.phase.is_active()) => Ok(()),
        };
        if downloading.is_some() {
            self.supervisor.set_downloading(None).await?;
        }
        set
    }

    /// Starts the revive its supervisor announced ([`supervisor::SupervisorHandle::revives_due`])
    /// as [`Self::start`] does a start: holding a start permit until zebrad's RPC answered, after
    /// [`Self::prepare`], which resolves the program again (a release downloaded first), so a
    /// program that did not resolve at the give-up may now. One that cannot be prepared leaves
    /// the node failed until the next revive; a stop sent meanwhile ends it.
    async fn revive(&self) {
        let seen = *self.supervisor.stops().borrow();
        let prepared = async {
            let permit = self.gates.start_permit().map_err(StartError::Refused)?;
            Ok::<_, StartError>(self.prepare(seen, false).await?.then_some(permit))
        };
        let options = StartOptions {
            stops_seen: Some(seen),
            ..StartOptions::default()
        };
        // The supervisor notes in the node's log how the revive went.
        let _ = match prepared.await {
            Ok(None) => return,
            Ok(Some(_permit)) => self.supervisor.revive(Ok(options)).await,
            Err(err) => self.supervisor.revive(Err(err.to_string())).await,
        };
    }

    /// zebrad runs or will without the user: its phase is active or a revive is scheduled
    /// ([`launcher_types::Status::will_run`]), or it is stopping on the way to a start, which
    /// holds a start permit ([`NodeGates::start_in_flight`]): a restart, a
    /// config apply, or a start sent while it stops. A node the user stops
    /// is left stopped.
    pub fn will_run(&self) -> bool {
        self.supervisor.status().will_run() || self.gates.start_in_flight()
    }

    /// Stops the node, then starts it again, under the same rules as
    /// [`NodeHandle::start`]: a stop sent meanwhile, also while the restart stops the node,
    /// ends it there.
    pub async fn restart(&self, settings: &Settings) -> Result<(), StartError> {
        firstrun::start_allowed(settings).map_err(StartError::Refused)?;
        let _permit = self.gates.start_permit().map_err(StartError::Refused)?;
        // A program that does not resolve fails the restart before it stops the node.
        let seen = *self.supervisor.stops().borrow();
        if !self.prepare(seen, true).await? {
            return Ok(());
        }
        let options = StartOptions {
            stops_seen: Some(seen),
            ..StartOptions::default()
        };
        unless_cancelled(self.supervisor.restart_with(options).await)
    }

    /// Starts the node, or restarts it, in a task, logging a failure: a start waits for the
    /// node's RPC.
    pub fn start_detached(self, settings: Settings, restart: bool) {
        tokio::spawn(async move {
            let started = match restart {
                true => self.restart(&settings).await,
                false => self.start(&settings, StartOptions::default()).await,
            };
            if let Err(err) = started {
                let what = if restart { "restart" } else { "start" };
                tracing::warn!(node = %self.id, %err, "the node did not {what}");
            }
        });
    }
}

/// A start that a later stop cancelled ([`SupervisorError::Cancelled`]) did not fail: the stop
/// is the last command, and the status shows it.
fn unless_cancelled(started: Result<(), SupervisorError>) -> Result<(), StartError> {
    match started {
        Err(SupervisorError::Cancelled) => Ok(()),
        started => Ok(started?),
    }
}

type Reply<T> = oneshot::Sender<Result<T, NodeError>>;

enum Cmd {
    Add {
        draft: NodeDraft,
        reply: Reply<NodeInfo>,
    },
    AddSpec {
        spec: NodeSpec,
        reply: Reply<NodeInfo>,
    },
    Update {
        id: NodeId,
        update: NodeUpdate,
        checked_for: Option<NodeKind>,
        reply: Reply<NodeInfo>,
    },
    SetDataDir {
        id: NodeId,
        dir: Option<String>,
        reply: Reply<NodeInfo>,
    },
    OwnPeerCache {
        id: NodeId,
        reply: Reply<()>,
    },
    Remove {
        id: NodeId,
        delete_data: bool,
        reply: Reply<u64>,
    },
    StopForUpdate {
        reply: oneshot::Sender<Vec<NodeHandle>>,
    },
    TakeStoppedForUpdate {
        reply: oneshot::Sender<Vec<NodeId>>,
    },
    HoldStarts {
        blocks: Vec<OwnedSemaphorePermit>,
    },
    AllowStarts {
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// What a removal holds from its start to its end: every start permit and
/// the config permit of the node.
type RemovalPermits = (OwnedSemaphorePermit, OwnedSemaphorePermit);

enum Event {
    /// A node's phase changed, or a start's download began or ended.
    Phase,
    /// A removal stopped its node, or could not.
    Stopped {
        serial: u64,
        delete_data: bool,
        result: Result<(), NodeError>,
        permits: RemovalPermits,
        reply: Reply<u64>,
    },
    /// A removal deleted its node's files, or could not.
    Deleted {
        serial: u64,
        /// The [`trash::Trash::id`] of its chain state.
        trash: u64,
        result: Result<u64, NodeError>,
        reply: Reply<u64>,
    },
    /// The sweep at launch emptied these [`trash::Trash`] entries' trash ([`sweep_trash`]).
    Swept(Vec<u64>),
    /// An add's check of the data folder the user chose ended: the node to
    /// add, or why Zeal cannot use the folder.
    Checked {
        id: NodeId,
        result: Result<NodeSpec, NodeError>,
        reply: Reply<NodeInfo>,
    },
}

/// A node as the actor keeps it: the published handle and the senders behind it.
struct Runtime {
    handle: NodeHandle,
    spec: watch::Sender<NodeSpec>,
    /// The ports of the node's newest spawn ([`NodeActors::launched`]).
    launched: watch::Receiver<Vec<NodePort>>,
    /// A removal is under way.
    removing: bool,
}

/// A cloneable handle to the registry actor.
#[derive(Clone, Debug)]
pub struct RegistryHandle {
    cmd: mpsc::Sender<Cmd>,
    nodes: watch::Receiver<Arc<Vec<NodeHandle>>>,
    summaries: watch::Receiver<Vec<NodeSummary>>,
    links: LinkCheck,
    hub: HubHandle,
    spawner: Spawner,
    /// The sizes measured this session ([`RegistryConfig::sizes`]).
    sizes: Arc<SizeCache>,
    /// The history Recorder's sender ([`RegistryConfig::recorder`]).
    recorder: Option<RecorderSender>,
    /// The Alerts task's sender ([`RegistryConfig::alerts`]).
    alerts: Option<mpsc::Sender<Forget>>,
    /// Bumped by every log subscription, to any node, and when the window shows no node's
    /// log ([`RegistryHandle::new_log_subscription`]); a watch, so a replaced forwarder hears
    /// of it at once ([`LogTurn::replaced`]).
    log_generation: Arc<watch::Sender<u64>>,
}

/// One log subscription's place among the window's: the newest is the only one that sends
/// ([`RegistryHandle::new_log_subscription`]).
#[derive(Clone, Debug)]
pub struct LogTurn {
    generation: watch::Receiver<u64>,
    mine: u64,
}

impl LogTurn {
    /// Whether no newer subscription replaced this one and the window still shows its node's
    /// log.
    pub fn is_current(&self) -> bool {
        *self.generation.borrow() == self.mine
    }

    /// Returns once the turn is no longer current, at once if it is not now: a forwarder that
    /// waits for it ends as it is replaced, with no line to send too. A turn still current when
    /// every [`RegistryHandle`] is gone stays so, and this never returns.
    pub async fn replaced(mut self) {
        let mine = self.mine;
        if self
            .generation
            .wait_for(|generation| *generation != mine)
            .await
            .is_err()
        {
            std::future::pending::<()>().await;
        }
    }
}

/// The check that a data folder the user chose is no other node's with links
/// resolved ([`nodes::check_data_dir_with`]), as [`RegistryConfig`] sets it.
#[derive(Clone)]
struct LinkCheck {
    resolve: LinkResolver,
    limit: Duration,
}

impl std::fmt::Debug for LinkCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkCheck")
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl LinkCheck {
    fn new(config: &RegistryConfig) -> Self {
        Self {
            resolve: config.resolve_links.clone(),
            limit: config.folder_read_limit,
        }
    }

    /// Checks `node` against `others` with every folder resolved, and a Zakura
    /// node's chain state ([`nodes::check_zakura_state`]), in a
    /// blocking task. A folder that does not answer within the limit (another
    /// node's, on a network mount that dropped) refuses the chosen folder,
    /// naming the one that did not answer: the caller's permits and
    /// reservations are freed, and the blocked thread is left behind.
    async fn check(
        &self,
        node: NodeSpec,
        others: Vec<NodeSpec>,
        paths: Paths,
    ) -> Result<(), NodeError> {
        let resolve = self.resolve.clone();
        // The folder being read, for the refusal.
        let (reading_tx, reading) = watch::channel(node.data_dir(&paths));
        let check = blocking(move || {
            let read = |path: &Path| {
                reading_tx.send_replace(path.to_path_buf());
                resolve(path)
            };
            let checked = nodes::check_data_dir_with(&node, &others, &paths, &read);
            Ok(checked.and_then(|()| {
                reading_tx.send_replace(node.state_dir(&paths));
                nodes::check_zakura_state(&node, &paths)
            }))
        });
        match tokio::time::timeout(self.limit, check).await {
            Ok(checked) => checked.map_err(|err| NodeError::Failed(err.to_string()))?,
            Err(_) => Err(NodeError::Failed(format!(
                "{} did not answer within {:?}, so the folder could not be compared with the \
                 other nodes' folders: if it is on a network drive, check that the drive is \
                 reachable, then try again",
                reading.borrow().display(),
                self.limit
            ))),
        }
    }
}

/// Starts a runtime for every node in `settings` and the registry actor.
/// Must be called inside a Tokio runtime. Every node is tracked on a hub
/// started here ([`RegistryHandle::hub`]), and spawns its zebrad from the one spawner
/// thread started here ([`RegistryHandle::spawner`]).
///
/// A node saved without a port its kind listens on gets a free one first
/// ([`nodes::add_missing_ports`], probed with [`RegistryConfig::port_in_use`]),
/// and while the first run is not done, the first node whose ports another
/// program holds gets free ones ([`nodes::free_first_ports`]); the list is
/// saved once with them. Before a node's runtime starts, a
/// configuration change that a launcher exit interrupted is rolled back
/// ([`config::recover`]) and the managed keys
/// of its `zebrad.toml` are brought up to date ([`config::ensure`]); a
/// failure of either is logged, not fatal, as zebrad reports a broken file
/// and the editor can fix it. No node is started. What cut-short deletions
/// of chain states left behind is deleted in the background
/// ([`sweep_trash`]).
pub fn spawn(config: RegistryConfig, settings: SettingsHandle) -> io::Result<RegistryHandle> {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let (events_tx, events_rx) = mpsc::channel(64);
    let hub = resources::spawn_hub(
        Arc::clone(&config.reader),
        config.resource_interval,
        config.recorder.clone(),
    );
    let spawner = Spawner::new(tokio::runtime::Handle::current())?;
    let mut actor = Actor {
        config,
        hub,
        spawner,
        settings,
        nodes: Vec::new(),
        adding: Vec::new(),
        deleting: Vec::new(),
        trash: Vec::new(),
        next_trash: 1,
        next_serial: 1,
        stopped_for_update: Vec::new(),
        update_blocks: Vec::new(),
        closed: false,
        cmd_rx,
        events_tx,
        events_rx,
        nodes_tx: watch::channel(Arc::new(Vec::new())).0,
        summaries_tx: watch::channel(Vec::new()).0,
    };
    actor.trash = trash::load(&actor.config.paths);
    // `load` numbers its entries from 1, and a list's length fits in a u64.
    actor.next_trash = actor.trash.len() as u64 + 1;
    let mut specs = actor.settings.nodes();
    let refusal = actor.config.port_in_use.clone();
    let probe = |role, port| refusal(role, port).is_some();
    let mut added = nodes::add_missing_ports(&mut specs, &probe);
    if !actor.settings.current().first_run_done {
        added |= nodes::free_first_ports(&mut specs, &probe);
    }
    for spec in specs {
        runtime::prepare_files(&actor.config.paths, &spec);
        let runtime = actor.new_runtime(spec)?;
        actor.nodes.push(runtime);
    }
    actor.publish();
    // Every release in use is fetched in the background, so a start does not wait for it.
    #[cfg(target_os = "linux")]
    if let Some(releases) = actor.config.releases.clone() {
        let in_use = actor.in_use();
        tokio::spawn(async move {
            for (kind, tag) in in_use {
                let _ = releases.fetch(kind, &tag).await;
            }
        });
    }
    sweep_trash(
        &actor.config.paths,
        &actor.nodes,
        actor.trash.clone(),
        actor.events_tx.clone(),
    );
    let handle = RegistryHandle {
        cmd: cmd_tx,
        nodes: actor.nodes_tx.subscribe(),
        summaries: actor.summaries_tx.subscribe(),
        links: LinkCheck::new(&actor.config),
        hub: actor.hub.clone(),
        spawner: actor.spawner.clone(),
        sizes: actor.config.sizes.clone(),
        recorder: actor.config.recorder.clone(),
        alerts: actor.config.alerts.clone(),
        log_generation: Arc::new(watch::Sender::new(0)),
    };
    tokio::spawn(actor.run(added));
    Ok(handle)
}

impl RegistryHandle {
    /// The nodes, in the list's order. Never empty while the registry runs, except in headless.
    pub fn nodes(&self) -> Arc<Vec<NodeHandle>> {
        self.nodes.borrow().clone()
    }

    /// A receiver that sees every change of the node set: a node added,
    /// removed, or given a new id.
    pub fn watch_nodes(&self) -> watch::Receiver<Arc<Vec<NodeHandle>>> {
        self.nodes.clone()
    }

    /// The node with `id`.
    pub fn node(&self, id: &NodeId) -> Result<NodeHandle, NodeError> {
        self.nodes
            .borrow()
            .iter()
            .find(|node| &node.id == id)
            .cloned()
            .ok_or_else(|| NodeError::NotFound(id.clone()))
    }

    /// The first node in the list: the one the first run sets up.
    pub fn first(&self) -> Option<NodeHandle> {
        self.nodes.borrow().first().cloned()
    }

    /// The nodes among `ids` that are in the list, in the order of `ids`: a
    /// node removed since its id was noted is left out.
    pub fn nodes_of(&self, ids: &[NodeId]) -> Vec<NodeHandle> {
        let nodes = self.nodes.borrow();
        ids.iter()
            .filter_map(|id| nodes.iter().find(|node| &node.id == id).cloned())
            .collect()
    }

    /// The ids of the nodes that run or will without the user
    /// ([`NodeHandle::will_run`]), in the list's order.
    pub fn running_nodes(&self) -> Vec<NodeId> {
        self.nodes
            .borrow()
            .iter()
            .filter(|node| node.will_run())
            .map(|node| node.id.clone())
            .collect()
    }

    /// Every node as the UI sees it, in the list's order.
    pub fn infos(&self) -> Vec<NodeInfo> {
        self.summaries
            .borrow()
            .iter()
            .map(|summary| summary.info.clone())
            .collect()
    }

    /// A receiver that sees every change of a node's spec or phase and of
    /// the list.
    pub fn watch_summaries(&self) -> watch::Receiver<Vec<NodeSummary>> {
        self.summaries.clone()
    }

    /// The ResourceHub that samples the nodes' process trees.
    pub fn hub(&self) -> &HubHandle {
        &self.hub
    }

    /// The thread that spawns every node's zebrad.
    pub fn spawner(&self) -> &Spawner {
        &self.spawner
    }

    /// Starts the window's next log subscription, to any node, and ends the one before: the
    /// window streams the log of the one node it shows (DESIGN-M3-M6 §2.4). The forwarder of
    /// the subscription ends as soon as the turn is not current ([`LogTurn::replaced`]), and
    /// asks it before each send, so a node switched away from leaves no stream behind, quiet or
    /// not, nor does a reloaded UI, whose first call (`unsubscribe_logs` when it shows no
    /// node's log) ends the earlier page's.
    pub fn new_log_subscription(&self) -> LogTurn {
        let mut mine = 0;
        // One modification, so no other subscription can take the same turn.
        self.log_generation.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
            mine = *generation;
        });
        // A subscription made since then replaced this one already: the turn is not current.
        LogTurn {
            generation: self.log_generation.subscribe(),
            mine,
        }
    }

    /// Ends the window's log subscription without starting another: it shows no node's log.
    pub fn end_log_subscription(&self) {
        self.log_generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// The folder each node's chain database is in, in the list's order,
    /// following a node added, removed or given another folder: whose volumes
    /// the machine sampler reads. A task keeps it up to date until the
    /// registry or every receiver is gone. Must be called inside a Tokio
    /// runtime.
    ///
    /// zebrad keeps its database in `state` in its `state.cache_dir`, the
    /// node's [`NodeHandle::state_dir`], and a legacy import moves the old
    /// one there too. Measuring that folder follows a link or a mount that
    /// puts the chain on another disk at either level; before the chain
    /// exists, [`crate::firstrun::volume_within`] measures the nearest folder
    /// that does, up to the data folder.
    pub fn watch_data_dirs(&self) -> watch::Receiver<Vec<resources::DataDir>> {
        let mut summaries = self.watch_summaries();
        let dirs = |summaries: &[NodeSummary]| -> Vec<resources::DataDir> {
            summaries
                .iter()
                .map(|summary| {
                    let data_dir = PathBuf::from(&summary.info.data_dir);
                    resources::DataDir {
                        node: summary.info.id.clone(),
                        path: data_dir.join("state").join("state"),
                        data_dir,
                    }
                })
                .collect()
        };
        let (tx, rx) = watch::channel(dirs(&summaries.borrow_and_update()));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = summaries.changed() => if changed.is_err() {
                        return;
                    },
                    () = tx.closed() => return,
                }
                let next = dirs(&summaries.borrow_and_update());
                tx.send_if_modified(|current| {
                    let changed = *current != next;
                    if changed {
                        *current = next;
                    }
                    changed
                });
            }
        });
        rx
    }

    /// How long a caller should wait for [`Self::shutdown`]: the longest of
    /// the nodes' shutdown caps, as they stop side by side.
    pub fn shutdown_cap(&self) -> Duration {
        self.nodes
            .borrow()
            .iter()
            .map(|node| node.supervisor.shutdown_cap())
            .max()
            .unwrap_or_else(|| supervisor::shutdown_cap(Duration::ZERO))
    }

    /// Adds the node `draft` describes, stopped, after the checks of
    /// [`nodes::plan_new_node`] and, for a data folder of the user's
    /// choosing, that Zeal can write there ([`firstrun::check_chosen_dir`]):
    /// its folder is created with a minimal `zebrad.toml`, and it is saved to
    /// the node list. The chosen folder is checked in a task, so one on a
    /// mount that hangs holds up only this add, and a picked program is run
    /// first ([`check_picked`]).
    pub async fn add(&self, draft: NodeDraft) -> Result<NodeInfo, NodeError> {
        check_picked(draft.kind, &draft.program).await?;
        self.ask(|reply| Cmd::Add { draft, reply }).await
    }

    /// Adds `spec`, a node `zeal-headless`'s config names, stopped, as a start of the registry
    /// takes the list's nodes: the ports it lacks are given, and its folder may hold what it
    /// kept when the config dropped it ([`runtime::prepare_files`]), which nothing deletes.
    /// Refused when the list would break [`nodes::check_list`] or hold more than [`MAX_NODES`].
    pub async fn add_spec(&self, spec: NodeSpec) -> Result<NodeInfo, NodeError> {
        self.ask(|reply| Cmd::AddSpec { spec, reply }).await
    }

    /// Changes a node ([`nodes::plan_update`], probed with
    /// [`RegistryConfig::port_in_use`], but for the ports its zebrad holds while it runs, its
    /// newest spawn's, so an edit can be undone before the restart). A new network moves its ports and
    /// rewrites the managed keys of its `zebrad.toml` right away, only while
    /// the node is stopped or failed and nothing starts it, and has the Alerts task forget
    /// the node's sync record ([`Forget::Data`]); new ports rewrite them
    /// right away then too, and otherwise at the node's next spawn, a crash restart's
    /// included, which checks and records the ports it writes. Both take effect on
    /// the node's next start, a new stop grace period on the next launch. A new
    /// program, a picked one run first ([`check_picked`]), is the supervisor's
    /// at once and runs from the next spawn, a crash restart too; a release from
    /// the next start, which downloads it.
    /// While the first run is not done, a
    /// node in the launcher's directories also takes its new network's id.
    pub async fn update(&self, id: &NodeId, update: NodeUpdate) -> Result<NodeInfo, NodeError> {
        let spec = self.node(id)?.spec();
        let checked_for =
            if let Some(program) = update.program.as_ref().filter(|p| **p != spec.program) {
                check_picked(spec.kind, program).await?;
                Some(spec.kind)
            } else {
                None
            };
        let id = id.clone();
        self.ask(|reply| Cmd::Update {
            id,
            update,
            checked_for,
            reply,
        })
        .await
    }

    /// Makes `path` the node's data folder: its chain state then lives in
    /// `<path>/state`. `path` is taken as given, not trimmed: a folder's name
    /// may end in whitespace. The folder is created if needed and must be
    /// writable, and may not be another node's, also with links resolved
    /// ([`nodes::check_data_dir_with`], giving up on a folder that does not
    /// answer within [`RegistryConfig::folder_read_limit`]); choosing the
    /// node's default folder restores the default. Only while the node is
    /// stopped or failed: it holds the node's data and config permits, and
    /// rewrites the managed `state.cache_dir`. Returns the node and the free
    /// space at `path`.
    pub async fn choose_data_dir(
        &self,
        id: &NodeId,
        path: &str,
    ) -> Result<(NodeInfo, Option<u64>), NodeError> {
        let node = self.node(id)?;
        let _data = node.gates.data_change_permit().map_err(NodeError::Failed)?;
        let _config = node.gates.try_config_permit().map_err(NodeError::Failed)?;
        let dir = PathBuf::from(path);
        let check_dir = dir.clone();
        let default = node.paths.data_dir().to_path_buf();
        let check = tokio::task::spawn_blocking(move || {
            firstrun::check_chosen_dir(&check_dir, &default).map_err(NodeError::Failed)
        });
        let limit = self.links.limit;
        let (free, is_default) = tokio::time::timeout(limit, check)
            .await
            .map_err(|_| {
                NodeError::Failed(format!(
                    "{} did not answer within {limit:?}; if it is on a network drive, check that \
                     the drive is reachable, then try again",
                    dir.display()
                ))
            })?
            .map_err(|err| NodeError::Failed(err.to_string()))??;
        if !is_default {
            // With links resolved, the folder may be no other node's either.
            let next = NodeSpec {
                data_dir: Some(path.to_string()),
                ..node.spec()
            };
            let others = self.nodes().iter().map(NodeHandle::spec).collect();
            self.links
                .check(next, others, node.launcher.clone())
                .await?;
        }
        let dir = (!is_default).then(|| path.to_string());
        let id = id.clone();
        let info = self.ask(|reply| Cmd::SetDataDir { id, dir, reply }).await?;
        Ok((info, free))
    }

    /// Replaces the node's `zebrad.toml` with a fresh minimal file holding only the managed
    /// keys ([`config::reset`]), keeping the old file as `zebrad.toml.before-reset`, and returns
    /// the new document. Only while the node is stopped or failed: it holds the node's data and
    /// config permits, so zebrad cannot start in the middle and no apply runs. A change an
    /// apply could not finish is undone first ([`config::recover_leftover`]). The new file
    /// has no `network.cache_dir` of the user's, so a node that kept its own
    /// ([`PeerCache::Kept`]) gets its own folder from now on, as a new node does, and its
    /// spec is saved with [`PeerCache::Own`].
    pub async fn reset_config(&self, id: &NodeId) -> Result<ConfigDocument, NodeError> {
        let node = self.node(id)?;
        let _data = node.gates.data_change_permit().map_err(NodeError::Failed)?;
        let _config = node.gates.try_config_permit().map_err(NodeError::Failed)?;
        let spec = node.spec();
        let keys = NodeSpec {
            peer_cache: PeerCache::Own,
            ..spec.clone()
        }
        .managed_keys(&node.launcher);
        let files = node.paths.clone();
        let document = blocking(move || {
            config::recover_leftover(&files)
                .and_then(|()| config::reset(&files, &keys))
                .map_err(io::Error::other)
        })
        .await
        .map_err(|err| NodeError::Failed(err.to_string()))?;
        if spec.peer_cache != PeerCache::Own {
            let id = id.clone();
            if let Err(err) = self.ask(|reply| Cmd::OwnPeerCache { id, reply }).await {
                // The file points at the node's own folder anyway; Zeal leaves the key alone.
                tracing::warn!(%err, "the reset zebrad.toml has the node's own peer cache, but the node list was not saved");
            }
        }
        Ok(document)
    }

    /// Removes a node: it is stopped (killed after its grace period) and
    /// leaves the node list, which is saved, and the Alerts task forgets it
    /// ([`forget_alerts`]); then its runtime is shut down
    /// and, when `delete_data` is set, its chain state deleted with
    /// [`firstrun::delete_node_data`]'s rules (with the rest of its folder,
    /// for a node in a folder of its own). Kept data stays where it is; the
    /// id is held back from a new node only while `<data>/nodes/<id>` exists
    /// ([`nodes::plan_new_node`]), so the first node's, whose files are the
    /// launcher's own, is free again once it is removed. Refused for
    /// the last node (but in headless, [`RegistryConfig::keep_one`]), while
    /// the node is starting or its data or config is being changed, while
    /// a zebrad from an earlier launcher run holds it, and with `delete_data` for a node the
    /// config file names ([`NodeSpec::from_file`]). Returns the bytes freed as far as they are known (0 for unknown or
    /// kept); [`NodeError::LeftBehind`] names what could not be deleted once
    /// the node had left the list.
    pub async fn remove(&self, id: &NodeId, delete_data: bool) -> Result<u64, NodeError> {
        let id = id.clone();
        self.ask(|reply| Cmd::Remove {
            id,
            delete_data,
            reply,
        })
        .await
    }

    /// Deletes the node's chain state with [`firstrun::delete_node_data`]'s
    /// rules (its config, logs and RPC cookie stay), then has the Alerts task
    /// forget the node's sync ([`Forget::Data`]) and the history Recorder its
    /// history ([`forget_history`]), and returns
    /// the bytes freed. Only while the node is stopped, and refused while a
    /// zebrad from an earlier launcher run is running for the node (its pid
    /// file names it), which has the chain open: on macOS one outlives a
    /// force-quit launcher. A history that cannot
    /// be deleted fails the call, after the chain state went. A deletion that
    /// fails once it moved the state aside (the rest of it waits in the
    /// trash) forgets the node and its history all the same, then fails
    /// ([`forget_if_moved_aside`]). A node whose data folder is missing (its
    /// disk unplugged) fails it with nothing deleted, its history included.
    ///
    /// The state is not walked just to count it: the bytes come from a size
    /// measured earlier this session ([`RegistryConfig::sizes`]), and are 0
    /// when none was, which the UI should show as "unknown".
    pub async fn delete_data(&self, id: &NodeId) -> Result<u64, NodeError> {
        let handle = self.node(id)?;
        let _data = handle
            .gates
            .data_change_permit()
            .map_err(NodeError::Failed)?;
        // The supervisor removes the pid file when its own run ends, and the
        // node is stopped, so a live zebrad there is one an earlier launcher
        // run left. The deletion would free none of the space it holds open,
        // and leave it running on a deleted chain.
        let pidfile = handle.paths.pidfile();
        if let Some(stale) = blocking(move || pidfile::check(&pidfile))
            .await
            .map_err(|err| NodeError::Failed(format!("could not read the pid file: {err}")))?
        {
            let program = handle.spec().kind.program();
            return Err(NodeError::Failed(format!(
                "a {program} from an earlier launcher run is still running (pid {}) with the chain \
                 open: stop it (or start the node and let Zeal stop it, then stop the node), then \
                 delete the node data",
                stale.pid
            )));
        }
        let roots = handle.data_roots();
        let forbidden = handle.forbidden_data_roots();
        let other_states: Vec<PathBuf> = self
            .nodes()
            .iter()
            .filter(|other| other.serial != handle.serial)
            .flat_map(|other| {
                let mut paths = vec![other.state_dir()];
                if other.spec().layout == NodeLayout::Folder {
                    paths.push(other.paths.data_dir().to_path_buf());
                }
                paths
            })
            .collect();
        let state = handle.state_dir();
        let dir = state.clone();
        let sizes = self.sizes.clone();
        let deleted = blocking(move || {
            let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
            let forbidden: Vec<&Path> = forbidden.iter().map(PathBuf::as_path).collect();
            let other_states: Vec<&Path> = other_states.iter().map(PathBuf::as_path).collect();
            firstrun::delete_node_data_excluding(&dir, &roots, &forbidden, &other_states, &sizes)
        })
        .await;
        let freed = match deleted {
            Ok(freed) => freed,
            Err(err) => {
                if forget_if_moved_aside(&state, self.recorder.as_ref(), &handle.paths).await {
                    forget_alerts(self.alerts.as_ref(), Forget::Data(id.clone()));
                }
                return Err(NodeError::Failed(err.to_string()));
            }
        };
        forget_alerts(self.alerts.as_ref(), Forget::Data(id.clone()));
        forget_history(self.recorder.as_ref(), &handle.paths)
            .await
            .map_err(|(path, err)| {
                NodeError::Failed(format!(
                    "the chain state was deleted, but its history in {} could not be: {err}",
                    path.display()
                ))
            })?;
        Ok(freed)
    }

    /// Stops every node that is not stopped, side by side, and remembers the
    /// ones that were running, for [`Self::take_stopped_for_update`]. Each
    /// stop waits for its node's exit (a kill after its grace period). From
    /// then on, until [`Self::take_stopped_for_update`] or [`Self::allow_starts`],
    /// every start is refused ([`NodeGates::block_starts`]), so none runs a node
    /// while the update installs: a start under way when the stop came ends first.
    pub async fn stop_for_update(&self) -> Result<(), NodeError> {
        let (reply, response) = oneshot::channel();
        self.cmd
            .send(Cmd::StopForUpdate { reply })
            .await
            .map_err(|_| NodeError::Closed)?;
        let nodes = response.await.map_err(|_| NodeError::Closed)?;
        // The stops are chosen first: a start under way is one to stop.
        let stops = begin_stops(nodes.clone());
        let mut blocks = Vec::new();
        let mut waits = JoinSet::new();
        for node in nodes {
            match node.gates.block_starts() {
                Ok(block) => blocks.push(block),
                Err(_) => {
                    waits.spawn(async move { node.gates.wait_block_starts().await });
                }
            }
        }
        let (stopped, ()) = tokio::join!(join_stops(stops), async {
            while let Some(waited) = waits.join_next().await {
                blocks.extend(waited.ok().flatten());
            }
        });
        self.cmd
            .send(Cmd::HoldStarts { blocks })
            .await
            .map_err(|_| NodeError::Closed)?;
        stopped
    }

    /// The nodes the last [`Self::stop_for_update`] found running, once: a
    /// second call returns none. Lets the nodes start again ([`Self::allow_starts`]).
    pub async fn take_stopped_for_update(&self) -> Vec<NodeId> {
        let (reply, response) = oneshot::channel();
        if self
            .cmd
            .send(Cmd::TakeStoppedForUpdate { reply })
            .await
            .is_err()
        {
            return Vec::new();
        }
        response.await.unwrap_or_default()
    }

    /// Lets the nodes start again after [`Self::stop_for_update`]: an install that failed, or
    /// never began, while no node ran. [`Self::take_stopped_for_update`] does it too.
    pub async fn allow_starts(&self) {
        let (reply, response) = oneshot::channel();
        if self.cmd.send(Cmd::AllowStarts { reply }).await.is_ok() {
            let _ = response.await;
        }
    }

    /// Stops every node that is not stopped, side by side.
    pub async fn stop_all(&self) -> Result<(), NodeError> {
        let nodes = self.nodes().iter().cloned().collect();
        stop_each(nodes).await
    }

    /// Stops every node and ends every runtime, side by side, each within its
    /// own stop grace; then the registry refuses further changes.
    pub async fn shutdown(&self) {
        let (reply, response) = oneshot::channel();
        if self.cmd.send(Cmd::Shutdown { reply }).await.is_ok() {
            let _ = response.await;
        }
    }

    /// The nodes' status as the updater follows it: [`herd_phase`] of the
    /// phases of the nodes on a bundled program, kept up to date by a task
    /// until the receiver or the registry is gone.
    pub fn watch_herd(&self) -> watch::Receiver<launcher_types::Status> {
        let fold = |summaries: &[NodeSummary]| launcher_types::Status {
            phase: herd_phase(
                summaries
                    .iter()
                    .filter(|summary| summary.info.program.channel().is_some())
                    .map(|summary| &summary.phase),
            ),
            ..launcher_types::Status::default()
        };
        let mut summaries = self.summaries.clone();
        let (tx, rx) = watch::channel(fold(&summaries.borrow_and_update()));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = summaries.changed() => if changed.is_err() {
                        return;
                    },
                    () = tx.closed() => return,
                }
                let status = fold(&summaries.borrow_and_update());
                tx.send_if_modified(|current| {
                    let changed = *current != status;
                    *current = status;
                    changed
                });
            }
        });
        rx
    }

    /// The statistics the updater reads the end of support from: those of
    /// the nodes on Mainnet, the only network with one, that run a bundled
    /// zebrad, which an update replaces, whose end of support comes first,
    /// among the nodes that report statistics (a node reports none while it
    /// is not running); `Mainnet(None)` while no such node does, and
    /// [`EosStats::NoMainnetNode`] while no such node is on Mainnet. Kept up
    /// to date by a task, which follows the node list too, until the receiver
    /// or the registry is gone; the receiver hears of a change of the value
    /// only.
    pub fn eos_stats(&self) -> watch::Receiver<EosStats> {
        let registry = self.clone();
        // Until the task looked: nothing heard, which clears nothing.
        let (tx, rx) = watch::channel(EosStats::Mainnet(None));
        tokio::spawn(async move {
            let publish = |latest: EosStats| {
                tx.send_if_modified(|current| {
                    let changed = *current != latest;
                    *current = latest;
                    changed
                });
            };
            let mut summaries = registry.summaries.clone();
            loop {
                summaries.borrow_and_update();
                let sources: Vec<_> = registry
                    .nodes()
                    .iter()
                    .filter(|node| {
                        let spec = node.spec();
                        spec.program.channel().is_some()
                            && spec.network == launcher_types::Network::Mainnet
                    })
                    .map(|node| node.stats.clone())
                    .collect();
                // A task per node wakes the loop below when the node's
                // statistics change or its monitor ends (with its runtime:
                // at quit, the others may still be stopping). Dropping the
                // set when the list changes ends them.
                let (wake_tx, mut wake) = mpsc::channel::<()>(1);
                let mut watchers = JoinSet::new();
                for source in &sources {
                    let mut source = source.clone();
                    let wake_tx = wake_tx.clone();
                    watchers.spawn(async move {
                        loop {
                            let ended = source.changed().await.is_err();
                            // A full channel already holds a wake-up.
                            if let Err(mpsc::error::TrySendError::Closed(())) = wake_tx.try_send(())
                            {
                                return;
                            }
                            if ended {
                                return;
                            }
                        }
                    });
                }
                drop(wake_tx);
                loop {
                    publish(eos_of(&sources));
                    tokio::select! {
                        woken = wake.recv() => if woken.is_none() {
                            // Every node's monitor ended, or there is no
                            // node: nothing more comes until the list changes.
                            publish(eos_of(&sources));
                            tokio::select! {
                                changed = summaries.changed() => if changed.is_err() {
                                    return;
                                },
                                () = tx.closed() => return,
                            }
                            break;
                        },
                        changed = summaries.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            break;
                        }
                        () = tx.closed() => return,
                    }
                }
            }
        });
        rx
    }

    /// Adds a launcher line to the log of `node`: what the launcher did or
    /// decided about it. A line about no node goes to no node's log, ring or
    /// file: it is about Zeal, and the launcher log has it. Never waits
    /// ([`supervisor::SupervisorHandle::note_at`]).
    pub fn note(&self, node: Option<&NodeId>, note: Note) {
        let Some(node) = node else {
            return;
        };
        if let Some(handle) = self.nodes.borrow().iter().find(|handle| &handle.id == node) {
            handle.supervisor.note_at(note);
        }
    }

    async fn ask<T>(&self, cmd: impl FnOnce(Reply<T>) -> Cmd) -> Result<T, NodeError> {
        let (reply, response) = oneshot::channel();
        self.cmd
            .send(cmd(reply))
            .await
            .map_err(|_| NodeError::Closed)?;
        response.await.map_err(|_| NodeError::Closed)?
    }
}

/// Stops each node that is not settled ([`launcher_types::Status::is_settled`]: a revive to come
/// counts) or has an in-flight start, side by side.
async fn stop_each(nodes: Vec<NodeHandle>) -> Result<(), NodeError> {
    join_stops(begin_stops(nodes)).await
}

/// Stops, each in a task of the set, every node that is not stopped or has a start under way.
fn begin_stops(nodes: Vec<NodeHandle>) -> JoinSet<Result<(), supervisor::SupervisorError>> {
    let mut stops = JoinSet::new();
    for node in nodes {
        if !node.supervisor.status().is_settled() || node.gates.start_in_flight() {
            stops.spawn(async move { node.supervisor.stop().await });
        }
    }
    stops
}

/// Waits for the stops of [`begin_stops`]: the error of a failed one.
async fn join_stops(
    mut stops: JoinSet<Result<(), supervisor::SupervisorError>>,
) -> Result<(), NodeError> {
    let mut result = Ok(());
    while let Some(stopped) = stops.join_next().await {
        if let Err(err) = stopped
            .map_err(|err| err.to_string())
            .and_then(|stopped| stopped.map_err(|err| err.to_string()))
        {
            result = Err(NodeError::Failed(err));
        }
    }
    result
}

struct Actor {
    config: RegistryConfig,
    /// Samples every node's process tree.
    hub: HubHandle,
    /// Spawns every node's zebrad.
    spawner: Spawner,
    settings: SettingsHandle,
    nodes: Vec<Runtime>,
    /// Nodes planned by an add that waits for its check of the data folder
    /// the user chose: no other node may take their names, ids, ports or
    /// folders meanwhile.
    adding: Vec<NodeSpec>,
    /// Removed nodes whose files a removal is deleting, by serial: no node
    /// may take their folders until it has ended.
    deleting: Vec<(u64, NodeSpec)>,
    /// The chain states removals with data are deleting, or left in their trash, as
    /// `deleting.json` has them ([`trash`]).
    trash: Vec<trash::Trash>,
    /// The next [`trash::Trash::id`].
    next_trash: u64,
    next_serial: u64,
    stopped_for_update: Vec<NodeId>,
    /// Every node's start permits, held from an update's stop until its install failed.
    update_blocks: Vec<OwnedSemaphorePermit>,
    /// A shutdown was asked for: no more changes.
    closed: bool,
    cmd_rx: mpsc::Receiver<Cmd>,
    events_tx: mpsc::Sender<Event>,
    events_rx: mpsc::Receiver<Event>,
    nodes_tx: watch::Sender<Arc<Vec<NodeHandle>>>,
    summaries_tx: watch::Sender<Vec<NodeSummary>>,
}

impl Actor {
    /// The actor's loop, after saving the list first when `ports_added` ([`spawn`]).
    async fn run(mut self, ports_added: bool) {
        if ports_added {
            match self.save(self.specs()).await {
                Ok(()) => tracing::info!("saved the ports given to the nodes as Zeal opened"),
                Err(err) => tracing::warn!(%err, "could not save the ports given to the nodes"),
            }
        }
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => match cmd {
                    Some(cmd) => self.on_cmd(cmd).await,
                    // Every handle is gone: stop the nodes on the way out.
                    None => {
                        self.shutdown_all(None);
                        return;
                    }
                },
                Some(event) = self.events_rx.recv() => self.on_event(event).await,
            }
        }
    }

    /// The runtime for `spec`: its spec watch, its supervisor (on the shared
    /// spawner), monitor and poller, its track on the hub, its gates, and in headless the task
    /// that starts its revives ([`NodeHandle::revive`]).
    fn new_runtime(&mut self, spec: NodeSpec) -> io::Result<Runtime> {
        let paths = spec.paths(&self.config.paths);
        // Made first: the hub names the node from it, so a rename reaches its lines.
        let (spec_tx, spec_rx) = watch::channel(spec.clone());
        // Shared by the gates and the runtime's rewrite of the managed keys at each spawn.
        let config_writer = Arc::new(Semaphore::new(1));
        let NodeActors {
            supervisor,
            stats,
            details,
            rpc_error,
            rpc,
            probe,
            requests,
            metrics,
            resources,
            ended,
            launched,
        } = runtime::spawn(
            &self.config,
            &self.hub,
            &self.spawner,
            spec_rx.clone(),
            config_writer.clone(),
        )?;
        // Phase changes, a start's download beginning or ending, and a zebrad from an
        // earlier run showing or going reach the summaries through the actor. A run of a
        // release that halts at its end of support retires the release.
        let mut status = supervisor.watch_status();
        let events = self.events_tx.clone();
        #[cfg(target_os = "linux")]
        let (releases, kind) = (self.config.releases.clone(), spec.kind);
        tokio::spawn(async move {
            let shown = |status: &launcher_types::Status| {
                (
                    status.phase.clone(),
                    status.downloading.is_some(),
                    status.stale.is_some(),
                )
            };
            let mut last = shown(&status.borrow_and_update());
            while status.changed().await.is_ok() {
                let (phase, downloading, stale) = shown(&status.borrow_and_update());
                if phase != last.0 || downloading != last.1 || stale != last.2 {
                    #[cfg(target_os = "linux")]
                    if let (Some(releases), Phase::Failed { class: EosHalt }) = (&releases, &phase)
                        && phase != last.0
                    {
                        let program = status.borrow().program.clone();
                        if let Some(NodeProgram::Release { tag }) = program {
                            releases.retire(kind, &tag).await;
                        }
                    }
                    last = (phase, downloading, stale);
                    if events.send(Event::Phase).await.is_err() {
                        return;
                    }
                }
            }
        });
        let serial = self.next_serial;
        self.next_serial += 1;
        let runtime = Runtime {
            handle: NodeHandle {
                id: spec.id,
                serial,
                spec: spec_rx,
                launcher: self.config.paths.clone(),
                gates: NodeGates::new(supervisor.watch_status(), config_writer),
                resolver: Resolver(self.config.resolver.clone()),
                #[cfg(target_os = "linux")]
                releases: self.config.releases.clone(),
                log_counts: supervisor.watch_log_counts(),
                paths,
                supervisor,
                stats,
                details,
                rpc_error,
                rpc,
                probe,
                requests,
                metrics,
                resources,
                ended,
            },
            spec: spec_tx,
            launched,
            removing: false,
        };
        // Each revive that comes due (headless) starts through the node, as a start does. The task
        // ends with the supervisor.
        if self.config.revive.is_some() {
            let node = runtime.handle.clone();
            tokio::spawn(async move {
                let mut due = node.supervisor.revives_due();
                while due.changed().await.is_ok() {
                    node.revive().await;
                }
            });
        }
        Ok(runtime)
    }

    fn specs(&self) -> Vec<NodeSpec> {
        self.nodes
            .iter()
            .map(|runtime| runtime.spec.borrow().clone())
            .collect()
    }

    /// The nodes a new or changed node is checked against: those in the
    /// list and those being added.
    fn planned(&self) -> Vec<NodeSpec> {
        let mut specs = self.specs();
        specs.extend(self.adding.iter().cloned());
        specs
    }

    fn index_of(&self, id: &NodeId) -> Result<usize, NodeError> {
        self.nodes
            .iter()
            .position(|runtime| &runtime.handle.id == id)
            .ok_or_else(|| NodeError::NotFound(id.clone()))
    }

    /// Publishes the node set (when it changed) and the summaries.
    fn publish(&self) {
        let handles: Vec<NodeHandle> = self.nodes.iter().map(|r| r.handle.clone()).collect();
        self.nodes_tx.send_if_modified(|current| {
            let same = current.len() == handles.len()
                && current
                    .iter()
                    .zip(&handles)
                    .all(|(a, b)| a.serial == b.serial);
            if !same {
                *current = Arc::new(handles);
            }
            !same
        });
        self.publish_summaries();
    }

    fn publish_summaries(&self) {
        let summaries: Vec<NodeSummary> = self
            .nodes
            .iter()
            .map(|runtime| {
                let status = runtime.handle.supervisor.status();
                NodeSummary {
                    info: runtime.handle.info(),
                    phase: status.phase,
                    downloading: status.downloading.is_some(),
                    stale: status.stale.is_some(),
                }
            })
            .collect();
        self.summaries_tx.send_if_modified(|current| {
            let changed = *current != summaries;
            if changed {
                *current = summaries;
            }
            changed
        });
        #[cfg(target_os = "linux")]
        if let Some(releases) = &self.config.releases {
            releases.set_in_use(self.in_use());
        }
    }

    /// The releases the nodes run or are to run: each node's program, and its run's until the
    /// run ended.
    #[cfg(target_os = "linux")]
    fn in_use(&self) -> InUse {
        let mut in_use = InUse::new();
        for runtime in &self.nodes {
            let (spec, status) = (runtime.spec.borrow(), runtime.handle.supervisor.status());
            let running = (!status.phase.is_settled()).then_some(status.program);
            for program in [Some(spec.program.clone()), running.flatten()] {
                if let Some(NodeProgram::Release { tag }) = program {
                    in_use.insert((spec.kind, tag));
                }
            }
        }
        for spec in &self.adding {
            if let NodeProgram::Release { tag } = &spec.program {
                in_use.insert((spec.kind, tag.clone()));
            }
        }
        in_use
    }

    /// `err`, a refused port named for what keeps the node from it: the system, rather than
    /// another program.
    fn port_cause(&self, err: NodeError) -> NodeError {
        match err {
            NodeError::PortInUse { role, port }
                if (self.config.port_in_use)(role, port) == Some(Refusal::Denied) =>
            {
                NodeError::PortDenied { role, port }
            }
            err => err,
        }
    }

    /// Takes the entries `ids` out of `deleting.json`: their trash is empty.
    async fn forget_trash(&mut self, ids: &[u64]) {
        let before = self.trash.len();
        self.trash.retain(|entry| !ids.contains(&entry.id));
        if self.trash.len() == before {
            return;
        }
        if let Err(err) = trash::save(&self.config.paths, &self.trash).await {
            // The entries stay in the file: the next launch finds their trash empty.
            tracing::warn!(%err, "could not update deleting.json");
        }
    }

    async fn save(&self, specs: Vec<NodeSpec>) -> Result<(), NodeError> {
        self.settings
            .save_nodes(specs)
            .await
            .map_err(|err| NodeError::Failed(err.to_string()))
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Add { draft, reply } => self.begin_add(draft, reply).await,
            Cmd::AddSpec { spec, reply } => {
                let _ = reply.send(self.add_spec(spec).await);
            }
            Cmd::Update {
                id,
                update,
                checked_for,
                reply,
            } => {
                let result = self.update(&id, update, checked_for).await;
                let _ = reply.send(result);
            }
            Cmd::SetDataDir { id, dir, reply } => {
                let result = self.set_data_dir(&id, dir).await;
                let _ = reply.send(result);
            }
            Cmd::OwnPeerCache { id, reply } => {
                let result = self.own_peer_cache(&id).await;
                let _ = reply.send(result);
            }
            Cmd::Remove {
                id,
                delete_data,
                reply,
            } => self.begin_remove(&id, delete_data, reply),
            Cmd::StopForUpdate { reply } => {
                self.stopped_for_update = self
                    .nodes
                    .iter()
                    .filter(|runtime| runtime.handle.will_run())
                    .map(|runtime| runtime.handle.id.clone())
                    .collect();
                let _ = reply.send(self.nodes.iter().map(|r| r.handle.clone()).collect());
            }
            Cmd::TakeStoppedForUpdate { reply } => {
                self.update_blocks.clear();
                let _ = reply.send(std::mem::take(&mut self.stopped_for_update));
            }
            Cmd::HoldStarts { blocks } => self.update_blocks = blocks,
            Cmd::AllowStarts { reply } => {
                self.update_blocks.clear();
                let _ = reply.send(());
            }
            Cmd::Shutdown { reply } => self.shutdown_all(Some(reply)),
        }
    }

    async fn on_event(&mut self, event: Event) {
        match event {
            Event::Phase => self.publish_summaries(),
            Event::Stopped {
                serial,
                delete_data,
                result,
                permits,
                reply,
            } => {
                self.finish_remove(serial, delete_data, result, permits, reply)
                    .await
            }
            Event::Deleted {
                serial,
                trash,
                result,
                reply,
            } => {
                self.deleting.retain(|(deleting, _)| *deleting != serial);
                // What a deletion that failed left waits in `deleting.json` for the next
                // launch.
                if result.is_ok() {
                    self.forget_trash(&[trash]).await;
                }
                let _ = reply.send(result);
            }
            Event::Swept(swept) => self.forget_trash(&swept).await,
            Event::Checked { id, result, reply } => {
                self.adding.retain(|planned| planned.id != id);
                let result = match result {
                    Ok(spec) => self.add(spec, false).await,
                    Err(err) => {
                        self.publish_summaries();
                        Err(err)
                    }
                };
                let _ = reply.send(result);
            }
        }
    }

    /// Plans the node `draft` describes. A data folder the user chose must be
    /// one Zeal can write to and, with links resolved, no other node's, as
    /// for `choose_data_dir`, which a task checks: the folder may be on a
    /// mount that hangs, and the actor goes on with other work meanwhile, the
    /// planned node held in `adding`. The comparison with the other nodes'
    /// folders gives up on one that does not answer ([`LinkCheck`]), so only a
    /// hang of the chosen folder holds the add. The node's own folder chosen
    /// by hand is its default.
    async fn begin_add(&mut self, draft: NodeDraft, reply: Reply<NodeInfo>) {
        if self.closed {
            let _ = reply.send(Err(NodeError::Closed));
            return;
        }
        let in_use = self.config.port_in_use.clone();
        let others = self.planned();
        let planned = nodes::plan_new_node(&draft, &others, &self.config.paths, &|role, port| {
            in_use(role, port).is_some()
        })
        .map_err(|err| self.port_cause(err));
        let spec = match planned.and_then(|spec| self.check_not_deleting(&spec).map(|()| spec)) {
            Ok(spec) => spec,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };
        let Some(dir) = spec.data_dir.clone() else {
            let result = self.add(spec, false).await;
            let _ = reply.send(result);
            return;
        };
        self.adding.push(spec.clone());
        self.publish_summaries();
        let id = spec.id.clone();
        let paths = self.config.paths.clone();
        let links = LinkCheck::new(&self.config);
        let events = self.events_tx.clone();
        let limit = self.config.folder_read_limit;
        tokio::spawn(
            async move {
                let own = spec.paths(&paths).data_dir().to_path_buf();
                let target_dir = dir.clone();
                let check = blocking(move || {
                    firstrun::check_chosen_dir(Path::new(&target_dir), &own)
                        .map_err(io::Error::other)
                });
                let chosen = match tokio::time::timeout(limit, check).await {
                    Ok(res) => res,
                    Err(_) => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{dir} did not answer within {limit:?}"),
                    )),
                };
                let result = match chosen {
                    Err(err) => Err(NodeError::Failed(err.to_string())),
                    Ok((_, true)) => Ok(NodeSpec {
                        data_dir: None,
                        ..spec
                    }),
                    Ok((_, false)) => links
                        .check(spec.clone(), others, paths)
                        .await
                        .map(|()| spec),
                };
                let _ = events.send(Event::Checked { id, result, reply }).await;
            }
            .in_current_span(),
        );
    }

    /// [`RegistryHandle::add_spec`].
    async fn add_spec(&mut self, spec: NodeSpec) -> Result<NodeInfo, NodeError> {
        let mut specs = self.planned();
        if specs.len() >= MAX_NODES {
            return Err(NodeError::TooMany);
        }
        specs.push(spec);
        let in_use = self.config.port_in_use.clone();
        nodes::add_missing_ports(&mut specs, &|role, port| in_use(role, port).is_some());
        nodes::check_list(&specs).map_err(|err| NodeError::Failed(err.to_string()))?;
        let spec = specs.pop().expect("the node was pushed above");
        self.check_not_deleting(&spec)?;
        self.add(spec, true).await
    }

    /// Adds the planned node `spec`, whose data folder was checked. `kept`: its folder may hold
    /// a chain, so it is prepared as at a start and never removed, unless follow mode makes the
    /// node, which it does only where no folder is ([`crate::follow::plan`]).
    async fn add(&mut self, spec: NodeSpec, kept: bool) -> Result<NodeInfo, NodeError> {
        if self.closed {
            return Err(NodeError::Closed);
        }
        // A folder left by a failed add would keep follow mode from ever making the node.
        let made = !kept || spec.followed;
        let specs = self.specs();
        // The folder is new unless `kept`: a removed node's folder keeps its id from being
        // planned. Created, and the node's runtime with it, before the list
        // is saved; both go again if either of the next steps fails, so the
        // list on disk never has a node the registry does not run. A folder
        // left half made would keep the id from being planned again.
        let files = spec.paths(&self.config.paths);
        let keys = spec.managed_keys(&self.config.paths);
        let created = files.clone();
        let (paths, prepared) = (self.config.paths.clone(), spec.clone());
        blocking(move || {
            if kept {
                runtime::prepare_files(&paths, &prepared);
                return Ok(());
            }
            let made = created
                .ensure_dirs()
                .and_then(|()| config::ensure(&created, &keys).map_err(io::Error::other));
            if made.is_err() {
                let _ = std::fs::remove_dir_all(created.data_dir());
            }
            made.map(drop)
        })
        .await
        .map_err(|err| NodeError::Failed(format!("could not create the node's files: {err}")))?;
        let folder = files.data_dir().to_path_buf();
        let runtime = match self.new_runtime(spec.clone()) {
            Ok(runtime) => runtime,
            Err(err) => {
                if made {
                    let _ = remove_folder(folder).await;
                }
                return Err(NodeError::Failed(format!(
                    "could not start the node's supervisor: {err}"
                )));
            }
        };
        let mut next = specs;
        next.push(spec);
        if let Err(err) = self.save(next).await {
            // The supervisor closes the node's log file before it answers,
            // unless the disk stalls, and Windows (or a virus scan of the new
            // files) keeps a folder with an open file: `remove_folder` retries
            // meanwhile.
            let _ = runtime.handle.supervisor.shutdown().await;
            if made {
                let _ = remove_folder(folder).await;
            }
            return Err(err);
        }
        let info = runtime.handle.info();
        tracing::info!(node = %info.id, name = %info.name, "added a node");
        self.nodes.push(runtime);
        self.publish();
        Ok(info)
    }

    async fn update(
        &mut self,
        id: &NodeId,
        update: NodeUpdate,
        checked_for: Option<NodeKind>,
    ) -> Result<NodeInfo, NodeError> {
        if self.closed {
            return Err(NodeError::Closed);
        }
        let index = self.index_of(id)?;
        let runtime = &self.nodes[index];
        if runtime.removing {
            return Err(NodeError::Failed("the node is being removed".into()));
        }
        let current = runtime.spec.borrow().clone();
        if let Some(program) = update.program.as_ref().filter(|p| **p != current.program) {
            if let Some(checked) = checked_for
                && checked != current.kind
            {
                return Err(NodeError::ProgramRefused(format!(
                    "this node runs {}, not {}",
                    current.kind.program(),
                    checked.program()
                )));
            }
            if matches!(program, NodeProgram::File { .. }) && checked_for != Some(current.kind) {
                return Err(NodeError::Failed(
                    "the node changed while its program was being checked; try again".into(),
                ));
            }
        }
        let others: Vec<NodeSpec> = self
            .planned()
            .into_iter()
            .filter(|spec| &spec.id != id)
            .collect();
        let rename = !self.settings.current().first_run_done;
        // Only the ports the node's own running zebrad actually bound at spawn are exempted,
        // and only for matching protocol; when stopped or failed, every port is probed.
        let held: Vec<NodePort> = if runtime.handle.supervisor.status().phase.is_settled() {
            Vec::new()
        } else {
            runtime.launched.borrow().clone()
        };
        let in_use = &*self.config.port_in_use;
        let probe = |role: PortRole, port: u16| in_use(role, port).is_some();
        let next = nodes::plan_update_holding(&current, &update, &others, rename, &held, &probe)
            .map_err(|err| self.port_cause(err))?;
        if next == current {
            return Ok(runtime.handle.info());
        }
        let new_keys =
            next.managed_keys(&self.config.paths) != current.managed_keys(&self.config.paths);
        // The managed keys are written now only while no spawn can begin: zebrad stopped or
        // failed, with every start permit held until the change is saved, as for a new data
        // folder. A running zebrad keeps the network it started on, so a new network waits for
        // that. New ports on a node that runs or starts are written by its next spawn, which
        // checks and records the ports it writes: a spawn meanwhile cannot pair this file with
        // the ports of the spec before it ([`runtime::spawn`]).
        let gates = &runtime.handle.gates;
        // Under the node's config permit whenever managed keys change, so an edit cannot
        // race `apply_config` or leave `zebrad.toml` behind the saved spec.
        let config_permit = if new_keys {
            Some(gates.try_config_permit().map_err(NodeError::Failed)?)
        } else {
            None
        };
        let data = if next.network != current.network {
            Some(gates.data_change_permit().map_err(NodeError::Failed)?)
        } else if new_keys {
            gates.data_change_permit().ok()
        } else {
            None
        };
        let wrote_keys = if new_keys && data.is_some() {
            let files = next.paths(&self.config.paths);
            let keys = next.managed_keys(&self.config.paths);
            blocking(move || config::ensure(&files, &keys).map_err(io::Error::other))
                .await
                .map_err(|err| {
                    NodeError::Failed(format!("zebrad.toml could not be updated: {err}"))
                })?;
            true
        } else {
            false
        };
        let mut specs = self.specs();
        specs[index] = next.clone();
        if let Err(err) = self.save(specs).await {
            if wrote_keys {
                self.restore_keys(&current).await;
            }
            drop(config_permit);
            return Err(err);
        }
        let runtime = &mut self.nodes[index];
        runtime.spec.send_replace(next.clone());
        if next.network != current.network {
            // Another chain: its sync is timed from its own first start, as after a deletion of
            // the node's data. The record is under the id the Alerts task saw.
            forget_alerts(
                self.config.alerts.as_ref(),
                Forget::Data(current.id.clone()),
            );
        }
        if next.id != current.id {
            // The first run gave the node its network's id: a new handle.
            runtime.handle.id = next.id.clone();
            runtime.handle.serial = self.next_serial;
            self.next_serial += 1;
            // About the node, under the id its log is found by now.
            tracing::info!(node = %next.id, from = %current.id, "the first node takes its network's id");
        }
        // A release already verified on disk is armed right away so a crash restart uses it too;
        // an uncached release waits for the node's next start to download it.
        let arm_now = match &next.program {
            NodeProgram::Release { tag } => {
                #[cfg(target_os = "linux")]
                {
                    self.config
                        .releases
                        .as_ref()
                        .is_some_and(|r| r.cached(next.kind, tag).is_some())
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = tag;
                    false
                }
            }
            _ => true,
        };
        if next.program != current.program
            && arm_now
            && let Err(err) = self.nodes[index].handle.set_program(true).await
        {
            tracing::warn!(node = %next.id, %err, "the new program waits for the next start");
        }
        let info = self.nodes[index].handle.info();
        tracing::info!(node = %info.id, "changed a node");
        if (next.from_file, next.followed) != (current.from_file, current.followed) {
            tracing::info!(node = %info.id, "the config file names the node: follow mode no longer touches it");
        }
        self.publish();
        Ok(info)
    }

    async fn set_data_dir(
        &mut self,
        id: &NodeId,
        dir: Option<String>,
    ) -> Result<NodeInfo, NodeError> {
        if self.closed {
            return Err(NodeError::Closed);
        }
        let index = self.index_of(id)?;
        let current = self.nodes[index].spec.borrow().clone();
        let next = NodeSpec {
            data_dir: dir,
            ..current.clone()
        };
        nodes::check_data_dir(&next, &self.planned(), &self.config.paths)?;
        self.check_not_deleting(&next)?;
        let specs = self.specs();
        let files = next.paths(&self.config.paths);
        let keys = next.managed_keys(&self.config.paths);
        blocking(move || config::ensure(&files, &keys).map_err(io::Error::other))
            .await
            .map_err(|err| {
                NodeError::Failed(format!(
                    "the data folder was not saved: zebrad.toml could not be updated: {err}"
                ))
            })?;
        let mut specs = specs;
        specs[index] = next.clone();
        if let Err(err) = self.save(specs).await {
            self.restore_keys(&current).await;
            return Err(err);
        }
        self.nodes[index].spec.send_replace(next);
        let info = self.nodes[index].handle.info();
        tracing::info!(node = %info.id, data_dir = %info.data_dir, "data folder chosen");
        self.publish();
        Ok(info)
    }

    /// Refuses a data folder that reaches the files a removal is deleting
    /// ([`nodes::data_dir_clash`]).
    fn check_not_deleting(&self, node: &NodeSpec) -> Result<(), NodeError> {
        let deleting = self.deleting.iter().map(|(_, spec)| spec);
        match nodes::data_dir_clash(node, deleting, &self.config.paths, &Path::to_path_buf) {
            Some(removed) => Err(NodeError::DataDirDeleting {
                dir: node.data_dir(&self.config.paths).display().to_string(),
                holder: removed.name.clone(),
            }),
            None => Ok(()),
        }
    }

    /// Writes the managed keys of `spec`, the node as the list keeps it, back
    /// into its `zebrad.toml` after a change written there could not be
    /// saved to the list: zebrad then starts as Zeal reports it. A failure is
    /// logged; the next launch writes them again.
    async fn restore_keys(&self, spec: &NodeSpec) {
        let files = spec.paths(&self.config.paths);
        let keys = spec.managed_keys(&self.config.paths);
        if let Err(err) =
            blocking(move || config::ensure(&files, &keys).map_err(io::Error::other)).await
        {
            tracing::warn!(
                node = %spec.id,
                %err,
                "zebrad.toml keeps a change the node list could not save, until Zeal opens again"
            );
        }
    }

    /// Saves that Zeal sets the node's `network.cache_dir` from now on.
    async fn own_peer_cache(&mut self, id: &NodeId) -> Result<(), NodeError> {
        if self.closed {
            return Err(NodeError::Closed);
        }
        let index = self.index_of(id)?;
        let current = self.nodes[index].spec.borrow().clone();
        if current.peer_cache == PeerCache::Own {
            return Ok(());
        }
        let next = NodeSpec {
            peer_cache: PeerCache::Own,
            ..current
        };
        let mut specs = self.specs();
        specs[index] = next.clone();
        self.save(specs).await?;
        self.nodes[index].spec.send_replace(next);
        tracing::info!(node = %id, "the node keeps its peers in its own folder");
        self.publish();
        Ok(())
    }

    fn begin_remove(&mut self, id: &NodeId, delete_data: bool, reply: Reply<u64>) {
        let index = match self.index_of(id) {
            Ok(index) if !self.closed => index,
            Ok(_) => {
                let _ = reply.send(Err(NodeError::Closed));
                return;
            }
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };
        if self.nodes[index].removing {
            let _ = reply.send(Err(NodeError::Failed("the node is being removed".into())));
            return;
        }
        // A follow pass may ask after a reload gave its node to the file.
        if delete_data && self.nodes[index].spec.borrow().from_file {
            let why = "the config file names the node: its data stays".into();
            let _ = reply.send(Err(NodeError::Failed(why)));
            return;
        }
        // A node must stay: another one that is not being removed as well.
        let others_stay = self
            .nodes
            .iter()
            .enumerate()
            .any(|(other, runtime)| other != index && !runtime.removing);
        if !others_stay && self.config.keep_one {
            let name = self.nodes[index].spec.borrow().name.clone();
            let _ = reply.send(Err(NodeError::LastNode(name)));
            return;
        }
        let runtime = &mut self.nodes[index];
        // No start may begin from here on and no configuration change be
        // applied: the permits go with the removal.
        let permits = runtime
            .handle
            .gates
            .block_starts()
            .and_then(|starts| Ok((starts, runtime.handle.gates.try_config_permit()?)));
        let permits = match permits {
            Ok(permits) => permits,
            Err(err) => {
                let _ = reply.send(Err(NodeError::Failed(err)));
                return;
            }
        };
        runtime.removing = true;
        let handle = runtime.handle.clone();
        let events = self.events_tx.clone();
        // What the removal logs is about the node.
        let span = tracing::info_span!("node", node = %handle.id);
        tokio::spawn(
            async move {
                let serial = handle.serial;
                let result = stop_for_removal(&handle).await;
                let _ = events
                    .send(Event::Stopped {
                        serial,
                        delete_data,
                        result,
                        permits,
                        reply,
                    })
                    .await;
            }
            .instrument(span),
        );
    }

    /// Once a removal stopped its node: the node leaves the list, which is
    /// saved, and its runtime goes; only then are its files deleted, in a
    /// task. A quit during a long deletion so never leaves the node listed
    /// with part of its state gone (a folder left behind keeps its id from a
    /// new node, as kept data does). Until the task reports back, the node's
    /// folders are in `deleting`, out of reach of a new or moved node. The
    /// permits go with that task, so no start can begin before the node's
    /// supervisor has ended.
    async fn finish_remove(
        &mut self,
        serial: u64,
        delete_data: bool,
        result: Result<(), NodeError>,
        permits: RemovalPermits,
        reply: Reply<u64>,
    ) {
        if self.closed {
            let _ = reply.send(Err(NodeError::Closed));
            return;
        }
        let Some(index) = self.nodes.iter().position(|r| r.handle.serial == serial) else {
            let _ = reply.send(Err(NodeError::Closed));
            return;
        };
        if let Err(err) = result {
            // The node stays, stopped, with its data.
            self.nodes[index].removing = false;
            let _ = reply.send(Err(err));
            return;
        }
        // The chain state goes in `deleting.json` before the node leaves the list: a quit
        // during its deletion leaves its trash where no listed node may name it.
        let trash_id = self.next_trash;
        if delete_data {
            let node = &self.nodes[index].handle;
            self.next_trash += 1;
            self.trash.push(trash::Trash {
                state: node.state_dir(),
                roots: node.data_roots(),
                id: trash_id,
            });
            if let Err(err) = trash::save(&self.config.paths, &self.trash).await {
                self.trash.pop();
                self.nodes[index].removing = false;
                let why = format!("could not note the deletion in deleting.json: {err}");
                let _ = reply.send(Err(NodeError::Failed(why)));
                return;
            }
        }
        let mut specs = self.specs();
        let spec = specs.remove(index);
        if let Err(err) = self.save(specs).await {
            self.nodes[index].removing = false;
            if delete_data {
                self.forget_trash(&[trash_id]).await;
            }
            let _ = reply.send(Err(err));
            return;
        }
        let runtime = self.nodes.remove(index);
        tracing::info!(node = %spec.id, delete_data, "removed a node");
        forget_alerts(self.config.alerts.as_ref(), Forget::Node(spec.id.clone()));
        if delete_data {
            self.deleting.push((serial, spec.clone()));
        }
        self.publish();
        let sizes = self.config.sizes.clone();
        let recorder = self.config.recorder.clone();
        let nodes_dir = self.config.paths.nodes_dir();
        let other_states: Vec<PathBuf> = self
            .nodes
            .iter()
            .flat_map(|other| {
                let mut paths = vec![other.handle.state_dir()];
                if other.spec.borrow().layout == NodeLayout::Folder {
                    paths.push(other.handle.paths.data_dir().to_path_buf());
                }
                paths
            })
            .collect();
        let events = self.events_tx.clone();
        let span = tracing::info_span!("node", node = %spec.id);
        tokio::spawn(
            async move {
                // The supervisor closes the node's log file before it answers
                // the shutdown; only then can the rest of its own folder go
                // (Windows keeps open files).
                let _ = runtime.handle.supervisor.shutdown().await;
                if delete_data {
                    let result = delete_files(
                        &runtime.handle,
                        &spec,
                        &nodes_dir,
                        &other_states,
                        &sizes,
                        recorder.as_ref(),
                    )
                    .await;
                    drop(permits);
                    // The actor frees the folders, then answers.
                    let _ = events
                        .send(Event::Deleted {
                            serial,
                            trash: trash_id,
                            result,
                            reply,
                        })
                        .await;
                } else {
                    drop(permits);
                    let _ = reply.send(Ok(0));
                }
            }
            .instrument(span),
        );
    }

    /// Stops every node and ends its runtime, in a task; `reply` hears when
    /// all are done.
    fn shutdown_all(&mut self, reply: Option<oneshot::Sender<()>>) {
        self.closed = true;
        let nodes: Vec<NodeHandle> = self.nodes.iter().map(|r| r.handle.clone()).collect();
        tokio::spawn(async move {
            let mut shutdowns = JoinSet::new();
            for node in nodes {
                shutdowns.spawn(async move { node.supervisor.shutdown().await });
            }
            while shutdowns.join_next().await.is_some() {}
            if let Some(reply) = reply {
                let _ = reply.send(());
            }
        });
    }
}

/// Stops `node` for its removal. Refused while a zebrad from an earlier
/// launcher run is still running for the node.
async fn stop_for_removal(node: &NodeHandle) -> Result<(), NodeError> {
    node.supervisor
        .stop()
        .await
        .map_err(|err| NodeError::Failed(err.to_string()))?;
    // The supervisor removes the pid file when its own run ends, so a live
    // zebrad there is one an earlier launcher run left behind, which only a
    // start would have met. Removing the node would leave it running on the
    // node's ports and files, with nothing left to find it again.
    let pidfile = node.paths.pidfile();
    if let Some(stale) = blocking(move || pidfile::check(&pidfile))
        .await
        .map_err(|err| NodeError::Failed(format!("could not read the pid file: {err}")))?
    {
        let program = node.spec().kind.program();
        return Err(NodeError::Failed(format!(
            "a {program} from an earlier launcher run is still running (pid {}): stop it, or start \
             the node and let Zeal stop it, then remove the node",
            stale.pid
        )));
    }
    Ok(())
}

/// Deletes the files of `node`, which has left the list: its chain state
/// with [`firstrun::delete_node_data`]'s rules (only a `state` folder inside
/// the launcher's data directory or the node's data folder), then its stored
/// history, which the Recorder on `recorder` forgets first so it writes none
/// of it again, then, for a node in a folder of its own under `nodes_dir`,
/// the rest of that folder. For the first node, whose data folder is the
/// launcher's own and stays, the history goes on its own
/// ([`forget_history`]). Returns the bytes freed as far as they are known;
/// what could not be deleted is named in the error, and the rest stays. A
/// deletion of the state that fails once it moved the state aside still
/// forgets the history ([`forget_if_moved_aside`]).
async fn delete_files(
    node: &NodeHandle,
    spec: &NodeSpec,
    nodes_dir: &Path,
    other_states: &[PathBuf],
    sizes: &Arc<SizeCache>,
    recorder: Option<&RecorderSender>,
) -> Result<u64, NodeError> {
    let left_behind = |path: &Path, err: io::Error| {
        tracing::warn!(%err, path = %path.display(), "could not delete a removed node's files");
        NodeError::LeftBehind {
            name: spec.name.clone(),
            path: path.display().to_string(),
            why: err.to_string(),
        }
    };
    let state = node.state_dir();
    let roots = node.data_roots();
    let forbidden = node.forbidden_data_roots();
    let other_states = other_states.to_vec();
    let sizes = sizes.clone();
    let target = state.clone();
    let deleted = blocking(move || {
        let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
        let forbidden: Vec<&Path> = forbidden.iter().map(PathBuf::as_path).collect();
        let other_states: Vec<&Path> = other_states.iter().map(PathBuf::as_path).collect();
        firstrun::delete_node_data_excluding(&target, &roots, &forbidden, &other_states, &sizes)
    })
    .await;
    let freed = match deleted {
        Ok(freed) => freed,
        Err(err) => {
            // Once the state was moved aside, the rest is in the trash. Until
            // then (a leftover of an earlier deletion that cannot be removed
            // stops it before the state is touched) the whole state stays.
            let trash = firstrun::trash_dir(&state);
            let left = if forget_if_moved_aside(&state, recorder, &node.paths).await
                && std::fs::symlink_metadata(&trash).is_ok()
            {
                trash
            } else {
                state.clone()
            };
            return Err(left_behind(&left, err));
        }
    };
    let folder = node.paths.data_dir();
    if spec.layout == NodeLayout::Folder && folder.starts_with(nodes_dir) {
        // What the Recorder could not delete goes with the folder.
        if let Some(recorder) = recorder {
            recorder::forget(recorder, SeriesFiles::node(&node.paths)).await;
        }
        remove_folder(folder.to_path_buf())
            .await
            .map_err(|err| left_behind(folder, err))?;
    } else {
        forget_history(recorder, &node.paths)
            .await
            .map_err(|(path, err)| left_behind(&path, err))?;
    }
    Ok(freed)
}

/// After a deletion of the chain state `state` failed: whether it had moved
/// the state aside ([`firstrun::trash_dir`]) first. The chain is gone then,
/// though the rest of it waits in the trash, and zebrad makes a new one at its
/// next start, so the node's history is forgotten all the same
/// ([`forget_history`]), as after a deletion that ended. What of the history
/// cannot be deleted is logged: the deletion's own error is the one reported.
/// A state whose data folder is missing too (its disk unplugged) was not
/// moved aside: the chain is still on that disk, and the history stays.
async fn forget_if_moved_aside(
    state: &Path,
    recorder: Option<&RecorderSender>,
    paths: &NodePaths,
) -> bool {
    let target = state.to_path_buf();
    let moved = blocking(move || {
        Ok(matches!(
            std::fs::symlink_metadata(&target),
            Err(err) if err.kind() == io::ErrorKind::NotFound
        ) && target.parent().is_some_and(Path::exists))
    })
    .await
    // The check panicked: the state may still be there.
    .unwrap_or(false);
    if moved && let Err((path, err)) = forget_history(recorder, paths).await {
        tracing::warn!(
            %err,
            path = %path.display(),
            "the chain state was moved aside to be deleted, but its history could not be deleted"
        );
    }
    moved
}

/// Has the Alerts task on `alerts` forget what `forget` names: the node's next start is a
/// first start.
fn forget_alerts(alerts: Option<&mpsc::Sender<Forget>>, forget: Forget) {
    if let Some(Err(err)) = alerts.map(|alerts| alerts.try_send(forget)) {
        let why = err.to_string();
        let forget = err.into_inner();
        tracing::warn!(%why, ?forget, "the alerts task did not take a node to forget");
    }
}

/// Has the history Recorder on `recorder` forget a node's history: it deletes
/// the files ([`recorder::forget`]) and drops the base its rows count from,
/// so it writes none of the history again, and a node still listed counts
/// from 0. Without a Recorder, or when it does not answer or cannot delete
/// them, the files are deleted here ([`remove_history`]), which retries for a
/// moment. Returns the path that could not be deleted with its error.
async fn forget_history(
    recorder: Option<&RecorderSender>,
    paths: &NodePaths,
) -> Result<(), (PathBuf, io::Error)> {
    if let Some(recorder) = recorder {
        match recorder::forget(recorder, SeriesFiles::node(paths)).await {
            Some(Ok(())) => return Ok(()),
            Some(Err(_)) => {}
            None => tracing::warn!(
                "the history recorder did not answer; the node's history files are deleted without it"
            ),
        }
    }
    remove_history(paths).await
}

/// Deletes a node's stored history ([`NodePaths::history_dir`],
/// [`NodePaths::node_json`] and [`NodePaths::runs_jsonl`]) when its data
/// folder stays, as the first node's does: it is the launcher's own data
/// folder. Otherwise the history would stay there for good, outside any
/// series the Recorder prunes, and a first node made again later would
/// count on from the removed one's. Returns the path that could not be
/// deleted with its error.
async fn remove_history(paths: &NodePaths) -> Result<(), (PathBuf, io::Error)> {
    for file in [paths.node_json(), paths.runs_jsonl()] {
        let target = file.clone();
        blocking(move || crate::fsutil::remove_if_exists(&target))
            .await
            .map_err(|err| (file, err))?;
    }
    let dir = paths.history_dir();
    remove_folder(dir.clone()).await.map_err(|err| (dir, err))
}

/// Deletes, in a blocking task off the launch, what chain state deletions
/// that a quit, a crash or a locked file cut short left in `state.deleting`
/// folders ([`firstrun::empty_state_trash`]): next to each node's state,
/// within the node's [`NodeHandle::data_roots`], and next to the states of
/// the nodes that are no longer listed (the launcher's own and every folder
/// under the nodes folder), within the launcher's data folder only. The rest
/// of a state can be hundreds of GB that nothing else would name or delete.
/// So are the states `deleting.json` names (`trash`), within the roots it
/// keeps for each: those of removed nodes in data folders of their own
/// choosing; the actor hears which of them were emptied (`events`). One
/// whose data folder is missing was not: like a deletion, the sweep cannot
/// tell an unplugged disk from an empty trash, so it waits for a launch
/// that finds the folder. A data folder that is itself a mount point is an
/// empty folder while unmounted, so that one is not caught.
/// What cannot be deleted is logged and waits for the next launch.
fn sweep_trash(
    paths: &Paths,
    nodes: &[Runtime],
    trash: Vec<trash::Trash>,
    events: mpsc::Sender<Event>,
) {
    let mut states: Vec<(PathBuf, Vec<PathBuf>)> = nodes
        .iter()
        .map(|runtime| (runtime.handle.state_dir(), runtime.handle.data_roots()))
        .collect();
    let data_dir = paths.data_dir().to_path_buf();
    let launcher_state = paths.launcher_node().data_dir().join("state");
    let nodes_dir = paths.nodes_dir();
    let span = tracing::info_span!("trash");
    tokio::task::spawn_blocking(move || {
        let _span = span.enter();
        let folders = match std::fs::read_dir(&nodes_dir) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path())
                .collect(),
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(%err, dir = %nodes_dir.display(), "could not list the nodes' folders");
                }
                Vec::new()
            }
        };
        for state in
            std::iter::once(launcher_state).chain(folders.into_iter().map(|f| f.join("state")))
        {
            if !states.iter().any(|(listed, _)| *listed == state) {
                states.push((state, vec![data_dir.clone()]));
            }
        }
        let noted = trash
            .into_iter()
            .map(|entry| (entry.state, entry.roots, Some(entry.id)));
        let mut swept = Vec::new();
        for (state, roots, id) in states.into_iter().map(|(s, r)| (s, r, None)).chain(noted) {
            let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
            match firstrun::empty_state_trash(&state, &roots) {
                // A removal whose data folder is missing (its disk unplugged, or the mount
                // it is in not mounted) keeps its entry: its trash is still on that disk.
                Ok(()) if id.is_some() && !state.parent().is_some_and(Path::exists) => {}
                Ok(()) => swept.extend(id),
                Err(err) => tracing::warn!(
                    %err,
                    dir = %firstrun::trash_dir(&state).display(),
                    "could not delete what an earlier deletion left"
                ),
            }
        }
        // An actor that ended keeps the entries for the next launch.
        let _ = events.blocking_send(Event::Swept(swept));
    });
}

/// Removes a node's own folder, of a removed node or of one whose add failed,
/// or a removed first node's history folder, retrying for a moment while a
/// file in it is still being closed.
async fn remove_folder(folder: PathBuf) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        let target = folder.clone();
        match blocking(move || match std::fs::remove_dir_all(&target) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        })
        .await
        {
            Err(_) if attempt < 9 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            result => return result,
        }
    }
}

/// Runs blocking file work off the async runtime, in the caller's tracing
/// span.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || span.in_scope(f))
        .await
        .map_err(io::Error::other)?
}

mod trash;

#[cfg(test)]
mod tests {
    use launcher_types::ExitClass;

    use super::*;

    #[test]
    fn the_herds_phase_is_running_while_any_node_is_and_halted_when_one_is() {
        let backoff = Phase::Backoff {
            until: std::time::SystemTime::UNIX_EPOCH,
            crashes: 1,
        };
        let halted = Phase::Failed {
            class: ExitClass::EosHalt,
        };
        let failed = Phase::Failed {
            class: ExitClass::ConfigError,
        };
        assert_eq!(herd_phase([]), Phase::Stopped);
        assert_eq!(herd_phase([&Phase::Stopped, &failed]), Phase::Stopped);
        assert_eq!(
            herd_phase([&Phase::Stopped, &Phase::Starting]),
            Phase::Running
        );
        assert_eq!(herd_phase([&backoff]), Phase::Running);
        assert_eq!(herd_phase([&Phase::Stopping]), Phase::Stopped);
        assert_eq!(herd_phase([&Phase::Running, &halted]), halted);
    }

    fn stats(version: &str, eos_in_days: Option<u64>) -> NodeStats {
        let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        NodeStats {
            best: None,
            height: 1,
            estimated_height: 1,
            verification_progress: 1.0,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: version.into(),
            warning: None,
            ready: None,
            eos: eos_in_days.map(|days| launcher_types::EosInfo {
                block_height: 9,
                estimated_time: now + Duration::from_secs(days * 86_400),
            }),
            updated_at: now,
        }
    }

    #[test]
    fn the_updater_reads_the_end_of_support_that_comes_first() {
        // A stopped node first, a nightly node with a late end of support,
        // a node with none reported yet, and a stable node whose comes first.
        let (_stopped, stopped) = watch::channel(None);
        let (nightly_tx, nightly) = watch::channel(Some(stats("nightly", Some(90))));
        let (_unknown, unknown) = watch::channel(Some(stats("unknown", None)));
        let (_stable, stable) = watch::channel(Some(stats("stable", Some(3))));
        let earliest = earliest_eos(&[stopped.clone(), nightly.clone(), unknown.clone(), stable]);
        assert_eq!(earliest, Some(stats("stable", Some(3))));
        // Without an end of support anywhere, a node's statistics still come.
        let earliest = earliest_eos(&[stopped.clone(), unknown.clone()]);
        assert_eq!(earliest, Some(stats("unknown", None)));
        assert_eq!(earliest_eos(&[stopped]), None);
        // A node whose monitor ended reports none.
        drop(nightly_tx);
        assert_eq!(earliest_eos(&[nightly]), None);
        assert_eq!(earliest_eos(&[]), None);
    }
}
