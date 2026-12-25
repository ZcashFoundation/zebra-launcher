//! The history Recorder (`crates/launcher-core/src/recorder.rs`): its rows follow fake
//! watches, the ResourceHub tells it of each run's close and of every memory sample, its
//! lifetime counters never fall, it resumes after being killed, and it serves the chart
//! series of the ring and the tiers.
//!
//! Unix only: the fakes build `TreeProbe`s, which on Windows carry a job only the crate makes.

#![cfg(unix)]

use std::{
    fs,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    firstrun::{self, Measure},
    nodes::NodeSpec,
    paths::Paths,
    peers::{PeerSample, Samples},
    process::{InheritNone, TreeProbe},
    recorder::{
        self, Latest, MemoryReading, NodeFeed, RecMsg, Recent, Recorder, RecorderConfig,
        RecorderHandle, RecorderSender, SIZE_TICKS, SeriesQuery, Sources, Whose, ZEAL,
        store::{self, NodeJson, OnNetwork, RunBuild, RunRecord, SeriesFiles, SeriesStore, Tier},
    },
    resources::{self, Denied, Identity, MemberReading, Reader, TreeReading},
};
use launcher_types::{
    BuildId, ExitClass, ExitInfo, MachineResources, MetricFamily, MetricKind, MetricSample,
    MetricsSnapshot, Network, NodeDetails, NodeId, NodeProgram, NodeResources, NodeStats, Platform,
    Status,
    herd::BuildTag,
    history::{self, CompareReply, MAX_POINTS, NodeRange, Row, SeriesKind, Span},
    metrics::names,
    peers::PeerGauges,
    perf::{Flag, Obs, Outcome, PerfBlock, Rtt},
};
use tokio::sync::{oneshot, watch};
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

#[path = "support/helpers.rs"]
mod support;
use support::{LIMIT, Lines, within_limit};

/// 2026-12-09 12:00:00 UTC.
const T0: u64 = 1_796_817_600;
const NODE: &str = "zebrad-mainnet";
/// The node's registry serial.
const SERIAL: u64 = 1;
/// The node's name, which its series carries for a chart's legend.
const NAME: &str = "Zebra · Mainnet";
const GIB: u64 = 1 << 30;

fn at(t: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(t)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_secs()
}

/// A sample of run `run`, spawned at `spawned`, read at `read_at`.
fn sample(run: u64, spawned: u64, read_at: u64, cpu: f64, io: u64, memory: u64) -> NodeResources {
    NodeResources {
        run,
        at: at(read_at),
        spawned_at: at(spawned),
        run_secs: 0.0,
        platform: Platform::Linux,
        cpu_secs: cpu,
        cpu_cores: Some(1.0),
        memory_bytes: memory,
        peak_memory_bytes: memory,
        committed_bytes: None,
        read_bytes: Some(io),
        written_bytes: Some(2 * io),
        processes: 1,
        threads: Some(40),
        descriptors: Some(300),
        fd_limit: None,
        members: Vec::new(),
    }
}

fn probe(run: u64, spawned: u64) -> TreeProbe {
    TreeProbe {
        run,
        pid: 4_000_000,
        spawned_at: at(spawned),
        spawned: Instant::now(),
    }
}

fn stats(height: u64, peers: u32) -> NodeStats {
    NodeStats {
        height,
        estimated_height: height + 10,
        best: None,
        verification_progress: 0.5,
        peers,
        mempool_transactions: 0,
        chain: "main".into(),
        zebrad_version: "7.3.0".into(),
        warning: None,
        ready: None,
        eos: None,
        updated_at: SystemTime::now(),
    }
}

fn details(headers: u64) -> NodeDetails {
    NodeDetails {
        best_block_hash: None,
        headers: Some(headers),
        difficulty: None,
        size_on_disk: None,
        chain_supply_zec: None,
        value_pools: Vec::new(),
        active_upgrade: None,
        subversion: None,
        protocol_version: None,
        mempool_bytes: None,
        mempool_usage: None,
        updated_at: SystemTime::now(),
    }
}

fn metrics(read_at: u64, net_in: f64, net_out: f64) -> MetricsSnapshot {
    let counter = |name: &str, value: f64| MetricFamily {
        name: name.into(),
        kind: MetricKind::Counter,
        help: None,
        samples: vec![MetricSample {
            name: name.into(),
            labels: Vec::new(),
            value,
        }],
    };
    MetricsSnapshot {
        at: at(read_at),
        families: vec![
            counter(names::NET_IN_BYTES, net_in),
            counter(names::NET_OUT_BYTES, net_out),
        ],
        peers: None,
        turned_away: None,
        handshake: None,
    }
}

/// A page read at `read_at` with `turned_away` handshakes and the successful ones' seconds and
/// count.
fn handshakes(read_at: u64, turned_away: [u32; 3], success: (f64, u64)) -> MetricsSnapshot {
    MetricsSnapshot {
        turned_away: Some(turned_away),
        handshake: Some(success),
        ..metrics(read_at, 0.0, 0.0)
    }
}

/// A node's watches, as its runtime would publish them.
struct FakeNode {
    probe: watch::Sender<Option<TreeProbe>>,
    status: watch::Sender<Status>,
    stats: watch::Sender<Option<NodeStats>>,
    details: watch::Sender<Option<NodeDetails>>,
    resources: watch::Sender<Option<NodeResources>>,
    ended: watch::Sender<Option<NodeResources>>,
    metrics: watch::Sender<Option<MetricsSnapshot>>,
    requests: Arc<AtomicU64>,
    /// PeerWatch's samples.
    peer_samples: watch::Sender<Samples>,
    files: SeriesFiles,
    /// Its chain state folder.
    state: PathBuf,
}

impl FakeNode {
    fn new(paths: &Paths) -> Self {
        let id = NodeId::new(NODE).expect("a valid id");
        Self {
            probe: watch::Sender::new(None),
            status: watch::Sender::new(Status::default()),
            stats: watch::Sender::new(None),
            details: watch::Sender::new(None),
            resources: watch::Sender::new(None),
            ended: watch::Sender::new(None),
            metrics: watch::Sender::new(None),
            requests: Arc::new(AtomicU64::new(0)),
            peer_samples: watch::Sender::new(Samples::default()),
            files: SeriesFiles::node(&paths.node_folder(&id)),
            state: paths.node_folder(&id).default_state_dir(),
        }
    }

    fn feed(&self) -> NodeFeed {
        NodeFeed {
            id: NodeId::new(NODE).expect("a valid id"),
            serial: SERIAL,
            name: NAME.into(),
            network: Network::Mainnet,
            files: self.files.clone(),
            state: self.state.clone(),
            probe: self.probe.subscribe(),
            status: self.status.subscribe(),
            stats: self.stats.subscribe(),
            details: self.details.subscribe(),
            resources: self.resources.subscribe(),
            ended: self.ended.subscribe(),
            metrics: self.metrics.subscribe(),
            requests: Arc::clone(&self.requests),
        }
    }

    /// Publishes `sample` as the live run's newest.
    fn sample(&self, sample: NodeResources) {
        self.resources.send_replace(Some(sample));
    }

    /// PeerWatch's sample of the node `serial`'s run `run`: the peers that joined and left,
    /// `[joined in, joined out, left in, left out]`.
    fn peers(&self, serial: u64, run: u64, churn: [u32; 4]) {
        let id = NodeId::new(NODE).expect("a valid id");
        let sample = PeerSample {
            serial,
            run,
            at: SystemTime::now(),
            inbound: 0,
            outbound: 0,
            out_top_group: 0,
            churn,
            stale: false,
            counts: Default::default(),
            rtt_ms: None,
            ping_stalled: 0,
        };
        self.peer_samples
            .send_replace(Arc::new([(id, sample)].into()));
    }

    /// The run stopped: its last sample moves to `ended`, as the hub does.
    fn stop(&self) {
        self.probe.send_replace(None);
        let last = self.resources.send_replace(None);
        self.ended.send_replace(last);
    }
}

/// The first row of the node that `done` accepts, within [`LIMIT`].
async fn until(
    latest: &mut watch::Receiver<Arc<Latest>>,
    what: &str,
    done: impl Fn(&Row) -> bool,
) -> Row {
    within_limit(LIMIT, what, async {
        latest
            .wait_for(|latest| latest.get(NODE).is_some_and(|recent| done(&recent.now)))
            .await
            .expect("the recorder publishes")
            .get(NODE)
            .expect("the node's row")
            .now
    })
    .await
}

/// A recorder in `root` that reads `node`, driven by the test.
fn recorder(
    root: &Path,
    node: &FakeNode,
    flush_ticks: u32,
) -> (
    Recorder,
    RecorderSender,
    watch::Sender<Option<NodeResources>>,
) {
    let (tx, rx) = recorder::channel();
    let zeal = watch::Sender::new(None);
    let config = RecorderConfig {
        flush_ticks,
        ..RecorderConfig::new(Paths::under(root))
    };
    let feed = node.feed();
    let sources = Sources {
        zeal: zeal.subscribe(),
        peers: node.peer_samples.subscribe(),
        ..sources(move || vec![feed.clone()])
    };
    (Recorder::new(config, rx, sources), tx, zeal)
}

/// The row `recorder` published last for the node.
fn node_row(recorder: &Recorder) -> Recent {
    *recorder
        .latest()
        .borrow()
        .get(NODE)
        .expect("the node has a row")
}

fn runs(files: &SeriesFiles) -> Vec<RunRecord> {
    store::read_jsonl(&files.runs_jsonl).expect("runs.jsonl reads")
}

/// The hub's close of the node's run `run`, spawned at `spawned`, with `totals`.
fn closed(run: u64, spawned: u64, totals: NodeResources, exact: bool) -> RecMsg {
    RecMsg::RunClosed {
        node: NodeId::new(NODE).expect("a valid id"),
        run,
        spawned_at: at(spawned),
        totals: Some(Box::new(totals)),
        exact,
    }
}

/// The status once run `run` exited at `at_secs`, of `class`, with `code`, before a next spawn.
fn exited(run: u64, at_secs: u64, class: ExitClass, code: i32) -> Status {
    Status {
        run,
        last_exit: Some(ExitInfo {
            code: Some(code),
            class,
            detail: None,
            at: at(at_secs),
            requested: true,
            spawned: true,
        }),
        ..Status::default()
    }
}

/// The Recorder's sources: `nodes`, and no readings of Zeal or of the computer.
fn sources(nodes: impl Fn() -> Vec<NodeFeed> + Send + 'static) -> Sources {
    Sources {
        nodes: Box::new(nodes),
        zeal: watch::Sender::new(None).subscribe(),
        machine: watch::Sender::new(None).subscribe(),
        peers: watch::Sender::new(Samples::default()).subscribe(),
        p2p: Arc::default(),
    }
}

/// Ticks `recorder` 10 s after the last of `rows` (`T0` before the first), and returns the
/// node's row, once it is checked that no lifetime counter fell since that last row.
fn tick(recorder: &mut Recorder, rows: &mut Vec<Row>) -> Row {
    let t = rows.last().map_or(T0, |row| row.t) + 10;
    recorder.tick_at(at(t));
    let row = node_row(recorder).now;
    if let Some(before) = rows.last() {
        assert_not_lower(before, &row);
    }
    rows.push(row);
    row
}

/// Every lifetime counter of `after` is at least that of `before`.
fn assert_not_lower(before: &Row, after: &Row) {
    let counters = |row: &Row| {
        [
            row.read,
            row.written,
            row.net_in.unwrap_or(0),
            row.net_out.unwrap_or(0),
            row.up_secs,
            row.zeal_requests,
        ]
        .into_iter()
        .chain(row.churn.unwrap_or_default().map(u64::from))
        .chain(row.turned_away.unwrap_or_default().map(u64::from))
        .chain(row.handshakes.unwrap_or_default())
    };
    assert!(
        after.cpu_secs >= before.cpu_secs,
        "CPU fell from {before:?} to {after:?}"
    );
    for (low, high) in counters(before).zip(counters(after)) {
        assert!(high >= low, "a counter fell from {before:?} to {after:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_follow_the_watches_every_tick() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let config = RecorderConfig {
        every: Duration::from_millis(50),
        flush_ticks: 1,
        ..RecorderConfig::new(paths.clone())
    };
    let feed = node.feed();
    let sources = sources(move || vec![feed.clone()]);
    let handle = recorder::spawn(config, recorder::channel(), sources).expect("the thread");
    let mut latest = handle.latest();

    let stopped = until(&mut latest, "a row of the stopped node", |row| !row.up).await;
    assert_eq!(
        (stopped.height, stopped.cpu_secs, stopped.rss),
        (None, 0.0, 0)
    );
    assert!(latest.borrow().get(ZEAL).is_some(), "Zeal has a row");
    assert!(
        latest.borrow().get(recorder::MACHINE).is_some(),
        "the computer has a row"
    );

    // A run: its sample, statistics, header, metrics and requests reach the next row.
    let spawned = now();
    node.probe.send_replace(Some(probe(1, spawned)));
    node.sample(sample(1, spawned, spawned + 5, 5.0, 1_000, GIB));
    node.stats.send_replace(Some(stats(100, 8)));
    node.details.send_replace(Some(details(150)));
    node.metrics
        .send_replace(Some(metrics(spawned + 5, 7_000.0, 9_000.0)));
    node.requests.store(12, Ordering::Relaxed);
    // The thread may tick between two of those sends: the row that has them all.
    let row = until(&mut latest, "the run's first row", |row| {
        row.cpu_secs == 5.0
            && row.height == Some(100)
            && row.headers == Some(150)
            && row.net_in.is_some()
            && row.zeal_requests == 12
    })
    .await;
    assert!(row.up);
    assert_eq!(row.height, Some(100));
    assert_eq!(row.estimated_height, Some(110));
    assert_eq!(row.headers, Some(150));
    assert_eq!(row.peers, Some(8));
    assert_eq!((row.read, row.written), (1_000, 2_000));
    assert_eq!((row.rss, row.fds, row.threads), (GIB, Some(300), Some(40)));
    assert_eq!((row.net_in, row.net_out), (Some(7_000), Some(9_000)));
    assert_eq!(row.zeal_requests, 12);

    // The next values follow at the next ticks.
    node.sample(sample(1, spawned, spawned + 10, 7.5, 3_000, 2 * GIB));
    node.stats.send_replace(Some(stats(120, 9)));
    let row = until(&mut latest, "the run's next row", |row| {
        row.height == Some(120) && row.cpu_secs == 7.5
    })
    .await;
    assert_eq!((row.read, row.rss), (3_000, 2 * GIB));

    // Every tick takes a row, and each is appended to the 10 s file.
    let stored = || -> Vec<Row> {
        store::tier_files(&node.files.dir, Tier::TenSeconds)
            .expect("the history folder lists")
            .iter()
            .flat_map(|file| store::read_rows(file).expect("the rows read"))
            .collect()
    };
    let rows = stored();
    assert!(rows.iter().any(|row| row.height == Some(100)), "{rows:?}");
    assert!(rows.iter().any(|row| row.height == Some(120)), "{rows:?}");
    let count = rows.len();
    within_limit(LIMIT, "three more rows", async {
        while stored().len() < count + 3 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    // The exit's flush answers, closes Zeal's run and stops the thread.
    assert!(handle.flush().await, "the flush is answered");
    let zeal_runs = runs(&SeriesFiles::zeal(&paths));
    assert_eq!(zeal_runs.len(), 1, "{zeal_runs:?}");
    assert!(zeal_runs[0].exact);
    // The node still runs: its run stays open for the next start to close.
    let rows = stored().len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stored().len(), rows, "no row after the flush");
    // A second shutdown, which ran beside the first, flushes again: the thread has ended,
    // and the flush is done.
    assert!(handle.flush().await, "a second flush finds the first done");
}

/// A Recorder whose thread ended without its flush (a panic, a bug) has written nothing at
/// exit: its flush says so, and the exit path warns that history may be lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorder_that_ended_without_its_flush_did_not_flush() {
    let dir = tempfile::tempdir().expect("tempdir");
    let handle = recorder::spawn(
        RecorderConfig::new(Paths::under(dir.path())),
        recorder::channel(),
        sources(|| panic!("a bug in the node list, to end the Recorder's thread")),
    )
    .expect("the thread");
    let mut latest = handle.latest();
    within_limit(LIMIT, "the thread's end", async {
        while latest.changed().await.is_ok() {}
    })
    .await;
    assert!(!handle.flush().await, "no flush was done");
}

#[test]
fn lifetime_counters_never_fall_across_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();

    // Run 1: three samples, its metrics and requests, on a picked file hashed after its spawn.
    node.probe.send_replace(Some(probe(1, T0)));
    let sha256 = "ab".repeat(32);
    node.status.send_replace(Status {
        run: 1,
        build: Some(BuildId {
            sha256: sha256.clone(),
        }),
        program: Some(NodeProgram::File {
            path: "/home/me/zebrad".into(),
        }),
        ..Status::default()
    });
    node.stats.send_replace(Some(stats(100, 8)));
    for i in 1..=3u32 {
        let secs = u64::from(i) * 10;
        node.sample(sample(
            1,
            T0,
            T0 + secs,
            10.0 * f64::from(i),
            100 * secs,
            GIB,
        ));
        node.metrics
            .send_replace(Some(metrics(T0 + secs, 1_000.0 * f64::from(i), 500.0)));
        node.requests.store(u64::from(i) * 5, Ordering::Relaxed);
        tick(&mut recorder, &mut rows);
    }
    // The hub's final reading closes it, exactly, while the supervisor still holds it.
    tx.send(closed(
        1,
        T0,
        sample(1, T0, T0 + 35, 35.0, 3_500, GIB),
        true,
    ))
    .expect("the recorder's channel");
    let closing = tick(&mut recorder, &mut rows);
    assert_eq!(closing.cpu_secs, 35.0);
    assert!(closing.up);
    // A late duplicate of the close changes nothing.
    tx.send(closed(
        1,
        T0,
        sample(1, T0, T0 + 40, 99.0, 9_900, GIB),
        false,
    ))
    .expect("the recorder's channel");
    node.status
        .send_replace(exited(1, T0 + 36, ExitClass::Clean, 0));
    node.stop();
    let stopped = tick(&mut recorder, &mut rows);
    assert_eq!(stopped.cpu_secs, 35.0);
    assert!(!stopped.up);
    assert_eq!(stopped.rss, 0);
    let lines = runs(&node.files);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        (
            lines[0].cpu,
            lines[0].read,
            lines[0].class,
            lines[0].code,
            lines[0].exact
        ),
        (35.0, 3_500, Some(ExitClass::Clean), Some(0), true)
    );
    assert_eq!(
        lines[0].build,
        RunBuild {
            sha256: Some(sha256),
            version: Some("7.3.0".into()),
            verification: Some("picked".into()),
        },
        "the line names what the run executed"
    );

    // Run 2 counts from 0 on top of run 1.
    let spawned = T0 + 55;
    node.probe.send_replace(Some(probe(2, spawned)));
    node.sample(sample(2, spawned, spawned + 5, 4.0, 10, GIB));
    let second = tick(&mut recorder, &mut rows);
    assert_eq!(second.cpu_secs, 39.0);
    node.sample(sample(2, spawned, spawned + 15, 8.0, 20, GIB));
    tick(&mut recorder, &mut rows);

    // Run 2 ends and run 3 starts between two ticks. The hub sent run 2's close before run
    // 3's first sample; the recorder borrows run 3's sample before it reads its channel.
    tx.send(closed(
        2,
        spawned,
        sample(2, spawned, spawned + 20, 9.0, 25, GIB),
        false,
    ))
    .expect("the recorder's channel");
    let third = spawned + 21;
    node.probe.send_replace(Some(probe(3, third)));
    node.sample(sample(3, third, third + 1, 1.0, 1, GIB));
    let switched = tick(&mut recorder, &mut rows);
    assert_eq!(switched.cpu_secs, 35.0 + 9.0 + 1.0);
    // A run no sample of reached the recorder still counts, once its close comes.
    node.stop();
    tx.send(closed(
        3,
        third,
        sample(3, third, third + 2, 2.0, 2, GIB),
        true,
    ))
    .expect("the recorder's channel");
    tx.send(closed(
        4,
        third + 5,
        sample(4, third + 5, third + 6, 0.5, 0, GIB),
        true,
    ))
    .expect("the recorder's channel");
    let last = tick(&mut recorder, &mut rows);
    assert_eq!(last.cpu_secs, 35.0 + 9.0 + 2.0 + 0.5);
    assert_eq!(
        last.net_in,
        Some(3_000),
        "run 1's network counters stay counted"
    );
    assert_eq!(last.zeal_requests, 15);
    let lines = runs(&node.files);
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.cpu, line.exact))
            .collect::<Vec<_>>(),
        [(35.0, true), (9.0, false), (2.0, true), (0.5, true)]
    );
}

/// `pc`, the peers PeerWatch saw join and leave the node, counts on from the base in
/// `node.json` across a run's close and a restart of the Recorder, as the other lifetime
/// counters do; `ab` is the metrics page's address book. `Recent.now` carries both, and so do
/// the minute and 10-minute rows, while the 10 s lines carry neither.
#[test]
fn peer_counts_count_on_across_runs_and_ride_only_the_coarse_tiers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut first, tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();
    let book = [37, 300, 2, 2_900, 1_600];

    // Run 1, whose counts PeerWatch publishes: those of a node with another serial, removed
    // and added again under the same id, are not the node's.
    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 5, 1.0, 1, GIB));
    node.metrics.send_replace(Some(MetricsSnapshot {
        peers: Some(PeerGauges { book, v2: None }),
        ..metrics(T0 + 5, 0.0, 0.0)
    }));
    node.peers(SERIAL + 1, 1, [50; 4]);
    let row = tick(&mut first, &mut rows);
    assert_eq!((row.churn, row.book), (Some([0; 4]), Some(book)));
    node.peers(SERIAL, 1, [2, 3, 1, 0]);
    assert_eq!(tick(&mut first, &mut rows).churn, Some([2, 3, 1, 0]));

    // Run 1 ends and PeerWatch drops it: its counts join the base. Run 2's add on.
    tx.send(closed(1, T0, sample(1, T0, T0 + 25, 2.0, 2, GIB), true))
        .expect("the recorder's channel");
    node.status
        .send_replace(exited(1, T0 + 26, ExitClass::Clean, 0));
    node.stop();
    node.peer_samples.send_replace(Samples::default());
    assert_eq!(tick(&mut first, &mut rows).churn, Some([2, 3, 1, 0]));
    node.probe.send_replace(Some(probe(2, T0 + 40)));
    node.sample(sample(2, T0 + 40, T0 + 45, 1.0, 1, GIB));
    node.peers(SERIAL, 2, [1, 1, 0, 2]);
    for _ in 0..60 {
        tick(&mut first, &mut rows);
    }
    assert_eq!(node_row(&first).now.churn, Some([3, 4, 1, 2]));

    // Zeal exits once run 2 stopped, and closes it into the base.
    node.stop();
    first.finish(at(rows.last().expect("rows").t + 10));
    let stored = |tier| -> Vec<Row> {
        let files = store::tier_files(&node.files.dir, tier).expect("the history lists");
        let rows = files
            .iter()
            .map(|file| store::read_rows(file).expect("the rows read"));
        rows.flatten().collect()
    };
    let fine = stored(Tier::TenSeconds);
    assert!(fine.len() > 60, "{} 10 s rows", fine.len());
    assert!(fine.iter().all(|row| (row.churn, row.book) == (None, None)));
    for tier in [Tier::Minute, Tier::TenMinutes] {
        let coarse = stored(tier);
        assert!(coarse.len() >= 2, "{tier:?}: {coarse:?}");
        let newest = coarse.last().expect("a coarse row");
        assert_eq!(
            (newest.churn, newest.book),
            (Some([3, 4, 1, 2]), Some(book))
        );
    }
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(&node.files.node_json).expect("node.json"))
            .expect("node.json parses");
    assert_eq!(
        json["base"]["pc"],
        serde_json::json!([3, 4, 1, 2]),
        "{json}"
    );

    // Zeal starts again: the node's new runtime numbers its runs from 1, its counts from 0.
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let spawned = T0 + 1_200;
    node.probe.send_replace(Some(probe(1, spawned)));
    node.sample(sample(1, spawned, spawned + 5, 1.0, 1, GIB));
    node.peers(SERIAL, 1, [5, 0, 0, 1]);
    recorder.tick_at(at(spawned + 10));
    assert_eq!(node_row(&recorder).now.churn, Some([8, 4, 1, 3]));
}

/// `ht` and `hs`, the failed handshakes and the successful ones' ms and count from the metrics
/// page, count on from the base across a run's close, and after a kill of Zeal from the newest
/// 10-minute row, the only tier that stores them: the open 10 minutes are lost, and no counter
/// falls below a stored row. `Recent.now` carries them; rows and a `node.json` from before
/// them still load.
#[test]
fn handshake_counters_count_on_across_runs_and_a_kill_and_ride_only_the_10_minute_tier() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut first, tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();
    let counts = |row: Row| (row.turned_away, row.handshakes);

    // Run 1: the page's counters, the ms rounded; a page from before the run counts nothing.
    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 5, 1.0, 1, GIB));
    node.metrics
        .send_replace(Some(handshakes(T0 - 5, [50; 3], (50.0, 50))));
    for _ in 0..2 {
        assert_eq!(counts(tick(&mut first, &mut rows)), (None, None));
    }
    node.metrics
        .send_replace(Some(handshakes(T0 + 5, [1, 2, 3], (1.5004, 3))));
    let row = tick(&mut first, &mut rows);
    assert_eq!(counts(row), (Some([1, 2, 3]), Some([1_500, 3])));
    node.metrics
        .send_replace(Some(handshakes(T0 + 15, [2, 4, 6], (3.0, 6))));
    tick(&mut first, &mut rows);

    // Run 1 ends: its counts join the base, and run 2's count on from them.
    tx.send(closed(1, T0, sample(1, T0, T0 + 25, 2.0, 2, GIB), true))
        .expect("the recorder's channel");
    node.status
        .send_replace(exited(1, T0 + 26, ExitClass::Clean, 0));
    node.stop();
    let stopped = tick(&mut first, &mut rows);
    assert_eq!(counts(stopped), (Some([2, 4, 6]), Some([3_000, 6])));
    node.probe.send_replace(Some(probe(2, T0 + 40)));
    node.sample(sample(2, T0 + 40, T0 + 45, 1.0, 1, GIB));
    node.metrics
        .send_replace(Some(handshakes(T0 + 45, [1, 0, 0], (0.25, 1))));
    while rows.last().expect("rows").t < T0 + 600 {
        tick(&mut first, &mut rows);
    }
    let stored = |tier| -> Vec<Row> {
        let files = store::tier_files(&node.files.dir, tier).expect("the history lists");
        let rows = files
            .iter()
            .map(|file| store::read_rows(file).expect("the rows read"));
        rows.flatten().collect()
    };
    let ten_minutes = stored(Tier::TenMinutes);
    assert_eq!(ten_minutes.len(), 1, "the first 10 minutes are written");
    assert_eq!(counts(ten_minutes[0]), (Some([3, 4, 6]), Some([3_250, 7])));
    for tier in [Tier::TenSeconds, Tier::Minute] {
        let rows = stored(tier);
        assert!(rows.len() > 1, "{tier:?}");
        assert!(
            rows.iter().all(|row| counts(*row) == (None, None)),
            "{tier:?}"
        );
    }

    // More counts in the open 10 minutes, then Zeal is killed: no flush, no close.
    node.metrics
        .send_replace(Some(handshakes(T0 + 610, [9, 0, 0], (2.0, 9))));
    let killed = tick(&mut first, &mut rows);
    assert_eq!(counts(killed), (Some([11, 4, 6]), Some([5_000, 15])));
    drop(first);

    // Zeal starts again: the base is the larger of node.json's (run 1's) and the 10-minute
    // row's, and the new runtime's run 1 counts on from it.
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let spawned = T0 + 700;
    node.probe.send_replace(Some(probe(1, spawned)));
    node.sample(sample(1, spawned, spawned + 5, 1.0, 1, GIB));
    node.metrics
        .send_replace(Some(handshakes(spawned + 5, [1, 1, 1], (0.5, 1))));
    for secs in [10, 20] {
        recorder.tick_at(at(spawned + secs));
    }
    let after = node_row(&recorder).now;
    assert_not_lower(&ten_minutes[0], &after);
    assert_eq!(counts(after), (Some([4, 5, 7]), Some([3_750, 8])));

    // Rows and a node.json from before `ht` and `hs` load, and count from 0.
    let old = dir.path().join("old");
    let files = SeriesFiles {
        node_json: old.join("node.json"),
        runs_jsonl: old.join("runs.jsonl"),
        dir: old.join("history"),
    };
    fs::create_dir_all(&files.dir).expect("a folder");
    let line = "{\"t\":1796817600,\"up\":true,\"c\":1.5,\"m\":9,\"mx\":9,\"r\":0,\"w\":0,\"us\":60,\"rq\":0,\"pc\":[1,2,3,4]}\n";
    fs::write(files.dir.join(Tier::TenMinutes.file_name(T0)), line).expect("an old row");
    let base = "{\"v\":1,\"base\":{\"c\":1.5,\"r\":0,\"w\":0,\"ni\":0,\"no\":0,\"us\":60,\"rq\":0,\"pc\":[1,2,3,4]},\"open_run\":null}";
    fs::write(&files.node_json, base).expect("an old node.json");
    let row = store::newest_row(&files.dir, Tier::TenMinutes, T0 + 60).expect("it reads");
    assert_eq!(row.map(counts), Some((None, None)));
    let (store, _) = SeriesStore::open(files, T0 + 60).expect("it opens");
    assert_eq!(
        (store.base().turned_away, store.base().handshakes),
        ([0; 3], [0; 2])
    );
    assert_eq!(store.base().churn, [1, 2, 3, 4]);
}

/// A node ready at every sample of a minute has `rd` on that minute's row, and the 10 s rows
/// never store it. Every 10 minutes, the first tick included, `Latest` gets the node's ready
/// window over the 1-minute rows, written or not: the pairs of rows that both have `rd`, with
/// the peak of their `mx`.
#[test]
fn minute_rows_say_whether_the_node_was_ready_and_latest_has_its_ready_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    node.probe.send_replace(Some(probe(1, T0)));
    let mut rows = Vec::new();
    for k in 1..=SIZE_TICKS + 1 {
        let t = T0 + 10 * k;
        // Not ready at one sample of the minute from T0 + 180, which also has the highest
        // memory; the next highest is in a ready minute.
        let memory = match k {
            20 => 9 * GIB,
            40 => 5 * GIB,
            _ => GIB,
        };
        let cpu = 2.0 * f64::from(u32::try_from(k).expect("a few ticks"));
        node.sample(sample(1, T0, t - 5, cpu, k, memory));
        let height = 3_000_000 + k;
        node.stats.send_replace(Some(NodeStats {
            ready: Some(k != 20),
            ..stats(height, 8)
        }));
        let row = tick(&mut recorder, &mut rows);
        assert_eq!(row.rd, k != 20, "the 10 s row of tick {k}");
        if k == 1 {
            let window = recorder.latest().borrow().ready.get(NODE).copied();
            assert_eq!(window.map(|w| w.secs), Some(0), "the first tick's window");
        }
    }
    let window = *recorder
        .latest()
        .borrow()
        .ready
        .get(NODE)
        .expect("taken at tick 61");
    // Ready pairs of minute rows (last rows at +50, +110, …, +590, and the open one at
    // +610): +50 to +170, then +290 to +590, then +590 to +610.
    assert_eq!(window.secs, 2 * 60 + 5 * 60 + 20);
    assert_eq!(window.rss_peak, 5 * GIB);
    assert_eq!(window.blocks, 6 * (2 + 5) + 2);
    assert_eq!(window.peer_secs, 8 * window.secs);
    assert_eq!(window.cpu_secs, Some(2.0 * f64::from(6 * (2 + 5) + 2)));
    let stored = |tier| -> Vec<Row> {
        let files = store::tier_files(&node.files.dir, tier).expect("the history lists");
        let read = files
            .iter()
            .map(|f| store::read_rows(f).expect("the rows read"));
        read.flatten().collect()
    };
    assert!(stored(Tier::TenSeconds).iter().all(|row| !row.rd));
    let minutes: Vec<(u64, bool)> = stored(Tier::Minute)
        .iter()
        .map(|r| (r.t - T0, r.rd))
        .collect();
    let ready: Vec<(u64, bool)> = (0..10).map(|m| (60 * m + 50, m != 3)).collect();
    assert_eq!(minutes, ready);
}

/// A node whose statistics stop coming, as when it hangs, is not ready from 45 s after their
/// last answer (`STALE_AFTER`), though the last still says ready: its hang and the catch-up
/// after it stay out of its ready window.
#[test]
fn a_node_whose_statistics_went_stale_is_not_ready() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    node.probe.send_replace(Some(probe(1, T0)));
    let mut rows = Vec::new();
    for k in 1..=12 {
        let t = T0 + 10 * k;
        let cpu = f64::from(u32::try_from(k).expect("a few ticks"));
        node.sample(sample(1, T0, t - 5, cpu, k, GIB));
        // The statistics answer up to T0 + 30, then never again.
        if k <= 3 {
            node.stats.send_replace(Some(NodeStats {
                ready: Some(true),
                updated_at: at(t),
                ..stats(3_000_000, 8)
            }));
        }
        let row = tick(&mut recorder, &mut rows);
        assert_eq!(row.rd, t <= T0 + 30 + 45, "the row at T0 + {}", 10 * k);
    }
}

/// Rows stored before `rd` read as not ready, and give no ready time; a row with it reads back.
#[test]
fn rows_stored_without_rd_still_load() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join(Tier::Minute.file_name(T0));
    let old = |t: u64| {
        format!(
            "{{\"t\":{t},\"up\":true,\"c\":1.5,\"m\":9,\"mx\":9,\"r\":0,\"w\":0,\"us\":60,\"rq\":0}}\n"
        )
    };
    let new = serde_json::to_string(&Row {
        rd: true,
        ..live_row(T0 + 120, 3.0)
    })
    .expect("a row serializes");
    fs::write(&file, format!("{}{}{new}\n", old(T0), old(T0 + 60))).expect("the old rows");
    let rows = store::read_rows(&file).expect("the rows read");
    assert_eq!(
        rows.iter().map(|r| r.rd).collect::<Vec<_>>(),
        [false, false, true]
    );
    assert_eq!(rows[0].cpu_secs, 1.5);
    assert_eq!(
        history::ready_window(&rows, 86_400),
        history::ReadyWindow::default()
    );
}

/// The ready window sums only the pairs whose rows both have `rd`, at most 2 minutes apart and
/// inside its span, and takes their highest `mx`; a counter that fell adds nothing.
#[test]
fn the_ready_window_skips_pairs_without_rd_and_takes_the_peak_from_mx() {
    let row = |t: u64, rd: bool, mx: u64, cpu: f64, height: u32| Row {
        rd,
        rss_max: mx,
        height: Some(height),
        written: t,
        ..live_row(t, cpu)
    };
    let rows = [
        row(T0 - 600, true, 99 * GIB, 0.0, 10),
        row(T0, true, 2 * GIB, 10.0, 20),
        row(T0 + 60, true, 3 * GIB, 16.0, 26),
        row(T0 + 120, false, 50 * GIB, 22.0, 32),
        row(T0 + 180, true, 4 * GIB, 28.0, 38),
        row(T0 + 400, true, 70 * GIB, 30.0, 40),
        row(T0 + 460, true, GIB, 29.0, 39),
    ];
    let window = history::ready_window(&rows, 1_000);
    // T0 to T0 + 60, and T0 + 400 to T0 + 460, where the CPU and the height fell.
    assert_eq!(
        (window.secs, window.cpu_secs, window.blocks, window.written),
        (120, Some(6.0), 6, Some(120))
    );
    assert_eq!(window.rss_peak, 70 * GIB);
    // A span that starts after T0: only the last pair.
    assert_eq!(history::ready_window(&rows, 100).secs, 60);
}

/// A row whose sample had no CPU figure (a node under Rosetta) or no I/O counters (the OS
/// refused them) left those counters standing still, so the ready window summed 0 CPU-seconds
/// or 0 B written over them, and the status document showed a node busy at the tip as using
/// 0 % of a core (sweep V15, 48a6af2f, which the charts already read). The sum a pair with such
/// a row is in is unknown now; the window's other sums stay.
#[test]
fn the_ready_window_does_not_know_the_cpu_or_bytes_a_row_did_not_measure() {
    let row = |t: u64, cpu: f64| Row {
        rd: true,
        height: Some(u32::try_from(t - T0).expect("a few minutes")),
        written: 1_000 * t,
        ..live_row(t, cpu)
    };
    let rows: Vec<Row> = (0..=3_u32)
        .map(|m| row(T0 + 60 * u64::from(m), 0.5 * f64::from(m)))
        .collect();
    let known = history::ready_window(&rows, 1_000);
    assert_eq!(
        (known.secs, known.cpu_secs, known.written, known.blocks),
        (180, Some(1.5), Some(180_000), 180)
    );
    // Rosetta's rows: the CPU-seconds never moved.
    let rosetta: Vec<Row> = rows
        .iter()
        .map(|r| Row {
            cpu_secs: 0.0,
            cpu_unknown: true,
            ..*r
        })
        .collect();
    let window = history::ready_window(&rosetta, 1_000);
    assert_eq!(
        (window.secs, window.cpu_secs, window.written, window.blocks),
        (180, None, Some(180_000), 180)
    );
    // One row of the I/O counters refused is enough: the bytes around it are not known.
    let mut refused = rows.clone();
    refused[2].io_unknown = true;
    let window = history::ready_window(&refused, 1_000);
    assert_eq!(
        (window.secs, window.cpu_secs, window.written),
        (180, Some(1.5), None)
    );
}

/// Review wave R22: after the resource reader panicked, the hub published no sample for the
/// run while its probe still named it, and the node's rows read as measured: up, with the CPU
/// and I/O counters standing still and not marked, so the rates to and from them read 0 cores
/// and 0 B/s, and its memory read 0 B. Such a row now marks the CPU, I/O and memory as unknown.
#[test]
fn a_live_run_without_a_sample_does_not_record_its_cpu_bytes_or_memory_as_measured() {
    let dir = tempfile::tempdir().expect("tempdir");
    let node = FakeNode::new(&Paths::under(dir.path()));
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();
    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 10, 1.0, 10, GIB));
    let measured = tick(&mut recorder, &mut rows);
    assert!(measured.up && !measured.cpu_unknown && !measured.io_unknown);
    assert_eq!(history::memory(&measured).map(|row| row.rss), Some(GIB));
    // The reader panicked: the hub publishes None, and the probe still names run 1.
    node.resources.send_replace(None);
    let unmeasured = tick(&mut recorder, &mut rows);
    assert!(unmeasured.up);
    assert!(
        unmeasured.cpu_unknown && unmeasured.io_unknown && unmeasured.memory_unknown,
        "{unmeasured:?}"
    );
    assert!(history::memory(&unmeasured).is_none());
}

/// A version is the node's answer to `getinfo`, which nothing bounds: one too long to be a
/// version stays out of `runs.jsonl`, which keeps a line per run for 2 years and is read
/// whole at every start.
#[test]
fn a_version_too_long_to_be_one_is_not_recorded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let node = FakeNode::new(&Paths::under(dir.path()));
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();
    node.probe.send_replace(Some(probe(1, T0)));
    node.stats.send_replace(Some(NodeStats {
        zebrad_version: "7".repeat(100_000),
        ..stats(100, 8)
    }));
    for secs in [10, 20] {
        node.sample(sample(1, T0, T0 + secs, 1.0, 10, GIB));
        tick(&mut recorder, &mut rows);
    }
    tx.send(closed(1, T0, sample(1, T0, T0 + 25, 2.0, 20, GIB), true))
        .expect("the recorder's channel");
    node.status
        .send_replace(exited(1, T0 + 26, ExitClass::Clean, 0));
    node.stop();
    tick(&mut recorder, &mut rows);
    let lines = runs(&node.files);
    assert_eq!(lines.len(), 1);
    let version = lines[0].build.version.as_ref().map(String::len);
    assert_eq!(version, None, "a version of this many bytes was kept");
}

/// S12 review: a release's run had no `verification` in `runs.jsonl`. It names the commit the
/// run's spawn read in the release's `verified.json`.
#[test]
fn a_release_run_records_the_commit_it_was_verified_with() {
    let dir = tempfile::tempdir().expect("tempdir");
    let node = FakeNode::new(&Paths::under(dir.path()));
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();
    node.probe.send_replace(Some(probe(1, T0)));
    node.status.send_replace(Status {
        run: 1,
        program: Some(NodeProgram::Release {
            tag: "v7.3.0".into(),
        }),
        commit: Some("9dbdddd6".into()),
        ..Status::default()
    });
    for secs in [10, 20] {
        node.sample(sample(1, T0, T0 + secs, 1.0, 10, GIB));
        tick(&mut recorder, &mut rows);
    }
    tx.send(closed(1, T0, sample(1, T0, T0 + 25, 2.0, 20, GIB), true))
        .expect("the recorder's channel");
    node.status
        .send_replace(exited(1, T0 + 26, ExitClass::Clean, 0));
    node.stop();
    tick(&mut recorder, &mut rows);
    let lines = runs(&node.files);
    let verification = lines[0].build.verification.as_deref();
    assert_eq!(verification, Some("release:9dbdddd6"));
}

/// While `runs.jsonl` cannot be written (a full disk, or a file another program holds for a
/// moment on Windows), a run that closes still joins the base: the rows never fall, the next
/// run counts on top of it, and each line is written once the file can be.
#[test]
fn runs_count_while_their_lines_cannot_be_written() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();
    let close = |run: u64, spawned: u64, cpu: f64| {
        closed(
            run,
            spawned,
            sample(run, spawned, spawned + 30, cpu, 100, GIB),
            true,
        )
    };

    // The history opens, then a folder takes the name of its `runs.jsonl`.
    tick(&mut recorder, &mut rows);
    fs::create_dir(&node.files.runs_jsonl).expect("a folder in its place");

    // Run 1 uses 1,000 CPU-seconds and stops.
    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 10, 900.0, 100, GIB));
    assert_eq!(tick(&mut recorder, &mut rows).cpu_secs, 900.0);
    tx.send(close(1, T0, 1_000.0))
        .expect("the recorder's channel");
    node.stop();
    assert_eq!(tick(&mut recorder, &mut rows).cpu_secs, 1_000.0);
    assert_eq!(tick(&mut recorder, &mut rows).cpu_secs, 1_000.0);

    // Run 2 counts on top of it, and closes too.
    let spawned = T0 + 60;
    node.probe.send_replace(Some(probe(2, spawned)));
    node.sample(sample(2, spawned, spawned + 5, 5.0, 10, GIB));
    assert_eq!(tick(&mut recorder, &mut rows).cpu_secs, 1_005.0);
    tx.send(close(2, spawned, 7.0))
        .expect("the recorder's channel");
    node.stop();
    assert_eq!(tick(&mut recorder, &mut rows).cpu_secs, 1_007.0);

    // Once the file can be written, each line goes in once.
    fs::remove_dir(&node.files.runs_jsonl).expect("the folder goes");
    tick(&mut recorder, &mut rows);
    tick(&mut recorder, &mut rows);
    assert_eq!(
        runs(&node.files)
            .iter()
            .map(|line| (line.started, line.cpu))
            .collect::<Vec<_>>(),
        [(T0, 1_000.0), (spawned, 7.0)]
    );
}

/// A history folder deleted behind the Recorder (by hand, or by a forget it never got) is
/// made again by the next ticks, which keep writing rows, instead of every write failing
/// until Zeal restarts.
#[test]
fn a_history_folder_deleted_behind_the_recorder_is_written_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let mut rows: Vec<Row> = Vec::new();
    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 10, 900.0, 100, GIB));
    tick(&mut recorder, &mut rows);
    tick(&mut recorder, &mut rows);
    assert!(node.files.dir.is_dir(), "the history folder is written");

    fs::remove_dir_all(&node.files.dir).expect("the history folder goes");
    for _ in 0..3 {
        tick(&mut recorder, &mut rows);
    }
    let stored = fs::read_dir(&node.files.dir)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert!(stored > 0, "the next ticks write the history folder again");
}

/// A forget sent while the Recorder's channel is full waits for room instead of being
/// dropped, which would leave the Recorder writing a history the caller then deletes.
#[tokio::test(flavor = "current_thread")]
async fn a_forget_waits_for_room_in_a_full_channel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let node = FakeNode::new(&Paths::under(dir.path()));
    let (tx, rx) = recorder::channel();
    for _ in 0..recorder::QUEUE {
        assert!(
            recorder::offer(&tx, RecMsg::Memory(Vec::new())),
            "room left"
        );
    }
    let reader = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        while let Ok(message) = rx.recv() {
            if let RecMsg::Forget { done, .. } = message {
                let _ = done.send(Ok(()));
                return;
            }
        }
    });
    let forgotten = recorder::forget(&tx, node.files.clone()).await;
    // The reader stops at the forget, or once the channel is closed.
    drop(tx);
    reader.join().expect("the reader");
    assert!(matches!(forgotten, Some(Ok(()))), "the forget got through");
}

#[test]
fn mx_is_the_highest_five_second_sample() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, zeal) = recorder(dir.path(), &node, 1);
    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 5, 1.0, 0, GIB));
    zeal.send_replace(Some(sample(0, T0, T0 + 5, 1.0, 0, 100)));

    // The hub read 3 GiB at the 5 s tick between two rows; the row borrows the 1 GiB after it.
    let memory = |whose: Whose, bytes: u64| MemoryReading {
        whose,
        run: 1,
        bytes,
    };
    let node_id = || Whose::Node(NodeId::new(NODE).expect("an id"));
    tx.send(RecMsg::Memory(vec![
        memory(node_id(), 3 * GIB),
        memory(Whose::Zeal, 300),
    ]))
    .expect("the recorder's channel");
    tx.send(RecMsg::Memory(vec![
        memory(node_id(), GIB),
        memory(Whose::Zeal, 100),
    ]))
    .expect("the recorder's channel");
    recorder.tick_at(at(T0 + 10));
    let row = node_row(&recorder).now;
    assert_eq!((row.rss, row.rss_max), (GIB, 3 * GIB));
    let zeal_row = recorder
        .latest()
        .borrow()
        .get(ZEAL)
        .expect("Zeal's row")
        .now;
    assert_eq!((zeal_row.rss, zeal_row.rss_max), (100, 300));

    // The next row starts again: its highest is what came since.
    tx.send(RecMsg::Memory(vec![memory(node_id(), GIB)]))
        .expect("the recorder's channel");
    recorder.tick_at(at(T0 + 20));
    assert_eq!(node_row(&recorder).now.rss_max, GIB);
    recorder.finish(at(T0 + 30));
    // The minute's row keeps the highest of its rows.
    let minute = store::read_rows(&node.files.dir.join(Tier::Minute.file_name(T0)))
        .expect("the minute's rows");
    assert_eq!(minute.last().map(|row| row.rss_max), Some(3 * GIB));
}

/// The hub's side: its readings' memory goes to the recorder from each read, so `mx` sees
/// every 5 s sample, not only those the recorder borrows every 10 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mx_takes_every_sample_the_hub_reads() {
    let reader = Arc::new(FakeReader::new(
        |n, _run| if n == 1 { 3 * GIB } else { GIB },
    ));
    let (tx, rx) = recorder::channel();
    let hub = resources::spawn_hub(reader.clone(), Duration::from_millis(30), Some(tx));
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    node.probe.send_replace(Some(probe(1, now())));
    let (mut samples, ended) = hub.track(watch::channel(spec()).1, node.probe.subscribe(), None);
    let mut feed = node.feed();
    feed.resources = samples.clone();
    feed.ended = ended;
    let sources = Sources {
        zeal: hub.zeal(),
        ..sources(move || vec![feed.clone()])
    };
    let mut recorder = Recorder::new(RecorderConfig::new(paths), rx, sources);

    // Reads 0, 1 and 2 of the node: 1 GiB, 3 GiB, then 1 GiB from then on.
    within_limit(LIMIT, "the node's third reading", async {
        samples
            .wait_for(|sample| sample.as_ref().is_some_and(|sample| sample.cpu_secs >= 2.0))
            .await
            .expect("the hub runs")
    })
    .await;
    recorder.tick_at(SystemTime::now());
    let row = node_row(&recorder).now;
    assert_eq!((row.rss, row.rss_max), (GIB, 3 * GIB));
}

/// The node's run closes in `messages`, in order: each close's run, `exact`, and the run of
/// its totals.
fn closes(messages: &[RecMsg]) -> Vec<(u64, bool, Option<u64>)> {
    messages
        .iter()
        .filter_map(|message| match message {
            RecMsg::RunClosed {
                node,
                run,
                totals,
                exact,
                ..
            } => {
                assert_eq!(node.as_str(), NODE);
                Some((*run, *exact, totals.as_ref().map(|totals| totals.run)))
            }
            _ => None,
        })
        .collect()
}

/// Whether `message` holds a memory reading of the node's run `run`.
fn node_memory(message: &RecMsg, run: u64) -> bool {
    match message {
        RecMsg::Memory(readings) => readings.iter().any(|reading| {
            matches!(&reading.whose, Whose::Node(id) if id.as_str() == NODE) && reading.run == run
        }),
        _ => false,
    }
}

/// Asserts that run `run`'s close comes in `messages` before every memory reading of the run
/// after it, of which there is one at least.
fn closed_before_the_next_runs_readings(messages: &[RecMsg], run: u64) {
    let close = messages
        .iter()
        .position(
            |message| matches!(message, RecMsg::RunClosed { run: closed, .. } if *closed == run),
        )
        .unwrap_or_else(|| panic!("run {run}'s close"));
    let first_of_next = messages
        .iter()
        .position(|message| node_memory(message, run + 1))
        .unwrap_or_else(|| panic!("run {}'s memory", run + 1));
    assert!(
        close < first_of_next,
        "run {run} closed at {close}, run {} read at {first_of_next}",
        run + 1
    );
}

/// Waits until `samples` hold a sample of run `run`, or `None` for no run.
async fn run_shows(samples: &watch::Receiver<Option<NodeResources>>, run: Option<u64>) {
    let mut samples = samples.clone();
    within_limit(LIMIT, &format!("run {run:?} in the samples"), async {
        samples
            .wait_for(|sample| sample.as_ref().map(|sample| sample.run) == run)
            .await
            .expect("the hub runs");
    })
    .await;
}

/// Takes the messages from `rx` into `messages` until one holds a memory reading of run `run`.
async fn until_memory_of(rx: &mpsc::Receiver<RecMsg>, messages: &mut Vec<RecMsg>, run: u64) {
    within_limit(LIMIT, &format!("a memory reading of run {run}"), async {
        loop {
            messages.extend(rx.try_iter());
            if messages.iter().any(|message| node_memory(message, run)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_closed_once_and_before_the_next_runs_readings() {
    let reader = Arc::new(FakeReader::new(|_n, run| run * GIB));
    let (tx, rx) = recorder::channel();
    let hub = resources::spawn_hub(reader, Duration::from_millis(30), Some(tx));
    let (finals, requests) = resources::FinalReadings::channel();
    let (probe_tx, probe_rx) = watch::channel(Some(probe(1, now())));
    let (samples, _) = hub.track(watch::channel(spec()).1, probe_rx, Some(requests));
    run_shows(&samples, Some(1)).await;

    // Run 1 exits: its final reading closes it, exactly, before the answer.
    assert!(
        finals.read(1, None, LIMIT).await,
        "the final reading is taken"
    );
    let mut messages: Vec<RecMsg> = rx.try_iter().collect();
    assert_eq!(closes(&messages), [(1, true, Some(1))]);

    // Run 2 starts: when its first sample shows, run 1's close is already in the channel, and
    // ahead of every memory reading of run 2.
    probe_tx.send_replace(Some(probe(2, now())));
    run_shows(&samples, Some(2)).await;
    until_memory_of(&rx, &mut messages, 2).await;
    closed_before_the_next_runs_readings(&messages, 1);

    // Run 2 ends without a final reading: closed once, not exactly, with its last sample.
    probe_tx.send_replace(None);
    run_shows(&samples, None).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    messages.extend(rx.try_iter());
    assert_eq!(closes(&messages), [(1, true, Some(1)), (2, false, Some(2))]);

    // The node's probe closes: nothing is left to close, and nothing closes twice.
    drop(probe_tx);
    tokio::time::sleep(Duration::from_millis(100)).await;
    messages.extend(rx.try_iter());
    assert_eq!(closes(&messages).len(), 2, "each run closes once");
}

/// The probe names run 2 straight after run 1, with no final reading of run 1 (macOS and
/// Windows take none, and on Linux it can fail or time out): the hub closes run 1, not
/// exactly, before it reads run 2. Otherwise the Recorder would close run 1 itself on run 2's
/// sample and drop the hub's close as late.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_replaced_without_a_final_reading_closes_before_the_next_runs_readings() {
    let reader = Arc::new(FakeReader::new(|_n, run| run * GIB));
    let (tx, rx) = recorder::channel();
    let hub = resources::spawn_hub(reader, Duration::from_millis(30), Some(tx));
    let (probe_tx, probe_rx) = watch::channel(Some(probe(1, now())));
    let samples = hub.track(watch::channel(spec()).1, probe_rx, None).0;
    run_shows(&samples, Some(1)).await;
    let mut messages: Vec<RecMsg> = rx.try_iter().collect();
    assert_eq!(closes(&messages), []);

    probe_tx.send_replace(Some(probe(2, now())));
    run_shows(&samples, Some(2)).await;
    until_memory_of(&rx, &mut messages, 2).await;
    assert_eq!(closes(&messages), [(1, false, Some(1))]);
    closed_before_the_next_runs_readings(&messages, 1);
}

/// Run 1 exits and run 2 starts, and run 2 exits too before the hub followed its probe: the
/// final reading of run 2 comes while the hub still follows run 1. The hub closes run 1, not
/// exactly, before it reads run 2, then closes run 2 exactly.
///
/// One thread, so the hub runs only when the test waits: it takes the request before it sees
/// the probe change, as it does when both are pending (it looks at the requests first).
#[tokio::test(flavor = "current_thread")]
async fn a_final_reading_of_a_run_not_followed_yet_closes_the_run_before_it_first() {
    let reader = Arc::new(FakeReader::new(|_n, run| run * GIB));
    let (tx, rx) = recorder::channel();
    let hub = resources::spawn_hub(reader, Duration::from_millis(30), Some(tx));
    let (finals, requests) = resources::FinalReadings::channel();
    let (probe_tx, probe_rx) = watch::channel(Some(probe(1, now())));
    let (samples, _) = hub.track(watch::channel(spec()).1, probe_rx, Some(requests));
    run_shows(&samples, Some(1)).await;
    let mut messages: Vec<RecMsg> = rx.try_iter().collect();

    probe_tx.send_replace(Some(probe(2, now())));
    assert!(
        finals.read(2, None, LIMIT).await,
        "run 2's final reading is taken"
    );
    until_memory_of(&rx, &mut messages, 2).await;
    assert_eq!(closes(&messages), [(1, false, Some(1)), (2, true, Some(2))]);
    closed_before_the_next_runs_readings(&messages, 1);
}

/// The Recorder takes its channel after it borrows the watches. Here the hub acts inside the
/// tick, between the start of the tick and the borrow (the node list is read there): it sends
/// run 1's exact close and publishes run 2's first sample. The borrow sees run 2, and the
/// close is in the channel when the tick takes it, so run 1 closes exactly. A tick that took
/// its channel first would close run 1 on run 2's sample, not exactly, and drop the hub's close
/// as late.
#[test]
fn a_close_sent_before_the_borrow_reaches_the_same_tick() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = Arc::new(FakeNode::new(&paths));
    let (tx, rx) = recorder::channel();
    // Set before the tick in which the hub acts.
    let switch = Arc::new(AtomicBool::new(false));
    let nodes = {
        let (node, tx, switch) = (Arc::clone(&node), tx.clone(), Arc::clone(&switch));
        move || {
            if switch.swap(false, Ordering::SeqCst) {
                tx.send(closed(1, T0, sample(1, T0, T0 + 15, 15.0, 150, GIB), true))
                    .expect("the recorder's channel");
                node.probe.send_replace(Some(probe(2, T0 + 16)));
                node.sample(sample(2, T0 + 16, T0 + 17, 1.0, 10, GIB));
            }
            vec![node.feed()]
        }
    };
    let sources = sources(nodes);
    let config = RecorderConfig {
        flush_ticks: 1,
        ..RecorderConfig::new(paths.clone())
    };
    let mut recorder = Recorder::new(config, rx, sources);

    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 10, 10.0, 100, GIB));
    recorder.tick_at(at(T0 + 10));
    assert_eq!(node_row(&recorder).now.cpu_secs, 10.0);

    switch.store(true, Ordering::SeqCst);
    recorder.tick_at(at(T0 + 20));
    assert!(!switch.load(Ordering::SeqCst), "the hub acted in the tick");
    assert_eq!(node_row(&recorder).now.cpu_secs, 15.0 + 1.0);
    let lines = runs(&node.files);
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.started, line.cpu, line.exact))
            .collect::<Vec<_>>(),
        [(T0, 15.0, true)]
    );
}

/// M3 review: a node removed with its data kept and added again within one tick's interval
/// left its old runtime's close of the run that was live in the channel. The tick that
/// followed the new runtime closed that run with what it saw, and the close drained after it,
/// which found no run open and no run closed under the new runtime's numbering, counted and
/// closed the run a second time: `node.json`'s base had its counters twice, and `runs.jsonl`
/// two lines for it. The run now closes once, with the close's own totals.
#[test]
fn a_node_added_again_within_a_tick_counts_its_last_run_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    // One folder, two runtimes: the second is the node added again.
    let old = Arc::new(FakeNode::new(&paths));
    let new = Arc::new(FakeNode::new(&paths));
    let (tx, rx) = recorder::channel();
    let added_again = Arc::new(AtomicBool::new(false));
    let nodes = {
        let (old, new, added_again) =
            (Arc::clone(&old), Arc::clone(&new), Arc::clone(&added_again));
        move || {
            if added_again.load(Ordering::SeqCst) {
                vec![new.feed()]
            } else {
                vec![old.feed()]
            }
        }
    };
    let sources = sources(nodes);
    let config = RecorderConfig {
        flush_ticks: 1,
        ..RecorderConfig::new(paths.clone())
    };
    let mut recorder = Recorder::new(config, rx, sources);

    // The old runtime's run 3, seen live.
    old.probe.send_replace(Some(probe(3, T0)));
    old.sample(sample(3, T0, T0 + 10, 10.0, 100, GIB));
    old.requests.store(4, Ordering::Relaxed);
    recorder.tick_at(at(T0 + 10));
    assert_eq!(node_row(&recorder).now.cpu_secs, 10.0);

    // Removed with its data kept: the hub's final reading closes run 3, the supervisor
    // publishes its exit and the run stops. Added again on the same folder before the tick.
    tx.send(closed(3, T0, sample(3, T0, T0 + 15, 15.0, 150, GIB), true))
        .expect("the recorder's channel");
    old.status
        .send_replace(exited(3, T0 + 16, ExitClass::Clean, 0));
    old.stop();
    added_again.store(true, Ordering::SeqCst);
    recorder.tick_at(at(T0 + 20));
    let row = node_row(&recorder).now;
    assert_eq!(
        row.cpu_secs, 15.0,
        "run 3 counts once, with its close's totals"
    );
    assert_eq!((row.read, row.zeal_requests), (150, 4));
    let lines = runs(&new.files);
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.started, line.cpu, line.class, line.exact))
            .collect::<Vec<_>>(),
        [(T0, 15.0, Some(ExitClass::Clean), true)]
    );

    // The new runtime's run 1 counts on top, from its own numbering: a late copy of the old
    // runtime's close of run 3, numbered above it, does not end it.
    new.probe.send_replace(Some(probe(1, T0 + 25)));
    new.sample(sample(1, T0 + 25, T0 + 30, 2.0, 20, GIB));
    recorder.tick_at(at(T0 + 30));
    tx.send(closed(3, T0, sample(3, T0, T0 + 15, 15.0, 150, GIB), false))
        .expect("the recorder's channel");
    new.sample(sample(1, T0 + 25, T0 + 40, 3.0, 30, GIB));
    recorder.tick_at(at(T0 + 40));
    let row = node_row(&recorder).now;
    assert_eq!((row.cpu_secs, row.read), (18.0, 180));
    assert!(row.up);
    assert_eq!(runs(&new.files).len(), 1, "run 1 is still open");

    // Run 1 ends: the base holds run 3 once and run 1.
    tx.send(closed(
        1,
        T0 + 25,
        sample(1, T0 + 25, T0 + 45, 4.0, 40, GIB),
        true,
    ))
    .expect("the recorder's channel");
    new.status
        .send_replace(exited(1, T0 + 46, ExitClass::Clean, 0));
    new.stop();
    recorder.tick_at(at(T0 + 50));
    assert_eq!(node_row(&recorder).now.cpu_secs, 19.0);
    assert_eq!(
        runs(&new.files)
            .iter()
            .map(|line| (line.started, line.cpu))
            .collect::<Vec<_>>(),
        [(T0, 15.0), (T0 + 25, 4.0)]
    );
}

/// Review wave R24: a node removed and added again within a tick of a run that no tick saw
/// (a crash loop) left that run's close in the channel. It drained after the new runtime was
/// followed, counted the run and marked its number closed, so the new runtime's runs up to
/// that number never opened. The old runtime's closes now count under it as it is followed.
#[test]
fn a_node_added_again_within_a_tick_of_an_unseen_run_counts_its_new_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let old = Arc::new(FakeNode::new(&paths));
    let new = Arc::new(FakeNode::new(&paths));
    let (tx, rx) = recorder::channel();
    let added_again = Arc::new(AtomicBool::new(false));
    let nodes = {
        let (old, new, added_again) =
            (Arc::clone(&old), Arc::clone(&new), Arc::clone(&added_again));
        move || {
            if added_again.load(Ordering::SeqCst) {
                vec![new.feed()]
            } else {
                vec![old.feed()]
            }
        }
    };
    let config = RecorderConfig {
        flush_ticks: 1,
        ..RecorderConfig::new(paths.clone())
    };
    let mut recorder = Recorder::new(config, rx, sources(nodes));
    recorder.tick_at(at(T0 + 10));

    // The old runtime's run 4 starts and ends between two ticks, and the node is removed and
    // added again on the same folder before the next.
    tx.send(closed(
        4,
        T0 + 12,
        sample(4, T0 + 12, T0 + 15, 5.0, 50, GIB),
        true,
    ))
    .expect("the recorder's channel");
    old.status
        .send_replace(exited(4, T0 + 16, ExitClass::Crash, 1));
    added_again.store(true, Ordering::SeqCst);
    recorder.tick_at(at(T0 + 20));
    assert_eq!(node_row(&recorder).now.cpu_secs, 5.0, "run 4 counts once");

    // The new runtime's run 1 counts on top.
    new.probe.send_replace(Some(probe(1, T0 + 25)));
    new.sample(sample(1, T0 + 25, T0 + 30, 2.0, 20, GIB));
    recorder.tick_at(at(T0 + 30));
    let row = node_row(&recorder).now;
    assert_eq!((row.cpu_secs, row.read), (7.0, 70), "{row:?}");
    let lines = runs(&new.files);
    assert_eq!(
        lines.iter().map(|line| line.started).collect::<Vec<_>>(),
        [T0 + 12]
    );
}

/// M3 review: the supervisor withdrew a run's probe before it published the run's exit, with
/// a pid file to delete in between. A tick that fell in that window found the probe gone, the
/// hub's close come and the previous run's exit, closed the run at once, and wrote its
/// `runs.jsonl` line for good with no class or code. The supervisor now publishes the exit
/// first; and a run whose close came waits for its exit, at most `CLOSE_AFTER` ticks.
#[test]
fn a_run_whose_exit_is_not_published_yet_waits_for_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);

    // Run 1 ended clean; run 2 runs.
    node.status
        .send_replace(exited(1, T0 - 100, ExitClass::Clean, 0));
    node.probe.send_replace(Some(probe(2, T0)));
    node.sample(sample(2, T0, T0 + 10, 10.0, 100, GIB));
    recorder.tick_at(at(T0 + 10));

    // Run 2 crashes. The hub's final reading closed it and its probe is gone, but the status
    // still holds run 1's exit.
    tx.send(closed(2, T0, sample(2, T0, T0 + 12, 12.0, 120, GIB), true))
        .expect("the recorder's channel");
    node.stop();
    recorder.tick_at(at(T0 + 20));
    assert!(
        runs(&node.files).is_empty(),
        "closed without its exit: {:?}",
        runs(&node.files)
    );
    assert_eq!(node_row(&recorder).now.cpu_secs, 12.0);

    // Its exit lands: the run closes with it, its counters once.
    node.status
        .send_replace(exited(2, T0 + 13, ExitClass::Crash, 101));
    recorder.tick_at(at(T0 + 30));
    let lines = runs(&node.files);
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.cpu, line.class, line.code, line.exact))
            .collect::<Vec<_>>(),
        [(12.0, Some(ExitClass::Crash), Some(101), true)]
    );
    assert_eq!(node_row(&recorder).now.cpu_secs, 12.0);

    // An exit that never comes holds a run at most CLOSE_AFTER ticks.
    node.probe.send_replace(Some(probe(3, T0 + 40)));
    node.sample(sample(3, T0 + 40, T0 + 45, 1.0, 10, GIB));
    recorder.tick_at(at(T0 + 50));
    tx.send(closed(
        3,
        T0 + 40,
        sample(3, T0 + 40, T0 + 52, 2.0, 20, GIB),
        true,
    ))
    .expect("the recorder's channel");
    node.stop();
    let mut t = T0 + 50;
    for _ in 1..recorder::CLOSE_AFTER {
        t += 10;
        recorder.tick_at(at(t));
        assert_eq!(runs(&node.files).len(), 1);
    }
    recorder.tick_at(at(t + 10));
    let lines = runs(&node.files);
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.cpu, line.class, line.exact))
            .collect::<Vec<_>>(),
        [(12.0, Some(ExitClass::Crash), true), (2.0, None, true)]
    );
    assert_eq!(node_row(&recorder).now.cpu_secs, 14.0);
}

/// The start, class and code of each line of `runs.jsonl`.
fn exits(files: &SeriesFiles) -> Vec<(u64, Option<ExitClass>, Option<i32>)> {
    runs(files)
        .iter()
        .map(|line| (line.started, line.class, line.code))
        .collect()
}

/// S4 (sweep 1): the status holds only the newest exit, and the Recorder took it for the exit
/// of any run spawned before it. Two runs that ended within one tick both got the second's
/// class and code: a clean stop followed by a restart that failed on its config was written
/// as two config errors.
#[test]
fn a_run_is_not_given_a_later_runs_exit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);

    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 10, 1.0, 10, GIB));
    recorder.tick_at(at(T0 + 10));

    // Run 1 stops clean and run 2 starts before the tick: the status names run 2, and the
    // exit it still holds is run 1's.
    tx.send(closed(1, T0, sample(1, T0, T0 + 12, 2.0, 20, GIB), true))
        .expect("the recorder's channel");
    node.status.send_replace(Status {
        run: 2,
        started_at: Some(at(T0 + 13)),
        ..exited(1, T0 + 12, ExitClass::Clean, 0)
    });
    node.probe.send_replace(Some(probe(2, T0 + 13)));
    node.sample(sample(2, T0 + 13, T0 + 15, 1.0, 10, GIB));
    recorder.tick_at(at(T0 + 20));
    assert_eq!(exits(&node.files), [(T0, Some(ExitClass::Clean), Some(0))]);

    // Run 2 stops clean and run 3 fails on its config, both before the next tick: the status
    // holds run 3's exit only.
    tx.send(closed(
        2,
        T0 + 13,
        sample(2, T0 + 13, T0 + 22, 2.0, 20, GIB),
        true,
    ))
    .expect("the recorder's channel");
    tx.send(closed(
        3,
        T0 + 23,
        sample(3, T0 + 23, T0 + 24, 0.5, 5, GIB),
        true,
    ))
    .expect("the recorder's channel");
    node.status
        .send_replace(exited(3, T0 + 24, ExitClass::ConfigError, 1));
    node.stop();
    recorder.tick_at(at(T0 + 30));
    assert_eq!(
        exits(&node.files),
        [
            (T0, Some(ExitClass::Clean), Some(0)),
            (T0 + 13, None, None),
            (T0 + 23, Some(ExitClass::ConfigError), Some(1)),
        ]
    );
}

/// S4 (sweep 1): a start Zeal refused before it spawned anything replaces the status's exit,
/// and the Recorder closed the run that had just stopped with the refusal's class.
#[test]
fn a_refused_start_is_no_runs_exit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);

    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 10, 1.0, 10, GIB));
    recorder.tick_at(at(T0 + 10));

    // Run 1 stops clean, then the next start is refused before the tick: its port is taken.
    tx.send(closed(1, T0, sample(1, T0, T0 + 12, 2.0, 20, GIB), true))
        .expect("the recorder's channel");
    node.status.send_replace(Status {
        last_exit: Some(ExitInfo {
            code: None,
            class: ExitClass::PortInUse,
            detail: Some("the RPC port is in use".into()),
            at: at(T0 + 13),
            requested: false,
            spawned: false,
        }),
        ..exited(1, T0 + 12, ExitClass::Clean, 0)
    });
    node.stop();
    let mut t = T0 + 10;
    for _ in 0..recorder::CLOSE_AFTER {
        t += 10;
        recorder.tick_at(at(t));
    }
    assert_eq!(exits(&node.files), [(T0, None, None)]);
    assert_eq!(node_row(&recorder).now.cpu_secs, 2.0);
}

/// T12 (sweep 2): on Windows the update's installer ends Zeal with `process::exit`, so the
/// history keeps only what the checkpoint before the install wrote. A run that ends without
/// a final reading is closed by the hub when its task next follows the node, which may be
/// after that checkpoint. The checkpoint left such a run open in `node.json`, and the next
/// launch closed it with no class or code, ended when it started.
#[test]
fn the_checkpoint_before_an_install_closes_the_runs_that_stopped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut first, _tx, _zeal) = recorder(dir.path(), &node, 1);
    node.probe.send_replace(Some(probe(1, T0)));
    node.sample(sample(1, T0, T0 + 10, 1.0, 10, GIB));
    first.tick_at(at(T0 + 10));

    // The update stops the node clean; the hub's close of run 1 has not come.
    node.status
        .send_replace(exited(1, T0 + 12, ExitClass::Clean, 0));
    node.stop();
    first.checkpoint(at(T0 + 20));
    // The installer exits Zeal: no flush, and nothing dropped.
    std::mem::forget(first);

    // Zeal starts again after the update.
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    recorder.tick_at(at(T0 + 100));
    assert_eq!(
        runs(&node.files)
            .iter()
            .map(|line| (line.started, line.ended, line.class, line.code, line.cpu))
            .collect::<Vec<_>>(),
        [(T0, T0 + 10, Some(ExitClass::Clean), Some(0), 1.0)]
    );
}

#[test]
fn latest_holds_the_rows_from_one_and_ten_minutes_and_a_day_ago() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    // A day and an hour of rows every 10 s, from an earlier session of Zeal.
    let (mut stored, _) =
        SeriesStore::open(node.files.clone(), T0).expect("the node's history opens");
    let mut row = Row {
        height: Some(1),
        ..Row::default()
    };
    for t in (T0 - 25 * 3_600..T0).step_by(10) {
        row.t = t;
        stored.append(&row);
    }
    stored.close().expect("the rows are written");

    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    recorder.tick_at(at(T0));
    let recent = node_row(&recorder);
    assert_eq!(recent.now.t, T0);
    assert_eq!(recent.min1.map(|row| row.t), Some(T0 - 60));
    assert_eq!(recent.min10.map(|row| row.t), Some(T0 - 600));
    let day = recent.day.expect("a row from a day ago").t;
    assert!(
        (T0 - 86_400 - 600 < day) && (day <= T0 - 86_400),
        "{day} is {} s before a day ago",
        T0 - 86_400 - day
    );
    // Zeal's series starts now: nothing before.
    let zeal = *recorder.latest().borrow().get(ZEAL).expect("Zeal's row");
    assert_eq!((zeal.min1, zeal.min10, zeal.day), (None, None, None));

    // A minute later the rows of this session are the ones from a minute ago.
    for i in 1..=6 {
        recorder.tick_at(at(T0 + 10 * i));
    }
    let recent = node_row(&recorder);
    assert_eq!(recent.min1.map(|row| row.t), Some(T0));
    assert_eq!(recent.min10.map(|row| row.t), Some(T0 + 60 - 600));
    let zeal = *recorder.latest().borrow().get(ZEAL).expect("Zeal's row");
    assert_eq!(zeal.min1.map(|row| row.t), Some(T0));

    // The clock steps back an hour. The rows from before the step now have later times than
    // those after it, and none is taken: the stored row a minute before the third tick by its
    // time was taken about an hour before it, and a rate over it would be some 60 times too
    // high.
    let stepped = T0 + 70 - 3_600;
    for i in 0..3 {
        recorder.tick_at(at(stepped + 10 * i));
    }
    let recent = node_row(&recorder);
    assert_eq!((recent.min1, recent.min10, recent.day), (None, None, None));
    let zeal = *recorder.latest().borrow().get(ZEAL).expect("Zeal's row");
    assert_eq!((zeal.min1, zeal.min10, zeal.day), (None, None, None));

    // A minute after the step, the rows taken since are the ones from a minute ago.
    for i in 3..=6 {
        recorder.tick_at(at(stepped + 10 * i));
    }
    let recent = node_row(&recorder);
    assert_eq!(recent.min1.map(|row| row.t), Some(stepped));
    assert_eq!((recent.min10, recent.day), (None, None));
}

/// `t` as a chart's x.
fn x_of(t: u64) -> f64 {
    // Unix seconds are below 2^53, so the f64 is exact.
    t as f64
}

/// A live row at `t` with `cpu` CPU-seconds, its other counters 0.
fn live_row(t: u64, cpu: f64) -> Row {
    Row {
        t,
        up: true,
        cpu_secs: cpu,
        rss: GIB,
        rss_max: GIB,
        ..Row::default()
    }
}

/// A run at `cores` CPUs as `tier` stores it: `n` rows a step apart, the last a step before
/// `end`.
fn steady(tier: Tier, end: u64, n: u64, cores: f64) -> Vec<Row> {
    let step = tier.step_secs();
    (1..=n)
        .rev()
        .map(|back| {
            let secs = u32::try_from(step * (n - back)).expect("a test's run is short");
            live_row(end - step * back, cores * f64::from(secs))
        })
        .collect()
}

/// Appends `rows` to `tier`'s files in `dir`, one JSON line each, as the store writes them.
fn store_rows(dir: &Path, tier: Tier, rows: &[Row]) {
    use std::io::Write;
    let mut files: std::collections::BTreeMap<String, Vec<u8>> = Default::default();
    for row in rows {
        let lines = files.entry(tier.file_name(row.t)).or_default();
        serde_json::to_writer(&mut *lines, row).expect("a row serializes");
        lines.push(b'\n');
    }
    fs::create_dir_all(dir).expect("the history folder");
    for (name, lines) in files {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))
            .and_then(|mut file| file.write_all(&lines))
            .expect("the rows are stored");
    }
}

/// Every value of `series` is `rate`, and it has some.
fn assert_rate(series: &history::Series, rate: f64, what: &str) {
    let values: Vec<f64> = series.points.iter().filter_map(|&(_, y)| y).collect();
    assert!(!values.is_empty(), "{what}: no value");
    for y in values {
        assert!((y - rate).abs() <= 1e-9 * rate, "{what}: {y} is not {rate}");
    }
}

/// The node's series of `kind` over `span` that `recorder` serves.
fn node_series(
    recorder: &Recorder,
    kind: SeriesKind,
    span: Span,
    since: Option<u64>,
) -> history::Series {
    let mut found = recorder
        .series(&[NODE.to_owned()], kind, span, since)
        .series;
    assert_eq!(found.len(), 1, "{kind:?} {span:?}: {found:?}");
    found.remove(0)
}

/// H1 and H6 read the 6 h ring, D1 and D7 the 1-minute tier, D30 and All the 10-minute tier,
/// each with its rows not written yet. Each tier here holds a run at its own pace, so the
/// rate tells which a span read. A span reaches back its length from the last tick.
#[test]
fn each_span_reads_its_ring_or_tier() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    // 2 h of 10 s rows at 1 core, 2 days of minute rows at 2, 40 days of 10-minute rows at 3.
    let history = &node.files.dir;
    let ten_seconds = steady(Tier::TenSeconds, T0, 720, 1.0);
    store_rows(history, Tier::TenSeconds, &ten_seconds);
    store_rows(
        history,
        Tier::Minute,
        &steady(Tier::Minute, T0, 2 * 1_440, 2.0),
    );
    store_rows(
        history,
        Tier::TenMinutes,
        &steady(Tier::TenMinutes, T0, 40 * 144, 3.0),
    );

    // The first tick fills the ring from the 10 s files. They go then, so H1 and H6 can only
    // read the ring.
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    recorder.tick_at(at(T0));
    for file in store::tier_files(history, Tier::TenSeconds).expect("the history lists") {
        fs::remove_file(file).expect("a 10 s file goes");
    }

    for (span, rate) in [
        (Span::H1, 1.0),
        (Span::H6, 1.0),
        (Span::D1, 2.0),
        (Span::D7, 2.0),
        (Span::D30, 3.0),
        (Span::All, 3.0),
    ] {
        let series = node_series(&recorder, SeriesKind::CpuCores, span, None);
        assert_eq!(
            (
                series.node.as_str(),
                series.name.as_str(),
                series.x_is_height
            ),
            (NODE, NAME, false),
            "{span:?}"
        );
        assert!(series.points.len() <= MAX_POINTS, "{span:?}");
        assert_rate(&series, rate, &format!("{span:?}"));
        // The newest point is the tick's row, of the stopped node, so a gap. Only the ring
        // and the open rows of the coarse tiers hold it: no file does.
        assert_eq!(series.points.last(), Some(&(x_of(T0), None)), "{span:?}");
        let first = series.points[0].0;
        if let Some(secs) = span.secs() {
            assert!(first > x_of(T0 - secs), "{span:?} starts at {first}");
        }
        // The spans the stored rows cover reach back their length.
        let reach = match span {
            Span::H1 => Some(3_600),
            Span::D1 => Some(86_400),
            Span::D30 => Some(30 * 86_400),
            _ => None,
        };
        if let Some(secs) = reach {
            assert!(
                first <= x_of(T0 - secs * 99 / 100),
                "{span:?} starts at {first}"
            );
        }
    }
    // H6 holds the whole ring.
    let six_hours = node_series(&recorder, SeriesKind::CpuCores, Span::H6, None);
    assert_eq!(six_hours.points[0].0, x_of(ten_seconds[0].t));
}

/// Peer history reads a range's minute rows in columns of a minute up to an hour and of 4
/// minutes for 4 hours, and all of the 10-minute rows in columns of their span's 60th rounded
/// up to 10 minutes: at most 60, lined up to end with the last tick's, with their width. `since`
/// gives the column holding it and those after, its churn still counted from the column before.
#[test]
fn peer_history_reads_a_coarse_tier_in_columns_of_its_range() {
    let dir = tempfile::tempdir().expect("tempdir");
    let node = FakeNode::new(&Paths::under(dir.path()));
    // A day of minute rows and 30 days of 10-minute rows, a peer of each kind a minute.
    let counted = |tier, n| -> Vec<Row> {
        let rows = steady(tier, T0, n, 1.0).into_iter().map(|row| {
            let minutes = (row.t - (T0 - 40 * 86_400)) / 60;
            let churn = Some([u32::try_from(minutes).expect("40 days of minutes"); 4]);
            Row { churn, ..row }
        });
        rows.collect()
    };
    store_rows(&node.files.dir, Tier::Minute, &counted(Tier::Minute, 1_440));
    store_rows(
        &node.files.dir,
        Tier::TenMinutes,
        &counted(Tier::TenMinutes, 4_320),
    );
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    recorder.tick_at(at(T0));

    let id = NodeId::new(NODE).expect("a valid id");
    let ranges = [
        (Some(900), 60, 16),
        (Some(3_600), 60, 60),
        (Some(14_400), 240, 60),
        (None, 43_200, 60),
    ];
    for (range, width, count) in ranges {
        let history = recorder.peer_history(std::slice::from_ref(&id), range, None);
        assert_eq!(
            (history.at, history.since, history.width),
            (T0, None, width)
        );
        let (node, columns) = &history.nodes[0];
        assert_eq!((node, columns.len()), (&id, count), "{range:?}");
        assert_eq!(columns.last().map(|column| column.t), Some(T0), "{range:?}");
        assert!(
            columns
                .windows(2)
                .all(|pair| pair[1].t - pair[0].t == width)
        );
        // The newest column holds the tick's row, which repeats the newest stored count.
        let per_column = Some([u32::try_from(width / 60).expect("a short width"); 4]);
        let older = &columns[..count - 1];
        assert!(
            older.iter().all(|column| column.churn == per_column),
            "{range:?}: {older:?}"
        );
    }
    let since = T0 - 570;
    let history = recorder.peer_history(std::slice::from_ref(&id), Some(3_600), Some(since));
    let columns = &history.nodes[0].1;
    assert_eq!(history.since, Some(since));
    assert_eq!((columns.len(), columns[0].t), (11, T0 - 600));
    assert_eq!(columns[0].churn, Some([1; 4]));
    // All too, its width from the oldest stored row, which a refresh reads instead of every
    // row: the first column's churn still comes from the column before it.
    let since = T0 - 2 * 43_200 + 5;
    let history = recorder.peer_history(std::slice::from_ref(&id), None, Some(since));
    let columns = &history.nodes[0].1;
    assert_eq!((history.since, history.width), (Some(since), 43_200));
    assert_eq!((columns.len(), columns[0].t), (3, T0 - 2 * 43_200));
    assert_eq!(columns[0].churn, Some([720; 4]));
    // With a gap just before the first column, the refresh reads back further for that row:
    // 10 minutes older, so 10 more of each kind.
    let dir = &node.files.dir;
    fs::remove_file(dir.join(Tier::TenMinutes.file_name(T0))).expect("the 10-minute file");
    let mut gap = counted(Tier::TenMinutes, 4_320);
    gap.retain(|row| row.t != T0 - 2 * 43_200 - 600);
    store_rows(dir, Tier::TenMinutes, &gap);
    let history = recorder.peer_history(std::slice::from_ref(&id), None, Some(since));
    assert_eq!(history.nodes[0].1[0].churn, Some([730; 4]));
}

/// How far [`stepped_back`]'s clock steps back.
const STEP_BACK: u64 = 3_605;

/// A recorder whose node ran at 1 core for 2 h, a block a tick, after which the clock stepped
/// back an hour and 5 s, and 30 more ticks: the newest row is at the returned time, and the
/// rows from before the step reach an hour past it.
fn stepped_back(root: &Path, node: &FakeNode) -> (Recorder, u64) {
    let (mut recorder, _tx, _zeal) = recorder(root, node, 1);
    node.probe.send_replace(Some(probe(1, T0)));
    let ticks = (1..=720u32)
        .map(|i| T0 + 10 * u64::from(i))
        .chain((1..=30u64).map(|j| T0 + 7_200 - STEP_BACK + 10 * j));
    let mut newest = T0;
    for (i, t) in (1u32..).zip(ticks) {
        node.sample(sample(1, T0, t, 10.0 * f64::from(i), 0, GIB));
        node.stats.send_replace(Some(stats(100 + u64::from(i), 8)));
        recorder.tick_at(at(t));
        newest = t;
    }
    assert_eq!(recorder.latest().borrow().at, newest);
    (recorder, newest)
}

/// Every point of `series` is at or before `newest`, and they go forward.
fn assert_forward(series: &history::Series, newest: u64, what: &str) {
    let xs: Vec<f64> = series.points.iter().map(|&(x, _)| x).collect();
    assert!(!xs.is_empty(), "{what}: no point");
    assert!(
        xs.iter().all(|&x| x <= x_of(newest)),
        "{what}: a point after the newest row at {newest}: {xs:?}"
    );
    assert!(
        xs.windows(2).all(|pair| pair[0] <= pair[1]),
        "{what}: the points go back: {xs:?}"
    );
}

/// After the clock stepped back an hour, a chart over the last hour or day has no point after
/// the newest row: the rows from before the step that the rows taken since reach again give
/// none, the older ones keep theirs, and the step is a gap (bugs-deferred rows 13 and 18,
/// "old points to the right of now").
#[test]
fn a_backward_clock_step_leaves_no_point_after_the_newest_row() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (recorder, newest) = stepped_back(dir.path(), &node);
    let first_after_step = T0 + 7_200 - STEP_BACK + 10;

    // The ring: the hour before the newest row, then the rows since the step.
    let hour = node_series(&recorder, SeriesKind::CpuCores, Span::H1, None);
    assert_forward(&hour, newest, "H1");
    assert_rate(&hour, 1.0, "H1");
    let gaps: Vec<f64> = hour
        .points
        .iter()
        .filter(|(_, y)| y.is_none())
        .map(|&(x, _)| x)
        .collect();
    assert_eq!(gaps, [x_of(first_after_step)]);
    assert_eq!(
        hour.points.first().map(|&(x, _)| x),
        Some(x_of(newest - 3_600 + 5))
    );

    // The minute tier, from its file and its open minute: the minutes before the step, a gap
    // at the first written after it, and those since.
    let day = node_series(&recorder, SeriesKind::CpuCores, Span::D1, None);
    assert_forward(&day, newest, "D1");
    assert_rate(&day, 1.0, "D1");
    assert_eq!(
        day.points
            .iter()
            .rev()
            .take(5)
            .map(|&(x, _)| x)
            .collect::<Vec<_>>(),
        [3_895, 3_835, 3_775, 3_715, 3_655].map(|secs| x_of(T0 + secs))
    );
    assert_eq!(day.points[day.points.len() - 5].1, None);

    // A value and a height too.
    for kind in [SeriesKind::Memory, SeriesKind::Height] {
        for span in [Span::H1, Span::D1] {
            let series = node_series(&recorder, kind, span, None);
            assert_forward(&series, newest, &format!("{kind:?} {span:?}"));
        }
    }
}

/// A chart refreshed with a `since` from before the clock stepped back gets the whole span, and
/// the answer says to replace its points, rather than nothing until the clock passes `since`
/// again (bugs-deferred row 18, "freeze until wall time catches up"). A `since` from after
/// the step gets only the newer points.
#[test]
fn a_since_from_before_a_backward_step_gets_the_whole_span() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (recorder, newest) = stepped_back(dir.path(), &node);
    let names = [NODE.to_owned()];
    // The time of a chart's last answer before the step.
    let before_step = T0 + 7_200;
    for span in [Span::H1, Span::D1] {
        let whole = recorder.series(&names, SeriesKind::CpuCores, span, None);
        assert_eq!((whole.at, whole.since), (newest, None), "{span:?}");
        let stale = recorder.series(&names, SeriesKind::CpuCores, span, Some(before_step));
        assert_eq!((stale.at, stale.since), (newest, None), "{span:?}");
        assert_eq!(stale.series, whole.series, "{span:?}");
        assert_forward(&stale.series[0], newest, &format!("{span:?}"));

        let since = newest - 60;
        let newer = recorder.series(&names, SeriesKind::CpuCores, span, Some(since));
        assert_eq!((newer.at, newer.since), (newest, Some(since)), "{span:?}");
        let expected: Vec<(f64, Option<f64>)> = whole.series[0]
            .points
            .iter()
            .copied()
            .filter(|&(x, _)| x > x_of(since))
            .collect();
        assert!(!expected.is_empty(), "{span:?}");
        assert_eq!(newer.series[0].points, expected, "{span:?}");

        // Nothing is newer than the newest row.
        let none = recorder.series(&names, SeriesKind::CpuCores, span, Some(newest));
        assert_eq!(none.since, Some(newest), "{span:?}");
        assert_eq!(none.series[0].points, [], "{span:?}");
    }
}

/// A chart that refreshes with the answer's `at` as its `since` loses no row, even when it
/// asked while a tick was being taken: that answer reaches to the tick before, whose rows are
/// the newest stored, and the next has the tick's own. By height x is no time, so only `at`
/// says where an answer ends, and the caller's clock, already past the tick, would skip it.
#[test]
fn a_refresh_from_the_answers_time_loses_no_row() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    node.probe.send_replace(Some(probe(1, T0)));
    // A block and 10 CPU-seconds a tick.
    let tick = |recorder: &mut Recorder, i: u32| {
        let t = T0 + 10 * u64::from(i);
        node.sample(sample(1, T0, t, 10.0 * f64::from(i), 0, GIB));
        node.stats.send_replace(Some(stats(100 + u64::from(i), 8)));
        recorder.tick_at(at(t));
    };
    for i in 1..=10 {
        tick(&mut recorder, i);
    }
    let names = [NODE.to_owned()];
    let kind = SeriesKind::CpuByHeight;

    // Asked as tick 11 starts: the Recorder takes the message after the tick's borrow, before
    // its rows.
    let (reply, mut answer) = oneshot::channel();
    tx.send(RecMsg::Series(SeriesQuery {
        names: names.to_vec(),
        kind,
        span: Span::H1,
        since: None,
        reply,
    }))
    .expect("the recorder listens");
    tick(&mut recorder, 11);
    let first = answer.try_recv().expect("answered within the tick");
    assert_eq!((first.at, first.since), (T0 + 100, None));
    let mut chart = first.series[0].points.clone();
    assert_eq!(chart.last().map(|&(x, _)| x), Some(110.0));

    // Refreshed with its time after the next tick: tick 11's row is there.
    tick(&mut recorder, 12);
    let next = recorder.series(&names, kind, Span::H1, Some(first.at));
    assert_eq!((next.at, next.since), (T0 + 120, Some(first.at)));
    chart.extend_from_slice(&next.series[0].points);
    let whole = node_series(&recorder, kind, Span::H1, None);
    assert_eq!(chart, whole.points);
    assert_eq!(
        chart.iter().map(|&(x, _)| x).collect::<Vec<_>>(),
        (101..=112).map(f64::from).collect::<Vec<_>>()
    );

    // The time the first answer came, by a clock that had passed tick 11's, skips its row.
    let skipped = node_series(&recorder, kind, Span::H1, Some(T0 + 110));
    assert_eq!(skipped.points, [(112.0, Some(120.0))]);
}

/// A Recorder in `root` that reads `node` on the network `network` holds at each tick, as the
/// node's spec has it once Settings > Network changed it, and appends its rows every tick.
fn recorder_on(
    root: &Path,
    node: &FakeNode,
    network: &watch::Sender<Network>,
) -> (Recorder, RecorderSender) {
    let (tx, rx) = recorder::channel();
    let config = RecorderConfig {
        flush_ticks: 1,
        ..RecorderConfig::new(Paths::under(root))
    };
    let feed = node.feed();
    let on = network.subscribe();
    let sources = Sources {
        peers: node.peer_samples.subscribe(),
        ..sources(move || {
            vec![NodeFeed {
                network: *on.borrow(),
                ..feed.clone()
            }]
        })
    };
    (Recorder::new(config, rx, sources), tx)
}

/// Every point of the node's series of a chain's `kind` that `recorder` serves over `span` is
/// of a row taken on Testnet: after `mainnet_until` for a series over time, below Mainnet's
/// heights for one against the height. Some are drawn.
fn assert_testnet_only(recorder: &Recorder, kind: SeriesKind, span: Span, mainnet_until: u64) {
    let series = node_series(recorder, kind, span, None);
    let what = format!("{kind:?} {span:?}");
    assert!(
        series.points.iter().any(|(_, y)| y.is_some()),
        "{what}: nothing drawn"
    );
    for &(x, y) in &series.points {
        if kind.x_is_height() {
            assert!(x < 1_000_000.0, "{what}: a Mainnet height {x} ({y:?})");
        } else {
            assert!(
                x > x_of(mainnet_until),
                "{what}: a Mainnet row at {x} ({y:?})"
            );
        }
    }
}

/// Settings > Network moved a stopped Mainnet node near the tip to Testnet, which syncs from
/// genesis: its height, blocks behind and the series against its height are Testnet's from
/// then on. Mainnet's heights are another chain's, from which the Height tile's change and
/// Blocks per minute would count ("-3,100,000 in the last hour", "0.0" blocks a minute while
/// it syncs thousands). Its CPU, the node's whichever chain it runs, still reaches back
/// before the change. A chart refreshed with a `since` from before the change gets the whole
/// span again, and Zeal started again keeps the change (bugs-sweep-2 T4).
#[test]
fn a_network_change_starts_the_chains_series_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let network = watch::Sender::new(Network::Mainnet);
    let (mut recorder, _tx) = recorder_on(dir.path(), &node, &network);

    // 30 minutes of a Mainnet run at the tip, a tick every 10 s.
    node.probe.send_replace(Some(probe(1, T0)));
    let mut t = T0;
    for i in 1..=180u32 {
        t += 10;
        node.sample(sample(1, T0, t, f64::from(i), 0, GIB));
        node.stats
            .send_replace(Some(stats(3_150_000 + u64::from(i / 60), 8)));
        recorder.tick_at(at(t));
    }
    let mainnet_until = t;
    // Stopped for 5 minutes, the network changed halfway.
    node.stop();
    node.stats.send_replace(None);
    for i in 1..=30 {
        if i == 15 {
            network.send_replace(Network::Testnet);
        }
        t += 10;
        recorder.tick_at(at(t));
    }
    // 10 minutes of a Testnet run from genesis, 10 blocks a tick.
    let spawned = t;
    node.probe.send_replace(Some(probe(2, spawned)));
    for i in 1..=60u32 {
        t += 10;
        node.sample(sample(2, spawned, t, f64::from(i), 0, GIB));
        node.stats
            .send_replace(Some(stats(10_000 + 10 * u64::from(i), 8)));
        recorder.tick_at(at(t));
    }

    for kind in [
        SeriesKind::Height,
        SeriesKind::Behind,
        SeriesKind::CpuByHeight,
    ] {
        for span in [Span::H1, Span::D1] {
            assert_testnet_only(&recorder, kind, span, mainnet_until);
        }
    }
    // The Height tile's change over the hour: Testnet's 590 blocks.
    let heights = node_series(&recorder, SeriesKind::Height, Span::H1, None);
    let drawn: Vec<f64> = heights.points.iter().filter_map(|&(_, y)| y).collect();
    assert_eq!(
        (drawn.first(), drawn.last()),
        (Some(&10_010.0), Some(&10_600.0))
    );
    let cpu = node_series(&recorder, SeriesKind::CpuCores, Span::H1, None);
    assert!(
        cpu.points
            .iter()
            .any(|&(x, y)| x <= x_of(mainnet_until) && y.is_some()),
        "the CPU before the change: {:?}",
        cpu.points
    );

    // A chart whose last answer was before the change gets the whole span again; one after
    // it gets only the newer points.
    let names = [NODE.to_owned()];
    let whole = recorder.series(&names, SeriesKind::Height, Span::H1, None);
    let stale = recorder.series(&names, SeriesKind::Height, Span::H1, Some(mainnet_until));
    assert_eq!((stale.at, stale.since), (t, None));
    assert_eq!(stale.series, whole.series);
    let since = t - 60;
    let newer = recorder.series(&names, SeriesKind::Height, Span::H1, Some(since));
    assert_eq!(newer.since, Some(since));
    assert_eq!(newer.series[0].points.len(), 6);

    // Zeal closes and opens again: the change is kept.
    t += 10;
    recorder.finish(at(t));
    drop(recorder);
    let (mut recorder, _tx) = recorder_on(dir.path(), &node, &network);
    t += 10;
    node.sample(sample(2, spawned, t, 62.0, 0, GIB));
    node.stats.send_replace(Some(stats(10_620, 8)));
    recorder.tick_at(at(t));
    for span in [Span::H1, Span::D1] {
        assert_testnet_only(&recorder, SeriesKind::Height, span, mainnet_until);
    }
}

/// Settings > Network moved a ready Mainnet node to Testnet, whose state was synced, and it ran
/// again within 10 minutes. `Latest` still gave Mainnet's 10-minute row, from whose height the
/// status document counted blocks a minute (hundreds of thousands of them), and the ready
/// window summed both chains' blocks and costs at the tip. `Recent` now says when the node's
/// chain starts, which a reader of its heights holds the rows before to, and the ready window
/// holds only the rows since (bugs-sweep-2 T4). The CPU still reaches back.
#[test]
fn latest_says_when_the_nodes_chain_starts_after_a_network_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let network = watch::Sender::new(Network::Mainnet);
    let (mut recorder, _tx) = recorder_on(dir.path(), &node, &network);
    let ready = |height, t| NodeStats {
        ready: Some(true),
        updated_at: at(t),
        ..stats(height, 8)
    };

    // 10 minutes of a ready Mainnet run at the tip, a block a minute.
    node.probe.send_replace(Some(probe(1, T0)));
    let mut t = T0;
    for i in 1..=60u32 {
        t += 10;
        node.sample(sample(1, T0, t, f64::from(i), 0, GIB));
        node.stats
            .send_replace(Some(ready(3_150_000 + u64::from(i / 6), t)));
        recorder.tick_at(at(t));
    }
    assert_eq!(node_row(&recorder).chain_since, 0, "no change seen");
    // Stopped for a minute, moved to Testnet after its first tick, and started on its synced
    // state.
    node.stop();
    node.stats.send_replace(None);
    for i in 0..6 {
        if i == 1 {
            network.send_replace(Network::Testnet);
        }
        t += 10;
        recorder.tick_at(at(t));
    }
    // The ready window taken at tick 61, the first of the stop, still on Mainnet.
    let window = |recorder: &Recorder| recorder.latest().borrow().ready[NODE];
    let mainnet = window(&recorder);
    assert!(mainnet.secs >= 480 && mainnet.blocks >= 8, "{mainnet:?}");
    let spawned = t;
    node.probe.send_replace(Some(probe(2, spawned)));
    for i in 1..=60u32 {
        t += 10;
        node.sample(sample(2, spawned, t, f64::from(i), 0, GIB));
        node.stats
            .send_replace(Some(ready(2_900_000 + u64::from(i / 6), t)));
        recorder.tick_at(at(t));
        let recent = node_row(&recorder);
        assert_eq!(recent.chain_since, spawned + 10, "tick {i}");
        // The row 10 minutes before is of Mainnet, or of the stop, all through the 10 minutes.
        let min10 = recent.min10.expect("a row 10 minutes before");
        assert!(min10.t < recent.chain_since, "tick {i}");
        assert_eq!(recent.of_chain(recent.min10), None, "tick {i}");
        assert_eq!(recent.of_chain(recent.min1).is_some(), i > 6, "tick {i}");
        if i == 1 {
            assert_eq!(min10.height, Some(3_150_001), "Mainnet's");
            assert!(
                recent.cpu_cores(recent.min10).is_some(),
                "its CPU reaches back"
            );
        }
    }
    // The ready window taken at tick 121, 54 ticks into the Testnet run, has its ready time
    // alone, at most those 540 s: Mainnet's minutes and blocks are not its.
    let testnet = window(&recorder);
    assert!(
        (1..=540).contains(&testnet.secs) && testnet.blocks <= 9,
        "{testnet:?} after {mainnet:?}"
    );
}

/// Settings > Network moved a stopped, ready Mainnet node to Testnet. Until its first Testnet
/// row with a height, its rows of a chain were still read as its chain's: the Testnet compare
/// and the ready window took Mainnet's heights, and `Latest` gave Mainnet's rows as its
/// chain's. While the network its rows were taken on differs from its spec's, none is
/// (review wave R48). Its CPU still reaches back.
#[test]
fn a_network_changed_while_stopped_reads_no_rows_of_the_old_chain() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let network = watch::Sender::new(Network::Mainnet);
    let (mut recorder, _tx) = recorder_on(dir.path(), &node, &network);
    let ready = |height, t| NodeStats {
        ready: Some(true),
        updated_at: at(t),
        ..stats(height, 8)
    };
    // 10 minutes of a ready Mainnet run at the tip, a block a minute.
    node.probe.send_replace(Some(probe(1, T0)));
    let mut t = T0;
    for i in 1..=60u32 {
        t += 10;
        node.sample(sample(1, T0, t, f64::from(i), 0, GIB));
        node.stats
            .send_replace(Some(ready(3_150_000 + u64::from(i / 6), t)));
        recorder.tick_at(at(t));
    }
    // Stopped and moved to Testnet before the next tick, which takes the ready window.
    node.stop();
    node.stats.send_replace(None);
    network.send_replace(Network::Testnet);
    for _ in 0..6 {
        t += 10;
        recorder.tick_at(at(t));
    }
    let recent = node_row(&recorder);
    assert_eq!(recent.of_chain(recent.min1), None, "{recent:?}");
    assert_eq!(recent.of_chain(recent.min10), None, "{recent:?}");
    let window = recorder.latest().borrow().ready[NODE];
    assert_eq!(window.secs, 0, "Mainnet's ready time: {window:?}");
    let heights = node_series(&recorder, SeriesKind::Height, Span::H1, None);
    assert!(
        heights.points.iter().all(|&(_, y)| y.is_none()),
        "Mainnet's heights: {:?}",
        heights.points
    );
    let cpu = node_series(&recorder, SeriesKind::CpuCores, Span::H1, None);
    assert!(
        cpu.points.iter().any(|&(_, y)| y.is_some()),
        "the CPU before the change"
    );
}

/// The node's series of a chain's `kind` that `recorder` serves over `span` still has a point
/// of the run that ended at `first_until` with heights below `next_height`, and a `since`
/// from that run's end gets only the newer points.
fn assert_first_run_kept(
    recorder: &Recorder,
    kind: SeriesKind,
    span: Span,
    first_until: u64,
    next_height: f64,
) {
    let series = node_series(recorder, kind, span, None);
    assert!(
        series.points.iter().any(|&(x, y)| {
            let first = if kind.x_is_height() {
                x < next_height
            } else {
                x <= x_of(first_until)
            };
            first && y.is_some()
        }),
        "{kind:?} {span:?}: no point of the first run: {:?}",
        series.points
    );
    let names = [NODE.to_owned()];
    let reply = recorder.series(&names, kind, span, Some(first_until));
    assert_eq!(reply.since, Some(first_until), "{kind:?} {span:?}");
}

/// Settings > Network moved a stopped Mainnet node to Testnet and back to Mainnet before it
/// ran again. No Testnet row was taken, so nothing of another chain is in its history: its
/// height, blocks behind and the series against its height keep the Mainnet rows from
/// before, a `since` from before the change gets only the newer points, and Zeal started
/// again keeps both (bugs-sweep-2 T4).
#[test]
fn a_network_change_reverted_before_a_run_keeps_the_chains_series() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let network = watch::Sender::new(Network::Mainnet);
    let (mut recorder, _tx) = recorder_on(dir.path(), &node, &network);

    // 30 minutes of a Mainnet run at the tip, a tick every 10 s.
    node.probe.send_replace(Some(probe(1, T0)));
    let mut t = T0;
    for i in 1..=180u32 {
        t += 10;
        node.sample(sample(1, T0, t, f64::from(i), 0, GIB));
        node.stats
            .send_replace(Some(stats(3_150_000 + u64::from(i / 60), 8)));
        recorder.tick_at(at(t));
    }
    let first_until = t;
    // Stopped for 5 minutes: Testnet saved, then Mainnet again.
    node.stop();
    node.stats.send_replace(None);
    for i in 1..=30 {
        if i == 10 {
            network.send_replace(Network::Testnet);
        } else if i == 20 {
            network.send_replace(Network::Mainnet);
        }
        t += 10;
        recorder.tick_at(at(t));
    }
    // 10 more minutes of Mainnet, from blocks the first run did not reach.
    let spawned = t;
    let next_height: u32 = 3_150_010;
    node.probe.send_replace(Some(probe(2, spawned)));
    for i in 1..=60u32 {
        t += 10;
        node.sample(sample(2, spawned, t, f64::from(i), 0, GIB));
        node.stats
            .send_replace(Some(stats(u64::from(next_height + i / 20), 8)));
        recorder.tick_at(at(t));
    }
    let next_height = f64::from(next_height);

    let kinds = [
        SeriesKind::Height,
        SeriesKind::Behind,
        SeriesKind::CpuByHeight,
    ];
    for kind in kinds {
        for span in [Span::H1, Span::D1] {
            assert_first_run_kept(&recorder, kind, span, first_until, next_height);
        }
    }

    // Zeal closes and opens again.
    t += 10;
    recorder.finish(at(t));
    drop(recorder);
    let (mut recorder, _tx) = recorder_on(dir.path(), &node, &network);
    t += 10;
    node.sample(sample(2, spawned, t, 62.0, 0, GIB));
    node.stats.send_replace(Some(stats(3_150_013, 8)));
    recorder.tick_at(at(t));
    for kind in kinds {
        for span in [Span::H1, Span::D1] {
            assert_first_run_kept(&recorder, kind, span, first_until, next_height);
        }
    }
}

/// `zeal` and `machine` name Zeal's series and the computer's, read from their folders in the
/// launcher's data, beside a node's from its own; a name with no series gets none. Asked
/// through the handle, so the Recorder's thread answers between its ticks, as it answers peer
/// history.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_and_zeal_series_come_from_their_folders() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    // The last hour of each, at a pace of its own.
    let end = now();
    for (files, cores) in [
        (SeriesFiles::zeal(&paths), 0.25),
        (SeriesFiles::machine(&paths), 3.5),
        (node.files.clone(), 1.0),
    ] {
        store_rows(
            &files.dir,
            Tier::TenSeconds,
            &steady(Tier::TenSeconds, end, 360, cores),
        );
    }
    // The first tick, at once, is the only one.
    let config = RecorderConfig {
        every: Duration::from_secs(3_600),
        ..RecorderConfig::new(paths.clone())
    };
    let feed = node.feed();
    let sources = sources(move || vec![feed.clone()]);
    let handle = recorder::spawn(config, recorder::channel(), sources).expect("the thread");
    let mut latest = handle.latest();
    within_limit(
        LIMIT,
        "the first tick",
        latest.wait_for(|latest| latest.at > 0),
    )
    .await
    .expect("the recorder publishes");

    let names = [ZEAL, recorder::MACHINE, NODE, "zebrad-testnet"]
        .map(String::from)
        .to_vec();
    let reply = within_limit(
        LIMIT,
        "the series",
        handle.series(names, SeriesKind::CpuCores, Span::H1, None),
    )
    .await
    .expect("the recorder answers");
    assert_eq!(reply.at, latest.borrow().at);
    let found = reply.series;
    assert_eq!(
        found
            .iter()
            .map(|series| (series.node.as_str(), series.name.as_str()))
            .collect::<Vec<_>>(),
        [
            (ZEAL, "Zeal"),
            (recorder::MACHINE, "Whole computer"),
            (NODE, NAME)
        ]
    );
    for (series, cores) in found.iter().zip([0.25, 3.5, 1.0]) {
        // The tick's own row ends each: Zeal's watch is empty, so its counters stand still,
        // the computer's has no sample, so its row measured nothing, and the node is stopped.
        let stored = history::Series {
            points: series.points[..series.points.len() - 1].to_vec(),
            ..series.clone()
        };
        assert_rate(&stored, cores, &series.node);
    }

    // Peer history comes between the ticks too: the next is an hour away, and the handle
    // gives up after 10 s.
    let node = NodeId::new(NODE).expect("a valid id");
    let history = within_limit(
        LIMIT,
        "the peer history",
        handle.peer_history(vec![node.clone()], Some(900), None),
    )
    .await
    .expect("the recorder answers between its ticks");
    assert_eq!(history.at, latest.borrow().at);
    assert_eq!(history.nodes.first().map(|(id, _)| id), Some(&node));
    assert!(handle.flush().await, "the flush is answered");
}

/// The feed of a node `id` whose watches hold nothing: its rows are those a test stores.
fn quiet_feed(paths: &Paths, id: &str) -> NodeFeed {
    let id = NodeId::new(id).expect("a valid id");
    let folder = paths.node_folder(&id);
    NodeFeed {
        serial: 2,
        name: id.to_string(),
        network: Network::Mainnet,
        files: SeriesFiles::node(&folder),
        state: folder.default_state_dir(),
        probe: watch::Sender::new(None).subscribe(),
        status: watch::Sender::new(Status::default()).subscribe(),
        stats: watch::Sender::new(None).subscribe(),
        details: watch::Sender::new(None).subscribe(),
        resources: watch::Sender::new(None).subscribe(),
        ended: watch::Sender::new(None).subscribe(),
        metrics: watch::Sender::new(None).subscribe(),
        requests: Arc::default(),
        id,
    }
}

/// A Recorder in `paths` that reads `feeds`, after its first tick, at `T0`, which fills each
/// ring from its 10 s files.
fn ticked(paths: &Paths, feeds: Vec<NodeFeed>) -> (Recorder, RecorderSender) {
    let (tx, rx) = recorder::channel();
    let config = RecorderConfig::new(paths.clone());
    let mut recorder = Recorder::new(config, rx, sources(move || feeds.clone()));
    recorder.tick_at(at(T0));
    (recorder, tx)
}

/// The nodes `handle` answers series of, asked for `names`.
async fn answered(handle: &RecorderHandle, names: Vec<String>) -> Vec<String> {
    let series = handle.series(names, SeriesKind::CpuCores, Span::H1, None);
    let reply = within_limit(LIMIT, "the series", series).await;
    let reply = reply.expect("the recorder answers");
    reply.series.into_iter().map(|series| series.node).collect()
}

/// The handle asks for each name once and for 10 at most (`MAX_NODES` + 2), so a caller
/// cannot have the Recorder's thread build one series many times: a name repeated is answered
/// once, and of 11 names the first 10 are. A comparison comes between the ticks too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn series_answers_each_name_once_and_10_at_most() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let ids: Vec<String> = (1..=11).map(|n| format!("zebrad-{n}")).collect();
    let feeds: Vec<NodeFeed> = ids.iter().map(|id| quiet_feed(&paths, id)).collect();
    let config = RecorderConfig {
        every: Duration::from_secs(3_600),
        ..RecorderConfig::new(paths.clone())
    };
    let sources = sources(move || feeds.clone());
    let handle = recorder::spawn(config, recorder::channel(), sources).expect("the thread");
    let mut latest = handle.latest();
    let first_tick = latest.wait_for(|latest| latest.at > 0);
    within_limit(LIMIT, "the first tick", first_tick)
        .await
        .expect("the recorder publishes");

    let repeated = [&ids[0], &ids[1], &ids[0], &ids[1]].map(String::clone);
    assert_eq!(answered(&handle, repeated.to_vec()).await, ids[..2]);
    assert_eq!(answered(&handle, ids.clone()).await, ids[..10]);

    // Nodes with no height have no range in common.
    let compared = within_limit(LIMIT, "the comparison", handle.compare(ids.clone())).await;
    assert_eq!(compared, Some(CompareReply::default()));
    assert!(handle.flush().await, "the flush is answered");
}

/// A node's row at `t` of a sync from height `h0` at `start`, `per` blocks a 10 s tick:
/// each counter grows with the ticks since `start`.
fn syncing(t: u64, start: u64, h0: u32, per: u32) -> Row {
    let ticks = u32::try_from((t - start) / 10).expect("a test's sync is short");
    Row {
        height: Some(h0 + per * ticks),
        written: 1_000 * u64::from(ticks),
        net_in: Some(300 * u64::from(ticks)),
        up_secs: 8 * u64::from(ticks),
        ..live_row(t, 0.5 * f64::from(ticks))
    }
}

/// Stores `row`'s rows from `start` to `T0` in `dir` as each tier holds them, the last row of
/// each of its steps: 10-minute rows throughout, minute rows over the last 2 days and 10 s
/// rows over the last 2 hours, which keep no `rd`.
fn store_tiers(dir: &Path, start: u64, row: impl Fn(u64) -> Row) {
    for (tier, back) in [
        (Tier::TenMinutes, T0 - start),
        (Tier::Minute, 2 * 86_400),
        (Tier::TenSeconds, 7_200),
    ] {
        let step = tier.step_secs();
        let from = T0 - back.min(T0 - start);
        let rows: Vec<Row> = (from / step..T0 / step)
            .map(|k| row(k * step + step - 10))
            .map(|row| Row {
                rd: row.rd && tier != Tier::TenSeconds,
                ..row
            })
            .collect();
        store_rows(dir, tier, &rows);
    }
}

/// `zebrad-a` synced from genesis over 20 days, `zakura-b` from 100,000 over the last 3, 3
/// blocks a tick, and `zebrad-c` from 50,000 over the last 3 hours, 200 a tick. The range runs
/// from `zakura-b`'s first height to `zebrad-a`'s height now. Each node's figures run between
/// its first rows at or above both ends, each from the finest tier that holds it, which its
/// time tells: `zebrad-a`'s start from a 10-minute row, `zakura-b`'s end and `zebrad-c`'s
/// start from minute rows, and `zebrad-c`'s end from the ring. The load beside each node is
/// over its own window: the cores Zeal and the other nodes used, then the rest of the
/// computer's busy cores, not the computer's whole, which held the node's own. Names of no
/// node, Zeal's among them, are left out.
#[test]
fn compare_reads_each_end_of_the_range_from_the_finest_tier_that_holds_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let ids = ["zebrad-a", "zakura-b", "zebrad-c"];
    let feeds: Vec<NodeFeed> = ids.iter().map(|id| quiet_feed(&paths, id)).collect();
    let (a_start, b_start, c_start) = (T0 - 20 * 86_400, T0 - 3 * 86_400, T0 - 10_800);
    for (feed, start, h0, per) in [
        (&feeds[0], a_start, 0, 1),
        (&feeds[1], b_start, 100_000, 3),
        (&feeds[2], c_start, 50_000, 200),
    ] {
        store_tiers(&feed.files.dir, start, |t| syncing(t, start, h0, per));
    }
    // One core busy since `zebrad-a` started, and 3 more since `zakura-b` did.
    let machine = |t: u64| Row {
        up_secs: t - a_start,
        ..live_row(t, x_of(t - a_start) + 3.0 * x_of(t.saturating_sub(b_start)))
    };
    store_tiers(&SeriesFiles::machine(&paths).dir, a_start, machine);
    // Zeal's quarter of a core since `zebrad-a` started.
    let zeal = |t: u64| live_row(t, x_of(t - a_start) / 4.0);
    store_tiers(&SeriesFiles::zeal(&paths).dir, a_start, zeal);
    let (recorder, _tx) = ticked(&paths, feeds);

    let names = ["zebrad-a", ZEAL, "zakura-b", "zebrad-gone", "zebrad-c"].map(String::from);
    let reply = recorder.compare(&names);
    // zakura-b's first row ends its first 10 minutes, 59 ticks in; zebrad-a's last is 10 s
    // before T0.
    assert_eq!(reply.range, Some((100_177, 172_799)));
    // zebrad-a's first 10-minute row at or above 100,177 is 100,199 ticks in, 8.4 days ago.
    // Over its 726,000 s, Zeal used 181,500 CPU-seconds, zakura-b 12,959.5 and zebrad-c 539.5
    // from their starts, and itself 36,300, of the computer's 1,503,570.
    let expected = [
        NodeRange {
            node: "zebrad-a".into(),
            heights: (100_199, 172_799),
            cpu_secs: Some(36_300.0),
            written: Some(72_600_000),
            net_in: Some(21_780_000),
            wall_secs: Some(726_000),
            up_secs: Some(580_800),
            sibling_cores: Some(194_999.0 / 726_000.0),
            elsewhere_cores: Some(1_272_271.0 / 726_000.0),
        },
        // It passes 172,799 4.6 hours ago, 20 s before a minute row. Of the computer's 4
        // cores, Zeal used 0.25, zebrad-a 0.05 and itself 0.05; zebrad-c had not started.
        NodeRange {
            node: "zakura-b".into(),
            heights: (100_177, 172_807),
            cpu_secs: Some(12_105.0),
            written: Some(24_210_000),
            net_in: Some(7_263_000),
            wall_secs: Some(242_100),
            up_secs: Some(193_680),
            sibling_cores: Some(0.3),
            elsewhere_cores: Some(3.65),
        },
        // It passes 100,177 on a minute row, 251 ticks in, and 172,799 between two minute
        // rows of the ring's time, 614 ticks in. Zeal and the other two used 0.35 cores.
        NodeRange {
            node: "zebrad-c".into(),
            heights: (100_200, 172_800),
            cpu_secs: Some(181.5),
            written: Some(363_000),
            net_in: Some(108_900),
            wall_secs: Some(3_630),
            up_secs: Some(2_904),
            sibling_cores: Some(0.35),
            elsewhere_cores: Some(3.6),
        },
    ];
    assert_eq!(reply.nodes, expected);
}

/// Review of M6 S3: a node that synced faster than its stored rows passes both ends of the
/// range, or most of it, within one row. `zebrad-a`'s 10-minute rows step 60,000 blocks, so its
/// first row at or above each end is the same one, and `zebrad-c`'s two rows are 7,000 blocks
/// apart: neither gets a figure, where `zebrad-a` had 0 of each and `zebrad-c` a cost over
/// 7,000 blocks. `zakura-b`'s figures stand, but its bytes written stood still: not 0, none.
#[test]
fn compare_gives_no_figures_over_a_nodes_own_rows_fewer_than_10_000_blocks_apart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let ids = ["zebrad-a", "zakura-b", "zebrad-c"];
    let feeds: Vec<NodeFeed> = ids.iter().map(|id| quiet_feed(&paths, id)).collect();
    // 10-minute rows from a day ago at `heights`, each with 100 CPU-seconds, `written` bytes
    // written, 1 MB received and 600 s live more than the one before.
    let rows = |heights: &[u32], written: u64| -> Vec<Row> {
        (heights.iter().zip(0_u64..))
            .map(|(height, k)| Row {
                height: Some(*height),
                written: written * k,
                net_in: Some(1_000_000 * k),
                up_secs: 600 * k,
                ..live_row(T0 - 86_400 + 600 * k, x_of(100 * k))
            })
            .collect()
    };
    for (feed, heights, written) in [
        (&feeds[0], &[0, 60_000, 120_000, 180_000][..], 1_000_000),
        (&feeds[1], &[100_000, 105_000, 110_000, 115_000], 0),
        (&feeds[2], &[0, 109_000, 116_000], 1_000_000),
    ] {
        store_rows(&feed.files.dir, Tier::TenMinutes, &rows(heights, written));
    }
    let (recorder, _tx) = ticked(&paths, feeds);

    let reply = recorder.compare(&ids.map(String::from));
    assert_eq!(reply.range, Some((100_000, 115_000)));
    let none = |node: &str, heights| NodeRange {
        node: node.into(),
        heights,
        cpu_secs: None,
        written: None,
        net_in: None,
        wall_secs: None,
        up_secs: None,
        sibling_cores: None,
        elsewhere_cores: None,
    };
    let b = NodeRange {
        cpu_secs: Some(300.0),
        net_in: Some(3_000_000),
        wall_secs: Some(1_800),
        up_secs: Some(1_800),
        ..none("zakura-b", (100_000, 115_000))
    };
    let expected = [
        none("zebrad-a", (120_000, 120_000)),
        b,
        none("zebrad-c", (109_000, 116_000)),
    ];
    assert_eq!(reply.nodes, expected);
}

/// A node's row at `t` of a sync from 0 at `start`, `per` blocks a tick, as [`syncing`], until
/// it reaches the tip, which is at 150,000 until 4 h before `T0` and gains a block every 10 s
/// from then on. Once there, it follows the tip, and is ready from the next whole minute, so
/// a minute row is ready only when each of its 10 s rows was.
fn caught_up(t: u64, start: u64, per: u32) -> Row {
    let tip = |t: u64| {
        let since = t.saturating_sub(T0 - 14_400) / 10;
        150_000 + u32::try_from(since).expect("a test's tip moves for 4 h at most")
    };
    let height = |t| {
        syncing(t, start, 0, per)
            .height
            .expect("a syncing row has a height")
    };
    let minute = t - t % 60;
    Row {
        height: Some(height(t).min(tip(t))),
        rd: height(minute) >= tip(minute),
        ..syncing(t, start, 0, per)
    }
}

/// Review of M6 S3: `zebrad-a` and `zakura-b` synced side by side from height 0, from 7.5 h
/// before `T0`, and both follow the tip now. The range ends where `zakura-b` first turned
/// ready, 1 h 55 min ago, not at their heights now, so each window ends inside the node's sync
/// rather than at `T0` with hours at the tip in it. Both turned ready within the last 2 h,
/// whose rows the ring's files keep without `rd`: their minute rows tell when. Alone,
/// `zebrad-a`'s range ends where it turned ready, 29 min ago.
#[test]
fn compare_ends_the_range_where_the_first_node_turned_ready() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let feeds = [
        quiet_feed(&paths, "zebrad-a"),
        quiet_feed(&paths, "zakura-b"),
    ];
    let start = T0 - 27_000;
    for (feed, per) in feeds.iter().zip([60, 75]) {
        store_tiers(&feed.files.dir, start, |t| caught_up(t, start, per));
    }
    let (recorder, _tx) = ticked(&paths, feeds.to_vec());

    let reply = recorder.compare(&["zebrad-a", "zakura-b"].map(String::from));
    assert_eq!(reply.range, Some((375, 150_750)));
    let window = |node: &NodeRange| (node.heights, node.wall_secs, node.up_secs, node.cpu_secs);
    let windows: Vec<_> = reply.nodes.iter().map(window).collect();
    let expected = [
        // Its row 1,870 s before T0, 70 s before it turned ready.
        ((660, 150_780), Some(25_020), Some(20_016), Some(1_251.0)),
        // The row it turned ready at, 6,900 s before T0.
        ((375, 150_750), Some(20_050), Some(16_040), Some(1_002.5)),
    ];
    assert_eq!(windows, expected);
    let alone = recorder.compare(&["zebrad-a".to_owned()]);
    assert_eq!(alone.range, Some((300, 151_266)));
}

/// Review of M6 S3: viewers asking for a comparison again and again kept the Recorder's thread
/// reading every stored row, and its ticks waited. The same names asked within a minute of
/// ticks are answered as they were; other names, or a minute later, afresh.
#[test]
fn a_comparison_asked_again_within_a_minute_is_answered_as_it_was() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let feed = quiet_feed(&paths, "zebrad-a");
    let history = feed.files.dir.clone();
    let at_height = |t: u64, height: u32| Row {
        height: Some(height),
        ..live_row(t, 0.0)
    };
    let rows = [at_height(T0 - 1_200, 0), at_height(T0 - 600, 5_000)];
    store_rows(&history, Tier::TenMinutes, &rows);
    let (mut recorder, tx) = ticked(&paths, vec![feed]);
    let ask = |recorder: &mut Recorder, names: &[&str]| {
        let (reply, mut answer) = oneshot::channel();
        let names = names.iter().map(|name| (*name).to_owned()).collect();
        tx.send(RecMsg::Compare(names, reply))
            .expect("the recorder listens");
        recorder.receive_between_ticks();
        answer.try_recv().expect("answered between the ticks").range
    };

    assert_eq!(ask(&mut recorder, &["zebrad-a"]), Some((0, 5_000)));
    store_rows(&history, Tier::TenMinutes, &[at_height(T0 - 60, 9_000)]);
    assert_eq!(ask(&mut recorder, &["zebrad-a"]), Some((0, 5_000)));
    assert_eq!(
        ask(&mut recorder, &["zebrad-a", "zebrad-b"]),
        Some((0, 9_000))
    );
    recorder.tick_at(at(T0 + 50));
    assert_eq!(ask(&mut recorder, &["zebrad-a"]), Some((0, 5_000)));
    recorder.tick_at(at(T0 + 60));
    assert_eq!(ask(&mut recorder, &["zebrad-a"]), Some((0, 9_000)));
}

/// `zebrad-a` moved from Mainnet to Testnet: its rows before are another chain's, whose
/// heights would put the range's start past every node's height now. Over 9,999 blocks the
/// answer gives the range and no figures; one block more gives them.
#[test]
fn compare_reads_each_chain_now_and_needs_10_000_blocks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    // Both on Testnet now, as `zebrad-a`'s history notes.
    let on = |id| NodeFeed {
        network: Network::Testnet,
        ..quiet_feed(&paths, id)
    };
    let (a, b) = (on("zebrad-a"), on("zakura-b"));
    let moved = T0 - 86_400;
    let on_testnet = NodeJson {
        network: Some(OnNetwork {
            network: Network::Testnet,
            since: moved,
        }),
        ..NodeJson::default()
    };
    fs::create_dir_all(&a.files.dir).expect("the history folder");
    let json = serde_json::to_vec(&on_testnet).expect("node.json serializes");
    fs::write(&a.files.node_json, json).expect("node.json is written");
    let at_height = |t: u64, height: u32| Row {
        height: Some(height),
        ..live_row(t, 0.0)
    };
    let a_rows = [
        at_height(moved - 1_210, 3_100_000),
        at_height(moved - 610, 3_100_050),
        at_height(moved + 590, 500),
        at_height(moved + 1_190, 5_000),
        at_height(moved + 1_790, 10_499),
    ];
    store_rows(&a.files.dir, Tier::TenMinutes, &a_rows);
    let b_rows = [
        at_height(moved + 590, 400),
        at_height(moved + 1_190, 9_000),
        at_height(moved + 1_790, 20_000),
    ];
    store_rows(&b.files.dir, Tier::TenMinutes, &b_rows);
    let a_dir = a.files.dir.clone();
    let (recorder, _tx) = ticked(&paths, vec![a, b]);

    let names = ["zebrad-a", "zakura-b"].map(String::from);
    let short = CompareReply {
        range: Some((500, 10_499)),
        nodes: Vec::new(),
    };
    assert_eq!(recorder.compare(&names), short);

    store_rows(
        &a_dir,
        Tier::TenMinutes,
        &[at_height(moved + 2_390, 10_500)],
    );
    let reply = recorder.compare(&names);
    assert_eq!(reply.range, Some((500, 10_500)));
    let heights: Vec<_> = (reply.nodes.iter())
        .map(|node| (node.node.as_str(), node.heights))
        .collect();
    assert_eq!(
        heights,
        [("zebrad-a", (500, 10_500)), ("zakura-b", (9_000, 20_000))]
    );
}

/// Audit of M6: a Mainnet node and a Testnet node, both syncing from 0, have no blocks in
/// common, though their heights overlap. Only the nodes on the first named node's network are
/// compared; the other is left out, as a name of no node is.
#[test]
fn compare_leaves_out_a_node_of_another_network() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let main = quiet_feed(&paths, "zebrad-main");
    let test = NodeFeed {
        network: Network::Testnet,
        ..quiet_feed(&paths, "zakura-test")
    };
    let at_height = |k: u64, height: u32| Row {
        height: Some(height),
        ..live_row(T0 - 86_400 + 600 * k, 0.0)
    };
    store_rows(
        &main.files.dir,
        Tier::TenMinutes,
        &[at_height(0, 0), at_height(1, 2_000_000)],
    );
    store_rows(
        &test.files.dir,
        Tier::TenMinutes,
        &[at_height(0, 0), at_height(1, 1_500_000)],
    );
    let (recorder, _tx) = ticked(&paths, vec![main, test]);

    let names = |names: [&str; 2]| names.map(String::from);
    let ids = |reply: &CompareReply| -> Vec<String> {
        reply.nodes.iter().map(|node| node.node.clone()).collect()
    };
    let reply = recorder.compare(&names(["zebrad-main", "zakura-test"]));
    assert_eq!(reply.range, Some((0, 2_000_000)));
    assert_eq!(ids(&reply), ["zebrad-main"]);
    let reply = recorder.compare(&names(["zebrad-gone", "zakura-test"]));
    assert_eq!(reply.range, Some((0, 1_500_000)));
    assert_eq!(ids(&reply), ["zakura-test"]);
}

/// Audit of M6: `zebrad-a` synced to 1,500,000, then synced again from 200 (its state deleted,
/// or a new state version) and stands at 2,000,000. Its window starts after the fall: one over
/// both passes would count about 3.5 million blocks of work against 2 million of heights.
#[test]
fn compare_reads_a_node_from_its_last_fall_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let ids = ["zebrad-a", "zakura-b"];
    let feeds: Vec<NodeFeed> = ids.iter().map(|id| quiet_feed(&paths, id)).collect();
    // 10-minute rows from a day ago at `heights`, each with 100 CPU-seconds more.
    let rows = |heights: &[u32]| -> Vec<Row> {
        (heights.iter().zip(0_u64..))
            .map(|(height, k)| Row {
                height: Some(*height),
                ..live_row(T0 - 86_400 + 600 * k, x_of(100 * k))
            })
            .collect()
    };
    let twice = [
        0, 500_000, 1_000_000, 1_500_000, 200, 500_000, 1_000_000, 1_500_000, 2_000_000,
    ];
    store_rows(&feeds[0].files.dir, Tier::TenMinutes, &rows(&twice));
    let once = [0, 1_000_000, 2_000_000, 2_500_000];
    store_rows(&feeds[1].files.dir, Tier::TenMinutes, &rows(&once));
    let (recorder, _tx) = ticked(&paths, feeds);

    let reply = recorder.compare(&ids.map(String::from));
    assert_eq!(reply.range, Some((200, 2_000_000)));
    let cost: Vec<_> = (reply.nodes.iter())
        .map(|node| (node.heights, node.cpu_secs))
        .collect();
    assert_eq!(
        cost,
        [
            ((200, 2_000_000), Some(400.0)),
            ((1_000_000, 2_000_000), Some(100.0))
        ]
    );
}

/// Sweep S3: the Recorder's first tick, at once, often comes before the machine sampler's
/// first sample. That row said the computer had 0 B in use, so the "Whole computer" line of
/// every launch started at 0 B, and its CPU-seconds stood still to the next row, a rate of 0
/// cores. After a panic of the computer's reader, every row said 0 B. A row taken with no
/// sample measured nothing: the memory and the CPU are gaps there.
#[test]
fn the_computers_rows_without_a_sample_measure_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_tx, rx) = recorder::channel();
    let machine = watch::Sender::new(None);
    let sources = Sources {
        machine: machine.subscribe(),
        ..sources(Vec::new)
    };
    let mut recorder = Recorder::new(RecorderConfig::new(Paths::under(dir.path())), rx, sources);

    // The first tick, before the first sample.
    recorder.tick_at(at(T0));
    // Two samples, 10 s apart: 8 GiB in use and 2 cores busy.
    for t in [T0 + 10, T0 + 20] {
        machine.send_replace(Some(machine_sample(t)));
        recorder.tick_at(at(t));
    }
    // The reader panicked: the sampler holds no sample from then on.
    machine.send_replace(None);
    recorder.tick_at(at(T0 + 30));

    let points = |kind| machine_points(&recorder, kind);
    let in_use = Some(IN_USE);
    assert_eq!(
        points(SeriesKind::Memory),
        [
            (x_of(T0), None),
            (x_of(T0 + 10), in_use),
            (x_of(T0 + 20), in_use),
            (x_of(T0 + 30), None),
        ]
    );
    assert_eq!(
        points(SeriesKind::CpuCores),
        [
            (x_of(T0), None),
            (x_of(T0 + 20), Some(2.0)),
            (x_of(T0 + 30), None)
        ]
    );
}

/// Review of S3: Zeal started again within 3 ticks of its exit (the updater's restart, or a
/// quick quit and reopen), and the sampler's first sample came before the Recorder's first
/// tick. That row counted no CPU-seconds yet, so against the exit's row, 15 s before, it read
/// 0 cores. The session's first row is a gap, sample or not.
#[test]
fn the_computers_first_row_after_a_quick_relaunch_is_not_0_cores() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    // The previous session's last row, at its exit 15 s ago.
    let (mut stored, _) = SeriesStore::open(SeriesFiles::machine(&paths), T0 - 15)
        .expect("the computer's history opens");
    stored.append(&live_row(T0 - 15, 100.0));
    stored.close().expect("the row is written");

    let (_tx, rx) = recorder::channel();
    // The sampler's first sample is in before the first tick.
    let machine = watch::Sender::new(Some(machine_sample(T0)));
    let sources = Sources {
        machine: machine.subscribe(),
        ..sources(Vec::new)
    };
    let mut recorder = Recorder::new(RecorderConfig::new(paths), rx, sources);
    recorder.tick_at(at(T0));
    for t in [T0 + 10, T0 + 20] {
        machine.send_replace(Some(machine_sample(t)));
        recorder.tick_at(at(t));
    }

    let points = |kind| machine_points(&recorder, kind);
    assert_eq!(
        points(SeriesKind::CpuCores),
        [(x_of(T0 - 15), None), (x_of(T0 + 20), Some(2.0))]
    );
    // `live_row`'s 1 GiB is below 2^53, so the f64 is exact.
    let stored_in_use = Some(GIB as f64);
    assert_eq!(
        points(SeriesKind::Memory),
        [
            (x_of(T0 - 15), stored_in_use),
            (x_of(T0), None),
            (x_of(T0 + 10), Some(IN_USE)),
            (x_of(T0 + 20), Some(IN_USE)),
        ]
    );
}

/// Sweep V15: a sample without a CPU or I/O figure (the computer's CPU on Windows with more
/// than one processor group, a node's CPU under Rosetta, a node's I/O that the OS refuses) left
/// its counter where it stood. Each pair of such rows read 0 cores or 0 B/s, so the charts drew
/// flat lines at 0 where the figure is unknown. Those rates are gaps now; the memory beside them
/// is still drawn.
#[test]
fn cpu_and_io_the_os_does_not_report_are_gaps_not_0() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (_tx, rx) = recorder::channel();
    let machine = watch::Sender::new(None);
    let feed = node.feed();
    let sources = Sources {
        machine: machine.subscribe(),
        ..sources(move || vec![feed.clone()])
    };
    let mut recorder = Recorder::new(RecorderConfig::new(paths), rx, sources);

    node.probe.send_replace(Some(probe(1, T0)));
    for t in [T0 + 10, T0 + 20, T0 + 30, T0 + 40] {
        // CPU and I/O not read: `cpu_secs` stays 0, as the fold leaves it.
        node.sample(NodeResources {
            cpu_cores: None,
            read_bytes: None,
            written_bytes: None,
            ..sample(1, T0, t, 0.0, 0, GIB)
        });
        machine.send_replace(Some(MachineResources {
            cpu_busy_cores: None,
            ..machine_sample(t)
        }));
        recorder.tick_at(at(t));
    }

    let drawn = |points: &[(f64, Option<f64>)]| -> Vec<f64> {
        points.iter().filter_map(|&(_, y)| y).collect()
    };
    for kind in [
        SeriesKind::CpuCores,
        SeriesKind::ReadRate,
        SeriesKind::WriteRate,
    ] {
        let series = node_series(&recorder, kind, Span::H1, None);
        assert_eq!(drawn(&series.points), [0.0; 0], "the node's {kind:?}");
    }
    assert_eq!(
        drawn(&machine_points(&recorder, SeriesKind::CpuCores)),
        [0.0; 0],
        "the computer's CPU"
    );
    // GIB is below 2^53, so the f64 is exact.
    let memory = node_series(&recorder, SeriesKind::Memory, Span::H1, None);
    assert_eq!(drawn(&memory.points), [GIB as f64; 4], "the node's memory");
    assert_eq!(
        drawn(&machine_points(&recorder, SeriesKind::Memory)),
        [IN_USE; 3],
        "the computer's memory, after its first row of the session"
    );
}

/// The bytes in use of [`machine_sample`]: 8 GiB is below 2^53, so the f64 is exact.
const IN_USE: f64 = (8 * GIB) as f64;

/// A sample of the computer taken at `t`: [`IN_USE`] of 16 GiB in use and 2 cores busy.
fn machine_sample(t: u64) -> MachineResources {
    MachineResources {
        at: at(t),
        logical_cpus: 8,
        cpu_busy_cores: Some(2.0),
        memory_total_bytes: 16 * GIB,
        memory_available_bytes: Some(8 * GIB),
        swap_total_bytes: None,
        swap_used_bytes: None,
        commit_bytes: None,
        commit_limit_bytes: None,
        pressure: None,
        volumes: Vec::new(),
    }
}

/// The points of the computer's `kind` over the last hour.
fn machine_points(recorder: &Recorder, kind: SeriesKind) -> Vec<(f64, Option<f64>)> {
    let names = [recorder::MACHINE.to_owned()];
    let mut reply = recorder.series(&names, kind, Span::H1, None);
    reply
        .series
        .pop()
        .expect("`machine` always names the computer's series")
        .points
}

#[test]
fn write_failures_are_logged_once_per_streak() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let (warnings, mut warned) = tokio::sync::mpsc::unbounded_channel();
    let blocker = node.files.dir.join(Tier::TenSeconds.file_name(T0));
    let mut t = T0;
    let mut ticks = |recorder: &mut Recorder, n: usize| {
        let subscriber = tracing_subscriber::registry().with(Lines {
            target: "launcher_core",
            level: Level::WARN,
            tx: warnings.clone(),
        });
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..n {
                recorder.tick_at(at(t));
                t += 10;
            }
        });
        std::iter::from_fn(|| warned.try_recv().ok())
            .map(|line| line.message)
            .collect::<Vec<String>>()
    };
    let failing_since = |recorder: &Recorder| recorder.latest().borrow().failing_since;

    assert_eq!(ticks(&mut recorder, 1), Vec::<String>::new());
    assert_eq!(failing_since(&recorder), None);

    // The day's 10 s file cannot be written: a folder took its name.
    fs::remove_file(&blocker).expect("the day's file was written");
    fs::create_dir(&blocker).expect("a folder in its place");
    let warned_now = ticks(&mut recorder, 4);
    assert_eq!(warned_now.len(), 1, "{warned_now:?}");
    assert!(
        warned_now[0].contains("node zebrad-mainnet's history"),
        "{warned_now:?}"
    );
    assert!(
        warned_now[0].contains("later failures are not reported"),
        "{warned_now:?}"
    );
    assert_eq!(failing_since(&recorder), Some(T0 + 10));

    // A write that works ends the streak; the next failure is reported again.
    fs::remove_dir(&blocker).expect("the folder goes");
    assert_eq!(ticks(&mut recorder, 1), Vec::<String>::new());
    assert_eq!(failing_since(&recorder), None);
    fs::remove_file(&blocker).expect("the file was written again");
    fs::create_dir(&blocker).expect("a folder in its place again");
    let warned_again = ticks(&mut recorder, 3);
    assert_eq!(warned_again.len(), 1, "{warned_again:?}");
    assert!(failing_since(&recorder).is_some());
}

/// Review wave R25: a `node.json` write that worked, at each run's start or end, cleared the
/// streak of failed tier appends, so a node that restarted more often than ZEAL ERROR
/// `recorder`'s hold never raised it while its rows were dropped. Only an append that works
/// ends the streak now.
#[test]
fn a_node_json_write_that_works_does_not_end_a_streak_of_failed_appends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let blocker = node.files.dir.join(Tier::TenSeconds.file_name(T0));
    let failing_since = |recorder: &Recorder| recorder.latest().borrow().failing_since;
    recorder.tick_at(at(T0));
    assert_eq!(failing_since(&recorder), None);

    // The day's 10 s file cannot be written: a folder took its name.
    fs::remove_file(&blocker).expect("the day's file was written");
    fs::create_dir(&blocker).expect("a folder in its place");
    recorder.tick_at(at(T0 + 10));
    assert_eq!(failing_since(&recorder), Some(T0 + 10));

    // A run starts: its note in `node.json` is written.
    node.probe.send_replace(Some(probe(1, T0 + 15)));
    node.sample(sample(1, T0 + 15, T0 + 20, 1.0, 10, GIB));
    recorder.tick_at(at(T0 + 20));
    let open: serde_json::Value =
        serde_json::from_slice(&fs::read(&node.files.node_json).expect("node.json"))
            .expect("node.json parses");
    assert!(!open["open_run"].is_null(), "{open}");
    assert_eq!(failing_since(&recorder), Some(T0 + 10));
}

/// `len` bytes that do not compress, written and synced to `path`, whose folders are made.
fn write_incompressible(path: &Path, offset: u64, len: usize) {
    use std::io::{Seek, SeekFrom, Write};
    fs::create_dir_all(path.parent().expect("a folder")).expect("the folders");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .expect("the file opens");
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64 ^ offset;
    let data: Vec<u8> = (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed.to_le_bytes()[0]
        })
        .collect();
    file.seek(SeekFrom::Start(offset)).expect("seek");
    file.write_all(&data).expect("write");
    file.sync_all().expect("sync");
}

/// Each node's chain state is sized every [`SIZE_TICKS`] ticks (10 minutes), the first tick
/// included, by the space its files take; the rows in between repeat the newest size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_data_size_is_measured_on_its_interval() {
    const MIB: u64 = 1 << 20;
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    // A sparse file: 64 MiB long, 64 KiB written. The size is what it takes.
    let sst = node.state.join("v27").join("mainnet").join("000001.sst");
    write_incompressible(&sst, MIB, 64 * 1024);
    fs::OpenOptions::new()
        .write(true)
        .open(&sst)
        .and_then(|file| file.set_len(64 * MIB))
        .expect("64 MiB long");
    let allocated = || {
        firstrun::dir_size(&node.state, usize::MAX, Measure::Allocated)
            .expect("the state reads")
            .0
    };
    let first = allocated();
    assert!(first < 2 * MIB, "{first}");

    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let data = |recorder: &Recorder| node_row(recorder).now.data;
    recorder.tick_at(at(T0));
    assert_eq!(
        data(&recorder),
        None,
        "no size before the first sizing ends"
    );
    assert!(recorder.wait_for_sizes(LIMIT), "the first sizing ends");
    recorder.tick_at(at(T0 + 10));
    assert_eq!(data(&recorder), Some(first), "the space the state takes");

    // The state grows: the rows keep the size until the next sizing, 10 minutes after the
    // first, and the one after it takes the new size.
    write_incompressible(
        &node.state.join("v27").join("mainnet").join("000002.sst"),
        0,
        256 * 1024,
    );
    let grown = allocated();
    assert!(grown >= first + 256 * 1024, "{grown}");
    for tick in 3..=SIZE_TICKS + 1 {
        recorder.tick_at(at(T0 + 10 * (tick - 1)));
        assert_eq!(data(&recorder), Some(first), "tick {tick}");
    }
    assert!(recorder.wait_for_sizes(LIMIT), "the second sizing ends");
    recorder.tick_at(at(T0 + 10 * (SIZE_TICKS + 1)));
    assert_eq!(data(&recorder), Some(grown));

    // The stored rows carry the sizes too.
    let stored: Vec<Option<u64>> = store::tier_files(&node.files.dir, Tier::TenSeconds)
        .expect("the history folder lists")
        .iter()
        .flat_map(|file| store::read_rows(file).expect("the rows read"))
        .map(|row| row.data)
        .collect();
    let expected: Vec<Option<u64>> = std::iter::once(None)
        .chain(std::iter::repeat_n(
            Some(first),
            usize::try_from(SIZE_TICKS).expect("small"),
        ))
        .chain(std::iter::once(Some(grown)))
        .collect();
    assert_eq!(stored, expected);
}

/// A sizing that stops at its entry limit gives a lower bound, which no row takes as the
/// state's size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_data_size_is_not_recorded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    for name in ["000001.sst", "000002.sst", "000003.sst"] {
        write_incompressible(&node.state.join(name), 0, 4096);
    }
    let feed = node.feed();
    let sources = sources(move || vec![feed.clone()]);
    let (_tx, rx) = recorder::channel();
    let config = RecorderConfig {
        size_limit: 2,
        ..RecorderConfig::new(paths.clone())
    };
    let mut recorder = Recorder::new(config, rx, sources);
    recorder.tick_at(at(T0));
    assert!(recorder.wait_for_sizes(LIMIT), "the sizing ends");
    recorder.tick_at(at(T0 + 10));
    assert_eq!(node_row(&recorder).now.data, None);
}

/// A state folder that cannot be read (no permission, a network mount that dropped) has no
/// size, which no row takes as 0; a missing one, as after Delete node data, is empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_chain_state_has_no_data_size() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    write_incompressible(&node.state.join("000001.sst"), 0, 4096);
    fs::set_permissions(&node.state, fs::Permissions::from_mode(0o000)).expect("lock it");
    let unlock = || {
        fs::set_permissions(&node.state, fs::Permissions::from_mode(0o700)).expect("unlock");
    };
    if fs::read_dir(&node.state).is_ok() {
        // Permissions do not bind this user (root): nothing to test.
        unlock();
        return;
    }

    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    recorder.tick_at(at(T0));
    assert!(recorder.wait_for_sizes(LIMIT), "the first sizing ends");
    recorder.tick_at(at(T0 + 10));
    assert_eq!(node_row(&recorder).now.data, None, "no size, not 0");

    unlock();
    fs::remove_dir_all(&node.state).expect("the state is deleted");
    for tick in 2..=SIZE_TICKS {
        recorder.tick_at(at(T0 + 10 * tick));
    }
    assert!(recorder.wait_for_sizes(LIMIT), "the second sizing ends");
    recorder.tick_at(at(T0 + 10 * (SIZE_TICKS + 1)));
    assert_eq!(
        node_row(&recorder).now.data,
        Some(0),
        "a missing state is empty"
    );
}

/// A node's history forgotten between a tick's borrow and its rows (its data deleted, or the
/// node removed with it while the tick ran) gets no row at that tick, so no file comes back.
/// At the next tick a node still listed starts a new history from 0: the run that was open,
/// its late close and the requests Zeal sent before do not count again.
#[test]
fn a_node_forgotten_within_a_tick_gets_no_row_then_counts_from_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    let spawned = T0 - 100;
    node.probe.send_replace(Some(probe(1, spawned)));
    node.sample(sample(1, spawned, T0, 50.0, 1_000, GIB));
    node.requests.store(7, Ordering::Relaxed);
    recorder.tick_at(at(T0));
    assert_eq!(node_row(&recorder).now.cpu_secs, 50.0);
    assert!(node.files.node_json.is_file(), "the run is noted");

    // The run stops and its data is deleted: the forget is in the channel when the next tick
    // starts, so the tick borrows the node and then takes the forget.
    node.stop();
    let (done, forgotten) = tokio::sync::oneshot::channel();
    tx.send(RecMsg::Forget {
        files: node.files.clone(),
        done,
    })
    .expect("the recorder listens");
    recorder.tick_at(at(T0 + 10));
    assert!(
        matches!(forgotten.blocking_recv(), Ok(Ok(()))),
        "the forget is answered"
    );
    assert!(recorder.latest().borrow().get(NODE).is_none(), "no row");
    for gone in [
        &node.files.dir,
        &node.files.node_json,
        &node.files.runs_jsonl,
    ] {
        assert!(fs::symlink_metadata(gone).is_err(), "{gone:?} came back");
    }

    // The hub's close of the old run comes late.
    tx.send(closed(
        1,
        spawned,
        sample(1, spawned, T0 + 5, 60.0, 2_000, GIB),
        true,
    ))
    .expect("the recorder listens");
    recorder.tick_at(at(T0 + 20));
    let row = node_row(&recorder).now;
    assert_eq!(
        (
            row.cpu_secs,
            row.read,
            row.written,
            row.up_secs,
            row.zeal_requests
        ),
        (0.0, 0, 0, 0, 0),
        "{row:?}"
    );
    assert!(runs(&node.files).is_empty(), "{:?}", runs(&node.files));
    node.requests.store(9, Ordering::Relaxed);
    recorder.tick_at(at(T0 + 30));
    assert_eq!(
        node_row(&recorder).now.zeal_requests,
        2,
        "requests count from the forget"
    );
}

/// A node's history forgotten between ticks (Delete node data while the thread waits for the
/// next tick) is gone before the next tick borrows the node, and so is its last row from
/// `Latest`, whose counters a start before that tick would take as its run's first. That tick
/// takes its row, counted from 0, and opens its new files.
#[test]
fn a_node_forgotten_between_ticks_gets_a_row_at_the_next_tick() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    let spawned = T0 - 100;
    node.probe.send_replace(Some(probe(1, spawned)));
    node.sample(sample(1, spawned, T0, 50.0, 1_000, GIB));
    node.requests.store(7, Ordering::Relaxed);
    recorder.tick_at(at(T0));
    assert_eq!(node_row(&recorder).now.cpu_secs, 50.0);

    node.stop();
    let (done, forgotten) = tokio::sync::oneshot::channel();
    tx.send(RecMsg::Forget {
        files: node.files.clone(),
        done,
    })
    .expect("the recorder listens");
    recorder.receive_between_ticks();
    assert!(
        matches!(forgotten.blocking_recv(), Ok(Ok(()))),
        "the forget is answered"
    );
    assert!(
        fs::symlink_metadata(&node.files.dir).is_err(),
        "the history is gone"
    );
    assert!(
        recorder.latest().borrow().get(NODE).is_none(),
        "no row of the history forgotten"
    );

    recorder.tick_at(at(T0 + 10));
    let row = recorder
        .latest()
        .borrow()
        .get(NODE)
        .map(|recent| recent.now);
    let row = row.expect("a row at the tick after the forget");
    assert_eq!(
        (row.cpu_secs, row.up_secs, row.zeal_requests),
        (0.0, 0, 0),
        "{row:?}"
    );
    assert!(node.files.dir.is_dir(), "the node's new history");
}

/// The variable that makes this test binary the recorder that gets killed.
const CHILD: &str = "ZEAL_RECORDER_CHILD";

/// What the child prints after each tick.
const CHILD_TICK: &str = "recorder-child tick";

#[test]
fn a_killed_recorder_resumes_without_lowering_counters() {
    if let Some(root) = std::env::var_os(CHILD) {
        killed_child(Path::new(&root));
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let mut child = Command::new(std::env::current_exe().expect("this test binary"))
        .args([
            "--exact",
            "a_killed_recorder_resumes_without_lowering_counters",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .inherit_none()
        .spawn()
        .expect("the child starts");
    let stdout = child.stdout.take().expect("the child's stdout");
    let (ticked, ticks) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(n) = line.strip_prefix(CHILD_TICK) {
                let _ = ticked.send(n.trim().parse::<u32>().unwrap_or(0));
            }
        }
    });
    let deadline = Instant::now() + LIMIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match ticks.recv_timeout(left) {
            Ok(n) if n >= 2 => break,
            Ok(_) => {}
            Err(_) => {
                let _ = child.kill();
                panic!("the child did not tick twice within {LIMIT:?}");
            }
        }
    }
    // SIGKILL: no flush, no close of the open runs.
    child.kill().expect("the child is killed");
    child.wait().expect("the child is reaped");

    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let before = store::newest_row(&node.files.dir, Tier::TenSeconds, now())
        .expect("the history reads")
        .expect("the child stored rows");
    assert!(before.cpu_secs >= 20.0, "{before:?}");
    let open: serde_json::Value =
        serde_json::from_slice(&fs::read(&node.files.node_json).expect("node.json"))
            .expect("node.json parses");
    assert!(
        !open["open_run"].is_null(),
        "the child's run was open: {open}"
    );
    assert!(runs(&node.files).is_empty());

    // Zeal starts again: the node's new runtime starts its runs from 1, its counters from 0.
    let (mut recorder, _tx, _zeal) = recorder(dir.path(), &node, 1);
    let spawned = now();
    node.probe.send_replace(Some(probe(1, spawned)));
    node.sample(sample(1, spawned, spawned, 0.5, 1, GIB));
    recorder.tick_at(SystemTime::now());
    let after = node_row(&recorder).now;
    assert_not_lower(&before, &after);
    assert_eq!(after.cpu_secs, before.cpu_secs + 0.5);
    let lines = runs(&node.files);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(!lines[0].exact);
    assert_eq!(lines[0].cpu, before.cpu_secs);
    let zeal_runs = runs(&SeriesFiles::zeal(&paths));
    assert_eq!(zeal_runs.len(), 1, "{zeal_runs:?}");
    assert!(!zeal_runs[0].exact);
}

/// The child: a recorder of a running node whose counters grow, storing every tick, until it
/// is killed.
fn killed_child(root: &Path) -> ! {
    let paths = Paths::under(root);
    let node = FakeNode::new(&paths);
    let (mut recorder, _tx, zeal) = recorder(root, &node, 1);
    let spawned = now();
    node.probe.send_replace(Some(probe(1, spawned)));
    zeal.send_replace(Some(sample(0, spawned, spawned, 1.0, 0, 100)));
    for n in 1u32.. {
        let cpu = 10.0 * f64::from(n);
        node.sample(sample(1, spawned, now(), cpu, 1_000 * u64::from(n), GIB));
        node.requests.store(u64::from(n), Ordering::Relaxed);
        recorder.tick_at(SystemTime::now());
        println!("{CHILD_TICK} {n}");
        std::thread::sleep(Duration::from_millis(100));
    }
    unreachable!("the child ticks until it is killed")
}

fn spec() -> NodeSpec {
    NodeSpec {
        id: NodeId::new(NODE).expect("a valid id"),
        ..NodeSpec::first(Network::Mainnet)
    }
}

/// A reader that answers each tree with its root alone: the node's `n`th reading (0 first)
/// has `n` CPU-seconds and the memory `memory(n, run)`; Zeal's own process reads as 1 MiB.
struct FakeReader {
    reads: AtomicU32,
    memory: Box<dyn Fn(u32, u64) -> u64 + Send + Sync>,
}

impl FakeReader {
    fn new(memory: impl Fn(u32, u64) -> u64 + Send + Sync + 'static) -> Self {
        Self {
            reads: AtomicU32::new(0),
            memory: Box::new(memory),
        }
    }
}

impl Reader for FakeReader {
    fn tree(&self, probe: &TreeProbe, _sticky: &[Identity]) -> io::Result<TreeReading> {
        let own = probe.pid == std::process::id();
        let (n, memory) = if own {
            (0, 1 << 20)
        } else {
            let n = self.reads.fetch_add(1, Ordering::SeqCst);
            (n, (self.memory)(n, probe.run))
        };
        let elapsed = probe.spawned.elapsed();
        Ok(TreeReading {
            at: probe.spawned_at + elapsed,
            mono: probe.spawned + elapsed,
            members: vec![MemberReading {
                id: Identity {
                    pid: probe.pid,
                    start: 7,
                },
                ppid: 1,
                name: "zebrad".into(),
                started_at: probe.spawned_at,
                cpu_own: f64::from(n),
                cpu_rollup: 0.0,
                memory: Some(memory),
                peak: Some(memory),
                committed: None,
                read: Some(0),
                written: Some(0),
                cancelled: Some(0),
                threads: Some(4),
                descriptors: None,
            }],
            denied: Denied::default(),
            job: None,
            fd_limit: None,
        })
    }
}

/// A perf record of `height` at `at_ms`, with one node that showed it and one that missed it.
fn perf_block(height: u32, at_ms: u64) -> PerfBlock {
    let seen = Obs {
        outcome: Outcome::Seen,
        lag_ms: Some(240),
        getblock: Some(Rtt::Ms(1.6)),
        peers: Some(8),
        rtt_p50: Some(40),
        build: Some(BuildTag(0x3f2a_1b9c_4d5e_6f70)),
    };
    let missed = Obs {
        outcome: Outcome::Missing,
        lag_ms: None,
        getblock: Some(Rtt::Timeout),
        peers: None,
        rtt_p50: None,
        build: None,
    };
    PerfBlock {
        height,
        hash: "0a".repeat(32),
        at_ms,
        size: Some(1_500),
        tx_count: Some(2),
        tick_ms: 1_000,
        busy_cores: Some(1.5),
        flag: Some(Flag::Stale),
        nodes: [("node-a".into(), seen), ("node-b".into(), missed)].into(),
    }
}

/// Perf records go to a file per network and UTC day and read back as they were; a torn last
/// line is skipped and the next write starts a new line; past 7 days a day's file goes, and
/// the files kept are counted.
#[test]
fn perf_records_round_trip_and_a_torn_line_is_skipped() {
    const DAY_MS: u64 = 86_400_000;
    let dir = tempfile::tempdir().expect("tempdir");
    let perf = Paths::under(dir.path()).perf_dir();
    let t = T0 * 1_000;
    let (a, b, c) = (
        perf_block(1, t),
        perf_block(2, t + DAY_MS),
        perf_block(3, t),
    );
    let blocks = [
        (Network::Mainnet, a.clone()),
        (Network::Mainnet, b.clone()),
        (Network::Testnet, c.clone()),
    ];
    store::append_perf(&perf, &blocks).expect("written");
    let second = store::perf_file(&perf, Network::Mainnet, t + DAY_MS);
    assert!(second.ends_with(format!("mainnet-{}.jsonl", day(T0 + 86_400))));
    let mut torn = fs::OpenOptions::new()
        .append(true)
        .open(&second)
        .expect("there");
    io::Write::write_all(&mut torn, br#"{"h":4,"id":"#).expect("written");
    let read = |network, since| store::read_perf(&perf, network, since).expect("read");
    assert_eq!(read(Network::Mainnet, 0), [a.clone(), b.clone()]);
    assert_eq!(read(Network::Mainnet, t + 1), std::slice::from_ref(&b));
    assert_eq!(read(Network::Testnet, 0), [c]);
    let d = perf_block(5, t + DAY_MS + 1);
    store::append_perf(&perf, &[(Network::Mainnet, d.clone())]).expect("written");
    assert_eq!(read(Network::Mainnet, 0), [a, b.clone(), d.clone()]);

    let mut pruned = store::Pruned::default();
    let kept = store::prune_perf(
        &perf,
        T0 + launcher_core::perf::summary::KEEP_MS / 1000 + 86_400,
        &mut pruned,
    );
    assert_eq!(pruned.removed.len(), 2, "{pruned:?}");
    assert_eq!(read(Network::Mainnet, 0), [b, d]);
    let len = fs::metadata(&second).expect("kept").len();
    assert_eq!(kept, len);
}

/// The UTC day of `t` (Unix seconds), as a tier file of 10 s rows names it.
fn day(t: u64) -> String {
    let name = Tier::TenSeconds.file_name(t);
    name["10s-".len()..name.len() - ".jsonl".len()].to_owned()
}

/// The Recorder appends the perf records it is sent with its flush, and answers a query with
/// the stored ones and those not written yet, each once.
#[test]
fn the_recorder_stores_and_serves_perf_records() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 2);
    let t = T0 * 1_000;
    let ask = |recorder: &mut Recorder, since| {
        let (reply, mut answer) = oneshot::channel();
        let query = RecMsg::PerfBlocks(Network::Mainnet, since, reply);
        tx.send(query).expect("the recorder listens");
        recorder.receive_between_ticks();
        answer.try_recv().expect("answered at once")
    };
    tx.send(RecMsg::Perf(Network::Mainnet, perf_block(1, t)))
        .expect("the recorder listens");
    recorder.tick_at(at(T0));
    assert!(!paths.perf_dir().exists(), "written with the flush");
    assert_eq!(ask(&mut recorder, 0), [perf_block(1, t)]);
    tx.send(RecMsg::Perf(Network::Mainnet, perf_block(2, t + 1)))
        .expect("the recorder listens");
    recorder.tick_at(at(T0 + 10));
    let stored = store::read_perf(&paths.perf_dir(), Network::Mainnet, 0).expect("read");
    assert_eq!(stored, [perf_block(1, t), perf_block(2, t + 1)]);
    assert_eq!(ask(&mut recorder, t + 1), [perf_block(2, t + 1)]);
}

/// A perf record that cannot be written is a failing Recorder write: ZEAL ERROR `recorder`
/// reads `failing_since`, which a later write that works clears.
#[test]
fn a_perf_write_that_fails_is_a_failing_recorder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let node = FakeNode::new(&paths);
    let (mut recorder, tx, _zeal) = recorder(dir.path(), &node, 1);
    let failing = |recorder: &Recorder| recorder.latest().borrow().failing_since;
    // A file where the perf folder goes.
    fs::create_dir_all(paths.perf_dir().parent().expect("a parent")).expect("a folder");
    fs::write(paths.perf_dir(), "not a folder").expect("a file in its place");
    let t = T0 * 1_000;
    tx.send(RecMsg::Perf(Network::Mainnet, perf_block(1, t)))
        .expect("the recorder listens");
    recorder.tick_at(at(T0));
    assert_eq!(failing(&recorder), Some(T0));
    fs::remove_file(paths.perf_dir()).expect("the file goes");
    tx.send(RecMsg::Perf(Network::Mainnet, perf_block(2, t + 10_000)))
        .expect("the recorder listens");
    recorder.tick_at(at(T0 + 10));
    assert_eq!(failing(&recorder), None);
}

/// A Recorder whose thread hangs (a node's history on a mount that hangs) takes nothing from
/// its channel: the channel holds at most `recorder::QUEUE` messages, and refuses the next
/// rather than growing for as long as the hang lasts.
#[test]
fn the_channel_of_a_hung_recorder_stays_bounded() {
    let (tx, _hung) = recorder::channel();
    let queued = (0..recorder::QUEUE + 10)
        .filter(|_| recorder::offer(&tx, RecMsg::Memory(Vec::new())))
        .count();
    assert_eq!(queued, recorder::QUEUE);
}
