//! The history Recorder: a row every 10 s for each node, for Zeal and for the computer,
//! stored on disk so charts reach past a restart of Zeal (docs/RESOURCES.md, "History on
//! disk").
//!
//! ```text
//!   ResourceHub ──RecMsg::RunClosed, Memory──┐
//!   exit path ───RecMsg::Flush──────────────┴─▶ std sync_channel ─▶ thread "zeal-recorder", every 10 s
//!   every node's watches, PeerWatch's samples,
//!   Zeal's row, the computer's ────────────────────────borrow──▶ │ one Row per series
//!                                                                ├─▶ 6 h ring, tier files (store)
//!                                                                └─▶ watch<Arc<Latest>>
//! ```
//!
//! Each tick borrows every node's watches first and then takes the messages in its channel:
//! the hub sends a run's [`RecMsg::RunClosed`] before it publishes any sample of the node's
//! next run, so a borrowed sample of the next run always finds the close of the run before
//! it, and no counter falls (DESIGN-M3-M6 §2.2). The ticks, sizing, forgetting, series and
//! flush are described in docs/RESOURCES.md, "The Recorder thread"; [`store`] holds the files.

use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use launcher_types::{
    MAX_NODES, MachineResources, MetricsSnapshot, Network, NodeDetails, NodeId, NodeResources,
    NodeStats, Status,
    history::{
        self, CompareReply, GAP_STEPS, MIN_COMPARED_BLOCKS, NodeRange, ReadyWindow, Row,
        SeriesKind, SeriesReply, Span, ready_window, series_from_rows,
    },
    peers::{COLUMNS, PeerHistory, peer_columns},
    perf::PerfBlock,
    unix_secs,
};
use tokio::sync::{oneshot, watch};

use crate::{
    alerts::{self, rules::LoadAt},
    firstrun::{self, Measure},
    p2p::P2pCounters,
    paths::Paths,
    peers::Samples,
    process::TreeProbe,
    registry::{NodeHandle, RegistryHandle},
};

mod series;
pub mod store;

pub use launcher_types::history::{MACHINE, ZEAL};
pub use series::{CLOSE_AFTER, RING_ROWS};
use series::{Closed, MachineSeries, NodeSeries, NodeView, ZealSeries};
use store::{SeriesFiles, Tier};

/// How often the Recorder takes a row of every series.
pub const EVERY: Duration = Duration::from_secs(10);

/// Every how many ticks the buffered rows are appended to the files: every 5 minutes at 10 s,
/// which a crash of Zeal loses at most. The system writes a file a page (4 KiB) at a time, and
/// each append dirties again the page the last one left, which was written already: appended
/// every minute, the 10 s and 1 minute tiers of six series cost the disk about 12 times the
/// bytes of their rows (work/m3-footprint.md). Charts and [`Latest`] read the rows not
/// appended yet too.
pub const FLUSH_TICKS: u32 = 30;

/// Every how many ticks the tier files past their retention or over the cap are deleted:
/// every 10 minutes at 10 s, the first tick included.
pub const PRUNE_TICKS: u64 = 60;

/// Every how many ticks each node's chain state is sized: every 10 minutes at 10 s, the first
/// tick included.
pub const SIZE_TICKS: u64 = 60;

/// How long the exit path waits for [`RecorderHandle::flush`]: a disk that stalls keeps the
/// rows, not Zeal's exit.
pub const FLUSH_WAIT: Duration = Duration::from_secs(10);

/// How long [`forget`] waits for the Recorder: on a disk that stalls, the caller deletes the
/// files itself.
pub const FORGET_WAIT: Duration = Duration::from_secs(10);

/// How long the Recorder may publish no [`Latest`] before Zeal's alerts take its thread as
/// hung (`recorder` ZEAL ERROR): its file work blocks in the kernel, on a node's history in a
/// folder on a mount that hangs, and no write fails. A tick, with its flush, prune or a
/// comparison, takes far less.
pub const STALLED_AFTER: Duration = Duration::from_secs(60);

/// How long [`RecorderHandle::series`] waits for the Recorder.
pub const SERIES_WAIT: Duration = Duration::from_secs(10);

/// A day, which a ready window spans.
const DAY_SECS: u64 = 86_400;

/// The most a node's height falls between two rows of one sync ([`Recorder::compare`]): a
/// reorganization rolls back far fewer blocks, so a larger fall is a sync started again.
const MAX_FALL: u32 = 1_000;

/// What a chart's legend calls Zeal's series.
const ZEAL_LABEL: &str = "Zeal";

/// What a chart's legend calls the computer's series.
const MACHINE_LABEL: &str = "Whole computer";

/// Whose memory a [`MemoryReading`] is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Whose {
    /// Zeal's own row.
    Zeal,
    /// A node's, by its id when the hub read it.
    Node(NodeId),
}

/// The memory of one sample the hub published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryReading {
    pub whose: Whose,
    /// The run the sample is of.
    pub run: u64,
    pub bytes: u64,
}

/// What the Recorder's channel carries.
#[derive(Debug)]
pub enum RecMsg {
    /// A node's run ended, from the ResourceHub, once per run and before any sample of the
    /// node's next run.
    RunClosed {
        /// The node, by its id when the hub sent this.
        node: NodeId,
        run: u64,
        /// When the run was spawned, on the wall clock.
        spawned_at: SystemTime,
        /// The run's last sample: its counters are the run's totals. `None` when the hub
        /// never read the run.
        totals: Option<Box<NodeResources>>,
        /// The totals come from the final reading of the exited run.
        exact: bool,
    },
    /// The memory of the samples the hub published in one read.
    Memory(Vec<MemoryReading>),
    /// A node's chain state was deleted, or the node removed with its data: its history goes,
    /// files and base, and its series starts again from nothing ([`forget`]). Answered once
    /// the files are gone, or with the first that could not be deleted.
    Forget {
        /// The node's history, by its files.
        files: SeriesFiles,
        done: oneshot::Sender<Result<(), (PathBuf, io::Error)>>,
    },
    /// Zeal is exiting: take a last row, close what ended, write every file and sync those of
    /// the last flush interval, answer, and stop.
    Flush(oneshot::Sender<()>),
    /// A self-update installer is about to run: take a row, close the runs whose probe moved on
    /// (as at an exit), write and sync buffered files, and answer while keeping the Recorder
    /// alive if the install does not exit.
    Checkpoint(oneshot::Sender<()>),
    /// Chart series asked for ([`RecorderHandle::series`]), answered as soon as it comes.
    Series(SeriesQuery),
    /// Peer history asked for ([`RecorderHandle::peer_history`]), answered as soon as it comes.
    PeerHistory(PeerQuery),
    /// A perf record, from the Alerts task, appended with the rows (docs/PERF.md).
    Perf(Network, PerfBlock),
    /// A network's perf records from a Unix ms on ([`RecorderHandle::perf_blocks`]), answered
    /// as soon as it comes.
    PerfBlocks(Network, u64, oneshot::Sender<Vec<PerfBlock>>),
    /// Nodes compared over the range they all synced ([`RecorderHandle::compare`]), answered
    /// as soon as it comes.
    Compare(Vec<String>, oneshot::Sender<CompareReply>),
}

/// The most names a request for series or a comparison reads: every node, Zeal's and the
/// computer's.
pub const MAX_NAMES: usize = MAX_NODES + 2;

/// How long a comparison is answered again as it was, in seconds of the ticks' clock: it reads
/// every stored row of the nodes' chains, and a minute barely moves the figures of a sync, so
/// viewers asking for it again and again do not keep the Recorder's thread from its ticks.
const COMPARED_FOR: u64 = 60;

/// The most comparisons kept to answer again, each of other names: the nodes of each network,
/// and a few more.
const COMPARED_KEPT: usize = 4;

/// The first [`MAX_NAMES`] of `names`, each once.
fn bounded(names: Vec<String>) -> Vec<String> {
    let mut kept = Vec::with_capacity(MAX_NAMES);
    for name in names {
        if kept.len() == MAX_NAMES {
            break;
        }
        if !kept.contains(&name) {
            kept.push(name);
        }
    }
    kept
}

/// A request for chart series: [`Recorder::series`]'s arguments and where to answer.
#[derive(Debug)]
pub struct SeriesQuery {
    pub names: Vec<String>,
    pub kind: SeriesKind,
    pub span: Span,
    pub since: Option<u64>,
    pub reply: oneshot::Sender<SeriesReply>,
}

/// A request for peer history: [`Recorder::peer_history`]'s nodes, range and since, and where
/// to answer.
pub type PeerQuery = (
    Vec<NodeId>,
    Option<u64>,
    Option<u64>,
    oneshot::Sender<PeerHistory>,
);

/// The sending half of the Recorder's channel. Cheap to clone. Send with [`offer`], which
/// never blocks: the channel is bounded.
pub type RecorderSender = mpsc::SyncSender<RecMsg>;

/// The receiving half, which [`spawn`] gives the Recorder's thread.
pub type RecorderReceiver = mpsc::Receiver<RecMsg>;

/// The most messages the Recorder's channel holds. Its thread takes them as they come, so the
/// channel fills only while the thread hangs (its file work blocked on a folder on a mount
/// that hangs): the hub's memory readings, the perf records and the queries asked again and
/// again then stop at this, about 17 minutes of the hub's readings, rather than growing for
/// as long as the hang lasts, and a thread that comes back works through no more.
pub const QUEUE: usize = 1_024;

/// The Recorder's channel, made before the Recorder, so the hub can hold its sender. Holds at
/// most [`QUEUE`] messages.
pub fn channel() -> (RecorderSender, RecorderReceiver) {
    mpsc::sync_channel(QUEUE)
}

/// Sends `message` to the Recorder on `tx` without blocking. Whether it was queued: not when
/// the Recorder ended, nor when its channel is full, as the Recorder hangs; the message is
/// dropped then, and ZEAL ERROR `recorder` tells of the hang ([`STALLED_AFTER`]).
pub fn offer(tx: &RecorderSender, message: RecMsg) -> bool {
    match tx.try_send(message) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(_)) => {
            tracing::debug!("the Recorder's channel is full: a message to it is dropped");
            false
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

/// Has the Recorder on `tx` forget a node's history ([`RecMsg::Forget`]): its files and the
/// base its rows count from, so it writes none of them again. Waits at most [`FORGET_WAIT`],
/// sending again while the channel is full, so a busy Recorder does not lose the message
/// while the caller deletes the files behind it. `None` when the Recorder did not answer: it
/// ended, or its disk stalls.
pub async fn forget(
    tx: &RecorderSender,
    files: SeriesFiles,
) -> Option<Result<(), (PathBuf, io::Error)>> {
    let deadline = tokio::time::Instant::now() + FORGET_WAIT;
    let (done, forgotten) = oneshot::channel();
    let mut message = RecMsg::Forget { files, done };
    loop {
        match tx.try_send(message) {
            Ok(()) => break,
            Err(mpsc::TrySendError::Full(back)) if tokio::time::Instant::now() < deadline => {
                message = back;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(_) => return None,
        }
    }
    tokio::time::timeout_at(deadline, forgotten)
        .await
        .ok()?
        .ok()
}

/// Whether `kind` reads a node's chain: its heights, or what is counted against them.
fn reads_the_chain(kind: SeriesKind) -> bool {
    matches!(kind, SeriesKind::Height | SeriesKind::Behind) || kind.x_is_height()
}

/// What the Recorder borrows of a node every tick.
#[derive(Clone, Debug)]
pub struct NodeFeed {
    /// The node's id, which names its series in [`Latest`] and in the hub's messages.
    pub id: NodeId,
    /// Its registry serial, which PeerWatch's samples carry.
    pub serial: u64,
    /// The name people see, which its chart series carries for a legend.
    pub name: String,
    /// Its network, as its spec has it now. Rows taken on another network are of another
    /// chain ([`store::OnNetwork`]).
    pub network: Network,
    /// Its history's files, in its data folder: what tells one series from another.
    pub files: SeriesFiles,
    /// Its chain state folder, which the Recorder sizes.
    pub state: PathBuf,
    /// The supervisor's probe: the run that is live, and its spawn.
    pub probe: watch::Receiver<Option<TreeProbe>>,
    /// The supervisor's status, for how a run ended.
    pub status: watch::Receiver<Status>,
    /// Heights and peers.
    pub stats: watch::Receiver<Option<NodeStats>>,
    /// The best header.
    pub details: watch::Receiver<Option<NodeDetails>>,
    /// The hub's samples of its process tree.
    pub resources: watch::Receiver<Option<NodeResources>>,
    /// The last sample of its newest run that ended.
    pub ended: watch::Receiver<Option<NodeResources>>,
    /// Its metrics page, for the network counters.
    pub metrics: watch::Receiver<Option<MetricsSnapshot>>,
    /// Every request Zeal sent it since its runtime started.
    pub requests: Arc<AtomicU64>,
}

impl NodeFeed {
    /// The feed of a registry's node.
    pub fn of(node: &NodeHandle) -> Self {
        let (name, network) = {
            let spec = node.watch_spec();
            let spec = spec.borrow();
            (spec.name.clone(), spec.network)
        };
        Self {
            id: node.id.clone(),
            serial: node.serial,
            name,
            network,
            files: SeriesFiles::node(&node.paths),
            state: node.state_dir(),
            probe: node.supervisor.watch_probe(),
            status: node.supervisor.watch_status(),
            stats: node.stats.clone(),
            details: node.details.clone(),
            resources: node.resources.clone(),
            ended: node.ended.clone(),
            metrics: node.metrics.clone(),
            requests: Arc::clone(&node.requests),
        }
    }
}

/// Where the Recorder's rows come from.
pub struct Sources {
    /// The nodes as the list has them now, called every tick.
    pub nodes: Box<dyn Fn() -> Vec<NodeFeed> + Send>,
    /// Zeal's own row ([`crate::resources::HubHandle::zeal`]).
    pub zeal: watch::Receiver<Option<NodeResources>>,
    /// The computer ([`crate::resources::MachineSampler`]).
    pub machine: watch::Receiver<Option<MachineResources>>,
    /// PeerWatch's samples ([`crate::peers::PeerWatchHandle::samples`]).
    pub peers: watch::Receiver<Samples>,
    /// Zeal's P2P counters, whose bytes are Zeal's `ni` and `no` ([`crate::p2p`]).
    pub p2p: Arc<P2pCounters>,
}

impl Sources {
    /// The registry's nodes, its hub's row of Zeal, `machine`, PeerWatch's `peers` and the
    /// crawler's `p2p` counters.
    pub fn of(
        registry: &RegistryHandle,
        machine: watch::Receiver<Option<MachineResources>>,
        peers: watch::Receiver<Samples>,
        p2p: Arc<P2pCounters>,
    ) -> Self {
        let nodes = registry.watch_nodes();
        Self {
            nodes: Box::new(move || nodes.borrow().iter().map(NodeFeed::of).collect()),
            zeal: registry.hub().zeal(),
            machine,
            peers,
            p2p,
        }
    }
}

/// How the Recorder runs.
#[derive(Clone, Debug)]
pub struct RecorderConfig {
    /// The launcher's folders, where Zeal's and the computer's series live.
    pub paths: Paths,
    /// The time between rows: [`EVERY`].
    pub every: Duration,
    /// Every how many ticks the rows are appended to the files: [`FLUSH_TICKS`].
    pub flush_ticks: u32,
    /// How many entries a sizing of a chain state looks at before it gives up:
    /// [`firstrun::SIZE_WALK_LIMIT`].
    pub size_limit: usize,
}

impl RecorderConfig {
    /// A row every [`EVERY`], appended every [`FLUSH_TICKS`] ticks, and chain states sized up
    /// to [`firstrun::SIZE_WALK_LIMIT`] entries.
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            every: EVERY,
            flush_ticks: FLUSH_TICKS,
            size_limit: firstrun::SIZE_WALK_LIMIT,
        }
    }
}

/// A series' newest row and its rows from before, for rates and day figures with no query.
///
/// The rows from before are taken by their times, `t`, and only from after the clock last
/// stepped back: the times of the rows before a backward step no longer tell how long ago
/// they were taken. So after a step back each is `None` until the rows taken since reach that
/// far back: a minute for `min1`, 10 minutes for `min10`, a day for `day`. A step forward is
/// not seen, since it looks like a gap (Zeal closed, or the computer asleep): a rate across
/// it counts the seconds the clock jumped.
///
/// A node's rows from before its network last changed are kept, as its CPU, memory and disk
/// are its own whichever chain it ran, but their heights, peers and handshakes are another
/// chain's: a reader of those takes a row from before through [`Recent::of_chain`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Recent {
    /// The row of the last tick.
    pub now: Row,
    /// The newest row taken at least a minute before it.
    pub min1: Option<Row>,
    /// The newest row taken at least 10 minutes before it.
    pub min10: Option<Row>,
    /// The newest 10-minute row taken at least a day before it: the last row of its 10
    /// minutes, so within 10 minutes of that.
    pub day: Option<Row>,
    /// When the rows of the node's chain start, in Unix seconds: the first row with a height
    /// taken after its network last changed (`store::OnNetwork::since`), or after this row
    /// while its spec names another network than its rows were taken on
    /// (`NodeSeries::chain_since`). 0 for Zeal's and the computer's series, and for a node
    /// whose network has not changed.
    pub chain_since: u64,
}

impl Recent {
    /// `row` when it is of the node's chain now: taken at or after [`Self::chain_since`], as
    /// [`Recorder::series`] takes the rows of a chart of the heights.
    pub fn of_chain(&self, row: Option<Row>) -> Option<Row> {
        row.filter(|row| row.t >= self.chain_since)
    }

    /// How fast `value` rose per second from `before` to the newest row; `None` without a row
    /// before, when either row measured nothing ([`history::live`]: a node's taken while it
    /// was not running, the computer's with no sample), or when it fell.
    pub fn rate(&self, before: Option<Row>, value: impl Fn(&Row) -> Option<f64>) -> Option<f64> {
        let before = before?;
        let secs = self.now.t.checked_sub(before.t).filter(|&secs| secs > 0)?;
        let value = |row: &Row| value(history::live(row)?);
        let rose = value(&self.now)? - value(&before)?;
        // Seconds between two rows, far below 2^52, so the cast is exact.
        (rose >= 0.0).then(|| rose / secs as f64)
    }

    /// The cores in use from `before` to the newest row, as [`Self::rate`]; also `None` when
    /// either row's sample had no CPU figure ([`history::cpu`]: a node's under Rosetta, the
    /// computer's on Windows with more than one processor group), whose CPU-seconds stood
    /// still, which is not 0 cores.
    pub fn cpu_cores(&self, before: Option<Row>) -> Option<f64> {
        self.rate(before, |row| Some(history::cpu(row)?.cpu_secs))
    }

    /// The bytes a second of the disk counter `bytes` (`read` or `written`) from `before` to
    /// the newest row, as [`Self::rate`]; also `None` when either row's sample had no I/O
    /// counters ([`history::io`]), which then stood still.
    pub fn io_rate(&self, before: Option<Row>, bytes: fn(&Row) -> u64) -> Option<f64> {
        // A count of bytes, exact below 2^53, and a rate past that loses nothing shown.
        self.rate(before, |row| Some(bytes(history::io(row)?) as f64))
    }
}

/// What the Recorder publishes every tick.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Latest {
    /// When the tick's rows were taken, in Unix seconds; 0 before the first tick.
    pub at: u64,
    /// Each series' rows, by its name: a node's id, [`ZEAL`] or [`MACHINE`]. A series whose
    /// files cannot be opened has none.
    pub series: BTreeMap<String, Recent>,
    /// Since when, in Unix seconds, the oldest streak of failed writes among the series has
    /// lasted; `None` while every write succeeds. Zeal's alerts raise an error past a while.
    pub failing_since: Option<u64>,
    /// Each node's ready window over the last 24 h of its 1-minute rows, by its id, taken every
    /// 10 minutes ([`ready_window`]): of the rows since its network last changed only.
    pub ready: BTreeMap<String, ReadyWindow>,
}

impl Latest {
    /// The rows of the series called `name`.
    pub fn get(&self, name: &str) -> Option<&Recent> {
        self.series.get(name)
    }
}

/// The running Recorder: its channel and what it publishes. Cheap to clone.
#[derive(Clone, Debug)]
pub struct RecorderHandle {
    tx: RecorderSender,
    latest: watch::Receiver<Arc<Latest>>,
    /// Set by the Recorder once its flush at exit is done ([`Recorder::finish`]).
    flushed: Arc<AtomicBool>,
}

impl RecorderHandle {
    /// What the Recorder published last.
    pub fn latest(&self) -> watch::Receiver<Arc<Latest>> {
        self.latest.clone()
    }

    /// Asks the Recorder for its last rows and to write every file and sync those of the last
    /// flush interval (5 minutes, [`FLUSH_TICKS`]), then stop; waits at most [`FLUSH_WAIT`]. For the exit path, once the nodes
    /// stopped.
    ///
    /// Whether the Recorder has flushed: it answered in time, or it had flushed already for
    /// another caller. The exit can run its shutdown twice (the end of the event loop waits
    /// for the shutdown already running), and the second flush finds the Recorder ended: its
    /// message is refused, or dropped with the channel. False when the Recorder did not
    /// answer in time, or ended without a flush (its thread panicked).
    pub async fn flush(&self) -> bool {
        let (done, answered) = oneshot::channel();
        if offer(&self.tx, RecMsg::Flush(done)) {
            // Answered, or dropped by a Recorder that ended first: the flag tells.
            let _ = tokio::time::timeout(FLUSH_WAIT, answered).await;
        }
        self.flushed.load(Ordering::Acquire)
    }

    /// Closes the runs that stopped, then writes and syncs buffered rows and closed runs,
    /// without stopping the Recorder thread (for self-update installers that may exit the
    /// process immediately on Windows), as [`Recorder::checkpoint`] does.
    pub async fn checkpoint(&self) -> bool {
        let (done, answered) = oneshot::channel();
        if offer(&self.tx, RecMsg::Checkpoint(done))
            && matches!(tokio::time::timeout(FLUSH_WAIT, answered).await, Ok(Ok(())))
        {
            return true;
        }
        self.flushed.load(Ordering::Acquire)
    }

    /// The chart series of `nodes` from the stored history, as [`Recorder::series`] builds
    /// them, answered by the Recorder's thread over a oneshot as soon as the message comes:
    /// of the first [`MAX_NAMES`] names, each once. `None` when it does not answer within
    /// [`SERIES_WAIT`]: it ended, or its disk stalls.
    pub async fn series(
        &self,
        nodes: Vec<String>,
        kind: SeriesKind,
        span: Span,
        since: Option<u64>,
    ) -> Option<SeriesReply> {
        let (reply, answer) = oneshot::channel();
        let query = SeriesQuery {
            names: bounded(nodes),
            kind,
            span,
            since,
            reply,
        };
        offer(&self.tx, RecMsg::Series(query)).then_some(())?;
        tokio::time::timeout(SERIES_WAIT, answer).await.ok()?.ok()
    }

    /// The peer history of `nodes`, as [`Recorder::peer_history`] builds it, answered as
    /// [`series`](Self::series) are.
    pub async fn peer_history(
        &self,
        nodes: Vec<NodeId>,
        range: Option<u64>,
        since: Option<u64>,
    ) -> Option<PeerHistory> {
        let (reply, answer) = oneshot::channel();
        let query = (nodes, range, since, reply);
        offer(&self.tx, RecMsg::PeerHistory(query)).then_some(())?;
        tokio::time::timeout(SERIES_WAIT, answer).await.ok()?.ok()
    }

    /// The first [`MAX_NAMES`] of `nodes`, each once, compared as [`Recorder::compare`] does,
    /// answered as [`series`](Self::series) are. Only on demand: it reads every stored row of
    /// each node's chain.
    pub async fn compare(&self, nodes: Vec<String>) -> Option<CompareReply> {
        let (reply, answer) = oneshot::channel();
        offer(&self.tx, RecMsg::Compare(bounded(nodes), reply)).then_some(())?;
        tokio::time::timeout(SERIES_WAIT, answer).await.ok()?.ok()
    }

    /// Stores a perf record of `network` with the next flush of the rows.
    pub fn perf(&self, network: Network, block: PerfBlock) {
        // A Recorder that ended stores nothing more, nor one that hangs.
        offer(&self.tx, RecMsg::Perf(network, block));
    }

    /// `network`'s perf records from `since_ms` (Unix ms) on, the ones not written yet
    /// included, answered as [`series`](Self::series) are.
    pub async fn perf_blocks(&self, network: Network, since_ms: u64) -> Option<Vec<PerfBlock>> {
        let (reply, answer) = oneshot::channel();
        let query = RecMsg::PerfBlocks(network, since_ms, reply);
        offer(&self.tx, query).then_some(())?;
        tokio::time::timeout(SERIES_WAIT, answer).await.ok()?.ok()
    }
}

/// Starts the Recorder's thread, `zeal-recorder`, on `channel` from [`channel`], whose sender
/// the hub may hold too. Its first rows are taken at once. Fails only when the thread cannot
/// start.
pub fn spawn(
    config: RecorderConfig,
    channel: (RecorderSender, RecorderReceiver),
    sources: Sources,
) -> io::Result<RecorderHandle> {
    let (tx, rx) = channel;
    let recorder = Recorder::new(config, rx, sources);
    let latest = recorder.latest();
    let flushed = Arc::clone(&recorder.flushed);
    // The thread logs where the caller does.
    let dispatch = tracing::dispatcher::get_default(tracing::Dispatch::clone);
    thread::Builder::new()
        .name("zeal-recorder".into())
        .spawn(move || {
            let _dispatch = tracing::dispatcher::set_default(&dispatch);
            recorder.run();
        })?;
    Ok(RecorderHandle {
        tx,
        latest,
        flushed,
    })
}

/// The Recorder's state, owned by its thread. Tests drive it with [`Recorder::tick_at`].
pub struct Recorder {
    config: RecorderConfig,
    rx: RecorderReceiver,
    sources: Sources,
    nodes: Vec<NodeSeries>,
    zeal: ZealSeries,
    machine: MachineSeries,
    /// Messages taken from the channel between ticks.
    pending: Vec<RecMsg>,
    /// Flushes asked for: answered once the files are written.
    flushes: Vec<oneshot::Sender<()>>,
    /// Non-terminating checkpoints asked for before a self-update installer runs.
    checkpoints: Vec<oneshot::Sender<()>>,
    /// Set once the flush at exit is done, before the flushes are answered: a flush that
    /// comes after finds it ([`RecorderHandle::flush`]).
    flushed: Arc<AtomicBool>,
    latest: watch::Sender<Arc<Latest>>,
    ticks: u64,
    /// A deletion of old tier files failed and was logged: quiet until a pass has no failure.
    prune_failing: bool,
    /// The sizings of the nodes' chain states that run, one per node at most.
    sizings: Vec<Sizing>,
    /// The perf records not written yet.
    perf: Vec<(Network, PerfBlock)>,
    /// Since when their writes have failed, as a series' `failing_since`.
    perf_failing_since: Option<u64>,
    /// The comparisons answered in the last [`COMPARED_FOR`] seconds, oldest first, each with
    /// the names asked and the time of the tick it was of ([`Recorder::answer_compare`]).
    compared: Vec<(Vec<String>, u64, CompareReply)>,
}

/// A walk of one node's chain state, running off the thread.
#[derive(Debug)]
struct Sizing {
    /// The node's series, by its history folder.
    dir: PathBuf,
    /// The series' generation when the walk started: a forget since makes the size stale.
    generation: u64,
    /// The folder walked.
    state: PathBuf,
    /// Where the walk sends its size, and whether the size is partial (a lower bound), or why
    /// the state folder could not be read, once.
    size: mpsc::Receiver<io::Result<(u64, bool)>>,
}

impl Recorder {
    /// A Recorder on `rx` that reads `sources`. Nothing is opened before the first tick.
    pub fn new(config: RecorderConfig, rx: RecorderReceiver, sources: Sources) -> Self {
        Self {
            zeal: ZealSeries::new(SeriesFiles::zeal(&config.paths)),
            machine: MachineSeries::new(SeriesFiles::machine(&config.paths), config.every),
            config,
            rx,
            sources,
            nodes: Vec::new(),
            pending: Vec::new(),
            flushes: Vec::new(),
            checkpoints: Vec::new(),
            flushed: Arc::new(AtomicBool::new(false)),
            latest: watch::Sender::new(Arc::new(Latest::default())),
            ticks: 0,
            prune_failing: false,
            sizings: Vec::new(),
            perf: Vec::new(),
            perf_failing_since: None,
            compared: Vec::new(),
        }
    }

    /// What it publishes every tick.
    pub fn latest(&self) -> watch::Receiver<Arc<Latest>> {
        self.latest.subscribe()
    }

    /// The thread's loop: a tick every `every`, the first at once, until a flush or until
    /// every sender is gone.
    pub fn run(mut self) {
        let every = self.config.every;
        let mut next = Instant::now();
        loop {
            if !self.flushes.is_empty() {
                self.finish(SystemTime::now());
                return;
            }
            if !self.checkpoints.is_empty() {
                self.checkpoint(SystemTime::now());
            }
            match self
                .rx
                .recv_timeout(next.saturating_duration_since(Instant::now()))
            {
                Ok(message) => self.receive(message, false),
                Err(RecvTimeoutError::Timeout) => {
                    self.tick_at(SystemTime::now());
                    let now = Instant::now();
                    next += every;
                    if next <= now {
                        // A tick that ran late, or a suspend: no catching up.
                        next = now + every;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.finish(SystemTime::now());
                    return;
                }
            }
        }
    }

    /// One tick, its rows taken at `now` (docs/RESOURCES.md, "The Recorder thread").
    pub fn tick_at(&mut self, now: SystemTime) {
        let t = unix_secs(now);
        self.ticks = self.ticks.wrapping_add(1);

        // 1. The nodes and every watch. The messages in the channel are taken as they are
        // first, so a node removed and added again finds its earlier runtime's last close,
        // sent as it stopped; like those taken after the borrow, they are handled after it.
        while let Ok(message) = self.rx.try_recv() {
            self.pending.push(message);
        }
        self.follow_nodes((self.sources.nodes)(), t);
        let samples = Arc::clone(&self.sources.peers.borrow());
        let views: Vec<NodeView> = self
            .nodes
            .iter()
            .map(|node| NodeView::of(&node.feed, samples.get(&node.feed.id)))
            .collect();
        let zeal = self.sources.zeal.borrow().clone();
        let p2p = [&self.sources.p2p.bytes_in, &self.sources.p2p.bytes_out];
        let p2p = p2p.map(|n| n.load(Ordering::Relaxed));
        let machine = self.sources.machine.borrow().clone();

        // 2. The messages, after the borrow, and the sizes of a sizing that ended.
        self.drain();
        self.wait_for_sizes(Duration::ZERO);
        let mut closed: Vec<Vec<Closed>> = vec![Vec::new(); self.nodes.len()];
        for message in std::mem::take(&mut self.pending) {
            match message {
                RecMsg::RunClosed {
                    node,
                    run,
                    spawned_at,
                    totals,
                    exact,
                } => match self.index_of(&node) {
                    Some(i) => closed[i].push(Closed {
                        run,
                        spawned_at,
                        totals,
                        exact,
                    }),
                    None => tracing::debug!(%node, run, "a run closed of a node not recorded"),
                },
                RecMsg::Memory(readings) => {
                    for reading in readings {
                        let series = match &reading.whose {
                            Whose::Zeal => Some(&mut self.zeal.series),
                            Whose::Node(id) => self.index_of(id).map(|i| &mut self.nodes[i].series),
                        };
                        if let Some(series) = series {
                            series.memory(reading.bytes);
                        }
                    }
                }
                RecMsg::Flush(done) => self.flushes.push(done),
                RecMsg::Checkpoint(done) => self.checkpoints.push(done),
                RecMsg::Forget { files, done } => {
                    let _ = done.send(self.forget(&files, true));
                }
                RecMsg::Series(query) => self.answer(query),
                RecMsg::PeerHistory(query) => self.answer_peers(query),
                RecMsg::Perf(network, block) => self.perf.push((network, block)),
                RecMsg::PerfBlocks(network, since, reply) => {
                    self.answer_perf(network, since, reply)
                }
                RecMsg::Compare(names, reply) => self.answer_compare(names, reply),
            }
        }

        // 3. and 4. The rows, into the rings and the buffers.
        let mut latest = Latest {
            at: t,
            ..Latest::default()
        };
        for ((node, view), closed) in self.nodes.iter_mut().zip(views).zip(closed) {
            if std::mem::take(&mut node.forgotten) {
                // Forgotten since the borrow: the node may be gone, and its folder with it.
                continue;
            }
            if let Some(row) = node.tick(view, closed, now) {
                let recent = Recent {
                    chain_since: node.chain_since(t),
                    ..node.series.push(row)
                };
                latest.series.insert(node.series.name.clone(), recent);
            }
        }
        if let Some(row) = self.zeal.tick(zeal, p2p, now) {
            latest
                .series
                .insert(ZEAL.into(), self.zeal.series.push(row));
        }
        if let Some(row) = self.machine.tick(machine, now) {
            latest
                .series
                .insert(MACHINE.into(), self.machine.series.push(row));
        }
        let flush_every = u64::from(self.config.flush_ticks.max(1));
        if self.ticks.is_multiple_of(flush_every) {
            self.for_each_series(|series| series.flush(t));
            self.flush_perf(t);
        }
        if self.ticks % PRUNE_TICKS == 1 {
            self.prune(t);
        }
        if self.ticks % SIZE_TICKS == 1 {
            self.size_states();
            for node in &mut self.nodes {
                let mut rows = node.series.rows(Span::D1, t.saturating_sub(DAY_SECS), t);
                // Its time at the tip of the chain it is on: another chain's blocks are not.
                let since = node.chain_since(t);
                rows.retain(|row| row.t >= since);
                node.window = Some(ready_window(&rows, DAY_SECS));
            }
        }
        for node in &self.nodes {
            if let Some(window) = node.window {
                latest.ready.insert(node.series.name.clone(), window);
            }
        }

        // 5. What the tick found.
        latest.failing_since = self.failing_since();
        self.latest.send_replace(Arc::new(latest));
    }

    /// Writes and syncs all buffered history without closing the Recorder: a last tick, then
    /// the runs whose probe moved on are closed, as at a clean exit, since the installer may
    /// end Zeal before the hub's close of them comes. Zeal's own run stays open.
    pub fn checkpoint(&mut self, now: SystemTime) {
        self.tick_at(now);
        let t = unix_secs(now);
        for node in &mut self.nodes {
            node.finish_at_exit(t);
        }
        self.for_each_series(|series| series.flush_and_sync(t));
        self.flush_perf(t);
        for done in self.checkpoints.drain(..) {
            let _ = done.send(());
        }
    }

    /// The flush at a clean exit: a last tick, then the runs that ended and Zeal's own are
    /// closed, and every file is written, those of the last flush interval synced. The flushes asked
    /// for are answered.
    pub fn finish(&mut self, now: SystemTime) {
        self.tick_at(now);
        let t = unix_secs(now);
        for node in &mut self.nodes {
            node.finish_at_exit(t);
        }
        self.zeal.finish(t);
        self.for_each_series(|series| series.close(t));
        self.flush_perf(t);
        self.flushed.store(true, Ordering::Release);
        for done in self.checkpoints.drain(..) {
            let _ = done.send(());
        }
        for done in self.flushes.drain(..) {
            let _ = done.send(());
        }
    }

    /// Waits up to `limit` for the sizings of the chain states that run, and takes the sizes
    /// of those that ended for the next rows. Whether none runs any more. The thread takes
    /// the sizes at its ticks without waiting; a wait is for callers that drive the ticks with
    /// [`Recorder::tick_at`], such as tests.
    pub fn wait_for_sizes(&mut self, limit: Duration) -> bool {
        let started = Instant::now();
        let mut index = 0;
        while let Some(sizing) = self.sizings.get(index) {
            match sizing
                .size
                .recv_timeout(limit.saturating_sub(started.elapsed()))
            {
                Ok(size) => {
                    let sizing = self.sizings.swap_remove(index);
                    self.take_size(&sizing, size);
                }
                // It ended without a size: its walk could not start.
                Err(RecvTimeoutError::Disconnected) => {
                    self.sizings.swap_remove(index);
                }
                Err(RecvTimeoutError::Timeout) => index += 1,
            }
        }
        self.sizings.is_empty()
    }

    /// Starts a walk of each node's chain state on a thread of its own, so a folder that hangs
    /// (a network mount that dropped) holds up only its node's size. A node whose last walk
    /// still runs is skipped.
    fn size_states(&mut self) {
        for node in &self.nodes {
            let dir = &node.series.files.dir;
            if self.sizings.iter().any(|sizing| &sizing.dir == dir) {
                tracing::debug!(
                    series = %node.series.name,
                    "the last sizing of the chain state still runs; this one is skipped"
                );
                continue;
            }
            let (tx, size) = mpsc::channel();
            let state = node.feed.state.clone();
            let limit = self.config.size_limit;
            let walk = {
                let state = state.clone();
                move || {
                    // The Recorder may have ended meanwhile.
                    let _ = tx.send(firstrun::dir_size(&state, limit, Measure::Allocated));
                }
            };
            // Detached. One that cannot start drops its sender, which ends the sizing.
            if let Err(err) = thread::Builder::new().name("zeal-sizer".into()).spawn(walk) {
                tracing::warn!(%err, "could not start a thread to size a chain state");
            }
            self.sizings.push(Sizing {
                dir: dir.clone(),
                generation: node.generation,
                state,
                size,
            });
        }
    }

    /// Gives a node the size its walk found, unless its history was forgotten or moved, or its
    /// chain state moved, since the walk started.
    fn take_size(&mut self, sizing: &Sizing, size: io::Result<(u64, bool)>) {
        if let Some(node) = self.nodes.iter_mut().find(|node| {
            node.series.files.dir == sizing.dir
                && node.generation == sizing.generation
                && node.feed.state == sizing.state
        }) {
            node.sized(size);
        }
    }

    /// Takes what the channel holds now, within a tick, after its borrow.
    fn drain(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            self.receive(message, true);
        }
    }

    /// Takes what the channel holds now, as the thread does while it waits for the next tick.
    /// For callers that drive the ticks with [`Recorder::tick_at`], such as tests.
    pub fn receive_between_ticks(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            self.receive(message, false);
        }
    }

    /// Takes a message: a flush is noted, a forget done and series answered at once, the rest
    /// kept for the tick. `borrowed` within a tick, which borrowed the nodes before.
    fn receive(&mut self, message: RecMsg, borrowed: bool) {
        match message {
            RecMsg::Flush(done) => self.flushes.push(done),
            RecMsg::Checkpoint(done) => self.checkpoints.push(done),
            RecMsg::Forget { files, done } => {
                let _ = done.send(self.forget(&files, borrowed));
            }
            RecMsg::Series(query) => self.answer(query),
            RecMsg::PeerHistory(query) => self.answer_peers(query),
            RecMsg::PerfBlocks(network, since, reply) => self.answer_perf(network, since, reply),
            RecMsg::Compare(names, reply) => self.answer_compare(names, reply),
            message => self.pending.push(message),
        }
    }

    /// The chart series of `names`, each a node's id, [`ZEAL`] or [`MACHINE`]; a name with no
    /// series gets none. [`series_from_rows`] builds each from the rows `span` reads: the 6 h
    /// ring for 1 and 6 hours, the 1-minute tier for 1 and 7 days, and the 10-minute tier for
    /// 30 days and all, with the tier's rows not written yet. The span reaches back from the
    /// last tick, whose time the answer carries ([`SeriesReply::at`]): asked within a tick,
    /// that is the tick before, whose rows are the newest stored. With `since`, only the
    /// points of rows taken after it, the first rate counted from the row before them; a
    /// `since` later than the last tick's time, from before a backward step of the clock,
    /// gets the whole span, and the answer says so ([`SeriesReply::since`]). A node's series
    /// of a kind that reads its chain has only the rows taken since its network last
    /// changed ([`store::OnNetwork`]), as those before are another chain's, and a `since`
    /// from before that change gets the whole span too.
    pub fn series(
        &self,
        names: &[String],
        kind: SeriesKind,
        span: Span,
        since: Option<u64>,
    ) -> SeriesReply {
        let at = self.latest.borrow().at;
        let now = match at {
            // Before the first tick.
            0 => unix_secs(SystemTime::now()),
            at => at,
        };
        // When the rows of `name` that `kind` reads start.
        let start = |name: &str| {
            (self.nodes.iter())
                .filter(|_| reads_the_chain(kind))
                .find(|node| node.feed.id.as_str() == name)
                .map_or(0, |node| node.chain_since(now))
        };
        let since = SeriesReply::follows(since, at)
            .filter(|since| names.iter().all(|name| start(name) <= *since));
        let step = span.step_secs();
        let after = since.max(span.secs().map(|secs| now.saturating_sub(secs)));
        // From the row before the first point, as far back as it can still be joined to it.
        let from = after.map_or(0, |after| {
            after.saturating_sub(step.saturating_mul(GAP_STEPS))
        });
        let series = names
            .iter()
            .filter_map(|name| {
                let (series, label) = match name.as_str() {
                    ZEAL => (&self.zeal.series, ZEAL_LABEL.to_owned()),
                    MACHINE => (&self.machine.series, MACHINE_LABEL.to_owned()),
                    id => self
                        .nodes
                        .iter()
                        .find(|node| node.feed.id.as_str() == id)
                        .map(|node| (&node.series, node.feed.name.clone()))?,
                };
                let mut rows = series.rows(span, from, now);
                let start = start(name);
                rows.retain(|row| row.t >= start);
                Some(history::Series {
                    node: name.clone(),
                    name: label,
                    x_is_height: kind.x_is_height(),
                    points: series_from_rows(&rows, kind, step, after),
                })
            })
            .collect();
        SeriesReply { at, since, series }
    }

    /// `names`' nodes compared over the block range they all synced on their chain now: from
    /// the highest of their first heights to the lowest of their heights now and of the
    /// heights at which each first turned ready (`rd`), so no window runs on into time at the
    /// tip, which grows with time rather than with blocks. Each node's figures run between its
    /// first rows at or above the two ends, and the load beside it between the computer's
    /// first rows at or after their times, with every series' CPU-seconds as they stood then,
    /// as for a sync (`alerts::status::load`); each row is read from the finest tier that
    /// holds it (`Series::finest_rows`). None over fewer than [`MIN_COMPARED_BLOCKS`] blocks.
    /// A name of no node is left out, and so is a node on another network than the first node
    /// named, whose heights are other blocks. A node whose height fell by more than
    /// [`MAX_FALL`] blocks between two rows (its state deleted, or a new state version) synced
    /// again from there, so only its rows from its last such fall on are read. It reads every
    /// stored row of each node's chain, and of every series from the earliest window's start,
    /// one series at a time.
    pub fn compare(&self, names: &[String]) -> CompareReply {
        let at = self.latest.borrow().at;
        let now = if at == 0 {
            unix_secs(SystemTime::now())
        } else {
            at
        };
        let mut named = (names.iter())
            .filter_map(|name| self.nodes.iter().find(|node| node.feed.id.as_str() == name))
            .peekable();
        let network = named.peek().map(|node| node.feed.network);
        // Each node's rows of its chain that have a height, from its last fall on, read a node
        // at a time and kept only up to the first that was ready, as no window ends past it: a
        // node synced months ago keeps its sync, not its months at the tip. And its height now.
        let fell =
            |pair: &[Row]| pair[1].height.map(|h| h.saturating_add(MAX_FALL)) < pair[0].height;
        let nodes: Vec<(&NodeSeries, Vec<Row>, Option<u32>)> = named
            .filter(|node| Some(node.feed.network) == network)
            .map(|node| {
                let mut rows = node.series.finest_rows(node.chain_since(now), now);
                rows.retain(|row| row.height.is_some());
                if let Some(at) = rows.windows(2).rposition(fell) {
                    rows.drain(..=at);
                }
                let height = rows.last().and_then(|row| row.height);
                if let Some(ready) = rows.iter().position(|row| row.rd) {
                    rows.truncate(ready + 1);
                }
                rows.shrink_to_fit();
                (node, rows, height)
            })
            .collect();
        // Its first height, and the lower of the one it first turned ready at and its height now.
        let ends: Option<Vec<(u32, u32)>> = (nodes.iter())
            .map(|(_, rows, now)| Some((rows.first()?.height?, rows.last()?.height?.min((*now)?))))
            .collect();
        let range = ends.and_then(|ends| {
            let lo = ends.iter().map(|(first, _)| *first).max()?;
            Some((lo, ends.iter().map(|(_, last)| *last).min()?))
        });
        let enough = |(lo, hi): &(u32, u32)| hi.checked_sub(*lo) >= Some(MIN_COMPARED_BLOCKS);
        let Some((lo, hi)) = range.filter(enough) else {
            let nodes = Vec::new();
            return CompareReply { range, nodes };
        };
        let reached =
            |rows: &[Row], height| rows.iter().copied().find(|row| row.height >= Some(height));
        let windows: Vec<(&NodeSeries, Row, Row)> = (nodes.iter())
            .filter_map(|(node, rows, _)| Some((*node, reached(rows, lo)?, reached(rows, hi)?)))
            .collect();
        drop(nodes);
        let from = windows
            .iter()
            .map(|(_, first, _)| first.t)
            .min()
            .unwrap_or(now);
        // Each window's ends on the computer's first rows at or after them, when they measured
        // its CPU, with the load at each to fill in.
        let mut loads: Vec<Option<[(u64, LoadAt); 2]>> = {
            let machine = self.machine.series.finest_rows(from, now);
            let at = |t: u64| {
                let row = history::cpu(machine.iter().find(|row| row.t >= t)?)?;
                let load = LoadAt {
                    machine_cpu: row.cpu_secs,
                    machine_secs: row.up_secs,
                    cpu: Vec::new(),
                };
                Some((row.t, load))
            };
            (windows.iter())
                .map(|(_, first, last)| Some([at(first.t)?, at(last.t)?]))
                .collect()
        };
        // Every series' CPU-seconds as they stood at those rows, Zeal's and each node's of any
        // network, as a sync's load takes them (`alerts::actor::load_at`), a series at a time.
        // None without a window the computer's rows measured: no series is read then.
        let until = (loads.iter().flatten().flatten()).map(|(t, _)| *t).max();
        let series = (self.nodes.iter())
            .map(|node| (node.feed.id.as_str(), &node.series))
            .chain([(ZEAL, &self.zeal.series)]);
        for (name, series) in series.filter(|_| until.is_some()) {
            let rows = series.finest_rows(from, until.unwrap_or(now));
            for (t, load) in loads.iter_mut().flatten().flatten() {
                if let Some(row) = rows.iter().rev().find(|row| row.t <= *t) {
                    load.cpu.push((name.to_owned(), row.cpu_secs));
                }
            }
        }
        let nodes = windows
            .iter()
            .zip(&loads)
            .filter_map(|((node, first, last), load)| {
                let id = node.feed.id.to_string();
                let cores = (load.as_ref()).map_or([None; 2], |[(_, a), (_, b)]| {
                    alerts::status::load(a, b, &id)
                });
                NodeRange::between(id, first, last, cores)
            });
        let nodes = nodes.collect();
        CompareReply { range, nodes }
    }

    /// Answers a comparison, unless its asker stopped waiting: as it was answered for the same
    /// names within [`COMPARED_FOR`] seconds of the last tick, or afresh.
    fn answer_compare(&mut self, names: Vec<String>, reply: oneshot::Sender<CompareReply>) {
        if reply.is_closed() {
            return;
        }
        let at = self.latest.borrow().at;
        // One of a later tick is from before a backward step of the clock.
        (self.compared).retain(|(_, of, _)| *of <= at && at.saturating_sub(*of) < COMPARED_FOR);
        let answer = match self.compared.iter().find(|(asked, ..)| *asked == names) {
            Some((.., answer)) => answer.clone(),
            None => {
                let answer = self.compare(&names);
                if self.compared.len() == COMPARED_KEPT {
                    self.compared.remove(0);
                }
                self.compared.push((names, at, answer.clone()));
                answer
            }
        };
        // The asker may stop waiting meanwhile.
        let _ = reply.send(answer);
    }

    /// Answers a request for series, unless its asker stopped waiting.
    fn answer(&self, query: SeriesQuery) {
        if !query.reply.is_closed() {
            let series = self.series(&query.names, query.kind, query.span, query.since);
            // The asker may stop waiting meanwhile.
            let _ = query.reply.send(series);
        }
    }

    /// The peer history of `nodes`; one with no series gets none. [`peer_columns`] groups each
    /// node's rows: for a `range` of seconds back from the last tick, the minute rows, in
    /// columns of its 60th rounded up to a minute; without one, the 10-minute rows since the
    /// oldest of any of the nodes (`Series::oldest`), in columns of that span's 60th
    /// rounded up to 10 minutes. `since` is as [`Self::series`] takes it. The rows are read
    /// back from the newest only as far as the first column's churn needs: a refresh with
    /// `since` reads to a step before its first column, where the row that churn starts from
    /// is unless a gap moved it, so about one column of rows, not 4 columns of 10-minute rows
    /// that each span days.
    pub fn peer_history(
        &self,
        nodes: &[NodeId],
        range: Option<u64>,
        since: Option<u64>,
    ) -> PeerHistory {
        let at = self.latest.borrow().at;
        let now = if at == 0 {
            unix_secs(SystemTime::now())
        } else {
            at
        };
        let since = SeriesReply::follows(since, at);
        let found: Vec<&NodeSeries> = (nodes.iter())
            .filter_map(|id| self.nodes.iter().find(|node| &node.feed.id == id))
            .collect();
        let (span, step, start) = match range {
            Some(secs) => (Span::D1, 60, now.saturating_sub(secs)),
            // The oldest stored row, and not after the tick, which rows from before a backward
            // step of the clock are.
            None => {
                let stored = found
                    .iter()
                    .map(|node| node.series.oldest(Tier::TenMinutes));
                (Span::All, 600, stored.flatten().fold(now, u64::min))
            }
        };
        // A 60th of the span rounded up to a step; COLUMNS is 60, which any integer holds.
        let column = now.saturating_sub(start).div_ceil(COLUMNS as u64);
        let width = column.div_ceil(step).max(1).saturating_mul(step);
        let from = since.map_or(start, |since| since.max(start));
        // The first column counts its churn from the newest row before it, up to GAP_STEPS
        // columns back.
        let first = from - from % width;
        let back_to = from.saturating_sub(width.saturating_mul(GAP_STEPS + 1));
        let columns = |node: &&NodeSeries| {
            let near = since.map(|_| node.series.rows(span, first.saturating_sub(step), now));
            let near = near.filter(|rows| rows.iter().any(|row| row.t < first));
            let rows = near.unwrap_or_else(|| node.series.rows(span, back_to, now));
            (node.feed.id.clone(), peer_columns(&rows, width, from))
        };
        let nodes = found.iter().map(columns).collect();
        PeerHistory {
            at,
            since,
            width,
            nodes,
        }
    }

    /// Answers a request for peer history, unless its asker stopped waiting.
    fn answer_peers(&self, (nodes, range, since, reply): PeerQuery) {
        if !reply.is_closed() {
            // The asker may stop waiting meanwhile.
            let _ = reply.send(self.peer_history(&nodes, range, since));
        }
    }

    /// Answers a request for perf records from the files and the records not written yet,
    /// unless its asker stopped waiting.
    fn answer_perf(&self, network: Network, since: u64, reply: oneshot::Sender<Vec<PerfBlock>>) {
        if reply.is_closed() {
            return;
        }
        let mut blocks = store::read_perf(&self.config.paths.perf_dir(), network, since)
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not read the perf records");
                Vec::new()
            });
        let buffered = self
            .perf
            .iter()
            .filter(|(of, b)| *of == network && b.at_ms >= since);
        blocks.extend(buffered.map(|(_, block)| block.clone()));
        // The asker may stop waiting meanwhile.
        let _ = reply.send(blocks);
    }

    /// Appends the perf records taken since the last flush; on a failure they are dropped,
    /// so a retry never writes one twice.
    fn flush_perf(&mut self, now: u64) {
        if self.perf.is_empty() {
            return;
        }
        let perf = std::mem::take(&mut self.perf);
        match store::append_perf(&self.config.paths.perf_dir(), &perf) {
            Ok(()) => self.perf_failing_since = None,
            Err(err) => {
                tracing::warn!(%err, records = perf.len(), "could not write the perf records");
                self.perf_failing_since.get_or_insert(now);
            }
        }
    }

    /// Forgets a node's history: its series, if the Recorder has it, starts again from
    /// nothing with no write ([`NodeSeries::forget`]), its rows leave [`Latest`] at once, so
    /// no reader takes their counters for the node's next run, and its files go. A tick that
    /// `borrowed` the node before takes no row of it, since the node may be gone, and its
    /// folder with it. Between ticks none is needed: a node removed has left the list
    /// already, which the next tick follows, and a node still listed gets its row.
    fn forget(&mut self, files: &SeriesFiles, borrowed: bool) -> Result<(), (PathBuf, io::Error)> {
        let mut forgotten_id: Option<NodeId> = None;
        // A comparison kept may hold the node's figures.
        self.compared.clear();
        if let Some(node) = self
            .nodes
            .iter_mut()
            .find(|node| node.series.files.dir == files.dir)
        {
            forgotten_id = Some(node.feed.id.clone());
            node.forget();
            node.forgotten |= borrowed;
            let name = node.series.name.as_str();
            self.latest
                .send_if_modified(|latest| Arc::make_mut(latest).series.remove(name).is_some());
        }
        if let Some(id) = &forgotten_id {
            self.pending.retain_mut(|msg| match msg {
                RecMsg::RunClosed { node, .. } => node != id,
                RecMsg::Memory(readings) => {
                    readings.retain(|r| r.whose != Whose::Node(id.clone()));
                    !readings.is_empty()
                }
                _ => true,
            });
        }
        let forgotten = store::forget(files);
        match &forgotten {
            Ok(()) => tracing::info!(dir = %files.dir.display(), "forgot a node's history"),
            Err((path, err)) => tracing::warn!(
                %err,
                path = %path.display(),
                "could not delete a node's history"
            ),
        }
        forgotten
    }

    /// Follows the node list: a new node's series is added, and one that left is dropped
    /// without a write, since its folder may be being deleted.
    fn follow_nodes(&mut self, feeds: Vec<NodeFeed>, now: u64) {
        self.nodes.retain(|node| {
            feeds
                .iter()
                .any(|feed| feed.files.dir == node.series.files.dir)
        });
        for feed in feeds {
            match self
                .nodes
                .iter_mut()
                .find(|node| node.series.files.dir == feed.files.dir)
            {
                Some(node) => node.follow(feed, now, &self.pending),
                None => self.nodes.push(NodeSeries::new(feed)),
            }
        }
    }

    fn index_of(&self, id: &NodeId) -> Option<usize> {
        self.nodes.iter().position(|node| &node.feed.id == id)
    }

    fn for_each_series(&mut self, mut each: impl FnMut(&mut series::Series)) {
        for node in &mut self.nodes {
            each(&mut node.series);
        }
        each(&mut self.zeal.series);
        each(&mut self.machine.series);
    }

    fn failing_since(&self) -> Option<u64> {
        self.nodes
            .iter()
            .map(|node| &node.series)
            .chain([&self.zeal.series, &self.machine.series])
            .filter_map(|series| series.failing_since)
            .chain(self.perf_failing_since)
            .min()
    }

    /// Deletes the tier files past their retention, then the oldest over the cap.
    fn prune(&mut self, now: u64) {
        let mut dirs: Vec<PathBuf> = Vec::new();
        self.for_each_series(|series| dirs.push(series.files.dir.clone()));
        let mut perf = store::Pruned::default();
        let kept = store::prune_perf(&self.config.paths.perf_dir(), now, &mut perf);
        let mut pruned = store::prune(&dirs, now, store::CAP_BYTES.saturating_sub(kept));
        pruned.removed.extend(perf.removed);
        pruned.failed.extend(perf.failed);
        if !pruned.removed.is_empty() {
            tracing::debug!(files = pruned.removed.len(), "deleted old history files");
        }
        match pruned.failed.into_iter().next() {
            Some((path, err)) if !self.prune_failing => {
                self.prune_failing = true;
                tracing::warn!(
                    %err,
                    path = %path.display(),
                    "could not delete an old history file; later failures are not reported until a pass deletes without one"
                );
            }
            Some(_) => {}
            None => self.prune_failing = false,
        }
    }
}
