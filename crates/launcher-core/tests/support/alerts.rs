//! The harness of `tests/alerts.rs` and `tests/alerts_perf.rs`, included with
//! `#[path = "support/alerts.rs"] mod harness;` after `support/helpers.rs` as `support`: Zeal
//! over fake-zebrads on Mainnet, wired as `launcher_core::zeal::start` wires it (the registry,
//! the Recorder, PeerWatch and the herd), with short thresholds, and what its Alerts task
//! publishes. Each test file uses the part it needs.

#![allow(dead_code)]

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
    geo::GeoView,
    herd::{self, HerdConfig},
    monitor::Cadence,
    nodes::NodeSpec,
    paths::Paths,
    peers::{self, PeerWatchHandle},
    perf::summary::PerfPages,
    policy::RestartPolicy,
    recorder::{
        self, RecorderConfig, RecorderHandle,
        store::{SeriesFiles, Tier},
    },
    registry::{self, NodeHandle, RegistryConfig, RegistryHandle},
    settings::{SettingsHandle, SettingsStore},
    supervisor::StartOptions,
};
use launcher_types::{
    MachineResources, Network, NodeDraft, NodeId, NodeKind, NodePort, NodeProgram, Phase, PortRole,
    alerts::{Alert, AlertKind},
    history::Row,
    map::GeoState,
    peers::PEERS_EVERY,
    status::{Mode, StatusDoc},
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::support::{self, fake_zebrad, free_ports, within, within_limit};

/// A Mainnet height well below every pinned release's end of support.
pub const H: u64 = 3_551_204;
/// How long an alert may take: a few steps of the rules, each 0.6 s apart, and a few rounds of
/// the herd.
pub const ALERT_WITHIN: Duration = Duration::from_secs(30);
/// How long a test may run before it ends the test binary, as one whose runtime is wedged would
/// otherwise run for hours ([`support::end_if_hung`]): the longest, the ignored real grid's,
/// takes about 4 minutes.
pub const HUNG_AFTER: Duration = Duration::from_secs(600);

/// One fake node: its chain (`FAKE_ZEBRAD_CHAIN`), its mode (`FAKE_ZEBRAD_MODE`) and how slowly
/// it answers `getblock` (`FAKE_ZEBRAD_GETBLOCK_DELAY_MS`). The modes `probe-failing` and
/// `probe-absent` are `ok` with the probes failing, with `-32000` after the first 60 or with
/// `-32601` from the first.
#[derive(Clone, Copy)]
pub struct Fake {
    pub chain: &'static str,
    pub mode: &'static str,
    pub getblock_ms: u64,
}

pub const fn fake(chain: &'static str) -> Fake {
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
pub struct Perf {
    pub tick: Duration,
    pub warmup: u64,
    pub close: u64,
    pub min_n: usize,
    pub enabled: bool,
    pub m3_cadence: bool,
}

/// Perf as Zeal measures by default, with the monitors every 200 ms.
pub const PERF: Perf = Perf {
    tick: Duration::from_secs(1),
    warmup: 600,
    close: 600,
    min_n: 100,
    enabled: true,
    m3_cadence: false,
};

/// What a test changes of Zeal besides its fakes.
#[derive(Default)]
pub struct Opts {
    pub perf: Option<Perf>,
    /// PeerWatch's poll: [`PEERS_EVERY`] when not set. Set, each node gets a peers file
    /// (`FAKE_ZEBRAD_PEERS`), at first `{}`.
    pub peers_every: Option<Duration>,
    /// The computer and its volumes, which no sampler reads here.
    pub machine: Option<watch::Receiver<Option<MachineResources>>>,
    /// Shortens the rules' thresholds beyond the harness's.
    pub tune: Option<fn(&mut Thresholds)>,
    /// Each node's history starts with a 10-minute row from a day before, which counted no
    /// handshake.
    pub day_old: bool,
    /// Each node's history starts with two ready 1-minute rows, 2 and 1 minutes before: its
    /// ready window has a minute from the Recorder's first sizing, not only once two of its own
    /// minute rows were taken, up to 2 minutes and 12 s in by where the minutes' edges fall.
    pub ready_minutes: bool,
}

/// Zeal over the fakes, and what its Alerts task publishes.
pub struct Zeal {
    _dir: tempfile::TempDir,
    pub paths: Paths,
    pub settings: SettingsHandle,
    pub registry: RegistryHandle,
    _peers: PeerWatchHandle,
    pub nodes: Vec<NodeHandle>,
    pub status: watch::Receiver<Arc<StatusDoc>>,
    pub alerts: mpsc::Receiver<Alert>,
    /// Each network's Performance page.
    pub pages: watch::Receiver<Arc<PerfPages>>,
    /// The control file of each node, by its position.
    pub controls: Vec<PathBuf>,
    /// The peers file of each node, by its position, when [`Opts::peers_every`] is set.
    pub peer_files: Vec<PathBuf>,
    /// Makes the task's next tick panic.
    pub panic: Arc<AtomicBool>,
    pub restarts: Arc<AtomicU64>,
    /// The Recorder, whose latest rows show what it took from the running fakes.
    pub recorder: RecorderHandle,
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
pub async fn start(fakes: &[Fake]) -> Zeal {
    start_with(fakes, None).await
}

/// [`start`], measuring perf as `perf` says.
pub async fn start_with(fakes: &[Fake], perf: Option<Perf>) -> Zeal {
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
pub async fn start_opts(fakes: &[Fake], opts: Opts) -> Zeal {
    support::end_if_hung(HUNG_AFTER);
    let Opts {
        perf,
        peers_every,
        machine,
        tune,
        day_old,
        ready_minutes,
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
    for node in registry.nodes().iter().filter(|_| ready_minutes) {
        let dir = SeriesFiles::node(&node.paths).dir;
        std::fs::create_dir_all(&dir).expect("a history folder");
        let minute = Tier::Minute.step_secs();
        let now = since_1970.as_secs() / minute * minute;
        for t in [now - 2 * minute, now - minute] {
            let row = Row {
                t,
                up: true,
                rd: true,
                ..Row::default()
            };
            let line = serde_json::to_string(&row).expect("a row") + "\n";
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(Tier::Minute.file_name(t)))
                .expect("a minute file");
            std::io::Write::write_all(&mut file, line.as_bytes()).expect("a ready row");
        }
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
        recorder,
    };
    for (node, fake) in zeal.nodes.iter().zip(fakes) {
        zeal.start_node(node, fake.mode == "ok").await;
    }
    zeal
}

impl Zeal {
    /// Starts `node`, and if it `runs`, waits for its statistics.
    pub async fn start_node(&self, node: &NodeHandle, runs: bool) {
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
    pub fn control(&self, i: usize, text: &str) {
        support::write_control(&self.controls[i], text);
    }

    /// Replaces node `i`'s peers file with `peers`, each `(n, inbound)` a peer at 192.0.2.n.
    pub fn peers(&self, i: usize, peers: &[(u8, bool)]) {
        let peer = |&(n, inbound): &(u8, bool)| {
            json!({"addr": format!("192.0.2.{n}:8233"), "inbound": inbound,
                   "connection_state": "connected", "subver": "/Zebra:7.3.0/", "version": 170_140})
        };
        let file = json!({"peers": peers.iter().map(peer).collect::<Vec<_>>()});
        support::write_control(&self.peer_files[i], &file.to_string());
    }

    /// The next alert of `kind`, once the ones before it are skipped.
    pub async fn next(&mut self, kind: AlertKind) -> Alert {
        self.each(&[kind]).await.remove(0)
    }

    /// The first alert of each of `kinds`, in their order, whatever order they come in; the
    /// others are skipped.
    pub async fn each(&mut self, kinds: &[AlertKind]) -> Vec<Alert> {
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
    pub async fn settled(&mut self, docs: u64) -> Vec<Alert> {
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
    pub async fn during(&mut self, secs: u64) -> Vec<Alert> {
        let mut raised = Vec::new();
        let until = tokio::time::Instant::now() + Duration::from_secs(secs);
        while let Ok(Some(alert)) = tokio::time::timeout_at(until, self.alerts.recv()).await {
            raised.push(alert);
        }
        raised
    }

    /// `alerts.json`'s sync records once `done` holds for them.
    pub async fn sync_records(&self, done: impl Fn(&Value) -> bool) -> Value {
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

/// What `node`'s fake received, by method.
pub async fn call_counts(node: &NodeHandle) -> Value {
    let client = node
        .rpc
        .borrow()
        .clone()
        .expect("a running node has a client");
    within(client.call("fakegetcallcounts", json!([])))
        .await
        .expect("call counts")
}

pub fn count(counts: &Value, method: &str) -> u64 {
    counts[method].as_u64().expect("a count")
}

/// `text`, kept for the test's life: a fake's chain is `&'static`.
pub fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// The answer to `GET /status` from a status server over `zeal`'s document.
pub async fn served_status(zeal: &Zeal) -> Value {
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
