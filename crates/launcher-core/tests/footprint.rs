//! Zeal's own footprint while it runs four fake zebrads, wired the way the app's `start`
//! (`src-tauri/src/lib.rs`) wires them: the registry with production intervals, the
//! computer's sampler and the herd, plus a model of `src-tauri/src/bridge.rs` that serializes
//! every event and log batch the bridge would send and counts them. This test process stands
//! in for Zeal's backend: its CPU, memory, threads and I/O are the figures, and the nodes are
//! its children.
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
    registry::{self, NodeHandle, NodeSummary, RegistryConfig, RegistryHandle},
    resources::MachineSampler,
    rpc::RpcClient,
    settings::SettingsStore,
    supervisor::{LogSubscription, StartOptions},
};
use launcher_types::{
    LogLine, MachineResources, Network, NodeDraft, NodeEvent, NodeId, NodeInfo, NodeKind, NodePort,
    NodeProgram, Phase, PortRole, events,
};
use serde::Serialize;
use serde_json::json;
use tokio::{
    sync::{broadcast::error::RecvError, watch},
    task::JoinHandle,
    time::MissedTickBehavior,
};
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
/// The bridge's log batch interval and size, and its herd throttle (`src-tauri/src/bridge.rs`).
const LOG_BATCH_INTERVAL: Duration = Duration::from_millis(100);
const MAX_LOG_BATCH: usize = 1000;
const HERD_INTERVAL: Duration = Duration::from_secs(1);
/// The name of each node's log-file writer thread (`crates/launcher-core/src/logfile.rs`):
/// its write syscalls are the log files', counted apart from the sockets' and the wakeups'.
const LOG_WRITER: &str = "zebrad-log-writer";
/// How much of a thread's name `/proc/<pid>/task/<tid>/comm` shows: 16 bytes with the NUL.
const COMM_LEN: usize = 15;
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
    let registry = registry::spawn(config, settings.clone()).expect("the registry");
    // As `start` in src-tauri/src/lib.rs.
    let machine = MachineSampler::spawn(registry.watch_data_dirs());
    let herd = herd::spawn(&registry, HerdConfig::default());
    let ipc = Arc::new(Ipc::default());
    bridge(&ipc, &registry, machine, &herd);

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
    let fakes: Vec<NodeHandle> = nodes
        .iter()
        .filter(|node| node.id.as_str() != REAL_ID)
        .cloned()
        .collect();
    let pids: Vec<Option<u32>> = nodes.iter().map(|n| n.supervisor.status().pid).collect();

    tokio::time::sleep(WARM_UP).await;
    let t0 = snapshot(&ipc, &reads, &fakes).await;
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let t1 = snapshot(&ipc, &reads, &fakes).await;
    for (node, pid) in nodes.iter().zip(&pids) {
        let status = node.supervisor.status();
        assert_eq!(status.phase, Phase::Running, "{} ran to the end", node.id);
        assert_eq!(status.pid, *pid, "{} kept its first run", node.id);
    }

    let (text, figures) = report(&t0, &t1, real.as_deref());
    println!("{text}");
    let problems = problems(&t0, &t1, &figures, ipc.failures.load(Ordering::Relaxed));
    within_limit(STOP_LIMIT, "stopping the nodes", registry.shutdown()).await;
    let out = std::env::var_os("ZEAL_FOOTPRINT_OUT").map(from_root);
    if let Err(err) = append_report(&text, &problems, out.as_deref()) {
        panic!("{err}");
    }
}

/// Why the window from `t0` to `t1` is not a fair measurement, empty when it is: each fake
/// was polled for its status and its metrics, every figure is finite, every payload
/// serialized (`failures` counts the ones that did not), and the same log-file writer threads
/// ran at both ends.
fn problems(t0: &Snapshot, t1: &Snapshot, figures: &[f64], failures: u64) -> Vec<String> {
    let mut problems = Vec::new();
    for ((id, before), (_, after)) in t0.requests.iter().zip(&t1.requests) {
        for key in ["getblockchaininfo", "metrics"] {
            let count = |counts: &BTreeMap<String, u64>| counts.get(key).copied().unwrap_or(0);
            if count(after).saturating_sub(count(before)) == 0 {
                problems.push(format!("{id} got no {key} request in the window"));
            }
        }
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
    problems
}

/// Appends the report `text` to `out`, but only for a run without `problems`: a run that
/// failed its checks leaves the file as it was, so no table in it looks like evidence
/// without being it.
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

/// What the bridge sends: its events, then the log channel's batches.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Nodes,
    Status,
    NodeStats,
    NodeDetails,
    Metrics,
    NodeResources,
    MachineResources,
    Herd,
    Logs,
}

impl Kind {
    const ALL: [Kind; 9] = [
        Kind::Nodes,
        Kind::Status,
        Kind::NodeStats,
        Kind::NodeDetails,
        Kind::Metrics,
        Kind::NodeResources,
        Kind::MachineResources,
        Kind::Herd,
        Kind::Logs,
    ];

    fn name(self) -> &'static str {
        match self {
            Kind::Nodes => events::NODES,
            Kind::Status => events::STATUS,
            Kind::NodeStats => events::NODE_STATS,
            Kind::NodeDetails => events::NODE_DETAILS,
            Kind::Metrics => events::METRICS,
            Kind::NodeResources => events::NODE_RESOURCES,
            Kind::MachineResources => events::MACHINE_RESOURCES,
            Kind::Herd => events::HERD,
            Kind::Logs => "log batches (channel)",
        }
    }

    fn index(self) -> usize {
        // A fieldless enum's discriminant: 0 to 8, its place in `ALL`.
        self as usize
    }
}

/// The bridge model's counters, shared by its tasks.
#[derive(Default)]
struct Ipc {
    events: [AtomicU64; 9],
    bytes: [AtomicU64; 9],
    /// Log lines in the batches, gap markers left out.
    lines: AtomicU64,
    /// Ticks of the log batchers that found no line to send: wakeups for nothing.
    idle_ticks: AtomicU64,
    /// Payloads serde_json refused; Tauri would log each and send nothing.
    failures: AtomicU64,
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

/// The model of the bridge `setup` starts: `forward_nodes`, `forward_machine_resources` and
/// `forward_herd`, with the log subscription the UI makes for every node.
fn bridge(
    ipc: &Arc<Ipc>,
    registry: &RegistryHandle,
    machine: watch::Receiver<Option<MachineResources>>,
    herd: &HerdHandle,
) {
    tokio::spawn(forward_list(ipc.clone(), registry.watch_summaries()));
    tokio::spawn(forward_nodes(ipc.clone(), registry.watch_nodes()));
    tokio::spawn(forward_watch(
        ipc.clone(),
        Kind::MachineResources,
        None,
        machine,
    ));
    for network in herd::NETWORKS {
        let ipc = ipc.clone();
        tokio::spawn(throttle(herd.watch(network), HERD_INTERVAL, move |view| {
            ipc.send(Kind::Herd, &view)
        }));
    }
}

/// `forward_nodes`: each published handle's forwarders, ended when it leaves the list.
async fn forward_nodes(ipc: Arc<Ipc>, mut nodes: watch::Receiver<Arc<Vec<NodeHandle>>>) {
    let mut running: Vec<(u64, Vec<JoinHandle<()>>)> = Vec::new();
    loop {
        let current = nodes.borrow_and_update().clone();
        running.retain(|(serial, tasks)| {
            let keep = current.iter().any(|node| node.serial == *serial);
            if !keep {
                tasks.iter().for_each(JoinHandle::abort);
            }
            keep
        });
        for node in current.iter() {
            if !running.iter().any(|(serial, _)| *serial == node.serial) {
                running.push((node.serial, forward_node(&ipc, node)));
            }
        }
        if nodes.changed().await.is_err() {
            return;
        }
    }
}

fn forward_node(ipc: &Arc<Ipc>, node: &NodeHandle) -> Vec<JoinHandle<()>> {
    let id = || Some(node.id.clone());
    vec![
        tokio::spawn(forward_watch(
            ipc.clone(),
            Kind::Status,
            id(),
            node.supervisor.watch_status(),
        )),
        tokio::spawn(forward_watch(
            ipc.clone(),
            Kind::NodeStats,
            id(),
            node.stats.clone(),
        )),
        tokio::spawn(forward_watch(
            ipc.clone(),
            Kind::NodeDetails,
            id(),
            node.details.clone(),
        )),
        tokio::spawn(forward_watch(
            ipc.clone(),
            Kind::Metrics,
            id(),
            node.metrics.clone(),
        )),
        tokio::spawn(forward_watch(
            ipc.clone(),
            Kind::NodeResources,
            id(),
            node.resources.clone(),
        )),
        tokio::spawn(forward_logs(ipc.clone(), node.clone())),
    ]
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

/// `forward_watch`, or `forward_value` without a node: the value now and on every change.
async fn forward_watch<T: Clone + Serialize>(
    ipc: Arc<Ipc>,
    kind: Kind,
    node: Option<NodeId>,
    mut rx: watch::Receiver<T>,
) {
    loop {
        let value = rx.borrow_and_update().clone();
        match &node {
            Some(node) => ipc.send(
                kind,
                &NodeEvent {
                    node: node.clone(),
                    value,
                },
            ),
            None => ipc.send(kind, &value),
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// `throttle`: the value now and after every change, at most once per `interval`.
async fn throttle<T: Clone>(
    mut rx: watch::Receiver<T>,
    interval: Duration,
    mut send: impl FnMut(T),
) {
    loop {
        let value = rx.borrow_and_update().clone();
        send(value);
        tokio::time::sleep(interval).await;
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// The `subscribe_logs` command and `pump_logs`: the history, then live lines in batches every
/// [`LOG_BATCH_INTERVAL`], a gap marker for lines the feed dropped.
async fn forward_logs(ipc: Arc<Ipc>, node: NodeHandle) {
    let mine = node.log_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let Ok(LogSubscription { history, mut live }) = node.supervisor.subscribe().await else {
        return;
    };
    let active = || node.log_generation.load(Ordering::SeqCst) == mine;
    let send = |batch: Vec<LogLine>| {
        let lines = batch.iter().filter(|line| !line.is_gap_marker()).count();
        ipc.lines
            .fetch_add(u64::try_from(lines).unwrap_or(u64::MAX), Ordering::Relaxed);
        ipc.send(Kind::Logs, &batch);
    };
    for chunk in history.chunks(MAX_LOG_BATCH) {
        if !active() {
            return;
        }
        send(chunk.iter().map(|line| LogLine::clone(line)).collect());
    }
    let mut batch = Vec::new();
    let mut dropped = 0u64;
    let mut tick = tokio::time::interval(LOG_BATCH_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            received = live.recv() => match received {
                Ok(line) => {
                    if dropped > 0 {
                        batch.push(LogLine::gap_marker(dropped, line.seq.saturating_sub(1)));
                        dropped = 0;
                    }
                    batch.push(Arc::unwrap_or_clone(line));
                    if batch.len() >= MAX_LOG_BATCH {
                        send(std::mem::take(&mut batch));
                    }
                }
                Err(RecvError::Lagged(n)) => dropped = dropped.saturating_add(n),
                Err(RecvError::Closed) => {
                    if !batch.is_empty() {
                        send(batch);
                    }
                    return;
                }
            },
            _ = tick.tick() => {
                if !active() {
                    return;
                }
                if batch.is_empty() {
                    ipc.idle_ticks.fetch_add(1, Ordering::Relaxed);
                } else {
                    send(std::mem::take(&mut batch));
                }
            }
        }
    }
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

/// The write syscalls of each log-file writer thread of this process, by thread id, from
/// `/proc/self/task/<tid>/io`, which counts that thread alone. `/proc/self/io` adds up every
/// thread's, the sockets' writes and the runtime's wakeups (an eventfd write each) included.
fn log_writers() -> BTreeMap<u32, u64> {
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
        if !is_log_writer(comm.trim_end_matches('\n')) {
            continue;
        }
        let Ok(io) = std::fs::read_to_string(task.path().join("io")) else {
            continue;
        };
        writers.insert(tid, count_of(&io, "syscw"));
    }
    writers
}

/// Everything counted, at one moment.
struct Snapshot {
    at: Instant,
    own: Own,
    events: [u64; 9],
    bytes: [u64; 9],
    lines: u64,
    idle_ticks: u64,
    read_micros: u64,
    reads: u64,
    loadavg: String,
    /// Each fake's `fakegetcallcounts`.
    requests: Vec<(NodeId, BTreeMap<String, u64>)>,
    /// Each log-file writer thread's write syscalls, by thread id.
    writers: BTreeMap<u32, u64>,
}

async fn snapshot(ipc: &Ipc, reads: &TreeReads, fakes: &[NodeHandle]) -> Snapshot {
    let load = |counters: &[AtomicU64; 9]| counters.each_ref().map(|c| c.load(Ordering::Relaxed));
    let at = Instant::now();
    let own = own();
    let writers = log_writers();
    let events = load(&ipc.events);
    let bytes = load(&ipc.bytes);
    let lines = ipc.lines.load(Ordering::Relaxed);
    let idle_ticks = ipc.idle_ticks.load(Ordering::Relaxed);
    let read_micros = reads.micros.load(Ordering::Relaxed);
    let read_count = reads.count.load(Ordering::Relaxed);
    let loadavg = std::fs::read_to_string("/proc/loadavg")
        .map(|text| {
            text.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_else(|err| format!("unread: {err}"));
    let mut requests = Vec::new();
    for node in fakes {
        let addr = node
            .supervisor
            .status()
            .rpc_addr
            .expect("a running fake has its RPC address");
        let client = RpcClient::new(addr, node.paths.rpc_cookie_file()).expect("an RPC client");
        let counts = within_limit(
            CALL_LIMIT,
            "fakegetcallcounts",
            client.call("fakegetcallcounts", json!([])),
        )
        .await
        .unwrap_or_else(|err| panic!("{} answered fakegetcallcounts: {err}", node.id));
        requests.push((node.id.clone(), counts));
    }
    Snapshot {
        at,
        own,
        events,
        bytes,
        lines,
        idle_ticks,
        read_micros,
        reads: read_count,
        loadavg,
        requests,
        writers,
    }
}

/// A count as a float: the counts here stay far below 2^53, where `f64` is exact.
fn float(n: u64) -> f64 {
    n as f64
}

/// One markdown table row.
fn row(out: &mut String, cells: &[String]) {
    out.push_str("| ");
    out.push_str(&cells.join(" | "));
    out.push_str(" |\n");
}

/// The report of the window from `t0` to `t1` in markdown, and every figure in it.
fn report(t0: &Snapshot, t1: &Snapshot, real: Option<&Path>) -> (String, Vec<f64>) {
    let mut figures = Vec::new();
    let mut fig = |x: f64| {
        figures.push(x);
        x
    };
    let secs = fig(t1.at.duration_since(t0.at).as_secs_f64());
    let minutes = secs / 60.0;
    let per_min = |a: u64, b: u64| float(b.saturating_sub(a)) / minutes;
    let ticks = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())
        .expect("Linux reports its clock ticks per second");
    let seconds_of = |a: u64, b: u64| float(b.saturating_sub(a)) / float(ticks);
    let cpu = fig(seconds_of(t0.own.cpu_ticks, t1.own.cpu_ticks));
    let cpu_pct = fig(cpu / secs * 100.0);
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
        .filter_map(|(tid, after)| Some(after.saturating_sub(*t0.writers.get(tid)?)))
        .sum();
    let syscw = fig(float(all_writes) / minutes);
    let log_syscw = fig(float(log_writes) / minutes);
    let other_syscw = fig(float(all_writes.saturating_sub(log_writes)) / minutes);
    let lines = fig(per_min(t0.lines, t1.lines));
    let idle_ticks = fig(per_min(t0.idle_ticks, t1.idle_ticks));
    let five_s = secs / 5.0;
    let read_ms = fig(float(t1.read_micros.saturating_sub(t0.read_micros)) / 1000.0 / five_s);
    let reads = fig(float(t1.reads.saturating_sub(t0.reads)) / five_s);

    // Requests per minute: a row per key, a column per fake.
    let mut requests = String::new();
    let mut header = vec!["Requests/min".to_string()];
    header.extend(t1.requests.iter().map(|(id, _)| format!("`{id}`")));
    row(&mut requests, &header);
    row(&mut requests, &vec!["---".to_string(); header.len()]);
    let pairs = || {
        t0.requests
            .iter()
            .zip(&t1.requests)
            .map(|((_, a), (_, b))| (a, b))
    };
    for key in REQUEST_KEYS {
        let mut cells = vec![format!("`{key}`")];
        for (before, after) in pairs() {
            cells.push(format!("{:.1}", fig(per_min(before[key], after[key]))));
        }
        row(&mut requests, &cells);
    }
    let totals: Vec<f64> = pairs()
        .map(|(before, after)| fig(per_min(before.values().sum(), after.values().sum())))
        .collect();
    let mut cells = vec!["total".to_string()];
    cells.extend(totals.iter().map(|total| format!("**{total:.1}**")));
    row(&mut requests, &cells);
    let fakes = float(u64::try_from(totals.len()).unwrap_or(u64::MAX));
    let mean_requests = fig(totals.iter().sum::<f64>() / fakes);

    // What reached the UI, by kind.
    let mut kinds = String::new();
    row(
        &mut kinds,
        &["Sent to the UI".into(), "per min".into(), "KB/min".into()],
    );
    row(&mut kinds, &["---".into(), "---".into(), "---".into()]);
    let (mut events, mut kb) = (0.0, 0.0);
    for kind in Kind::ALL {
        let i = kind.index();
        let count = fig(per_min(t0.events[i], t1.events[i]));
        let size = fig(per_min(t0.bytes[i], t1.bytes[i]) / 1000.0);
        events += count;
        kb += size;
        row(
            &mut kinds,
            &[
                format!("`{}`", kind.name()),
                format!("{count:.1}"),
                format!("{size:.1}"),
            ],
        );
    }
    row(
        &mut kinds,
        &[
            "total".into(),
            format!("**{events:.1}**"),
            format!("**{kb:.1}**"),
        ],
    );

    let figures_table = [
        ("CPU", format!("{cpu:.2} s, {cpu_pct:.2} % of a core")),
        ("RSS", format!("peak {peak_rss:.1} MB, final {rss:.1} MB")),
        ("Threads", t1.own.threads.to_string()),
        (
            "Storage written, net of cancelled writes",
            format!("{storage:.1} KB/min"),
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
            "Requests to each fake",
            format!("{mean_requests:.1}/min (mean)"),
        ),
        (
            "Events and log batches to the UI",
            format!("{events:.1}/min, {kb:.1} KB/min"),
        ),
        ("Log lines delivered", format!("{lines:.1}/min")),
        (
            "Log batcher wakeups with nothing to send",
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
        "### Zeal's footprint: {nodes}, {secs:.0} s\n\n\
         Host: {host}. Fakes: {env}. The window opens {warm} s after every node runs with \
         statistics. 1 KB = 1,000 bytes, 1 MB = 1,000,000 bytes.\n\n",
        warm = WARM_UP.as_secs(),
    );
    row(&mut out, &["Zeal's backend".into(), "Figure".into()]);
    row(&mut out, &["---".into(), "---".into()]);
    for (what, value) in figures_table {
        row(&mut out, &[what.to_string(), value]);
    }
    out.push('\n');
    out.push_str(&requests);
    out.push('\n');
    out.push_str(&kinds);
    (out, figures)
}

/// A snapshot with these request counts for one fake, and nothing else counted.
fn counted(requests: &[(&str, u64)]) -> Snapshot {
    Snapshot {
        at: Instant::now(),
        own: Own::default(),
        events: [0; 9],
        bytes: [0; 9],
        lines: 0,
        idle_ticks: 0,
        read_micros: 0,
        reads: 0,
        loadavg: String::new(),
        requests: vec![(
            NodeId::new("zebrad-mainnet").expect("a valid id"),
            requests
                .iter()
                .map(|(key, count)| (key.to_string(), *count))
                .collect(),
        )],
        writers: BTreeMap::from([(1, 0)]),
    }
}

#[test]
fn a_run_that_fails_its_checks_appends_nothing() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("a folder");
    let out = dir.path().join("evidence.md");
    let t0 = counted(&[("getblockchaininfo", 3), ("metrics", 2)]);

    // The metrics poll stopped, a figure came out NaN and a payload did not serialize.
    let stalled = counted(&[("getblockchaininfo", 5), ("metrics", 2)]);
    let found = problems(&t0, &stalled, &[1.0, f64::NAN], 1);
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

    let polled = counted(&[("getblockchaininfo", 5), ("metrics", 3)]);
    let found = problems(&t0, &polled, &[1.0, 2.5], 0);
    assert!(found.is_empty(), "{found:?}");
    append_report("a table", &found, Some(&out)).expect("a valid run is appended");
    assert_eq!(
        std::fs::read_to_string(&out).expect("the report"),
        "a table\n"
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
    assert_eq!(after[&tid].saturating_sub(before[&tid]), 10, "one per line");

    // A window without the writers, or with others at its end, is not a fair measurement.
    let t0 = counted(&[("getblockchaininfo", 3), ("metrics", 2)]);
    let mut t1 = counted(&[("getblockchaininfo", 5), ("metrics", 3)]);
    t1.writers = BTreeMap::from([(2, 0)]);
    assert_eq!(
        problems(&t0, &t1, &[], 0),
        ["a log-file writer thread started or ended in the window"],
    );
    let mut t0 = t0;
    t0.writers.clear();
    assert_eq!(
        problems(&t0, &t1, &[], 0),
        ["no `zebrad-log-writer` thread was found, so the log files' writes are not counted"],
    );
}
