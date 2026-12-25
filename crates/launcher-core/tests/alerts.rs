//! The Alerts task over fake-zebrads on Mainnet, wired as `launcher_core::zeal::start` wires it
//! (the registry, the Recorder, PeerWatch and the herd), with short thresholds: a chain split
//! raised with its last common block and both hashes, then resolved once healed, also with one
//! side syncing 2,000 blocks behind; a stall of one node and of the whole chain; a first sync
//! with its times, forgotten with the node's data and at its removal; an end-of-support halt
//! and a give-up, and a halt that comes after the tip passed the end of support; NO OUTBOUND,
//! PEERS OK, UNREACHABLE and REACHABLE from PeerWatch's samples, and the peer set's handshakes
//! since a day before from a fake's metrics; DISK LOW and DISK OK from the
//! volumes; and a panic, after which the task starts again from `alerts.json`, raises
//! ZEAL ERROR and sends nothing again. With perf on, its probe set probes the synced nodes and
//! never a syncing one, and each record finalized reaches the network's Performance page.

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
    alerts::{self, AlertsConfig, Thresholds, actor::RULES_EVERY, digest::arrival_text},
    geo::GeoView,
    herd::{self, HerdConfig},
    monitor::Cadence,
    nodes::NodeSpec,
    paths::Paths,
    peers::{self, PeerWatchHandle},
    perf::summary::{PerfPages, page_since},
    policy::RestartPolicy,
    recorder::{
        self, RecorderConfig,
        store::{SeriesFiles, Tier},
    },
    registry::{self, NodeHandle, RegistryConfig, RegistryHandle},
    settings::{SettingsHandle, SettingsStore},
    supervisor::StartOptions,
};
use launcher_types::{
    MachineResources, Network, NodeDraft, NodeId, NodeKind, NodePort, NodeProgram, NodeUpdate,
    Phase, PortRole, VolumeUsage,
    alerts::{Alert, AlertKind},
    history::Row,
    map::GeoState,
    peers::PEERS_EVERY,
    perf::Point,
    status::{Mode, StatusDoc},
    thousands,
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
/// How long a test may run before it ends the test binary, as one whose runtime is wedged would
/// otherwise run for hours ([`support::end_if_hung`]): the longest, the ignored real grid's,
/// takes about 4 minutes.
const HUNG_AFTER: Duration = Duration::from_secs(600);

/// One fake node: its chain (`FAKE_ZEBRAD_CHAIN`), its mode (`FAKE_ZEBRAD_MODE`) and how slowly
/// it answers `getblock` (`FAKE_ZEBRAD_GETBLOCK_DELAY_MS`). The modes `probe-failing` and
/// `probe-absent` are `ok` with the probes failing, with `-32000` after the first 60 or with
/// `-32601` from the first.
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

/// What a test changes of Zeal besides its fakes.
#[derive(Default)]
struct Opts {
    perf: Option<Perf>,
    /// PeerWatch's poll: [`PEERS_EVERY`] when not set. Set, each node gets a peers file
    /// (`FAKE_ZEBRAD_PEERS`), at first `{}`.
    peers_every: Option<Duration>,
    /// The computer and its volumes, which no sampler reads here.
    machine: Option<watch::Receiver<Option<MachineResources>>>,
    /// Shortens the rules' thresholds beyond the harness's.
    tune: Option<fn(&mut Thresholds)>,
    /// Each node's history starts with a 10-minute row from a day before, which counted no
    /// handshake.
    day_old: bool,
}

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
    /// Each network's Performance page.
    pages: watch::Receiver<Arc<PerfPages>>,
    /// The control file of each node, by its position.
    controls: Vec<PathBuf>,
    /// The peers file of each node, by its position, when [`Opts::peers_every`] is set.
    peer_files: Vec<PathBuf>,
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
    start_opts(
        fakes,
        Opts {
            perf,
            ..Opts::default()
        },
    )
    .await
}

/// [`start`], with what `opts` changes.
async fn start_opts(fakes: &[Fake], opts: Opts) -> Zeal {
    support::end_if_hung(HUNG_AFTER);
    let Opts {
        perf,
        peers_every,
        machine,
        tune,
        day_old,
    } = opts;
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
    let peer_files: Vec<PathBuf> = (0..fakes.len())
        .filter(|_| peers_every.is_some())
        .map(|i| dir.path().join(format!("peers-{i}.json")))
        .collect();
    for file in &peer_files {
        std::fs::write(file, "{}").expect("a peers file");
    }
    let per_node: Vec<(NodeId, Fake, PathBuf, Option<PathBuf>)> = ids
        .iter()
        .cloned()
        .zip(fakes.iter().copied())
        .zip(controls.iter().cloned())
        .enumerate()
        .map(|(i, ((id, fake), control))| (id, fake, control, peer_files.get(i).cloned()))
        .collect();
    let mut config = RegistryConfig::with_resolver(paths.clone(), |_| Ok(fake_zebrad()));
    config.customize = Some(Arc::new(move |spec, supervisor| {
        let (_, fake, control, peers) = (per_node.iter())
            .find(|(id, ..)| *id == spec.id)
            .expect("every node is a fake");
        if let Some(peers) = peers {
            supervisor
                .command
                .env
                .push(("FAKE_ZEBRAD_PEERS".into(), peers.into()));
        }
        let probe_error = match fake.mode {
            "probe-failing" => Some(("-32000", "60")),
            "probe-absent" => Some(("-32601", "0")),
            _ => None,
        };
        if let Some((code, after)) = probe_error {
            supervisor.command.env.extend([
                (
                    "FAKE_ZEBRAD_FAIL_METHOD".into(),
                    "getbestblockheightandhash".into(),
                ),
                ("FAKE_ZEBRAD_FAIL_CODE".into(), code.into()),
                ("FAKE_ZEBRAD_FAIL_AFTER".into(), after.into()),
            ]);
        }
        let mode = if probe_error.is_some() {
            "ok"
        } else {
            fake.mode
        };
        if fake.mode == "eos-halt-later" {
            let halt = ("FAKE_ZEBRAD_EXIT_AFTER_MS".into(), "5000".into());
            supervisor.command.env.push(halt);
        }
        supervisor.command.env.extend([
            ("FAKE_ZEBRAD_MODE".into(), mode.into()),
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
    let tick = perf.map_or(PERF.tick, |perf| perf.tick);
    let (link, ends) = launcher_core::perf::link_on(launcher_core::perf::Grid::new(tick));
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
    let since_1970 = std::time::UNIX_EPOCH
        .elapsed()
        .expect("the clock is past 1970");
    for node in registry.nodes().iter().filter(|_| day_old) {
        let t = since_1970.as_secs() - 86_400 - 300;
        let row = Row {
            t,
            up: true,
            turned_away: Some([0; 3]),
            handshakes: Some([0; 2]),
            ..Row::default()
        };
        let dir = SeriesFiles::node(&node.paths).dir;
        std::fs::create_dir_all(&dir).expect("a history folder");
        let line = serde_json::to_string(&row).expect("a row") + "\n";
        let file = dir.join(Tier::TenMinutes.file_name(t));
        std::fs::write(file, line).expect("a day-old row");
    }
    let restarts = Arc::new(AtomicU64::new(0));
    // No GeoIP table: PeerWatch places nothing.
    let geo = GeoView {
        state: GeoState::Absent,
        table: None,
    };
    let peers = peers::spawn(
        &registry,
        peers_every.unwrap_or(PEERS_EVERY),
        watch::channel(geo).1,
        restarts.clone(),
    );
    let machine = machine.unwrap_or_else(|| watch::channel(None).1);
    let recorder = recorder::spawn(
        RecorderConfig {
            every: Duration::from_millis(200),
            ..RecorderConfig::new(paths.clone())
        },
        (recorder_tx, recorder_rx),
        recorder::Sources::of(
            &registry,
            machine.clone(),
            peers.samples.clone(),
            Arc::default(),
        ),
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
    let mut thresholds = Thresholds {
        stall: 2,
        chain_stall_mainnet: 2,
        perf_warmup: timing.warmup,
        perf_close: timing.close,
        perf_min_n: timing.min_n,
        ..Thresholds::default()
    };
    if let Some(tune) = tune {
        tune(&mut thresholds);
    }
    let config = AlertsConfig {
        every: Duration::from_millis(200),
        thresholds,
        ..AlertsConfig::new(paths.clone(), Mode::Headless, restarts.clone())
    };
    let perf = perf.map(|_| (ends, recorder.clone()));
    let (status, alerts, pages) = alerts::spawn(config, sources, forget_rx, perf);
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
        pages,
        controls,
        peer_files,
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

    /// Replaces node `i`'s peers file with `peers`, each `(n, inbound)` a peer at 192.0.2.n.
    fn peers(&self, i: usize, peers: &[(u8, bool)]) {
        let peer = |&(n, inbound): &(u8, bool)| {
            json!({"addr": format!("192.0.2.{n}:8233"), "inbound": inbound,
                   "connection_state": "connected", "subver": "/Zebra:7.3.0/", "version": 170_140})
        };
        let file = json!({"peers": peers.iter().map(peer).collect::<Vec<_>>()});
        support::write_control(&self.peer_files[i], &file.to_string());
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

    /// The alerts raised by the time the task has published `docs` more status documents. A
    /// tick sends its step's alerts before it publishes its document, so these are every alert
    /// of those ticks, with no window of time to guess: `docs` of `2 * RULES_EVERY` cover at
    /// least two steps of the rules.
    async fn settled(&mut self, docs: u64) -> Vec<Alert> {
        self.status.borrow_and_update();
        within_limit(ALERT_WITHIN, &format!("{docs} status documents"), async {
            for _ in 0..docs {
                self.status.changed().await.expect("the task runs");
            }
        })
        .await;
        std::iter::from_fn(|| self.alerts.try_recv().ok()).collect()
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
/// sync raises SYNCED again. Moving it to another network forgets it too: that chain's sync is
/// timed from its own first start, never from the other's (bugs-sweep-2 T4), and a record of
/// a sync done would hold back its SYNCED and SYNC TIMEOUT. Removing it forgets it too.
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

    zeal.sync_records(|sync| sync.get(id.as_str()).is_some())
        .await;
    within(node.supervisor.stop()).await.expect("stopped");
    let testnet = NodeUpdate {
        network: Some(Network::Testnet),
        ..NodeUpdate::default()
    };
    within(zeal.registry.update(&id, testnet))
        .await
        .expect("moved to Testnet");
    zeal.sync_records(|sync| sync.is_object() && unknown(sync))
        .await;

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
    // The whole alert: its detail says how the node failed, if not by crashing.
    assert!(raised[1].text.contains(": crash, "), "{:?}", raised[1]);

    zeal.panic.store(true, Ordering::SeqCst);
    let error = zeal.next(AlertKind::ZealError).await;
    assert!(error.text.contains("restart"), "{}", error.text);
    assert_eq!(zeal.restarts.load(Ordering::SeqCst), 1);
    // Two steps of the restarted task's rules.
    let steps = 2 * RULES_EVERY;
    let again = zeal.settled(steps).await;
    let resent = |a: &&Alert| matches!(a.kind, AlertKind::Retired | AlertKind::GaveUp);
    assert_eq!(again.iter().filter(resent).count(), 0, "{again:?}");
    // The usual step at an end of support, or after a give-up: their phases stay Failed.
    for node in &zeal.nodes[1..] {
        within(zeal.registry.delete_data(&node.id))
            .await
            .expect("deleted");
    }
    let again = zeal.settled(steps).await;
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

/// A node whose tip passed its end of support runs on until zebrad's hourly check halts it:
/// RETIRED once, by the end-of-support height, and not again at the halt, which the Monitor
/// shows without the node's statistics.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retired_is_raised_once_for_a_node_that_halts_after_its_end_of_support() {
    // The fakes' end of support is block 3,706,000.
    let halts = Fake {
        mode: "eos-halt-later",
        ..fake("start=3706008")
    };
    let mut zeal = start(&[fake("start=3706010"), halts]).await;
    // Its end of support is read before the halt, so its RETIRED is by the height.
    let node = zeal.nodes[1].clone();
    let mut stats = node.stats.clone();
    let read = |s: &Option<launcher_types::NodeStats>| s.as_ref().is_some_and(|s| s.eos.is_some());
    within(stats.wait_for(read))
        .await
        .expect("its end of support is read");
    let halted = |s: &launcher_types::Status| matches!(s.phase, Phase::Failed { .. });
    within_limit(ALERT_WITHIN, "the halt", node.supervisor.wait_until(halted))
        .await
        .expect("halts");
    let raised = zeal.during(3).await;
    let retired = |id: &NodeId| {
        let ours = |a: &&Alert| a.kind == AlertKind::Retired && a.node.as_ref() == Some(id);
        raised.iter().filter(ours).count()
    };
    let ids = [&zeal.nodes[0].id, &node.id];
    assert_eq!(ids.map(retired), [1, 1], "{raised:?}");
}

/// The peer-set rules over PeerWatch's samples of the fakes' `getpeerinfo`: NO OUTBOUND, then
/// PEERS OK once the node has an outbound peer; UNREACHABLE once neither Running node has an
/// inbound peer, and REACHABLE at the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_peer_set_rules_read_peerwatch() {
    let opts = Opts {
        peers_every: Some(Duration::from_millis(300)),
        tune: Some(|t| (t.no_outbound, t.peers_ok, t.unreachable) = (2, 2, 2)),
        ..Opts::default()
    };
    let mut zeal = start_opts(&[fake("start=3551204"), fake("start=3551204")], opts).await;
    zeal.peers(0, &[(1, true)]);
    zeal.peers(1, &[(2, false), (3, true)]);
    let raised = zeal.next(AlertKind::NoOutbound).await;
    assert_eq!(raised.node.as_ref(), Some(&zeal.nodes[0].id));
    zeal.peers(0, &[(1, false)]);
    zeal.peers(1, &[(2, false)]);
    zeal.next(AlertKind::PeersOk).await;
    let unreachable = [
        zeal.next(AlertKind::Unreachable).await,
        zeal.next(AlertKind::Unreachable).await,
    ];
    let mut nodes: Vec<_> = unreachable.iter().filter_map(|a| a.node.clone()).collect();
    let mut ids: Vec<_> = zeal.nodes.iter().map(|n| n.id.clone()).collect();
    nodes.sort();
    ids.sort();
    assert_eq!(nodes, ids);
    zeal.peers(1, &[(2, false), (4, true)]);
    zeal.next(AlertKind::Reachable).await;
}

/// A fake's failed and successful handshakes, which rise on its metrics page, show in its peer
/// set as their rise since its row of a day before: each reason's, and the successful ones'
/// mean ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_peer_set_shows_the_handshakes_since_a_day_before() {
    let opts = Opts {
        peers_every: Some(Duration::from_millis(300)),
        day_old: true,
        ..Opts::default()
    };
    let mut zeal = start_opts(&[fake("start=3551204")], opts).await;
    let peer = json!({"addr": "192.0.2.1:8233", "inbound": false,
        "connection_state": "connected", "subver": "/Zebra:7.3.0/", "version": 170_140});
    for (failed, (ms, n), want) in [
        ([1, 2, 3, 0], (0.5, 2), ([1, 2, 3], 250)),
        ([3, 5, 4, 6], (2.0, 5), ([3, 5, 10], 400)),
    ] {
        let reasons = [
            "obsolete_version",
            "timeout",
            "io_error",
            "connection_closed",
        ];
        let mut page = "# TYPE zcash_net_peer_handshake_failures_total counter\n".to_owned();
        for (reason, n) in reasons.iter().zip(failed) {
            page +=
                &format!("zcash_net_peer_handshake_failures_total{{reason=\"{reason}\"}} {n}\n");
        }
        page += "# TYPE zcash_net_peer_handshake_duration_seconds histogram\n";
        page +=
            &format!("zcash_net_peer_handshake_duration_seconds_sum{{result=\"success\"}} {ms}\n");
        page +=
            &format!("zcash_net_peer_handshake_duration_seconds_count{{result=\"success\"}} {n}\n");
        let file = json!({"peers": [peer.clone()], "metrics": page});
        support::write_control(&zeal.peer_files[0], &file.to_string());
        let shown = |doc: &StatusDoc| {
            let set = doc.nodes[0].peer_set?;
            Some((set.turned_away_24h?, set.handshake_ms_24h?))
        };
        within_limit(ALERT_WITHIN, "the handshakes in the peer set", async {
            zeal.status
                .wait_for(|doc| shown(doc) == Some(want))
                .await
                .expect("the task runs");
        })
        .await;
    }
}

/// DISK LOW from the volumes the sampler publishes, at once while critical, then DISK OK.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disk_low_reads_the_volumes() {
    let (volumes, machine) = watch::channel(None);
    let opts = Opts {
        machine: Some(machine),
        tune: Some(|t| t.disk_for = 1),
        ..Opts::default()
    };
    let mut zeal = start_opts(&[fake("start=3551204")], opts).await;
    let id = zeal.nodes[0].id.clone();
    let reading = |free_gb: u64| {
        Some(MachineResources {
            at: std::time::SystemTime::now(),
            logical_cpus: 4,
            cpu_busy_cores: None,
            memory_total_bytes: 1 << 34,
            memory_available_bytes: None,
            swap_total_bytes: None,
            swap_used_bytes: None,
            commit_bytes: None,
            commit_limit_bytes: None,
            pressure: None,
            volumes: vec![VolumeUsage {
                label: "/mnt/zcash".into(),
                total_bytes: 2_000 << 30,
                free_bytes: free_gb << 30,
                nodes: vec![id.clone()],
                measured_at: std::time::SystemTime::now(),
            }],
        })
    };
    volumes.send_replace(reading(5));
    let low = zeal.next(AlertKind::DiskLow).await;
    assert!(low.text.ends_with(", critical"), "{}", low.text);
    // The reader reads again every minute; here, every half second.
    let ok = within_limit(ALERT_WITHIN, "DISK OK", async {
        loop {
            volumes.send_replace(reading(500));
            tokio::select! {
                alert = zeal.alerts.recv() => {
                    let alert = alert.expect("the task runs");
                    if alert.kind == AlertKind::DiskOk {
                        return alert;
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    })
    .await;
    assert!(
        ok.text.starts_with(&format!("DISK OK {id}: ")),
        "{}",
        ok.text
    );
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
    let epoch = chain::schedule_clock().as_millis();
    let schedule = format!("start={H},rate=0.33333333,epoch_ms={epoch}");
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
    let counts = call_counts(&zeal.nodes[3]).await;
    assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
    assert_eq!(count(&counts, "getblock"), 0, "{counts}");

    let served = served_status(&zeal).await;
    assert!(served["networks"][0]["perf"].is_object(), "{served}");
    let nodes = served["nodes"].as_array().expect("nodes");
    assert!(nodes.iter().all(|n| n.get("day").is_some()), "{served}");
    // The page has the records finalized (maybe one more since the document was read), with
    // A's and B's lags, ordered by time.
    let pages = zeal.pages.borrow().clone();
    let page = page_since(&pages, Network::Mainnet, None).expect("Mainnet's page");
    let summary = &page.summary;
    assert!(
        summary.seq >= perf.seq && summary.baseline == perf.baseline,
        "{summary:?}"
    );
    let points = &page.points;
    assert!(points.len() >= 20, "{} points", points.len());
    assert!(points.is_sorted_by_key(|p| p.at_ms), "{points:?}");
    let lags = |id: &NodeId| {
        let at = page.ids.iter().position(|n| n == id).expect("a node");
        let lag = |p: &&Point| p.nodes[at].and_then(|n| n[0]).is_some();
        points.iter().filter(lag).count()
    };
    assert!(lags(&a) >= 20 && lags(&b) >= 20, "{points:?}");
    let diff = summary.comparisons[&b].lag_diff_ms;
    let arrival = arrival_text(diff.as_ref(), summary.min_n);
    assert_eq!(page.headline[&b].arrival, arrival);
    let newest = points.iter().map(|p| p.seq).max();
    let since = page_since(&pages, Network::Mainnet, newest).expect("Mainnet's page");
    assert!(since.points.is_empty(), "{:?}", since.points);
    assert!(page_since(&pages, Network::Testnet, None).is_none());
    within_limit(ALERT_WITHIN, "A's ready window", async {
        let mut status = zeal.status.clone();
        let ready = |doc: &Arc<StatusDoc>| doc.nodes[0].day.is_some_and(|d| d.window.secs > 0);
        status.wait_for(ready).await.expect("the task runs");
    })
    .await;
}

/// R2 review: a node whose probes kept failing stayed measured, so no record had a `getblock`
/// time of every node measured, and the other nodes' figures stayed empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_whose_probes_keep_failing_is_not_measured() {
    let epoch = chain::schedule_clock().as_millis();
    let a = fake(leak(format!("start={H},rate=0.5,epoch_ms={epoch}")));
    let failing = Fake {
        mode: "probe-failing",
        ..a
    };
    let perf = Perf {
        tick: Duration::from_millis(250),
        warmup: 0,
        close: 5,
        min_n: 1,
        ..PERF
    };
    let zeal = start_with(&[a, a, failing], Some(perf)).await;
    let id = zeal.nodes[0].id.clone();
    let mut status = zeal.status.clone();
    let times = move |doc: &StatusDoc| {
        let perf = doc.networks[0].perf.as_ref();
        perf.and_then(|p| Some(p.nodes.get(&id)?.getblock_ms.n))
            .unwrap_or(0)
    };
    within_limit(Duration::from_secs(60), "A's first getblock times", async {
        let some = |doc: &Arc<StatusDoc>| times(doc) > 0;
        status.wait_for(some).await.expect("the task runs");
    })
    .await;
    // C's 60 good probes take 15 s, and its next 6 failures, backing off, about 16 s.
    tokio::time::sleep(Duration::from_secs(40)).await;
    let before = times(&zeal.status.borrow());
    within_limit(
        Duration::from_secs(30),
        "A's getblock times after C failed",
        async {
            let more = |doc: &Arc<StatusDoc>| times(doc) > before;
            status.wait_for(more).await.expect("the task runs");
        },
    )
    .await;
}

/// R2 review: a node without `getbestblockheightandhash` counted as the second node of the
/// probe set, so the network was measured, and probed, with nothing to compare.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_without_the_probe_method_is_not_a_second_node() {
    let epoch = chain::schedule_clock().as_millis();
    let a = fake(leak(format!("start={H},rate=0.5,epoch_ms={epoch}")));
    let absent = Fake {
        mode: "probe-absent",
        ..a
    };
    let perf = Perf {
        tick: Duration::from_millis(250),
        warmup: 0,
        close: 5,
        min_n: 1,
        ..PERF
    };
    let zeal = start_with(&[a, absent], Some(perf)).await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    let doc = zeal.status.borrow().clone();
    let measuring = doc.networks[0].perf.as_ref().is_some_and(|p| p.measuring);
    assert!(!measuring, "{:?}", doc.networks[0].perf);
    let calls = count(
        &call_counts(&zeal.nodes[0]).await,
        "getbestblockheightandhash",
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    let later = count(
        &call_counts(&zeal.nodes[0]).await,
        "getbestblockheightandhash",
    );
    assert_eq!(calls, later, "A is not probed");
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
