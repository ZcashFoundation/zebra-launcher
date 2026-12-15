//! The Alerts task over fake-zebrads on Mainnet, wired as `launcher_core::zeal::start` wires it
//! (the registry, the Recorder, PeerWatch and the herd), with short thresholds: a chain split
//! raised with its last common block and both hashes, then resolved once healed, also with one
//! side syncing 2,000 blocks behind; a stall of one node and of the whole chain; a first sync
//! with its times, forgotten with the node's data and at its removal; an end-of-support halt
//! and a give-up; and a panic, after which the task starts again from `alerts.json`, raises
//! ZEAL ERROR and sends nothing again. With perf on, its probe set probes the synced nodes and
//! never a syncing one.

use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use launcher_core::{
    alerts::{self, AlertsConfig, Thresholds},
    herd::{self, HerdConfig},
    monitor::Cadence,
    nodes::NodeSpec,
    paths::Paths,
    peers::{self, PeerWatchHandle},
    policy::RestartPolicy,
    recorder::{self, RecorderConfig},
    registry::{self, NodeHandle, RegistryConfig, RegistryHandle},
    settings::{SettingsHandle, SettingsStore},
    supervisor::StartOptions,
};
use launcher_types::{
    Network, NodeDraft, NodeId, NodeKind, NodePort, NodeProgram, Phase, PortRole,
    alerts::{Alert, AlertKind},
    peers::PEERS_EVERY,
    status::{Mode, StatusDoc},
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

#[path = "support/helpers.rs"]
mod support;
use support::{fake_zebrad, free_ports, within, within_limit};

#[path = "../src/bin/fake/chain.rs"]
mod chain;

/// A Mainnet height well below every pinned release's end of support.
const H: u64 = 3_551_204;
/// How long an alert may take: a few steps of the rules, each 0.6 s apart, and a few rounds of
/// the herd.
const ALERT_WITHIN: Duration = Duration::from_secs(30);

/// One fake node: its chain (`FAKE_ZEBRAD_CHAIN`), its mode (`FAKE_ZEBRAD_MODE`) and how slowly
/// it answers `getblock` (`FAKE_ZEBRAD_GETBLOCK_DELAY_MS`).
#[derive(Clone, Copy)]
struct Fake {
    chain: &'static str,
    mode: &'static str,
    getblock_ms: u64,
}

const fn fake(chain: &'static str) -> Fake {
    Fake {
        chain,
        mode: "ok",
        getblock_ms: 0,
    }
}

/// How a test measures perf: the grid's tick, the thresholds' warm-up and close (seconds) and
/// blocks, whether the settings turn it on, and whether the monitors poll at M3's cadence
/// rather than every 200 ms.
#[derive(Clone, Copy)]
struct Perf {
    tick: Duration,
    warmup: u64,
    close: u64,
    min_n: usize,
    enabled: bool,
    m3_cadence: bool,
}

/// Perf as Zeal measures by default, with the monitors every 200 ms.
const PERF: Perf = Perf {
    tick: Duration::from_secs(1),
    warmup: 600,
    close: 600,
    min_n: 100,
    enabled: true,
    m3_cadence: false,
};

/// Zeal over the fakes, and what its Alerts task publishes.
struct Zeal {
    _dir: tempfile::TempDir,
    paths: Paths,
    settings: SettingsHandle,
    registry: RegistryHandle,
    _peers: PeerWatchHandle,
    nodes: Vec<NodeHandle>,
    status: watch::Receiver<Arc<StatusDoc>>,
    alerts: mpsc::Receiver<Alert>,
    /// The perf figures the Alerts task publishes.
    perf: Option<watch::Receiver<Arc<launcher_core::perf::summary::PerfState>>>,
    /// The control file of each node, by its position.
    controls: Vec<PathBuf>,
    /// Makes the task's next tick panic.
    panic: Arc<AtomicBool>,
    restarts: Arc<AtomicU64>,
}

fn ports(free: &mut impl Iterator<Item = u16>) -> Vec<NodePort> {
    let roles = [
        PortRole::P2p,
        PortRole::Rpc,
        PortRole::Metrics,
        PortRole::Health,
    ];
    let port = |role| NodePort {
        role,
        port: free.next().expect("four ports a node"),
    };
    roles.into_iter().map(port).collect()
}

/// Starts Zeal over `fakes`, the first as its first node, then starts each and waits for each
/// that should run to answer.
async fn start(fakes: &[Fake]) -> Zeal {
    start_with(fakes, None).await
}

/// [`start`], measuring perf as `perf` says.
async fn start_with(fakes: &[Fake], perf: Option<Perf>) -> Zeal {
    let dir = tempfile::tempdir().expect("a folder");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("folders");
    let settings = SettingsStore::open(&paths).expect("settings");
    let mut free = free_ports(4 * fakes.len()).into_iter();
    let first = NodeSpec {
        ports: ports(&mut free),
        ..NodeSpec::first(Network::Mainnet)
    };
    let mut ids = vec![first.id.clone()];
    ids.extend((1..fakes.len()).map(|i| NodeId::new(format!("fake-{i}")).expect("an id")));
    within(settings.save_nodes(vec![first]))
        .await
        .expect("saved");
    let enabled = perf.is_none_or(|perf| perf.enabled);
    within(settings.update(move |s| (s.first_run_done, s.perf.enabled) = (true, enabled)))
        .await
        .expect("saved");
    let controls: Vec<PathBuf> = (0..fakes.len())
        .map(|i| dir.path().join(format!("control-{i}")))
        .collect();
    for control in &controls {
        std::fs::write(control, "").expect("an empty control file");
    }
    let per_node: Vec<(NodeId, Fake, PathBuf)> = ids
        .iter()
        .cloned()
        .zip(fakes.iter().copied())
        .zip(controls.iter().cloned())
        .map(|((id, fake), control)| (id, fake, control))
        .collect();
    let mut config = RegistryConfig::with_resolver(paths.clone(), |_| Ok(fake_zebrad()));
    config.customize = Some(Arc::new(move |spec, supervisor| {
        let (_, fake, control) = (per_node.iter())
            .find(|(id, ..)| *id == spec.id)
            .expect("every node is a fake");
        supervisor.command.env.extend([
            ("FAKE_ZEBRAD_MODE".into(), fake.mode.into()),
            ("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "200".into()),
            ("FAKE_ZEBRAD_CHAIN".into(), fake.chain.into()),
            ("FAKE_ZEBRAD_CONTROL".into(), OsString::from(control)),
            (
                "FAKE_ZEBRAD_GETBLOCK_DELAY_MS".into(),
                fake.getblock_ms.to_string().into(),
            ),
        ]);
        supervisor.stop_grace = Duration::from_secs(3);
        supervisor.exit_drain = Duration::from_millis(500);
        supervisor.restart = RestartPolicy {
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(200),
            window: Duration::from_secs(60),
            max_crashes: 3,
        };
    }));
    if !perf.is_some_and(|perf| perf.m3_cadence) {
        config.monitor_cadence = Cadence::uniform(Duration::from_millis(200));
        config.metrics_interval = Duration::from_millis(200);
    }
    let (recorder_tx, recorder_rx) = recorder::channel();
    config.recorder = Some(recorder_tx.clone());
    let (forget_tx, forget_rx) = alerts::channel();
    config.alerts = Some(forget_tx);
    let (link, ends) = launcher_core::perf::link();
    for plan in &ends.plans {
        plan.send_modify(|plan| plan.tick = perf.map_or(PERF.tick, |perf| perf.tick));
    }
    let figures = perf.map(|_| ends.state.subscribe());
    config.perf = perf.is_some().then_some(link);
    let registry = registry::spawn(config, settings.clone()).expect("the registry");
    for (i, id) in ids.iter().enumerate().skip(1) {
        let draft = NodeDraft {
            kind: NodeKind::Zebrad,
            network: Network::Mainnet,
            name: format!("Fake {i}"),
            id: Some(id.clone()),
            ports: Some(ports(&mut free)),
            data_dir: None,
            program: NodeProgram::Bundled,
            autostart: false,
            prune: false,
        };
        within(registry.add(draft)).await.expect("added");
    }
    let restarts = Arc::new(AtomicU64::new(0));
    let peers = peers::spawn(&registry, PEERS_EVERY, restarts.clone());
    let machine = watch::channel(None).1;
    let recorder = recorder::spawn(
        RecorderConfig {
            every: Duration::from_millis(200),
            ..RecorderConfig::new(paths.clone())
        },
        (recorder_tx, recorder_rx),
        recorder::Sources::of(&registry, machine.clone(), peers.samples.clone()),
    )
    .expect("the recorder");
    let herd = herd::spawn(
        &registry,
        HerdConfig {
            every: Duration::from_millis(300),
            restarts: restarts.clone(),
            ..HerdConfig::default()
        },
    );
    let panic = Arc::new(AtomicBool::new(false));
    let (panics, list) = (panic.clone(), registry.watch_nodes());
    let sources = alerts::Sources {
        nodes: Arc::new(move || {
            assert!(!panics.swap(false, Ordering::SeqCst), "an injected panic");
            list.borrow().clone()
        }),
        settings: settings.watch(),
        ..alerts::Sources::of(&registry, &herd, &recorder, machine, &peers)
    };
    let timing = perf.unwrap_or(PERF);
    let config = AlertsConfig {
        every: Duration::from_millis(200),
        thresholds: Thresholds {
            stall: 2,
            chain_stall_mainnet: 2,
            perf_warmup: timing.warmup,
            perf_close: timing.close,
            perf_min_n: timing.min_n,
            ..Thresholds::default()
        },
        ..AlertsConfig::new(paths.clone(), Mode::Headless, restarts.clone())
    };
    let perf = perf.map(|_| (ends, recorder.clone()));
    let (status, alerts) = alerts::spawn(config, sources, forget_rx, perf);
    let nodes = registry.nodes().to_vec();
    let zeal = Zeal {
        _dir: dir,
        paths,
        settings,
        registry,
        _peers: peers,
        nodes,
        status,
        alerts,
        perf: figures,
        controls,
        panic,
        restarts,
    };
    for (node, fake) in zeal.nodes.iter().zip(fakes) {
        zeal.start_node(node, fake.mode == "ok").await;
    }
    zeal
}

impl Zeal {
    /// Starts `node`, and if it `runs`, waits for its statistics.
    async fn start_node(&self, node: &NodeHandle, runs: bool) {
        let (starting, settings) = (node.clone(), self.settings.current());
        let started =
            tokio::spawn(async move { starting.start(&settings, StartOptions::default()).await });
        if !runs {
            return;
        }
        let started = within(started).await.expect("the start does not panic");
        started.expect("started");
        within(node.supervisor.wait_until(|s| s.phase == Phase::Running))
            .await
            .expect("runs");
        let mut stats = node.stats.clone();
        within(stats.wait_for(Option::is_some))
            .await
            .expect("answers");
    }

    /// Replaces node `i`'s control file with `text`.
    fn control(&self, i: usize, text: &str) {
        support::write_control(&self.controls[i], text);
    }

    /// The next alert of `kind`, once the ones before it are skipped.
    async fn next(&mut self, kind: AlertKind) -> Alert {
        self.each(&[kind]).await.remove(0)
    }

    /// The first alert of each of `kinds`, in their order, whatever order they come in; the
    /// others are skipped.
    async fn each(&mut self, kinds: &[AlertKind]) -> Vec<Alert> {
        let mut found: Vec<Option<Alert>> = vec![None; kinds.len()];
        within_limit(ALERT_WITHIN, &format!("{kinds:?}"), async {
            while found.iter().any(Option::is_none) {
                let alert = self.alerts.recv().await.expect("the task runs");
                if let Some(i) = kinds.iter().position(|&kind| kind == alert.kind) {
                    found[i].get_or_insert(alert);
                }
            }
        })
        .await;
        found.into_iter().flatten().collect()
    }

    /// The alerts raised over `secs` seconds.
    async fn during(&mut self, secs: u64) -> Vec<Alert> {
        let mut raised = Vec::new();
        let until = tokio::time::Instant::now() + Duration::from_secs(secs);
        while let Ok(Some(alert)) = tokio::time::timeout_at(until, self.alerts.recv()).await {
            raised.push(alert);
        }
        raised
    }

    /// `alerts.json`'s sync records once `done` holds for them.
    async fn sync_records(&self, done: impl Fn(&Value) -> bool) -> Value {
        within_limit(ALERT_WITHIN, "alerts.json", async {
            loop {
                let text = std::fs::read(self.paths.alerts_file()).unwrap_or_default();
                let saved: Value = serde_json::from_slice(&text).unwrap_or_default();
                let sync = saved["rules"]["sync"].clone();
                if done(&sync) {
                    return sync;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
    }
}

/// `n` with commas: `3,551,204`.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Two nodes on the main chain and one on a branch of its own 10 blocks below its tip, which
/// is `behind` the others: CHAIN SPLIT names the last common block and the first divergent
/// one with both hashes, the status shows the split since then, and once the branch node
/// reorganizes onto the main chain a block lower, SPLIT RESOLVED. (The herd holds a
/// catching-up node at one tip for 5 minutes while it climbs, and checks it again at once when
/// its tip falls.)
async fn split_then_heal(behind: u64) {
    let tip = H - behind;
    let fork = tip - 10;
    let branch = format!("start={tip},headers_ahead={behind},fork_at={fork},fork_seed=24");
    let branch: &'static str = branch.leak();
    let main = fake("start=3551204");
    let mut zeal = start(&[main, main, fake(branch)]).await;
    let split = zeal.next(AlertKind::ChainSplit).await;
    let ours = chain::Chain {
        fork_at: fork,
        fork_seed: 24,
        ..chain::Chain::default()
    };
    let (common, first) = (thousands(fork), thousands(fork + 1));
    let text = &split.text;
    assert!(text.starts_with("CHAIN SPLIT Mainnet: "), "{text}");
    let expected = format!("last common block {common} {}", chain::block_hash(fork));
    assert!(text.contains(&expected), "{text}");
    assert!(text.contains(&format!("first divergent block {first}: ")));
    assert!(
        text.contains(&format!("fake-2={}", ours.hash(fork + 1))),
        "{text}"
    );
    assert!(
        text.contains(&format!("={}", chain::block_hash(fork + 1))),
        "{text}"
    );
    assert_eq!(split.network, Some(Network::Mainnet));
    within(zeal.status.wait_for(|doc| {
        let splits = doc.networks.iter().flat_map(|n| &n.splits);
        splits.into_iter().any(|s| s.since == Some(split.at))
    }))
    .await
    .expect("the status shows the split");

    zeal.control(2, &format!("fork_seed=0,start={}", tip - 1));
    let resolved = zeal.next(AlertKind::SplitResolved).await;
    assert_eq!(resolved.network, Some(Network::Mainnet));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_is_raised_with_its_last_common_block_and_resolved_once_healed() {
    split_then_heal(0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_whose_one_side_syncs_2000_blocks_behind_is_raised_and_resolved() {
    split_then_heal(2_000).await;
}

/// A node stalls below the others' rising tip: STALLED, then RECOVERED once it moves on. Then
/// every node stops at one height: CHAIN STALLED, and CHAIN RESUMED at the next block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_node_recovers_and_a_stalled_chain_resumes() {
    let rising = fake("start=3551204,rate=2");
    let stalls = fake("start=3551104,rate=10,stall_at=3551124");
    let mut zeal = start(&[rising, rising, stalls]).await;
    let stalled = zeal.next(AlertKind::Stalled).await;
    assert_eq!(stalled.node.as_ref(), Some(&zeal.nodes[2].id));
    assert!(stalled.text.contains("block 3,551,124"), "{}", stalled.text);
    zeal.control(2, "stall_at=none");
    let recovered = zeal.next(AlertKind::Recovered).await;
    assert_eq!(recovered.node.as_ref(), Some(&zeal.nodes[2].id));

    for i in 0..3 {
        zeal.control(i, "start=3556204,rate=0,stall_at=none");
    }
    let stalled = zeal.next(AlertKind::ChainStalled).await;
    assert_eq!(stalled.network, Some(Network::Mainnet));
    for i in 0..3 {
        zeal.control(i, "start=3556214,rate=0,stall_at=none");
    }
    zeal.next(AlertKind::ChainResumed).await;
}

/// A node that syncs to its `/ready`: SYNCED with its wall time, its running time and costs
/// from the Recorder's rows, and its tip. Deleting its data forgets its record, so its next
/// sync raises SYNCED again; removing it forgets it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_sync_is_raised_with_its_times_and_forgotten_with_the_node() {
    let syncs = fake("start=3551144,rate=10,headers_ahead=2000,ready_at=3551204");
    let mut zeal = start(&[fake("start=3551204"), syncs]).await;
    let id = zeal.nodes[1].id.clone();
    let synced = zeal.next(AlertKind::Synced).await;
    let text = &synced.text;
    assert!(text.starts_with(&format!("SYNCED {id} in ")), "{text}");
    assert!(
        text.contains("(running ") && text.contains(" CPU-s, "),
        "{text}"
    );
    assert!(text.contains("tip 3,551,2"), "{text}");

    let node = zeal.nodes[1].clone();
    within(node.supervisor.stop()).await.expect("stopped");
    within(zeal.registry.delete_data(&id))
        .await
        .expect("deleted");
    let unknown = |sync: &Value| sync.get(id.as_str()).is_none();
    zeal.sync_records(|sync| sync.is_object() && unknown(sync))
        .await;
    zeal.start_node(&node, true).await;
    let again = zeal.next(AlertKind::Synced).await;
    assert_eq!(again.node.as_ref(), Some(&id));
    // Its running time counts from this start, not from the counters of the data deleted.
    assert!(!again.text.contains("(running 0s, "), "{}", again.text);

    within(zeal.registry.remove(&id, false))
        .await
        .expect("removed");
    zeal.sync_records(|sync| sync.is_object() && unknown(sync))
        .await;
}

/// A node halts at its end of support: RETIRED; one crashes until Zeal gives up: GAVE UP. A
/// panic of the task then raises ZEAL ERROR from a new task that read `alerts.json`, and
/// nothing is sent or written to `events.jsonl` again, nor once both nodes' data is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retired_and_gave_up_are_not_sent_again_after_a_panic() {
    let halts = Fake {
        mode: "eos-halt",
        ..fake("start=3551204")
    };
    let crashes = Fake {
        mode: "crash",
        ..fake("start=3551204")
    };
    let mut zeal = start(&[fake("start=3551204"), halts, crashes]).await;
    let raised = zeal.each(&[AlertKind::Retired, AlertKind::GaveUp]).await;
    let nodes: Vec<_> = raised.iter().map(|a| a.node.clone()).collect();
    let ids = [&zeal.nodes[1].id, &zeal.nodes[2].id];
    assert_eq!(nodes, ids.map(|id| Some(id.clone())));
    assert!(
        raised[1].text.contains(": crash after "),
        "{}",
        raised[1].text
    );

    zeal.panic.store(true, Ordering::SeqCst);
    let error = zeal.next(AlertKind::ZealError).await;
    assert!(error.text.contains("restart"), "{}", error.text);
    assert_eq!(zeal.restarts.load(Ordering::SeqCst), 1);
    let again = zeal.during(3).await;
    let resent = |a: &&Alert| matches!(a.kind, AlertKind::Retired | AlertKind::GaveUp);
    assert_eq!(again.iter().filter(resent).count(), 0, "{again:?}");
    // The usual step at an end of support, or after a give-up: their phases stay Failed.
    for node in &zeal.nodes[1..] {
        within(zeal.registry.delete_data(&node.id))
            .await
            .expect("deleted");
    }
    let again = zeal.during(3).await;
    assert_eq!(again.iter().filter(resent).count(), 0, "{again:?}");
    let doc = zeal.status.borrow().clone();
    let kinds: Vec<_> = doc.alerts.iter().map(|a| a.kind).collect();
    assert!(kinds.contains(&AlertKind::Retired) && kinds.contains(&AlertKind::ZealError));
    let events = std::fs::read_to_string(zeal.paths.events_file()).expect("events.jsonl");
    let events: Vec<Alert> = (events.lines())
        .map(|line| serde_json::from_str(line).expect("an alert a line"))
        .collect();
    for kind in [AlertKind::Retired, AlertKind::GaveUp, AlertKind::ZealError] {
        let written = events.iter().filter(|a| a.kind == kind);
        assert_eq!(written.count(), 1, "{kind:?} in {events:?}");
    }
}

/// What `node`'s fake received, by method.
async fn call_counts(node: &NodeHandle) -> Value {
    let client = node
        .rpc
        .borrow()
        .clone()
        .expect("a running node has a client");
    within(client.call("fakegetcallcounts", json!([])))
        .await
        .expect("call counts")
}

fn count(counts: &Value, method: &str) -> u64 {
    counts[method].as_u64().expect("a count")
}

/// With perf on, the probe set takes the two synced nodes, whose plan then measures: they are
/// probed and asked `getblock`. The syncing node never enters it, and gets neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_probes_the_synced_nodes_and_never_a_syncing_one() {
    let synced = fake("start=3551204,rate=1");
    let syncing = fake("start=3549204,rate=1,headers_ahead=2000,ready_at=3600000");
    let zeal = start_with(&[synced, synced, syncing], Some(PERF)).await;
    let probed = |counts: &Value| {
        count(counts, "getbestblockheightandhash") > 0 && count(counts, "getblock") > 0
    };
    within_limit(ALERT_WITHIN, "the synced nodes are probed", async {
        while !(probed(&call_counts(&zeal.nodes[0]).await)
            && probed(&call_counts(&zeal.nodes[1]).await))
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let counts = call_counts(&zeal.nodes[2]).await;
    assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
    assert_eq!(count(&counts, "getblock"), 0, "{counts}");
    assert!(count(&counts, "getblockchaininfo") > 10, "{counts}");
}

/// Unix ms now.
fn now_ms() -> u64 {
    launcher_core::perf::wall_ms()
}

/// `text`, kept for the test's life: a fake's chain is `&'static`.
fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// The answer to `GET /status` from a status server over `zeal`'s document.
async fn served_status(zeal: &Zeal) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let any = "127.0.0.1:0".parse().expect("an address");
    let addr = launcher_core::http::spawn_status(any, zeal.status.clone()).await;
    let mut stream = tokio::net::TcpStream::connect(addr.expect("binds"))
        .await
        .expect("connects");
    let ask = "GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stream.write_all(ask.as_bytes()).await.expect("sends");
    let mut answer = String::new();
    within(stream.read_to_string(&mut answer))
        .await
        .expect("reads");
    let body = answer.split_once("\r\n\r\n").expect("a body").1;
    serde_json::from_str(body).expect("JSON")
}

/// DESIGN-PERF §9's integration: three synced fakes on one schedule, a block every 3 s, and a
/// syncing one, on a 250 ms grid with no warm-up, for 2 minutes. B shows each block 1,500 ms
/// late, C answers `getblock` 20 ms slowly and stalls after a minute. The first node, the
/// baseline, reads about 1,500 ms sooner than B and some times faster than C, C misses blocks,
/// A's `getblock` times go on past C's stall, the syncing node is never probed, and `/status`
/// has `perf` and `day`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_figures_compare_the_synced_nodes_with_the_baseline() {
    let schedule = format!("start={H},rate=0.33333333,epoch_ms={}", now_ms());
    let a = fake(leak(schedule.clone()));
    let b = fake(leak(format!("{schedule},lag_ms=1500")));
    let c = Fake {
        getblock_ms: 20,
        ..a
    };
    let d = fake("start=3549204,rate=1,headers_ahead=2000,ready_at=3600000");
    let perf = Perf {
        tick: Duration::from_millis(250),
        warmup: 0,
        close: 20,
        min_n: 20,
        m3_cadence: true,
        ..PERF
    };
    let zeal = start_with(&[a, b, c, d], Some(perf)).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    // At the next block, so its tip never steps back to a stall below it.
    let tip = zeal.nodes[2].stats.borrow().as_ref().map(|s| s.height + 1);
    zeal.control(2, &format!("stall_at={}", tip.expect("C answers")));
    tokio::time::sleep(Duration::from_secs(60)).await;

    let doc = zeal.status.borrow().clone();
    let net = &doc.networks[0];
    let perf = net.perf.as_ref().expect("Mainnet is measured");
    let [a, b, c, d] = [0, 1, 2, 3].map(|i| zeal.nodes[i].id.clone());
    assert!(perf.measuring, "{perf:?}");
    assert_eq!(perf.baseline.as_ref(), Some(&a), "the first zebrad node");
    let lag = perf.comparisons[&b].lag_diff_ms.expect("lags of both");
    assert!(lag.n >= 20, "{lag:?}");
    assert!((1_250.0..=1_750.0).contains(&lag.mean), "{lag:?}");
    let ratio = perf.comparisons[&c].getblock.ratio;
    assert!(
        ratio.is_some_and(|r| r >= 1.1),
        "{:?}",
        perf.comparisons[&c]
    );
    assert!(perf.nodes[&c].missing > 0, "{:?}", perf.nodes[&c]);
    // C left the probe set: the common block set no longer waits for its times.
    let (a_n, c_seen) = (perf.nodes[&a].getblock_ms.n, perf.nodes[&c].seen);
    assert!(a_n > c_seen, "A has {a_n} times, C saw {c_seen}");
    assert!(!perf.nodes.contains_key(&d));
    let digest =
        launcher_core::alerts::digest::build(&doc, &Default::default(), &Default::default());
    let line = (digest.detail.as_deref().unwrap_or_default().lines())
        .find(|line| line.starts_with("Mainnet perf: "))
        .map(str::to_owned)
        .expect("a perf line");
    assert!(
        line.contains(&format!("{a} vs {b}: 1,")) && line.contains(" ms sooner on average"),
        "{line}"
    );
    assert!(
        line.contains(&format!("{a} vs {c}: ")) && line.contains("× faster"),
        "{line}"
    );
    println!(
        "{line}\nA vs B {lag:?}; C {:?}; C missed {}",
        perf.comparisons[&c], perf.nodes[&c].missing
    );
    let published = zeal.perf.as_ref().expect("measured").borrow().nets[0].clone();
    assert_eq!(published.map(|p| p.seq), Some(perf.seq));
    let counts = call_counts(&zeal.nodes[3]).await;
    assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
    assert_eq!(count(&counts, "getblock"), 0, "{counts}");

    let served = served_status(&zeal).await;
    assert!(served["networks"][0]["perf"].is_object(), "{served}");
    let nodes = served["nodes"].as_array().expect("nodes");
    assert!(nodes.iter().all(|n| n.get("day").is_some()), "{served}");
    within_limit(ALERT_WITHIN, "A's ready window", async {
        let mut status = zeal.status.clone();
        let ready = |doc: &Arc<StatusDoc>| doc.nodes[0].day.is_some_and(|d| d.window.secs > 0);
        status.wait_for(ready).await.expect("the task runs");
    })
    .await;
}

/// With perf off in the settings no node is probed or asked `getblock`, and a synced node gets
/// M3's requests (`tests/footprint.rs`): 12 a minute, and one more of each of the 7 kinds on
/// the window's edges.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_off_probes_nothing_and_keeps_m3s_requests() {
    let synced = fake("start=3551204");
    let perf = Perf {
        enabled: false,
        m3_cadence: true,
        ..PERF
    };
    let zeal = start_with(&[synced, synced, synced], Some(perf)).await;
    let total = |counts: &Value| -> u64 {
        let calls = counts.as_object().expect("counts by method").iter();
        calls
            .filter(|(m, _)| *m != "fakegetcallcounts")
            .filter_map(|(_, n)| n.as_u64())
            .sum()
    };
    let before = total(&call_counts(&zeal.nodes[0]).await);
    tokio::time::sleep(Duration::from_secs(60)).await;
    for node in &zeal.nodes {
        let counts = call_counts(node).await;
        assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
        assert_eq!(count(&counts, "getblock"), 0, "{counts}");
    }
    let minute = total(&call_counts(&zeal.nodes[0]).await) - before;
    assert!(minute <= 12 + 7, "{minute} requests in a minute");
    assert!(zeal.status.borrow().networks[0].perf.is_none());
}

/// DESIGN-PERF §8's request counts on the real 1 s grid for 3 minutes: 60 ± 2 probes a minute
/// to each synced node and exactly one `getblock` per block it showed, and none to a syncing
/// one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs for minutes: see docs/PERF.md, Testing"]
async fn the_real_grid_probes_60_times_a_minute_and_getblock_once_a_block() {
    let synced = fake("start=3551204,rate=0.33333333");
    let syncing = fake("start=3549204,rate=1,headers_ahead=2000,ready_at=3600000");
    let perf = Perf {
        warmup: 0,
        m3_cadence: true,
        ..PERF
    };
    let zeal = start_with(&[synced, synced, syncing], Some(perf)).await;
    let probed = |counts: &Value| count(counts, "getblock") > 0;
    within_limit(ALERT_WITHIN, "the synced nodes are probed", async {
        while !(probed(&call_counts(&zeal.nodes[0]).await)
            && probed(&call_counts(&zeal.nodes[1]).await))
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    let tip = |i: usize| {
        zeal.nodes[i]
            .stats
            .borrow()
            .as_ref()
            .map_or(0, |s| s.height)
    };
    let before: Vec<(Value, u64)> = vec![
        (call_counts(&zeal.nodes[0]).await, tip(0)),
        (call_counts(&zeal.nodes[1]).await, tip(1)),
    ];
    tokio::time::sleep(Duration::from_secs(180)).await;
    for (i, (counts, height)) in before.iter().enumerate() {
        let now = call_counts(&zeal.nodes[i]).await;
        let probes =
            count(&now, "getbestblockheightandhash") - count(counts, "getbestblockheightandhash");
        assert!(
            (174..=186).contains(&probes),
            "node {i}: {probes} probes in 3 minutes"
        );
        let blocks = tip(i) - height;
        let getblocks = count(&now, "getblock") - count(counts, "getblock");
        assert!(
            blocks.abs_diff(getblocks) <= 1,
            "node {i}: {getblocks} getblock for {blocks} blocks"
        );
        println!(
            "node {i}: {probes} probes, {getblocks} getblock for {blocks} blocks in 3 minutes"
        );
    }
    let counts = call_counts(&zeal.nodes[2]).await;
    assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
    assert_eq!(count(&counts, "getblock"), 0, "{counts}");
}
