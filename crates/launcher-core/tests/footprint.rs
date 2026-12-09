//! Zeal's own footprint while it runs four fake zebrads, wired the way the app's `start`
//! (`src-tauri/src/lib.rs`) wires them: the registry with production intervals, the
//! computer's sampler, the history recorder and the herd, plus a model of
//! `src-tauri/src/bridge.rs` and of the UI's calls to it, which serializes every event, tick
//! and log batch the bridge would send, and every reply to the Dashboard's asks (the shown
//! node's peer list every 15 s, its series of the stored history every 30 s), and counts them.
//! The window is shown for the first half of the measured time and hidden for the second. This
//! test process stands in for Zeal's backend: its CPU, memory, threads and I/O are the
//! figures, the recorder's history files included, and the nodes are its children.
//!
//! Besides the figures, the run checks the footprint targets that depend only on Zeal's
//! cadence ([`targets`]: requests to each node in each half, the peer list only for the node
//! on screen, ticks while shown, nothing while hidden, log file writes), that Zeal's own row
//! agrees with `getrusage`, and that each node's request counter agrees with what its fake
//! received. CPU and memory are reported, not checked: they depend on the host.
//!
//! Linux only, and ignored by default: it runs for minutes. docs/DEVELOPMENT.md (Footprint)
//! says how to run it, which variables it reads and what it reports.

#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use launcher_core::{
    herd::{self, HerdConfig, HerdHandle},
    nodes::NodeSpec,
    paths::Paths,
    recorder::{self, MACHINE, RecorderConfig, RecorderHandle, Sources},
    registry::{self, LogTurn, NodeHandle, NodeSummary, RegistryConfig, RegistryHandle},
    resources::MachineSampler,
    rpc::RpcClient,
    settings::SettingsStore,
    stream::{pump_logs, throttle},
    supervisor::StartOptions,
    tick::{TICK_INTERVAL, TickBuilder, Visibility, emit_every},
};
use launcher_types::{
    LogLine, MachineResources, Network, NodeDraft, NodeEvent, NodeId, NodeInfo, NodeKind, NodePort,
    NodeProgram, NodeResources, Phase, PortRole, Status, at_tip, events,
    history::{SeriesKind, Span},
};
use nix::sys::{
    resource::{UsageWho, getrusage},
    time::TimeValLike as _,
};
use serde::Serialize;
use serde_json::json;
use tokio::{sync::watch, task::JoinHandle, time::MissedTickBehavior};
use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    subscriber::Interest,
};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

#[path = "support/helpers.rs"]
mod support;
use support::{fake_zebrad, within_limit};

/// The fake nodes, all on Mainnet, so the herd compares them.
const FAKES: usize = 4;
/// Time for the first polls, reads and log replays before the window opens.
const WARM_UP: Duration = Duration::from_secs(15);
/// The window when `ZEAL_FOOTPRINT_SECS` is not set.
const DEFAULT_SECS: u64 = 180;
const START_LIMIT: Duration = Duration::from_secs(120);
const STOP_LIMIT: Duration = Duration::from_secs(90);
const CALL_LIMIT: Duration = Duration::from_secs(10);
/// The id of the real zebrad that `ZEAL_FOOTPRINT_ZEBRAD` adds.
const REAL_ID: &str = "real-zebrad";
/// The bridge's herd throttle (`HERD_INTERVAL` in `src-tauri/src/bridge.rs`). The log batching,
/// the throttle itself and the tick loop are the app's own, from `launcher_core::stream` and
/// `launcher_core::tick`.
const HERD_INTERVAL: Duration = Duration::from_secs(1);
/// The name of each node's log-file writer thread (`crates/launcher-core/src/logfile.rs`):
/// its write syscalls are the log files', counted apart from the sockets' and the wakeups'.
const LOG_WRITER: &str = "zebrad-log-writer";
/// The name of the history Recorder's thread (`crates/launcher-core/src/recorder.rs`): what it
/// writes to storage is the history files', counted apart.
const RECORDER: &str = "zeal-recorder";
/// How much of a thread's name `/proc/<pid>/task/<tid>/comm` shows: 16 bytes with the NUL.
const COMM_LEN: usize = 15;
/// The log-file writer's buffer (`BUFFER` in `crates/launcher-core/src/logfile.rs`): one that
/// fills goes to disk by itself, on top of the one write a second.
const LOG_BUFFER: u64 = 64 * 1024;
/// The keys of `fakegetcallcounts`, in the report's order.
const REQUEST_KEYS: [&str; 9] = [
    "getblockchaininfo",
    "getinfo",
    "getmempoolinfo",
    "getpeerinfo",
    "getdeprecationinfo",
    "getblockhash",
    "metrics",
    "unauthorized",
    "unknown",
];
/// The most requests a minute Zeal may send a node that syncs, and one at the tip.
const SYNCING_REQUESTS: f64 = 16.0;
const SYNCED_REQUESTS: f64 = 11.0;
/// The kinds of request a node gets on a schedule (the tip, `getinfo`, `getmempoolinfo`, end of
/// support and `/metrics`): one of each may fall on either edge of a window, so a window may
/// hold one more of each than its length allows. The node on screen gets one kind more while
/// shown, its peer list.
const REQUEST_KINDS: f64 = 5.0;
/// How many of a node's requests may be in flight as a snapshot reads them, counted by Zeal as
/// they leave and by the fake as they arrive: one of each kind, the peer list included.
const IN_FLIGHT: u64 = 6;
/// How often the Dashboard asks for the shown node's peer list (`PEERS_INTERVAL` in
/// `ui/src/pages/dashboard.rs`), and for its series of the stored history (`SERIES_INTERVAL` in
/// `ui/src/series.rs`).
const PEERS_INTERVAL: Duration = Duration::from_secs(15);
const SERIES_INTERVAL: Duration = Duration::from_secs(30);
/// The series the Dashboard draws (`KINDS` in `ui/src/series.rs`), a `get_series` each; CPU and
/// memory with the computer's.
const SERIES_KINDS: [SeriesKind; 7] = [
    SeriesKind::CpuCores,
    SeriesKind::Memory,
    SeriesKind::ReadRate,
    SeriesKind::WriteRate,
    SeriesKind::Height,
    SeriesKind::Behind,
    SeriesKind::Peers,
];
/// The span the Dashboard's default range, the last hour, reads (`span_of` in
/// `ui/src/series.rs`).
const SERIES_SPAN: Span = Span::H1;
/// How far Zeal's own row may be from `getrusage(RUSAGE_SELF)`, as a share of the latter, on
/// top of what the two readings' rounding and timing allow ([`CPU_SLACK_TICKS`],
/// [`WRITTEN_SLACK`]), which a short or quiet window would otherwise fail on.
const ROW_TOLERANCE: f64 = 0.10;
/// The clock ticks the row's CPU may be off `getrusage`'s besides [`ROW_TOLERANCE`]: the row
/// adds `utime` and `stime` from `/proc/self/stat`, each cut to a whole tick, so at each end of
/// the window it reads up to two ticks low, where `getrusage` counts microseconds.
const CPU_SLACK_TICKS: f64 = 2.0;
/// The bytes the row's written count may be off `getrusage`'s besides [`ROW_TOLERANCE`]: one
/// log-file buffer whose pages are dirtied between the hub's read of `/proc/self/io` and
/// `getrusage`, at either end of the window.
const WRITTEN_SLACK: u64 = LOG_BUFFER;
/// The rows a history series stores a day: 8,640 of 10 s, 1,440 of 1 min and 144 of 10 min.
const ROWS_A_DAY: f64 = 10_224.0;
/// The history's tier files (`crates/launcher-core/src/recorder/store.rs`) start with one of
/// these; `node.json` and `runs.jsonl` share Zeal's and the computer's folders.
const TIER_PREFIXES: [&str; 3] = ["10s-", "1m-", "10m-"];

#[test]
#[ignore = "runs for minutes: see docs/DEVELOPMENT.md, Footprint"]
fn footprint_of_four_fake_nodes() {
    // The hub's read times come from its debug events, so the subscriber is in place before
    // the hub starts.
    let reads = TreeReads::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(reads.clone()))
        .expect("this test binary installs no other subscriber");
    // Tauri's async runtime: multi-threaded, a worker per logical CPU, every driver on.
    let runtime = tokio::runtime::Runtime::new().expect("a Tokio runtime can be built");
    runtime.block_on(measure(reads));
    runtime.shutdown_timeout(Duration::from_secs(10));
}

async fn measure(reads: TreeReads) {
    let secs = std::env::var("ZEAL_FOOTPRINT_SECS").map_or(DEFAULT_SECS, |secs| {
        secs.parse()
            .expect("ZEAL_FOOTPRINT_SECS is a whole number of seconds")
    });
    assert!(secs > 0, "ZEAL_FOOTPRINT_SECS is above 0");
    let real = std::env::var_os("ZEAL_FOOTPRINT_ZEBRAD").map(from_root);
    let fake_env = fake_env();

    let dir = tempfile::Builder::new()
        .prefix("footprint-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("a folder under the target's tmp");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("the launcher's folders");
    let settings = SettingsStore::open(&paths).expect("settings");
    let mut ports = free_ports(3 * (FAKES + usize::from(real.is_some()))).into_iter();
    let mut node_ports = || {
        [PortRole::P2p, PortRole::Rpc, PortRole::Metrics]
            .into_iter()
            .map(|role| NodePort {
                role,
                port: ports.next().expect("three ports for each node"),
            })
            .collect::<Vec<_>>()
    };
    within_limit(
        CALL_LIMIT,
        "saving the first node",
        settings.save_nodes(vec![NodeSpec {
            ports: node_ports(),
            ..NodeSpec::first(Network::Mainnet)
        }]),
    )
    .await
    .expect("the first node");
    within_limit(
        CALL_LIMIT,
        "finishing the first run",
        settings.update(|s| s.first_run_done = true),
    )
    .await
    .expect("first run done");

    let mut config = RegistryConfig::new(paths.clone(), fake_zebrad());
    let real_binary = real.clone();
    config.customize = Some(Arc::new(move |spec, supervisor| {
        if spec.id.as_str() == REAL_ID {
            if let Some(binary) = &real_binary {
                supervisor.command.binary = binary.clone();
            }
            return;
        }
        supervisor.command.env.extend(fake_env.iter().cloned());
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    let (recorder_tx, recorder_rx) = recorder::channel();
    config.recorder = Some(recorder_tx.clone());
    let registry = registry::spawn(config, settings.clone()).expect("the registry");
    // As `start` in src-tauri/src/lib.rs.
    let machine = MachineSampler::spawn(registry.watch_data_dirs());
    let recorder = recorder::spawn(
        RecorderConfig::new(paths.clone()),
        (recorder_tx, recorder_rx),
        Sources::of(&registry, machine.clone()),
    )
    .expect("the recorder's thread");
    let herd = herd::spawn(&registry, HerdConfig::default());
    let ipc = Arc::new(Ipc::default());
    // The window opens shown; the UI's `set_ui_visible` sets it.
    let visibility = Visibility::default();
    let (asks_idle_tx, mut asks_idle) = watch::channel(true);
    bridge(
        &ipc,
        &registry,
        machine,
        &herd,
        &recorder,
        &visibility,
        asks_idle_tx,
    );

    for i in 2..=FAKES {
        add(
            &registry,
            Network::Mainnet,
            &format!("Fake {i}"),
            None,
            node_ports(),
        )
        .await;
    }
    if real.is_some() {
        let id = NodeId::new(REAL_ID).expect("a valid id");
        add(
            &registry,
            Network::Testnet,
            "Real zebrad",
            Some(id),
            node_ports(),
        )
        .await;
    }
    let nodes = registry.nodes();
    let now = settings.current();
    for node in nodes.iter() {
        within_limit(
            START_LIMIT,
            &format!("starting {}", node.id),
            node.start(&now, StartOptions::default()),
        )
        .await
        .unwrap_or_else(|err| panic!("{} did not start: {err}", node.id));
        within_limit(
            START_LIMIT,
            &format!("{} reaching Running", node.id),
            node.supervisor.wait_until(|s| s.phase == Phase::Running),
        )
        .await
        .expect("the supervisor runs");
        let mut stats = node.stats.clone();
        within_limit(
            START_LIMIT,
            &format!("{}'s first statistics", node.id),
            stats.wait_for(Option::is_some),
        )
        .await
        .expect("the monitor runs");
    }
    let pids: Vec<Option<u32>> = nodes.iter().map(|n| n.supervisor.status().pid).collect();
    let mut series: Vec<PathBuf> = nodes.iter().map(|n| n.paths.history_dir()).collect();
    series.extend([paths.zeal_history_dir(), paths.machine_history_dir()]);
    let mut meters = Meters {
        ipc: ipc.clone(),
        reads,
        fakes: nodes
            .iter()
            .filter(|node| node.id.as_str() != REAL_ID)
            .cloned()
            .collect(),
        zeal: registry.hub().zeal(),
        series,
    };

    tokio::time::sleep(WARM_UP).await;
    let t0 = meters.snapshot().await;
    tokio::time::sleep(Duration::from_secs(secs) / 2).await;
    // As the UI when its page is hidden: `set_ui_visible(false)`, and its log target goes to
    // none, which the bridge model follows (`forward_shown_logs`); the Dashboard's intervals
    // are cleared. Its asks out at the hide count with the shown half, as they were made then.
    visibility.set(false);
    within_limit(
        CALL_LIMIT,
        "the Dashboard's asks out at the hide",
        asks_idle.wait_for(|idle| *idle),
    )
    .await
    .expect("the Dashboard model runs while the visibility it follows is there");
    let tm = meters.snapshot().await;
    let end = t0.at + Duration::from_secs(secs);
    tokio::time::sleep(end.saturating_duration_since(Instant::now())).await;
    let t1 = meters.snapshot().await;
    for (node, pid) in nodes.iter().zip(&pids) {
        let status = node.supervisor.status();
        assert_eq!(status.phase, Phase::Running, "{} ran to the end", node.id);
        assert_eq!(status.pid, *pid, "{} kept its first run", node.id);
    }

    let report = report(&t0, &tm, &t1, real.as_deref());
    println!("{}", report.text);
    let problems = problems(
        &t0,
        &tm,
        &t1,
        &report.figures,
        ipc.failures.load(Ordering::Relaxed),
    );
    within_limit(STOP_LIMIT, "stopping the nodes", registry.shutdown()).await;
    // As the app's exit path.
    assert!(recorder.flush().await, "the recorder writes its files");
    let out = std::env::var_os("ZEAL_FOOTPRINT_OUT").map(from_root);
    if let Err(err) = append_report(&report.text, &problems, out.as_deref()) {
        panic!("{err}");
    }
    let missed: Vec<&str> = report
        .targets
        .iter()
        .filter(|target| !target.met)
        .map(|target| target.what.as_str())
        .collect();
    assert!(missed.is_empty(), "missed: {missed:?}");
}

/// Why the window from `t0` to `t1`, shown until `tm`, is not a fair measurement, empty when it
/// is: each fake was polled for its status and its metrics, the Dashboard asked for the shown
/// node's peer list and for its series while shown and none of its asks failed, every figure
/// is finite, every payload serialized (`failures` counts the ones that did not), and the same
/// log-file writer threads ran at both ends.
fn problems(
    t0: &Snapshot,
    tm: &Snapshot,
    t1: &Snapshot,
    figures: &[f64],
    failures: u64,
) -> Vec<String> {
    let mut problems = Vec::new();
    for (before, after) in t0.requests.iter().zip(&t1.requests) {
        for key in ["getblockchaininfo", "metrics"] {
            if after.received(key).saturating_sub(before.received(key)) == 0 {
                problems.push(format!("{} got no {key} request in the window", after.id));
            }
        }
    }
    // The first fake is the node on screen.
    if let (Some(before), Some(after)) = (t0.requests.first(), tm.requests.first()) {
        let key = "getpeerinfo";
        if after.received(key).saturating_sub(before.received(key)) == 0 {
            problems.push(format!("{} got no {key} request while shown", after.id));
        }
    }
    let series = Kind::Series.index();
    if tm.events[series].saturating_sub(t0.events[series]) == 0 {
        problems.push("the Dashboard got no get_series reply while shown".to_string());
    }
    let failed = t1.failed_asks.saturating_sub(t0.failed_asks);
    if failed > 0 {
        problems.push(format!("the Dashboard's asks that failed: {failed}"));
    }
    let infinite = figures.iter().filter(|figure| !figure.is_finite()).count();
    if infinite > 0 {
        problems.push(format!("figures that are not finite: {infinite}"));
    }
    if failures > 0 {
        problems.push(format!("payloads that did not serialize: {failures}"));
    }
    if t0.writers.is_empty() {
        problems.push(format!(
            "no `{LOG_WRITER}` thread was found, so the log files' writes are not counted"
        ));
    } else if t0.writers.keys().ne(t1.writers.keys()) {
        problems.push("a log-file writer thread started or ended in the window".to_string());
    }
    if t0.recorder.len() != 1 || t0.recorder.keys().ne(t1.recorder.keys()) {
        problems.push(format!(
            "not one `{RECORDER}` thread through the window, so the history's storage is not counted"
        ));
    }
    problems
}

/// Appends the report `text` to `out`, but only for a run without `problems`: a run that
/// failed its checks leaves the file as it was, so no table in it looks like evidence
/// without being it. A fair run that misses a target is appended, with the miss in its table.
fn append_report(text: &str, problems: &[String], out: Option<&Path>) -> Result<(), String> {
    if !problems.is_empty() {
        let kept = out.map_or(String::new(), |out| {
            format!(", so nothing was appended to {}", out.display())
        });
        return Err(format!(
            "the run failed its checks{kept}:\n{}",
            problems.join("\n")
        ));
    }
    if let Some(out) = out {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(out)
            .and_then(|mut file| file.write_all(format!("{text}\n").as_bytes()))
            .map_err(|err| format!("could not append to {}: {err}", out.display()))?;
    }
    Ok(())
}

/// Adds a zebrad node with `ports` to `registry`.
async fn add(
    registry: &RegistryHandle,
    network: Network,
    name: &str,
    id: Option<NodeId>,
    ports: Vec<NodePort>,
) {
    let draft = NodeDraft {
        kind: NodeKind::Zebrad,
        network,
        name: name.into(),
        id,
        ports: Some(ports),
        data_dir: None,
        program: NodeProgram::Bundled,
        autostart: false,
    };
    within_limit(CALL_LIMIT, "adding a node", registry.add(draft))
        .await
        .unwrap_or_else(|err| panic!("{name} was not added: {err}"));
}

/// `n` ports that were free a moment ago, all different: each stays bound until all are.
fn free_ports(n: usize) -> Vec<u16> {
    let held: Vec<_> = (0..n)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").expect("a free port"))
        .collect();
    held.iter()
        .map(|listener| listener.local_addr().expect("a bound address").port())
        .collect()
}

/// The fakes' environment: a 50 ms heartbeat (20 log lines a second), then every
/// `FAKE_ZEBRAD_*` variable of this run, so a run can add `FAKE_ZEBRAD_BURN_MS` or
/// `FAKE_ZEBRAD_WRITE_MB`, or change the heartbeat.
fn fake_env() -> Vec<(OsString, OsString)> {
    let mut env = vec![("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "50".into())];
    for (key, value) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("FAKE_ZEBRAD_"))
        {
            env.retain(|(known, _)| *known != key);
            env.push((key, value));
        }
    }
    env
}

/// A path from the environment; a relative one is taken from the workspace root, since cargo
/// runs the test in the crate's folder.
fn from_root(value: OsString) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_relative() {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path)
    } else {
        path
    }
}

/// What the bridge sends: its events, the replies to the Dashboard's asks, then the log
/// channel's batches.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Nodes,
    Status,
    Tick,
    Herd,
    Peers,
    Series,
    Logs,
}

/// How many kinds there are: the length of [`Kind::ALL`].
const KINDS: usize = 7;

impl Kind {
    const ALL: [Kind; KINDS] = [
        Kind::Nodes,
        Kind::Status,
        Kind::Tick,
        Kind::Herd,
        Kind::Peers,
        Kind::Series,
        Kind::Logs,
    ];

    fn name(self) -> &'static str {
        match self {
            Kind::Nodes => events::NODES,
            Kind::Status => events::STATUS,
            Kind::Tick => events::TICK,
            Kind::Herd => events::HERD,
            Kind::Peers => "get_node_peers replies",
            Kind::Series => "get_series replies",
            Kind::Logs => "log batches (channel)",
        }
    }

    fn index(self) -> usize {
        // A fieldless enum's discriminant: 0 to 6, its place in `ALL`.
        self as usize
    }

    /// Whether it is an event, not a reply to an ask or a log batch.
    fn is_event(self) -> bool {
        matches!(self, Kind::Nodes | Kind::Status | Kind::Tick | Kind::Herd)
    }

    /// Whether it is a reply to one of the Dashboard's asks.
    fn is_reply(self) -> bool {
        matches!(self, Kind::Peers | Kind::Series)
    }
}

/// The bridge model's counters, shared by its tasks.
#[derive(Default)]
struct Ipc {
    events: [AtomicU64; KINDS],
    bytes: [AtomicU64; KINDS],
    /// Status events whose phase differs from the node's status event before.
    phases: AtomicU64,
    /// Log lines in the batches, gap markers left out.
    lines: AtomicU64,
    /// Timer wakeups of the log batchers that found no line to send (`pump_logs`' `idle`).
    idle_ticks: AtomicU64,
    /// Payloads serde_json refused; Tauri would log each and send nothing.
    failures: AtomicU64,
    /// The Dashboard's asks that failed: the backend's error went back instead of the answer.
    failed_asks: AtomicU64,
}

impl Ipc {
    /// Serializes `payload` as Tauri's `emit` and `Channel::send` do, and counts it.
    fn send(&self, kind: Kind, payload: &impl Serialize) {
        match serde_json::to_vec(payload) {
            Ok(json) => {
                self.events[kind.index()].fetch_add(1, Ordering::Relaxed);
                let len = u64::try_from(json.len()).unwrap_or(u64::MAX);
                self.bytes[kind.index()].fetch_add(len, Ordering::Relaxed);
            }
            Err(_) => {
                self.failures.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The model of the bridge `setup` starts: `forward_nodes`, `forward_ticks` and `forward_herd`
/// following `visibility`, with what the UI asks for the node it shows (the first node's
/// Dashboard) while the window is shown: its log subscription, its peer list and its series of
/// the stored history ([`dashboard_asks`], which says on `asks_idle` when no ask is out).
fn bridge(
    ipc: &Arc<Ipc>,
    registry: &RegistryHandle,
    machine: watch::Receiver<Option<MachineResources>>,
    herd: &HerdHandle,
    recorder: &RecorderHandle,
    visibility: &Visibility,
    asks_idle: watch::Sender<bool>,
) {
    tokio::spawn(forward_list(ipc.clone(), registry.watch_summaries()));
    tokio::spawn(forward_nodes(ipc.clone(), registry.watch_nodes()));
    tokio::spawn(forward_shown_logs(
        ipc.clone(),
        registry.clone(),
        visibility.watch(),
    ));
    tokio::spawn(dashboard_asks(
        ipc.clone(),
        registry.clone(),
        recorder.clone(),
        visibility.watch(),
        asks_idle,
    ));
    let builder = TickBuilder::new(registry.watch_nodes(), machine, registry.hub().zeal());
    let ticks = ipc.clone();
    tokio::spawn(emit_every(
        builder,
        TICK_INTERVAL,
        visibility.watch(),
        move |tick| ticks.send(Kind::Tick, &tick),
    ));
    for network in herd::NETWORKS {
        let ipc = ipc.clone();
        tokio::spawn(throttle(
            herd.watch(network),
            HERD_INTERVAL,
            visibility.watch(),
            move |view| ipc.send(Kind::Herd, &view),
        ));
    }
}

/// `forward_nodes`: each published handle's status forwarder, ended when it leaves the list.
async fn forward_nodes(ipc: Arc<Ipc>, mut nodes: watch::Receiver<Arc<Vec<NodeHandle>>>) {
    let mut running: Vec<(u64, JoinHandle<()>)> = Vec::new();
    loop {
        let current = nodes.borrow_and_update().clone();
        running.retain(|(serial, task)| {
            let keep = current.iter().any(|node| node.serial == *serial);
            if !keep {
                task.abort();
            }
            keep
        });
        for node in current.iter() {
            if !running.iter().any(|(serial, _)| *serial == node.serial) {
                let task = tokio::spawn(forward_status(
                    ipc.clone(),
                    node.id.clone(),
                    node.supervisor.watch_status(),
                ));
                running.push((node.serial, task));
            }
        }
        if nodes.changed().await.is_err() {
            return;
        }
    }
}

/// The UI's log streams (`LogStreams` and `log_target` in `ui/src/app.rs`): while the window
/// is shown, the log of the node it shows, the first node, subscribed again whenever another
/// node is first, which ends the subscription before; while it is hidden, none
/// (`unsubscribe_logs`).
async fn forward_shown_logs(
    ipc: Arc<Ipc>,
    registry: RegistryHandle,
    mut visible: watch::Receiver<bool>,
) {
    let mut nodes = registry.watch_nodes();
    // The serial of the node whose log streams, `None` while none does.
    let mut streamed = None;
    // Whether `visible`'s sender is still there; once it is gone, its last value holds.
    let mut told = true;
    loop {
        let shown = *visible.borrow_and_update();
        let first = nodes.borrow_and_update().first().cloned();
        match first.filter(|_| shown) {
            Some(node) if streamed != Some(node.serial) => {
                streamed = Some(node.serial);
                let turn = registry.new_log_subscription();
                tokio::spawn(forward_logs(ipc.clone(), turn, node, visible.clone()));
            }
            None if streamed.is_some() => {
                streamed = None;
                registry.end_log_subscription();
            }
            _ => {}
        }
        tokio::select! {
            changed = nodes.changed() => if changed.is_err() {
                return;
            },
            changed = visible.changed(), if told => told = changed.is_ok(),
        }
    }
}

/// One of the Dashboard's asks.
#[derive(Clone, Copy, Debug)]
enum Ask {
    Peers,
    Series,
}

/// The Dashboard's asks while it shows the first node in a shown window
/// (`ask_for_peers_while_shown` and `ask_for_series_while_shown` in
/// `ui/src/pages/dashboard.rs`): the node's peer list (`get_node_peers`, through
/// `NodeHandle::peers`) while it runs, and its series of the stored history with the
/// computer's (`get_series`, a call for each of [`SERIES_KINDS`] over [`SERIES_SPAN`], one
/// after the other), each at once when the window is shown, then every [`PEERS_INTERVAL`] and
/// [`SERIES_INTERVAL`] until it is hidden. After the series' first answers, each asks only for
/// the rows since its last answer's `at`, as `DashSeries::asks` does. Each reply is counted as
/// what the command sends back. `idle` is true while no ask is out, so the hide can wait for
/// the asks the shown window started.
async fn dashboard_asks(
    ipc: Arc<Ipc>,
    registry: RegistryHandle,
    recorder: RecorderHandle,
    mut visible: watch::Receiver<bool>,
    idle: watch::Sender<bool>,
) {
    let every = |period| {
        let mut timer = tokio::time::interval(period);
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        timer
    };
    // The node the series are of, and the `at` of each kind's last answer.
    let mut series_of: Option<(NodeId, [Option<u64>; SERIES_KINDS.len()])> = None;
    loop {
        if visible.wait_for(|shown| *shown).await.is_err() {
            return;
        }
        let (mut peers, mut series) = (every(PEERS_INTERVAL), every(SERIES_INTERVAL));
        loop {
            let ask = tokio::select! {
                _ = peers.tick() => Ask::Peers,
                _ = series.tick() => Ask::Series,
                changed = visible.changed() => match changed {
                    Err(_) => return,
                    Ok(()) if *visible.borrow_and_update() => continue,
                    Ok(()) => break,
                },
            };
            idle.send_replace(false);
            // Hidden since the timer fired: the UI has cleared its intervals.
            let first = registry.nodes().first().cloned();
            if let Some(node) = first.filter(|_| *visible.borrow()) {
                match ask {
                    Ask::Peers => ask_for_peers(&ipc, &node).await,
                    Ask::Series => ask_for_series(&ipc, &recorder, &node, &mut series_of).await,
                }
            }
            idle.send_replace(true);
        }
    }
}

/// `get_node_peers` for `node`, as the Dashboard asks it: only while the node runs.
async fn ask_for_peers(ipc: &Ipc, node: &NodeHandle) {
    if node.supervisor.status().phase != Phase::Running {
        return;
    }
    match node.peers().await {
        Ok(peers) => ipc.send(Kind::Peers, &peers),
        Err(err) => {
            ipc.failed_asks.fetch_add(1, Ordering::Relaxed);
            ipc.send(Kind::Peers, &err.to_string());
        }
    }
}

/// `get_series` for each of [`SERIES_KINDS`] of `node`, as the Dashboard asks them: the whole
/// span at first, or for another node than `series_of`'s, then only the rows after each
/// kind's last answer. A failure ends the round and keeps the `at`s, as the UI keeps its
/// series.
async fn ask_for_series(
    ipc: &Ipc,
    recorder: &RecorderHandle,
    node: &NodeHandle,
    series_of: &mut Option<(NodeId, [Option<u64>; SERIES_KINDS.len()])>,
) {
    let known = match series_of.take() {
        Some((id, known)) if id == node.id => known,
        _ => [None; SERIES_KINDS.len()],
    };
    let mut answered = known;
    for (kind, (since, at)) in SERIES_KINDS.iter().zip(known.iter().zip(&mut answered)) {
        let mut names = vec![node.id.to_string()];
        if matches!(kind, SeriesKind::CpuCores | SeriesKind::Memory) {
            names.push(MACHINE.to_owned());
        }
        match recorder.series(names, *kind, SERIES_SPAN, *since).await {
            Some(reply) => {
                *at = Some(reply.at);
                ipc.send(Kind::Series, &reply);
            }
            None => {
                ipc.failed_asks.fetch_add(1, Ordering::Relaxed);
                ipc.send(Kind::Series, &"the history recorder did not answer");
                *series_of = Some((node.id.clone(), known));
                return;
            }
        }
    }
    *series_of = Some((node.id.clone(), answered));
}

/// `forward_list`: the node list whenever the nodes' infos change.
async fn forward_list(ipc: Arc<Ipc>, mut summaries: watch::Receiver<Vec<NodeSummary>>) {
    let mut last: Option<Vec<NodeInfo>> = None;
    loop {
        let infos: Vec<NodeInfo> = summaries
            .borrow_and_update()
            .iter()
            .map(|summary| summary.info.clone())
            .collect();
        if last.as_ref() != Some(&infos) {
            ipc.send(Kind::Nodes, &infos);
            last = Some(infos);
        }
        if summaries.changed().await.is_err() {
            return;
        }
    }
}

/// `forward_watch` for a node's status: the value now and on every change, counting the
/// changes of phase.
async fn forward_status(ipc: Arc<Ipc>, node: NodeId, mut rx: watch::Receiver<Status>) {
    let mut phase = None;
    loop {
        let value = rx.borrow_and_update().clone();
        if phase.as_ref().is_some_and(|before| *before != value.phase) {
            ipc.phases.fetch_add(1, Ordering::Relaxed);
        }
        phase = Some(value.phase.clone());
        ipc.send(
            Kind::Status,
            &NodeEvent {
                node: node.clone(),
                value,
            },
        );
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// The `subscribe_logs` command and the bridge's `forward_logs`, around the app's own
/// `pump_logs`: the history, then live lines in batches, a gap marker for lines the feed
/// dropped, nothing while `visible` says the window is hidden.
async fn forward_logs(
    ipc: Arc<Ipc>,
    turn: LogTurn,
    node: NodeHandle,
    visible: watch::Receiver<bool>,
) {
    let Ok(subscription) = node.supervisor.subscribe().await else {
        return;
    };
    let replaced = turn.clone().replaced();
    let active = || turn.is_current();
    let send = |batch: Vec<LogLine>| {
        let lines = batch.iter().filter(|line| !line.is_gap_marker()).count();
        ipc.lines
            .fetch_add(u64::try_from(lines).unwrap_or(u64::MAX), Ordering::Relaxed);
        ipc.send(Kind::Logs, &batch);
        true
    };
    let idle = || {
        ipc.idle_ticks.fetch_add(1, Ordering::Relaxed);
    };
    let history = |since| {
        let supervisor = node.supervisor.clone();
        async move { supervisor.history_since(since).await.unwrap_or_default() }
    };
    pump_logs(subscription, visible, history, send, active, replaced, idle).await;
}

/// Adds up the hub's tree reads from the debug event each `Reader::trees` call logs ("read the
/// nodes' process trees", with its `ms`): one read is one `/proc` scan for every node. Every
/// other callsite is never enabled, so the rest of Zeal's tracing costs what it costs without a
/// subscriber.
#[derive(Clone, Default)]
struct TreeReads {
    micros: Arc<AtomicU64>,
    count: Arc<AtomicU64>,
}

impl TreeReads {
    fn wanted(meta: &Metadata<'_>) -> bool {
        meta.is_event()
            && meta.target() == "launcher_core::resources::hub"
            && meta.fields().field("ms").is_some()
    }
}

impl<S: Subscriber> Layer<S> for TreeReads {
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        if Self::wanted(meta) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, S>) -> bool {
        Self::wanted(meta)
    }

    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        struct Ms(Option<f64>);
        impl Visit for Ms {
            fn record_f64(&mut self, field: &Field, value: f64) {
                if field.name() == "ms" {
                    self.0 = Some(value);
                }
            }
            fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
        }
        let mut ms = Ms(None);
        event.record(&mut ms);
        if let Some(ms) = ms.0 {
            // A read takes far less than u64::MAX µs; `as` saturates, and turns a NaN into 0.
            let micros = (ms * 1000.0).round() as u64;
            self.micros.fetch_add(micros, Ordering::Relaxed);
            self.count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// This process's own figures: Zeal's backend.
#[derive(Clone, Copy, Debug, Default)]
struct Own {
    /// utime + stime of every thread, in clock ticks; reaped children not included.
    cpu_ticks: u64,
    /// cutime + cstime: the children reaped so far, whose I/O `/proc/self/io` includes.
    reaped_ticks: u64,
    rss: u64,
    peak_rss: u64,
    threads: u64,
    write_bytes: u64,
    cancelled_write_bytes: u64,
    wchar: u64,
    syscw: u64,
}

fn own() -> Own {
    let read = |file: &str| {
        std::fs::read_to_string(file).unwrap_or_else(|err| panic!("{file} is readable: {err}"))
    };
    let stat = read("/proc/self/stat");
    // Fields 14 to 17 are utime, stime, cutime and cstime; the name's `) ` ends field 2.
    let fields: Vec<&str> = stat
        .rsplit_once(") ")
        .expect("the process name ends with `) `")
        .1
        .split_whitespace()
        .collect();
    let field = |n: usize| -> u64 {
        fields
            .get(n - 3)
            .and_then(|field| field.parse().ok())
            .unwrap_or_else(|| panic!("field {n} of /proc/self/stat is a count"))
    };
    let status = read("/proc/self/status");
    let io = read("/proc/self/io");
    let key = count_of;
    Own {
        cpu_ticks: field(14).saturating_add(field(15)),
        reaped_ticks: field(16).saturating_add(field(17)),
        rss: key(&status, "VmRSS").saturating_mul(1024),
        peak_rss: key(&status, "VmHWM").saturating_mul(1024),
        threads: key(&status, "Threads"),
        write_bytes: key(&io, "write_bytes"),
        cancelled_write_bytes: key(&io, "cancelled_write_bytes"),
        wchar: key(&io, "wchar"),
        syscw: key(&io, "syscw"),
    }
}

/// Zeal's own row as the hub published it, and `getrusage(RUSAGE_SELF)` read right after.
/// Not its memory: `ru_maxrss` keeps the peak of the image this process replaced at `exec`
/// (cargo's, for a test), so it tells nothing of Zeal's own peak.
#[derive(Clone, Copy, Debug, Default)]
struct RowCheck {
    /// The row's CPU-seconds since Zeal started, and its written bytes.
    row_cpu: f64,
    row_written: u64,
    /// `ru_utime + ru_stime`, and `ru_oublock × 512`.
    usage_cpu: f64,
    usage_written: u64,
}

/// [`RowCheck`] at the hub's next publication of Zeal's row: the two are read within
/// moments of each other.
async fn row_check(zeal: &mut watch::Receiver<Option<NodeResources>>) -> RowCheck {
    zeal.mark_unchanged();
    within_limit(CALL_LIMIT, "Zeal's next row", zeal.changed())
        .await
        .expect("the hub runs while the registry does");
    let usage = getrusage(UsageWho::RUSAGE_SELF).expect("a process can read its own usage");
    let row = zeal
        .borrow_and_update()
        .clone()
        .expect("Linux measures Zeal's own process");
    let micros = usage
        .user_time()
        .num_microseconds()
        .saturating_add(usage.system_time().num_microseconds());
    // The kernel's counts are never negative; a negative one would read as 0.
    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    RowCheck {
        row_cpu: row.cpu_secs,
        row_written: row.written_bytes.expect("Linux reads Zeal's own I/O"),
        usage_cpu: float(count(micros)) / 1e6,
        usage_written: count(usage.block_writes()).saturating_mul(512),
    }
}

/// The count after `key:` in a `/proc` file such as `status` or `io`.
fn count_of(text: &str, key: &str) -> u64 {
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| *name == key)
        .and_then(|(_, value)| value.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| panic!("{key} is a count"))
}

/// Whether a thread with this `comm` is a log-file writer.
fn is_log_writer(comm: &str) -> bool {
    let shown = LOG_WRITER.get(..COMM_LEN).unwrap_or(LOG_WRITER);
    comm == shown
}

/// One writer thread's write syscalls, the bytes it passed to them, and the bytes of storage it
/// dirtied (`write_bytes`: a page counts each time a write dirties it again after it was
/// written back, so small appends cost a page each).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WriterIo {
    syscw: u64,
    wchar: u64,
    write_bytes: u64,
}

/// The I/O of each log-file writer thread of this process, by thread id, from
/// `/proc/self/task/<tid>/io`, which counts that thread alone. `/proc/self/io` adds up every
/// thread's, the sockets' writes and the runtime's wakeups (an eventfd write each) included.
fn log_writers() -> BTreeMap<u32, WriterIo> {
    threads_io(is_log_writer)
}

/// The I/O of the history Recorder's thread, by thread id, as [`log_writers`].
fn recorder_threads() -> BTreeMap<u32, WriterIo> {
    threads_io(|comm| comm == RECORDER)
}

/// The I/O of each thread of this process whose `comm` is `wanted`, by thread id.
fn threads_io(wanted: fn(&str) -> bool) -> BTreeMap<u32, WriterIo> {
    let tasks = std::fs::read_dir("/proc/self/task").expect("Linux lists this process's threads");
    let mut writers = BTreeMap::new();
    for task in tasks {
        let task = task.expect("an entry of /proc/self/task");
        let Some(tid) = task.file_name().to_str().and_then(|tid| tid.parse().ok()) else {
            continue;
        };
        // A thread that ends between the listing and the reads is skipped: `problems` reports
        // a writer that is not there at both ends of the window.
        let Ok(comm) = std::fs::read_to_string(task.path().join("comm")) else {
            continue;
        };
        if !wanted(comm.trim_end_matches('\n')) {
            continue;
        }
        let Ok(io) = std::fs::read_to_string(task.path().join("io")) else {
            continue;
        };
        let io = WriterIo {
            syscw: count_of(&io, "syscw"),
            wchar: count_of(&io, "wchar"),
            write_bytes: count_of(&io, "write_bytes"),
        };
        writers.insert(tid, io);
    }
    writers
}

/// The history's tier files, every series together.
#[derive(Clone, Copy, Debug, Default)]
struct History {
    bytes: u64,
    rows: u64,
    /// The most bytes a row of one series takes, on average over its rows.
    largest_row: f64,
}

/// The tier files in the series folders `dirs`; a folder with none yet adds nothing.
fn history(dirs: &[PathBuf]) -> History {
    let mut history = History::default();
    for dir in dirs {
        let (mut bytes, mut rows) = (0u64, 0u64);
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !(name.ends_with(".jsonl") && TIER_PREFIXES.iter().any(|t| name.starts_with(t))) {
                continue;
            }
            // A file pruned between the listing and the read adds nothing.
            let Ok(file) = std::fs::read(entry.path()) else {
                continue;
            };
            let lines = file.iter().filter(|&&b| b == b'\n').count();
            bytes = bytes.saturating_add(u64::try_from(file.len()).unwrap_or(u64::MAX));
            rows = rows.saturating_add(u64::try_from(lines).unwrap_or(u64::MAX));
        }
        if rows > 0 {
            history.largest_row = history.largest_row.max(float(bytes) / float(rows));
        }
        history.bytes = history.bytes.saturating_add(bytes);
        history.rows = history.rows.saturating_add(rows);
    }
    history
}

/// One fake's requests at a snapshot.
struct Requests {
    id: NodeId,
    /// Its `fakegetcallcounts`: what it received, by key.
    counts: BTreeMap<String, u64>,
    /// Its node's `NodeHandle::requests`: what Zeal sent it, read just before.
    sent: u64,
    /// Its statistics say it is at the tip, where the synced limit holds.
    synced: bool,
}

impl Requests {
    fn received(&self, key: &str) -> u64 {
        self.counts.get(key).copied().unwrap_or(0)
    }

    fn total(&self) -> u64 {
        self.counts.values().sum()
    }
}

/// Everything counted, at one moment.
struct Snapshot {
    at: Instant,
    own: Own,
    zeal: RowCheck,
    events: [u64; KINDS],
    bytes: [u64; KINDS],
    phases: u64,
    lines: u64,
    idle_ticks: u64,
    /// The Dashboard's asks that failed so far.
    failed_asks: u64,
    read_micros: u64,
    reads: u64,
    loadavg: String,
    requests: Vec<Requests>,
    /// Each log-file writer thread's I/O, by thread id.
    writers: BTreeMap<u32, WriterIo>,
    /// The history Recorder's thread's I/O, by thread id.
    recorder: BTreeMap<u32, WriterIo>,
    history: History,
    /// How many series the history holds: [`Meters::series`].
    series: usize,
}

/// What the snapshots read.
struct Meters {
    ipc: Arc<Ipc>,
    reads: TreeReads,
    fakes: Vec<NodeHandle>,
    /// [`registry::RegistryHandle::hub`]'s Zeal's row.
    zeal: watch::Receiver<Option<NodeResources>>,
    /// Every series' history folder: each node's, Zeal's and the computer's.
    series: Vec<PathBuf>,
}

impl Meters {
    /// Everything counted, once the hub publishes Zeal's next row (within 5 s).
    async fn snapshot(&mut self) -> Snapshot {
        let zeal = row_check(&mut self.zeal).await;
        let load =
            |counters: &[AtomicU64; KINDS]| counters.each_ref().map(|c| c.load(Ordering::Relaxed));
        let at = Instant::now();
        let own = own();
        let writers = log_writers();
        let recorder = recorder_threads();
        let ipc = &self.ipc;
        let events = load(&ipc.events);
        let bytes = load(&ipc.bytes);
        let phases = ipc.phases.load(Ordering::Relaxed);
        let lines = ipc.lines.load(Ordering::Relaxed);
        let idle_ticks = ipc.idle_ticks.load(Ordering::Relaxed);
        let failed_asks = ipc.failed_asks.load(Ordering::Relaxed);
        let read_micros = self.reads.micros.load(Ordering::Relaxed);
        let read_count = self.reads.count.load(Ordering::Relaxed);
        let loadavg = std::fs::read_to_string("/proc/loadavg")
            .map(|text| {
                text.split_whitespace()
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_else(|err| format!("unread: {err}"));
        let history = history(&self.series);
        let mut requests = Vec::new();
        for node in &self.fakes {
            let addr = node
                .supervisor
                .status()
                .rpc_addr
                .expect("a running fake has its RPC address");
            let synced = node.stats.borrow().as_ref().is_some_and(|stats| {
                at_tip(
                    stats.height,
                    stats.estimated_height,
                    stats.verification_progress,
                )
            });
            // A client of its own: its calls count on no node's counter.
            let client = RpcClient::new(addr, node.paths.rpc_cookie_file()).expect("an RPC client");
            let sent = node.requests.load(Ordering::Relaxed);
            let counts = within_limit(
                CALL_LIMIT,
                "fakegetcallcounts",
                client.call("fakegetcallcounts", json!([])),
            )
            .await
            .unwrap_or_else(|err| panic!("{} answered fakegetcallcounts: {err}", node.id));
            requests.push(Requests {
                id: node.id.clone(),
                counts,
                sent,
                synced,
            });
        }
        Snapshot {
            at,
            own,
            zeal,
            events,
            bytes,
            phases,
            lines,
            idle_ticks,
            failed_asks,
            read_micros,
            reads: read_count,
            loadavg,
            requests,
            writers,
            recorder,
            history,
            series: self.series.len(),
        }
    }
}

/// A count as a float: the counts here stay far below 2^53, where `f64` is exact.
fn float(n: u64) -> f64 {
    n as f64
}

/// Seconds from `a` to `b`.
fn secs_between(a: &Snapshot, b: &Snapshot) -> f64 {
    b.at.duration_since(a.at).as_secs_f64()
}

/// Whether `count` in `secs` seconds keeps to `per_min` a minute, with `edge` more for what
/// may fall on the window's edges.
fn within_rate(count: u64, secs: f64, per_min: f64, edge: f64) -> bool {
    float(count) <= per_min * secs / 60.0 + edge
}

/// Whether Zeal's row's `row` is within [`ROW_TOLERANCE`] of `getrusage`'s `usage`, plus
/// `slack` for the readings' rounding and timing.
fn agrees(row: f64, usage: f64, slack: f64) -> bool {
    (row - usage).abs() <= ROW_TOLERANCE * usage + slack
}

/// The kernel's clock ticks a second (`USER_HZ`), the unit of `/proc/<pid>/stat`'s CPU times.
fn clock_ticks() -> u64 {
    nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())
        .expect("Linux reports its clock ticks per second")
}

/// One checked target.
#[derive(Debug)]
struct Target {
    what: String,
    limit: String,
    measured: String,
    met: bool,
}

/// The requests a fake got from `a` to `b`, `secs` apart, a minute, the limit and the state it
/// holds for (from `b`), and whether they kept to it; `on_screen` for the node on screen while
/// shown, which gets its peer list too.
fn requests_in(a: &Requests, b: &Requests, secs: f64, on_screen: bool) -> (f64, String, bool) {
    let count = b.total().saturating_sub(a.total());
    let (limit, state) = if b.synced {
        (SYNCED_REQUESTS, "synced")
    } else {
        (SYNCING_REQUESTS, "syncing")
    };
    let edge = REQUEST_KINDS + if on_screen { 1.0 } else { 0.0 };
    (
        float(count) / secs * 60.0,
        format!("≤{limit:.0}/min ({state})"),
        within_rate(count, secs, limit, edge),
    )
}

/// The targets of the window from `t0` to `t1`, shown until `tm` and hidden from it: requests
/// to each fake in each half, the peer list only for the node on screen while shown, ticks
/// while shown, nothing but statuses while hidden, the log files' writes, Zeal's request
/// counters against the fakes', and Zeal's own row against `getrusage`.
fn targets(t0: &Snapshot, tm: &Snapshot, t1: &Snapshot) -> Vec<Target> {
    let whole = secs_between(t0, t1);
    let (shown, hidden) = (secs_between(t0, tm), secs_between(tm, t1));
    let mut targets = Vec::new();

    // Each half on its own, so the hidden half does not dilute what the node on screen, the
    // first fake, gets while shown.
    for (i, ((before, middle), after)) in t0
        .requests
        .iter()
        .zip(&tm.requests)
        .zip(&t1.requests)
        .enumerate()
    {
        let (shown_rate, shown_limit, shown_met) = requests_in(before, middle, shown, i == 0);
        let (hidden_rate, hidden_limit, hidden_met) = requests_in(middle, after, hidden, false);
        let limit = if shown_limit == hidden_limit {
            format!("{shown_limit} in each half")
        } else {
            format!("{shown_limit} shown, {hidden_limit} hidden")
        };
        targets.push(Target {
            what: format!("Requests to `{}`", after.id),
            limit,
            measured: format!("{shown_rate:.1}/min shown, {hidden_rate:.1}/min hidden"),
            met: shown_met && hidden_met,
        });
    }
    let peer_lists = |a: &Snapshot, b: &Snapshot| -> Vec<u64> {
        a.requests
            .iter()
            .zip(&b.requests)
            .map(|(x, y)| {
                y.received("getpeerinfo")
                    .saturating_sub(x.received("getpeerinfo"))
            })
            .collect()
    };
    let (asked_shown, asked_hidden) = (peer_lists(t0, tm), peer_lists(tm, t1));
    let on_screen = asked_shown.first().copied().unwrap_or(0);
    let elsewhere: u64 = asked_shown.iter().skip(1).chain(&asked_hidden).sum();
    let peers_a_minute = 60.0 / PEERS_INTERVAL.as_secs_f64();
    targets.push(Target {
        what: "`getpeerinfo`: the peer list of the node on screen, while shown".into(),
        limit: format!(
            "≤{peers_a_minute:.0}/min to the node on screen while shown, plus one; none otherwise"
        ),
        measured: format!(
            "{:.1}/min to `{}` while shown; {elsewhere} otherwise",
            float(on_screen) / shown * 60.0,
            t1.requests
                .first()
                .map_or("no fake", |fake| fake.id.as_str()),
        ),
        // The first ask goes out at once, so the window may hold one more.
        met: within_rate(on_screen, shown, peers_a_minute, 1.0) && elsewhere == 0,
    });
    let counters: Vec<(u64, u64)> = t0
        .requests
        .iter()
        .zip(&t1.requests)
        .map(|(before, after)| {
            (
                after.sent.saturating_sub(before.sent),
                after.total().saturating_sub(before.total()),
            )
        })
        .collect();
    targets.push(Target {
        what: "Zeal's count of its requests to each fake (`NodeHandle.requests`)".into(),
        limit: format!("the fake's, give or take {IN_FLIGHT} in flight"),
        measured: counters
            .iter()
            .map(|(sent, received)| format!("{sent} sent, {received} received"))
            .collect::<Vec<_>>()
            .join("; "),
        met: counters
            .iter()
            .all(|(sent, received)| sent.abs_diff(*received) <= IN_FLIGHT),
    });

    let tick = Kind::Tick.index();
    let ticks = tm.events[tick].saturating_sub(t0.events[tick]);
    let phases = tm.phases.saturating_sub(t0.phases);
    let per_min = 60.0 / TICK_INTERVAL.as_secs_f64();
    targets.push(Target {
        what: "Ticks while shown".into(),
        limit: format!("≤{per_min:.0}/min, plus phase changes"),
        measured: format!(
            "{:.1}/min, {phases} phase changes",
            float(ticks) / shown * 60.0
        ),
        // The first tick may fall on the window's edge.
        met: within_rate(ticks, shown, per_min, 1.0 + float(phases)),
    });
    let sent_hidden = [
        Kind::Tick,
        Kind::Herd,
        Kind::Logs,
        Kind::Peers,
        Kind::Series,
    ]
    .map(|kind| t1.events[kind.index()].saturating_sub(tm.events[kind.index()]));
    targets.push(Target {
        what: "Ticks, herd events, log batches and replies to the Dashboard while hidden".into(),
        limit: "0".into(),
        measured: sent_hidden.map(|n| n.to_string()).join(", "),
        met: sent_hidden.iter().all(|&n| n == 0),
    });

    let mut most = 0.0_f64;
    let mut kept = true;
    for (tid, after) in &t1.writers {
        // `problems` reports a writer that is not there at both ends.
        let Some(before) = t0.writers.get(tid) else {
            continue;
        };
        let writes = after.syscw.saturating_sub(before.syscw);
        let full_buffers = after.wchar.saturating_sub(before.wchar) / LOG_BUFFER;
        kept &= within_rate(writes, whole, 60.0, float(full_buffers) + 1.0);
        most = most.max(float(writes) / whole);
    }
    targets.push(Target {
        what: "Write syscalls to each node's log file".into(),
        limit: "≤1/s, plus one per 64 KiB written".into(),
        measured: format!("{most:.2}/s at most, {} files", t1.writers.len()),
        met: kept,
    });

    let (z0, z1) = (t0.zeal, t1.zeal);
    let cpu = (z1.row_cpu - z0.row_cpu, z1.usage_cpu - z0.usage_cpu);
    let written = (
        float(z1.row_written.saturating_sub(z0.row_written)),
        float(z1.usage_written.saturating_sub(z0.usage_written)),
    );
    let cpu_slack = CPU_SLACK_TICKS / float(clock_ticks());
    for (what, (row, usage), unit, scale, slack, allowed) in [
        (
            "CPU",
            cpu,
            "s",
            1.0,
            cpu_slack,
            format!("{CPU_SLACK_TICKS:.0} clock ticks"),
        ),
        (
            "bytes written",
            written,
            "KB",
            1e3,
            float(WRITTEN_SLACK),
            format!("{} KiB", WRITTEN_SLACK / 1024),
        ),
    ] {
        targets.push(Target {
            what: format!("Zeal's row: {what}, against `getrusage`"),
            limit: format!("within {:.0} %, plus {allowed}", ROW_TOLERANCE * 100.0),
            measured: format!(
                "{:.2} {unit} against {:.2} {unit}",
                row / scale,
                usage / scale
            ),
            met: agrees(row, usage, slack),
        });
    }
    targets
}

/// One markdown table row.
fn row(out: &mut String, cells: &[String]) {
    out.push_str("| ");
    out.push_str(&cells.join(" | "));
    out.push_str(" |\n");
}

/// The run's markdown, every figure in it, and the targets checked.
struct Report {
    text: String,
    figures: Vec<f64>,
    targets: Vec<Target>,
}

/// The report of the window from `t0` to `t1`, shown until `tm` and hidden from it.
fn report(t0: &Snapshot, tm: &Snapshot, t1: &Snapshot, real: Option<&Path>) -> Report {
    let mut figures = Vec::new();
    let mut fig = |x: f64| {
        figures.push(x);
        x
    };
    let secs = fig(secs_between(t0, t1));
    let (shown_secs, hidden_secs) = (fig(secs_between(t0, tm)), fig(secs_between(tm, t1)));
    let minutes = secs / 60.0;
    let per_min = |a: u64, b: u64| float(b.saturating_sub(a)) / minutes;
    let ticks = clock_ticks();
    let seconds_of = |a: u64, b: u64| float(b.saturating_sub(a)) / float(ticks);
    let cpu = fig(seconds_of(t0.own.cpu_ticks, t1.own.cpu_ticks));
    let cpu_pct = fig(cpu / secs * 100.0);
    let shown_pct = fig(seconds_of(t0.own.cpu_ticks, tm.own.cpu_ticks) / shown_secs * 100.0);
    let hidden_pct = fig(seconds_of(tm.own.cpu_ticks, t1.own.cpu_ticks) / hidden_secs * 100.0);
    let reaped = fig(seconds_of(t0.own.reaped_ticks, t1.own.reaped_ticks));
    let peak_rss = fig(float(t1.own.peak_rss) / 1e6);
    let rss = fig(float(t1.own.rss) / 1e6);
    let net = |own: &Own| own.write_bytes.saturating_sub(own.cancelled_write_bytes);
    let storage = fig(per_min(net(&t0.own), net(&t1.own)) / 1000.0);
    let wchar = fig(per_min(t0.own.wchar, t1.own.wchar) / 1000.0);
    // The log files' writes are their writer threads', each counted when it ran at both ends of
    // the window; the rest are the sockets', the pipes' and the runtime's eventfd wakeups.
    let all_writes = t1.own.syscw.saturating_sub(t0.own.syscw);
    let log_writes: u64 = t1
        .writers
        .iter()
        .filter_map(|(tid, after)| Some(after.syscw.saturating_sub(t0.writers.get(tid)?.syscw)))
        .sum();
    // What the threads that ran at both ends of the window dirtied in storage.
    let dirtied = |before: &BTreeMap<u32, WriterIo>, after: &BTreeMap<u32, WriterIo>| {
        let bytes: u64 = after
            .iter()
            .filter_map(|(tid, after)| {
                Some(
                    after
                        .write_bytes
                        .saturating_sub(before.get(tid)?.write_bytes),
                )
            })
            .sum();
        float(bytes) / minutes / 1000.0
    };
    let history_storage = fig(dirtied(&t0.recorder, &t1.recorder));
    let logs_storage = fig(dirtied(&t0.writers, &t1.writers));
    let syscw = fig(float(all_writes) / minutes);
    let log_syscw = fig(float(log_writes) / minutes);
    let other_syscw = fig(float(all_writes.saturating_sub(log_writes)) / minutes);
    // The log stream runs only while shown.
    let shown_minutes = shown_secs / 60.0;
    let lines = fig(float(tm.lines.saturating_sub(t0.lines)) / shown_minutes);
    let idle_ticks = fig(float(tm.idle_ticks.saturating_sub(t0.idle_ticks)) / shown_minutes);
    let five_s = secs / 5.0;
    let read_ms = fig(float(t1.read_micros.saturating_sub(t0.read_micros)) / 1000.0 / five_s);
    let reads = fig(float(t1.reads.saturating_sub(t0.reads)) / five_s);
    let series = float(u64::try_from(t1.series).unwrap_or(u64::MAX));
    let history_kb = fig(per_min(t0.history.bytes, t1.history.bytes) / 1000.0);
    let grown_a_day = fig(history_kb * 1000.0 * 60.0 * 24.0 / series / 1e6);
    let row_bytes = fig(float(t1.history.bytes) / float(t1.history.rows.max(1)));
    let rows_a_day = fig(row_bytes * ROWS_A_DAY / 1e6);
    let largest_row = fig(t1.history.largest_row);
    let largest_a_day = fig(largest_row * ROWS_A_DAY / 1e6);

    // Requests per minute: a row per key, a column per fake, then Zeal's own count.
    let mut requests = String::new();
    let mut header = vec!["Requests/min".to_string()];
    header.extend(t1.requests.iter().map(|fake| format!("`{}`", fake.id)));
    row(&mut requests, &header);
    row(&mut requests, &vec!["---".to_string(); header.len()]);
    let pairs = || t0.requests.iter().zip(&t1.requests);
    for key in REQUEST_KEYS {
        let mut cells = vec![format!("`{key}`")];
        for (before, after) in pairs() {
            let count = fig(per_min(before.received(key), after.received(key)));
            cells.push(format!("{count:.1}"));
        }
        row(&mut requests, &cells);
    }
    let totals: Vec<f64> = pairs()
        .map(|(before, after)| fig(per_min(before.total(), after.total())))
        .collect();
    let mut cells = vec!["total received".to_string()];
    cells.extend(totals.iter().map(|total| format!("**{total:.1}**")));
    row(&mut requests, &cells);
    // Each half's total: the node on screen, the first, gets its peer list while shown.
    let rate = |a: &Requests, b: &Requests, half_secs: f64| {
        float(b.total().saturating_sub(a.total())) / half_secs * 60.0
    };
    for (label, a, b, half_secs) in [
        ("received while shown", t0, tm, shown_secs),
        ("received while hidden", tm, t1, hidden_secs),
    ] {
        let mut cells = vec![label.to_string()];
        for (before, after) in a.requests.iter().zip(&b.requests) {
            cells.push(format!("{:.1}", fig(rate(before, after, half_secs))));
        }
        row(&mut requests, &cells);
    }
    let on_screen_shown = t0
        .requests
        .first()
        .zip(tm.requests.first())
        .map_or(0.0, |(before, after)| rate(before, after, shown_secs));
    let mut cells = vec!["sent, by Zeal's count".to_string()];
    for (before, after) in pairs() {
        cells.push(format!("{:.1}", fig(per_min(before.sent, after.sent))));
    }
    row(&mut requests, &cells);
    let fakes = float(u64::try_from(totals.len()).unwrap_or(u64::MAX));
    let mean_requests = fig(totals.iter().sum::<f64>() / fakes);
    let on_screen = t1
        .requests
        .first()
        .map_or("no fake", |fake| fake.id.as_str());

    // What reached the UI, by kind, while shown and while hidden.
    let mut kinds = String::new();
    row(
        &mut kinds,
        &[
            "Sent to the UI".into(),
            "shown: per min".into(),
            "shown: KB/min".into(),
            "hidden: per min".into(),
            "hidden: KB/min".into(),
        ],
    );
    row(&mut kinds, &vec!["---".to_string(); 5]);
    // Per minute and KB per minute, shown then hidden: everything, the events alone, the
    // replies to the Dashboard's asks alone, and both.
    let mut sent = [0.0; 4];
    let mut events = [0.0; 4];
    let mut replies = [0.0; 4];
    for kind in Kind::ALL {
        let i = kind.index();
        let mut cells = vec![format!("`{}`", kind.name())];
        for (half, (a, b, half_secs)) in [(t0, tm, shown_secs), (tm, t1, hidden_secs)]
            .into_iter()
            .enumerate()
        {
            let half_min = half_secs / 60.0;
            let count = fig(float(b.events[i].saturating_sub(a.events[i])) / half_min);
            let size = fig(float(b.bytes[i].saturating_sub(a.bytes[i])) / 1000.0 / half_min);
            sent[2 * half] += count;
            sent[2 * half + 1] += size;
            let into = if kind.is_event() {
                Some(&mut events)
            } else if kind.is_reply() {
                Some(&mut replies)
            } else {
                None
            };
            if let Some(into) = into {
                into[2 * half] += count;
                into[2 * half + 1] += size;
            }
            cells.extend([format!("{count:.1}"), format!("{size:.1}")]);
        }
        row(&mut kinds, &cells);
    }
    let mut cells = vec!["total".to_string()];
    cells.extend(sent.iter().map(|total| format!("**{total:.1}**")));
    row(&mut kinds, &cells);
    let both: [f64; 4] = std::array::from_fn(|i| events[i] + replies[i]);
    let halves = |x: [f64; 4]| {
        format!(
            "shown {:.1}/min, {:.1} KB/min; hidden {:.1}/min, {:.1} KB/min",
            x[0], x[1], x[2], x[3]
        )
    };

    let figures_table = [
        (
            "CPU",
            format!(
                "{cpu:.2} s, {cpu_pct:.2} % of a core: {shown_pct:.2} % shown, \
                 {hidden_pct:.2} % hidden"
            ),
        ),
        ("RSS", format!("peak {peak_rss:.1} MB, final {rss:.1} MB")),
        ("Threads", t1.own.threads.to_string()),
        (
            "Storage written, net of cancelled writes",
            format!("{storage:.1} KB/min"),
        ),
        (
            "Storage written by the history (the `zeal-recorder` thread) and by the node log writers",
            format!("{history_storage:.1} KB/min and {logs_storage:.1} KB/min"),
        ),
        (
            "Bytes passed to write calls (wchar)",
            format!("{wchar:.1} KB/min"),
        ),
        (
            "Write syscalls, all: log files, sockets, wakeups",
            format!("{syscw:.1}/min"),
        ),
        (
            "Write syscalls to the node log files",
            format!("{log_syscw:.1}/min, by {} writer threads", t1.writers.len()),
        ),
        (
            "Other write syscalls: sockets, pipes, eventfd wakeups",
            format!("{other_syscw:.1}/min"),
        ),
        (
            "History files",
            format!(
                "{history_kb:.2} KB/min for {} series, {grown_a_day:.2} MB a day each; \
                 {row_bytes:.0} B a row, so {rows_a_day:.2} MB a day each at 10,224 rows; \
                 the largest series {largest_row:.0} B a row, {largest_a_day:.2} MB a day",
                t1.series
            ),
        ),
        (
            "Requests to each fake",
            format!(
                "{mean_requests:.1}/min (mean); `{on_screen}`, the node on screen, \
                 {on_screen_shown:.1}/min while shown"
            ),
        ),
        (
            "Sent to the UI in all: events, replies and log batches",
            halves(sent),
        ),
        ("Events alone", halves(events)),
        (
            "Replies to the Dashboard's asks: `get_node_peers` every 15 s, `get_series` every 30 s",
            halves(replies),
        ),
        ("Events and replies, log batches left out", halves(both)),
        ("Log lines delivered while shown", format!("{lines:.1}/min")),
        (
            "Log batcher wakeups with nothing to send, while shown",
            format!("{idle_ticks:.1}/min"),
        ),
        (
            "/proc tree reads",
            format!("{read_ms:.2} ms per 5 s ({reads:.1} reads)"),
        ),
        (
            "Load average",
            format!("{} at the start, {} at the end", t0.loadavg, t1.loadavg),
        ),
        (
            "Children reaped in the window",
            format!("{reaped:.2} CPU-s (their I/O counts above)"),
        ),
    ];

    let processes = std::fs::read_dir("/proc").map_or(0, |dir| {
        dir.filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            })
            .count()
    });
    let host = format!(
        "{} logical CPUs, {processes} processes, Linux {}",
        std::thread::available_parallelism().map_or(0, |n| n.get()),
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim(),
    );
    let env = fake_env()
        .iter()
        .map(|(key, value)| format!("`{}={}`", key.to_string_lossy(), value.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(", ");
    let nodes = match real {
        Some(path) => format!(
            "{FAKES} fake zebrads on Mainnet and a real zebrad on Testnet ({})",
            path.display()
        ),
        None => format!("{FAKES} fake zebrads on Mainnet"),
    };
    let mut out = format!(
        "### Zeal's footprint: {nodes}, {secs:.0} s, shown {shown_secs:.0} s then hidden \
         {hidden_secs:.0} s\n\n\
         Host: {host}. Fakes: {env}. The window opens {warm} s after every node runs with \
         statistics. 1 KB = 1,000 bytes, 1 MB = 1,000,000 bytes.\n\n",
        warm = WARM_UP.as_secs(),
    );
    row(&mut out, &["Zeal's backend".into(), "Figure".into()]);
    row(&mut out, &["---".into(), "---".into()]);
    for (what, value) in figures_table {
        row(&mut out, &[what.to_string(), value]);
    }
    let targets = targets(t0, tm, t1);
    out.push('\n');
    row(
        &mut out,
        &[
            "Checked".into(),
            "Limit".into(),
            "Measured".into(),
            "Verdict".into(),
        ],
    );
    row(&mut out, &vec!["---".to_string(); 4]);
    for target in &targets {
        let verdict = if target.met { "met" } else { "**missed**" };
        row(
            &mut out,
            &[
                target.what.clone(),
                target.limit.clone(),
                target.measured.clone(),
                verdict.into(),
            ],
        );
    }
    out.push('\n');
    out.push_str(&requests);
    out.push('\n');
    out.push_str(&kinds);
    Report {
        text: out,
        figures,
        targets,
    }
}

/// A snapshot at `at` with these request counts for one fake, Zeal's count of them as
/// `sent`, and nothing else counted.
fn counted(at: Instant, requests: &[(&str, u64)], sent: u64) -> Snapshot {
    Snapshot {
        at,
        own: Own::default(),
        zeal: RowCheck::default(),
        events: [0; KINDS],
        bytes: [0; KINDS],
        phases: 0,
        lines: 0,
        idle_ticks: 0,
        failed_asks: 0,
        read_micros: 0,
        reads: 0,
        loadavg: String::new(),
        requests: vec![Requests {
            id: NodeId::new("zebrad-mainnet").expect("a valid id"),
            counts: requests
                .iter()
                .map(|(key, count)| (key.to_string(), *count))
                .collect(),
            sent,
            synced: false,
        }],
        writers: BTreeMap::from([(1, WriterIo::default())]),
        recorder: BTreeMap::from([(2, WriterIo::default())]),
        history: History::default(),
        series: 1,
    }
}

/// `snapshot` once the Dashboard asked for the node's peer list and its series: a
/// `getpeerinfo` and a `get_series` reply counted.
fn asked(mut snapshot: Snapshot) -> Snapshot {
    snapshot.requests[0].counts.insert("getpeerinfo".into(), 1);
    snapshot.requests[0].sent += 1;
    snapshot.events[Kind::Series.index()] = 1;
    snapshot
}

#[test]
fn a_run_that_fails_its_checks_appends_nothing() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("a folder");
    let out = dir.path().join("evidence.md");
    let now = Instant::now();
    let t0 = counted(now, &[("getblockchaininfo", 3), ("metrics", 2)], 5);
    let tm = asked(counted(now, &[("getblockchaininfo", 4), ("metrics", 2)], 6));

    // The metrics poll stopped, a figure came out NaN and a payload did not serialize.
    let stalled = counted(now, &[("getblockchaininfo", 5), ("metrics", 2)], 7);
    let found = problems(&t0, &tm, &stalled, &[1.0, f64::NAN], 1);
    assert_eq!(
        found,
        [
            "zebrad-mainnet got no metrics request in the window",
            "figures that are not finite: 1",
            "payloads that did not serialize: 1",
        ],
    );
    let err = append_report("a table", &found, Some(&out)).expect_err("the run is not valid");
    assert!(err.contains("no metrics request"), "{err}");
    assert!(!out.exists(), "nothing was written");

    let polled = counted(now, &[("getblockchaininfo", 5), ("metrics", 3)], 8);
    let found = problems(&t0, &tm, &polled, &[1.0, 2.5], 0);
    assert!(found.is_empty(), "{found:?}");
    append_report("a table", &found, Some(&out)).expect("a valid run is appended");
    assert_eq!(
        std::fs::read_to_string(&out).expect("the report"),
        "a table\n"
    );
}

#[test]
fn a_shown_half_without_the_dashboards_asks_is_not_fair() {
    let now = Instant::now();
    let t0 = counted(now, &[("getblockchaininfo", 3), ("metrics", 2)], 5);
    let polled = counted(now, &[("getblockchaininfo", 5), ("metrics", 3)], 8);
    // Neither the peer list nor the series were asked for while shown.
    let silent = counted(now, &[("getblockchaininfo", 4), ("metrics", 2)], 6);
    assert_eq!(
        problems(&t0, &silent, &polled, &[], 0),
        [
            "zebrad-mainnet got no getpeerinfo request while shown",
            "the Dashboard got no get_series reply while shown",
        ],
    );
    // An ask that failed brought the backend's error, not what the UI draws.
    let mut failed = counted(now, &[("getblockchaininfo", 5), ("metrics", 3)], 8);
    failed.failed_asks = 1;
    assert_eq!(
        problems(&t0, &asked(silent), &failed, &[], 0),
        ["the Dashboard's asks that failed: 1"],
    );
}

#[test]
fn the_log_files_write_syscalls_are_counted_apart() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("a folder");
    let path = dir.path().join("zebrad.log");
    let (to_writer, from_test) = std::sync::mpsc::channel::<()>();
    let (to_test, from_writer) = std::sync::mpsc::channel::<u32>();
    let writer = std::thread::Builder::new()
        .name(LOG_WRITER.into())
        .spawn(move || {
            let tid = u32::try_from(nix::unistd::gettid().as_raw())
                .expect("Linux thread ids are positive");
            let mut file = std::fs::File::create(&path).expect("a log file");
            to_test.send(tid).expect("the test waits for the thread id");
            from_test.recv().expect("the test lets the thread write");
            // An unbuffered file: one write(2) per line.
            for _ in 0..10 {
                file.write_all(b"a line\n")
                    .expect("a write to a temporary file");
            }
            to_test.send(tid).expect("the test waits for the writes");
            // Alive until the test has read its count; the channel closes when it has.
            let _ = from_test.recv();
        })
        .expect("a thread");
    let tid = from_writer.recv().expect("the writer started");
    let before = log_writers();
    to_writer.send(()).expect("the writer waits");
    from_writer.recv().expect("the writer wrote");
    let after = log_writers();
    drop(to_writer);
    writer.join().expect("the writer ends");
    assert!(before.contains_key(&tid), "{before:?} has the writer {tid}");
    let (before, after) = (before[&tid], after[&tid]);
    assert_eq!(after.syscw.saturating_sub(before.syscw), 10, "one per line");
    assert_eq!(
        after.wchar.saturating_sub(before.wchar),
        70,
        "the lines' bytes"
    );

    // A window without the writers, or with others at its end, is not a fair measurement.
    let now = Instant::now();
    let t0 = counted(now, &[("getblockchaininfo", 3), ("metrics", 2)], 5);
    let tm = asked(counted(now, &[("getblockchaininfo", 4), ("metrics", 2)], 6));
    let mut t1 = counted(now, &[("getblockchaininfo", 5), ("metrics", 3)], 8);
    t1.writers = BTreeMap::from([(2, WriterIo::default())]);
    assert_eq!(
        problems(&t0, &tm, &t1, &[], 0),
        ["a log-file writer thread started or ended in the window"],
    );
    let mut t0 = t0;
    t0.writers.clear();
    assert_eq!(
        problems(&t0, &tm, &t1, &[], 0),
        ["no `zebrad-log-writer` thread was found, so the log files' writes are not counted"],
    );
    // The same for the Recorder's thread.
    let t0 = counted(now, &[("getblockchaininfo", 3), ("metrics", 2)], 5);
    let mut t1 = counted(now, &[("getblockchaininfo", 5), ("metrics", 3)], 8);
    t1.recorder.clear();
    assert_eq!(
        problems(&t0, &tm, &t1, &[], 0),
        [
            "not one `zeal-recorder` thread through the window, so the history's storage is not counted"
        ],
    );
}

/// The log-file writer thread 1, after `syscw` writes of `wchar` bytes.
fn writer(syscw: u64, wchar: u64) -> BTreeMap<u32, WriterIo> {
    BTreeMap::from([(
        1,
        WriterIo {
            syscw,
            wchar,
            ..WriterIo::default()
        },
    )])
}

/// What `targets` says of a window shown for 300 s, then hidden for 300 s, whose three
/// snapshots `change` changes first: met, as given, by Zeal's cadence.
fn verdicts(change: impl Fn(&mut Snapshot, &mut Snapshot, &mut Snapshot)) -> Vec<(String, bool)> {
    let start = Instant::now();
    let shown = Duration::from_secs(300);
    // Ten minutes at eight requests a minute, as Zeal polls a node, and its peer list four
    // times a minute while it is on screen in a shown window.
    let mut t0 = counted(start, &[("getblockchaininfo", 10), ("metrics", 2)], 12);
    let mut tm = counted(
        start + shown,
        &[
            ("getblockchaininfo", 40),
            ("metrics", 12),
            ("getpeerinfo", 20),
        ],
        72,
    );
    let mut t1 = counted(
        start + 2 * shown,
        &[
            ("getblockchaininfo", 70),
            ("metrics", 22),
            ("getpeerinfo", 20),
        ],
        112,
    );
    // A tick every 5 s while shown, then none; the series' seven replies every 30 s.
    tm.events[Kind::Tick.index()] = 60;
    t1.events[Kind::Tick.index()] = 60;
    tm.events[Kind::Series.index()] = 70;
    t1.events[Kind::Series.index()] = 70;
    // One write a second, of 20 KB.
    t1.writers = writer(600, 12_000_000);
    // Zeal's row as getrusage, give or take a clock tick.
    t0.zeal = RowCheck {
        row_cpu: 10.0,
        row_written: 1_000_000,
        usage_cpu: 10.004,
        usage_written: 1_000_000,
    };
    t1.zeal = RowCheck {
        row_cpu: 13.0,
        row_written: 9_000_000,
        usage_cpu: 13.006,
        usage_written: 9_000_000,
    };
    change(&mut t0, &mut tm, &mut t1);
    targets(&t0, &tm, &t1)
        .into_iter()
        .map(|target| (target.what, target.met))
        .collect()
}

/// The targets of [`verdicts`] that were missed.
fn missed(change: impl Fn(&mut Snapshot, &mut Snapshot, &mut Snapshot)) -> Vec<String> {
    verdicts(change)
        .into_iter()
        .filter(|(_, met)| !met)
        .map(|(what, _)| what)
        .collect()
}

#[test]
fn the_targets_hold_at_zeals_cadence_and_each_miss_is_named() {
    let all = verdicts(|_, _, _| ());
    assert_eq!(all.len(), 8, "{all:?}");
    assert!(missed(|_, _, _| ()).is_empty(), "{all:?}");

    // 26 requests a minute while hidden to a node that syncs, 90 more than Zeal counted.
    let more = missed(|_, _, t1| {
        t1.requests[0].counts.insert("getinfo".into(), 90);
    });
    assert_eq!(
        more,
        [
            "Requests to `zebrad-mainnet`",
            "Zeal's count of its requests to each fake (`NodeHandle.requests`)",
        ]
    );
    // 16 a minute is too many at the tip, not while syncing.
    let at_tip = |synced: bool| {
        missed(move |_, _, t1| {
            t1.requests[0].counts.insert("getinfo".into(), 40);
            t1.requests[0].sent = 152;
            t1.requests[0].synced = synced;
        })
    };
    assert!(at_tip(false).is_empty());
    assert_eq!(at_tip(true), ["Requests to `zebrad-mainnet`"]);
    // The node on screen: Zeal's ten polls a minute and its peer list four times make 14,
    // under the syncing limit, over the synced one; the hidden half's 10 do not dilute them.
    let on_screen = |synced: bool| {
        missed(move |_, tm, t1| {
            for (snapshot, each, sent) in [(&mut *tm, 5, 82), (&mut *t1, 10, 132)] {
                for key in ["getinfo", "getmempoolinfo"] {
                    snapshot.requests[0].counts.insert(key.into(), each);
                }
                snapshot.requests[0].sent = sent;
            }
            tm.requests[0].synced = synced;
        })
    };
    assert!(on_screen(false).is_empty());
    assert_eq!(on_screen(true), ["Requests to `zebrad-mainnet`"]);

    // The peer list: four a minute and one more, while shown, and none while hidden.
    let peers = "`getpeerinfo`: the peer list of the node on screen, while shown";
    let asked_hidden = missed(|_, _, t1| {
        t1.requests[0].counts.insert("getpeerinfo".into(), 21);
        t1.requests[0].sent = 113;
    });
    assert_eq!(asked_hidden, [peers]);
    let five_a_minute = missed(|_, tm, t1| {
        for (snapshot, sent) in [(&mut *tm, 77), (&mut *t1, 117)] {
            snapshot.requests[0].counts.insert("getpeerinfo".into(), 25);
            snapshot.requests[0].sent = sent;
        }
    });
    assert_eq!(five_a_minute, [peers]);

    // A tick more than one every 5 s, unless a phase changed meanwhile.
    let ticks = |phases: u64| {
        missed(move |_, tm, t1| {
            tm.events[Kind::Tick.index()] = 62;
            t1.events[Kind::Tick.index()] = 62;
            tm.phases = phases;
            t1.phases = phases;
        })
    };
    assert_eq!(ticks(0), ["Ticks while shown"]);
    assert!(ticks(1).is_empty());

    // Anything but a status while hidden.
    for kind in [
        Kind::Tick,
        Kind::Herd,
        Kind::Logs,
        Kind::Peers,
        Kind::Series,
    ] {
        let found = missed(|_, _, t1| t1.events[kind.index()] += 1);
        assert_eq!(
            found,
            ["Ticks, herd events, log batches and replies to the Dashboard while hidden"]
        );
    }
    assert!(missed(|_, _, t1| t1.events[Kind::Status.index()] += 3).is_empty());

    // Two writes a second, unless their bytes filled the buffer that often.
    let writes = |wchar: u64| missed(move |_, _, t1| t1.writers = writer(1_200, wchar));
    assert_eq!(
        writes(12_000_000),
        ["Write syscalls to each node's log file"]
    );
    assert!(writes(600 * LOG_BUFFER).is_empty());

    // Zeal's row 12 % off getrusage, in each figure.
    let cpu = missed(|_, _, t1| t1.zeal.row_cpu = 13.36);
    assert_eq!(cpu, ["Zeal's row: CPU, against `getrusage`"]);
    let written = missed(|_, _, t1| t1.zeal.row_written = 9_960_000);
    assert_eq!(written, ["Zeal's row: bytes written, against `getrusage`"]);
}

#[test]
fn a_quiet_windows_row_may_be_two_clock_ticks_and_a_log_buffer_off_getrusage() {
    let tick = 1.0 / float(clock_ticks());
    // A quiet window: 5 ticks of CPU and 40 KB written, by getrusage. The row reads
    // `row_ticks` of them, and `row_written` bytes.
    let quiet = |row_ticks: f64, row_written: u64| {
        missed(move |t0, _, t1| {
            t0.zeal = RowCheck {
                row_cpu: 1.0,
                row_written: 1_000_000,
                usage_cpu: 1.0,
                usage_written: 1_000_000,
            };
            t1.zeal = RowCheck {
                row_cpu: 1.0 + row_ticks * tick,
                row_written,
                usage_cpu: 1.0 + 5.0 * tick,
                usage_written: 1_040_000,
            };
        })
    };
    // Two ticks low, the most the cut to whole ticks takes, and 32 KB more: a log buffer
    // dirtied between the hub's read and getrusage.
    assert!(
        quiet(3.0, 1_072_000).is_empty(),
        "{:?}",
        quiet(3.0, 1_072_000)
    );
    // Three ticks, or 70 KB, is more than the readings explain.
    assert_eq!(
        quiet(2.0, 1_040_000),
        ["Zeal's row: CPU, against `getrusage`"]
    );
    assert_eq!(
        quiet(5.0, 1_110_000),
        ["Zeal's row: bytes written, against `getrusage`"]
    );
}
