//! The history Recorder: a row every 10 s for each node, for Zeal and for the computer,
//! stored on disk so charts reach past a restart of Zeal (docs/RESOURCES.md, "History on
//! disk").
//!
//! ```text
//!   ResourceHub ──RecMsg::RunClosed, Memory──┐
//!   exit path ───RecMsg::Flush──────────────┴─▶ std mpsc ─▶ thread "zeal-recorder", every 10 s
//!   every node's watches, Zeal's row, the computer's ──borrow──▶ │ one Row per series
//!                                                                ├─▶ 6 h ring, tier files (store)
//!                                                                └─▶ watch<Arc<Latest>>
//! ```
//!
//! [`channel`] makes the sender first, so the registry's ResourceHub can hold it
//! ([`crate::registry::RegistryConfig::recorder`]); [`spawn`] then starts the thread on the
//! receiver. The thread waits on its channel until the next tick (`recv_timeout`), keeping the
//! messages, and each tick:
//!
//! 1. follows the node list and borrows every node's probe, status, statistics, details,
//!    samples, metrics and request count ([`NodeFeed`]), Zeal's row and the computer's. A
//!    node removed with its data kept and added again since the last tick has another runtime
//!    on the same folder: its earlier runtime's open run closes at once, with the totals of the
//!    hub's close of it, which the channel is read for first (it was sent as that runtime
//!    stopped), and no later close of that runtime's runs counts again;
//! 2. takes the messages kept and those still in the channel. That comes after the borrow: the
//!    hub sends a run's [`RecMsg::RunClosed`] before it publishes any sample of the node's
//!    next run, so a borrowed sample of the next run always finds the close of the run before
//!    it, and no counter falls;
//! 3. builds one [`Row`] per series: the lifetime counters before the open run plus that run's
//!    own, the network counters from the node's metrics and the requests from its counter;
//!    `mx` is the most memory of every sample the hub sent ([`RecMsg::Memory`]) since the
//!    last row;
//! 4. keeps each row in the series' 6 h ring and buffers it for its tier files, which are
//!    appended to every [`FLUSH_TICKS`] ticks (5 minutes) and pruned every [`PRUNE_TICKS`];
//! 5. publishes [`Latest`]: each series' row and its rows from 1 minute, 10 minutes and a day
//!    before, and since when a write has been failing.
//!
//! Every [`SIZE_TICKS`] ticks (10 minutes), the first included, it sizes every node's chain
//! state off its thread, each node's on its own, by the space its files take
//! ([`firstrun::dir_size`] with [`Measure::Allocated`]); a node whose last walk still runs
//! is skipped. The rows take the sizes as
//! `d` from the tick after the sizing ends, and repeat them until the next one. A walk that
//! stops at [`RecorderConfig::size_limit`] entries gives a lower bound, which no row takes,
//! and a state folder that cannot be read gives no size; a missing one is empty.
//!
//! [`RecMsg::Forget`], from a deletion of a node's chain state or a removal of the node with
//! its data ([`forget`]), is handled as soon as it comes, between ticks or within one: the
//! node's series starts again from nothing, with no write, and its files go
//! ([`store::forget`]). A tick that borrowed the node before the forget takes no row of it. A
//! node still listed gets a row and new files at the next tick, its counters from 0.
//!
//! [`RecMsg::Series`], from [`RecorderHandle::series`] (the app's `get_series`), is answered
//! as soon as it comes, between ticks or within one: the chart series of the named nodes, of
//! Zeal or of the computer, from the 6 h ring or a tier's files, with the time of the last
//! tick's rows, which a chart passes back as its next `since` ([`Recorder::series`]).
//!
//! [`RecMsg::Flush`], sent by the exit path once the nodes stopped, takes a last row of every
//! series, closes the runs that ended and Zeal's own, writes every file and syncs those the
//! rows of the last flush interval went to ([`store::SeriesStore::close`]), answers and ends the
//! thread. A write that fails is logged once per streak, for each series. A
//! series whose files cannot be opened records nothing, and is tried again every tick.
//!
//! A node's history lives in its data folder ([`store::SeriesFiles::node`]). A node that
//! leaves the list is dropped without a write, since a removal may be deleting its folder:
//! its rows not flushed yet are lost, and a run left open is closed when it is opened again.
//!
//! [`store`] holds the files: each series' rows in three tiers, its `node.json` (the
//! lifetime counters the rows count from) and its `runs.jsonl`, with their bounds and the
//! recovery after a crash of Zeal.

use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use launcher_types::{
    MachineResources, MetricsSnapshot, NodeDetails, NodeId, NodeResources, NodeStats, Status,
    history::{self, GAP_STEPS, Row, SeriesKind, SeriesReply, Span, series_from_rows},
};
use tokio::sync::{oneshot, watch};

use crate::{
    firstrun::{self, Measure},
    paths::Paths,
    process::TreeProbe,
    registry::{NodeHandle, RegistryHandle},
};

mod series;
pub mod store;

pub use series::{CLOSE_AFTER, RING_ROWS};
use series::{Closed, MachineSeries, NodeSeries, NodeView, ZealSeries, unix};
use store::SeriesFiles;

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

/// How long [`RecorderHandle::series`] waits for the Recorder.
pub const SERIES_WAIT: Duration = Duration::from_secs(10);

/// The name of Zeal's own series in [`Latest`] and [`RecorderHandle::series`].
pub const ZEAL: &str = "zeal";

/// The name of the computer's series in [`Latest`] and [`RecorderHandle::series`].
pub const MACHINE: &str = "machine";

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
    /// Chart series asked for ([`RecorderHandle::series`]), answered as soon as it comes.
    Series(SeriesQuery),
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

/// The sending half of the Recorder's channel. Cheap to clone; sending never blocks.
pub type RecorderSender = mpsc::Sender<RecMsg>;

/// The receiving half, which [`spawn`] gives the Recorder's thread.
pub type RecorderReceiver = mpsc::Receiver<RecMsg>;

/// The Recorder's channel, made before the Recorder, so the hub can hold its sender.
pub fn channel() -> (RecorderSender, RecorderReceiver) {
    mpsc::channel()
}

/// Has the Recorder on `tx` forget a node's history ([`RecMsg::Forget`]): its files and the
/// base its rows count from, so it writes none of them again. Waits at most [`FORGET_WAIT`].
/// `None` when the Recorder did not answer: it ended, or its disk stalls.
pub async fn forget(
    tx: &RecorderSender,
    files: SeriesFiles,
) -> Option<Result<(), (PathBuf, io::Error)>> {
    let (done, forgotten) = oneshot::channel();
    tx.send(RecMsg::Forget { files, done }).ok()?;
    tokio::time::timeout(FORGET_WAIT, forgotten)
        .await
        .ok()?
        .ok()
}

/// What the Recorder borrows of a node every tick.
#[derive(Clone, Debug)]
pub struct NodeFeed {
    /// The node's id, which names its series in [`Latest`] and in the hub's messages.
    pub id: NodeId,
    /// The name people see, which its chart series carries for a legend.
    pub name: String,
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
        Self {
            id: node.id.clone(),
            name: node.watch_spec().borrow().name.clone(),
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
}

impl Sources {
    /// The registry's nodes, its hub's row of Zeal, and `machine`.
    pub fn of(
        registry: &RegistryHandle,
        machine: watch::Receiver<Option<MachineResources>>,
    ) -> Self {
        let nodes = registry.watch_nodes();
        Self {
            nodes: Box::new(move || nodes.borrow().iter().map(NodeFeed::of).collect()),
            zeal: registry.hub().zeal(),
            machine,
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
    /// minute, then stop; waits at most [`FLUSH_WAIT`]. For the exit path, once the nodes
    /// stopped.
    ///
    /// Whether the Recorder has flushed: it answered in time, or it had flushed already for
    /// another caller. The exit can run its shutdown twice (the end of the event loop waits
    /// for the shutdown already running), and the second flush finds the Recorder ended: its
    /// message is refused, or dropped with the channel. False when the Recorder did not
    /// answer in time, or ended without a flush (its thread panicked).
    pub async fn flush(&self) -> bool {
        let (done, answered) = oneshot::channel();
        if self.tx.send(RecMsg::Flush(done)).is_ok() {
            // Answered, or dropped by a Recorder that ended first: the flag tells.
            let _ = tokio::time::timeout(FLUSH_WAIT, answered).await;
        }
        self.flushed.load(Ordering::Acquire)
    }

    /// Has the Recorder forget a node's history: see [`forget`].
    pub async fn forget(&self, files: SeriesFiles) -> Option<Result<(), (PathBuf, io::Error)>> {
        forget(&self.tx, files).await
    }

    /// The chart series of `nodes` from the stored history, as [`Recorder::series`] builds
    /// them, answered by the Recorder's thread over a oneshot as soon as the message comes.
    /// `None` when it does not answer within [`SERIES_WAIT`]: it ended, or its disk stalls.
    pub async fn series(
        &self,
        nodes: Vec<String>,
        kind: SeriesKind,
        span: Span,
        since: Option<u64>,
    ) -> Option<SeriesReply> {
        let (reply, answer) = oneshot::channel();
        let query = SeriesQuery {
            names: nodes,
            kind,
            span,
            since,
            reply,
        };
        self.tx.send(RecMsg::Series(query)).ok()?;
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
    /// Set once the flush at exit is done, before the flushes are answered: a flush that
    /// comes after finds it ([`RecorderHandle::flush`]).
    flushed: Arc<AtomicBool>,
    latest: watch::Sender<Arc<Latest>>,
    ticks: u64,
    /// A deletion of old tier files failed and was logged: quiet until a pass has no failure.
    prune_failing: bool,
    /// The sizings of the nodes' chain states that run, one per node at most.
    sizings: Vec<Sizing>,
    /// The Tokio runtime the Recorder was made in, whose blocking pool sizes the chain states;
    /// `None` outside one, where each sizing gets a thread of its own.
    runtime: Option<tokio::runtime::Handle>,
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
    /// A Recorder on `rx` that reads `sources`. Nothing is opened before the first tick. The
    /// chain states are sized on the blocking pool of the Tokio runtime this is called in, or
    /// on a thread of their own outside one.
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
            flushed: Arc::new(AtomicBool::new(false)),
            latest: watch::Sender::new(Arc::new(Latest::default())),
            ticks: 0,
            prune_failing: false,
            sizings: Vec::new(),
            runtime: tokio::runtime::Handle::try_current().ok(),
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

    /// One tick, its rows taken at `now`: see the module's doc.
    pub fn tick_at(&mut self, now: SystemTime) {
        let t = unix(now);
        self.ticks = self.ticks.wrapping_add(1);

        // 1. The nodes and every watch. The messages in the channel are taken as they are
        // first, so a node removed and added again finds its earlier runtime's last close,
        // sent as it stopped; like those taken after the borrow, they are handled after it.
        while let Ok(message) = self.rx.try_recv() {
            self.pending.push(message);
        }
        self.follow_nodes((self.sources.nodes)(), t);
        let views: Vec<NodeView> = self
            .nodes
            .iter()
            .map(|node| NodeView::of(&node.feed))
            .collect();
        let zeal = self.sources.zeal.borrow().clone();
        let machine = self.sources.machine.borrow().clone();

        // 2. The messages, after the borrow, and the sizes of a sizing that ended.
        self.drain();
        self.poll_sizes();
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
                RecMsg::Forget { files, done } => {
                    let _ = done.send(self.forget(&files, true));
                }
                RecMsg::Series(query) => self.answer(query),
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
                let recent = node.series.push(row);
                latest.series.insert(node.series.name.clone(), recent);
            }
        }
        if let Some(row) = self.zeal.tick(zeal, now) {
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
        }
        if self.ticks % PRUNE_TICKS == 1 {
            self.prune(t);
        }
        if self.ticks % SIZE_TICKS == 1 {
            self.size_states();
        }

        // 5. What the tick found.
        latest.failing_since = self.failing_since();
        self.latest.send_replace(Arc::new(latest));
    }

    /// The flush at a clean exit: a last tick, then the runs that ended and Zeal's own are
    /// closed, and every file is written, those of the last flush interval synced. The flushes asked
    /// for are answered.
    pub fn finish(&mut self, now: SystemTime) {
        self.tick_at(now);
        let t = unix(now);
        for node in &mut self.nodes {
            node.finish_at_exit(t);
        }
        self.zeal.finish(t);
        self.for_each_series(|series| series.close(t));
        let latest = Latest {
            failing_since: self.failing_since(),
            ..Latest::clone(&self.latest.borrow())
        };
        self.latest.send_replace(Arc::new(latest));
        self.flushed.store(true, Ordering::Release);
        for done in self.flushes.drain(..) {
            let _ = done.send(());
        }
    }

    /// Waits up to `limit` for the sizings of the chain states that run, and takes their sizes
    /// for the next rows. Whether none runs any more. The thread takes the sizes at its ticks;
    /// this is for callers that drive the ticks with [`Recorder::tick_at`], such as tests.
    pub fn wait_for_sizes(&mut self, limit: Duration) -> bool {
        let started = Instant::now();
        while let Some(sizing) = self.sizings.pop() {
            match sizing
                .size
                .recv_timeout(limit.saturating_sub(started.elapsed()))
            {
                Ok(size) => self.take_size(&sizing, size),
                Err(RecvTimeoutError::Disconnected) => {}
                Err(RecvTimeoutError::Timeout) => {
                    self.sizings.push(sizing);
                    return false;
                }
            }
        }
        true
    }

    /// Starts a walk of each node's chain state off the thread, each on its own, so a folder
    /// that hangs (a network mount that dropped) holds up only its node's size. A node whose
    /// last walk still runs is skipped.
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
            match &self.runtime {
                // The task runs detached. On a runtime that shut down it never runs, and its
                // sender goes with it, which ends the sizing.
                Some(runtime) => drop(runtime.spawn_blocking(walk)),
                None => {
                    if let Err(err) = thread::Builder::new().name("zeal-sizer".into()).spawn(walk) {
                        tracing::warn!(%err, "could not start a thread to size a chain state");
                    }
                }
            }
            self.sizings.push(Sizing {
                dir: dir.clone(),
                generation: node.generation,
                state,
                size,
            });
        }
    }

    /// Takes the sizes of the walks that ended.
    fn poll_sizes(&mut self) {
        let mut index = 0;
        while index < self.sizings.len() {
            match self.sizings[index].size.try_recv() {
                Ok(size) => {
                    let sizing = self.sizings.swap_remove(index);
                    self.take_size(&sizing, size);
                }
                // It ended without a size: its walk could not start.
                Err(TryRecvError::Disconnected) => {
                    self.sizings.swap_remove(index);
                }
                Err(TryRecvError::Empty) => index += 1,
            }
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
            RecMsg::Forget { files, done } => {
                let _ = done.send(self.forget(&files, borrowed));
            }
            RecMsg::Series(query) => self.answer(query),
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
    /// gets the whole span, and the answer says so ([`SeriesReply::since`]).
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
            0 => unix(SystemTime::now()),
            at => at,
        };
        let since = SeriesReply::follows(since, at);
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
                Some(history::Series {
                    node: name.clone(),
                    name: label,
                    x_is_height: kind.x_is_height(),
                    points: series_from_rows(&series.rows(span, from, now), kind, step, after),
                })
            })
            .collect();
        SeriesReply { at, since, series }
    }

    /// Answers a request for series, unless its asker stopped waiting.
    fn answer(&self, query: SeriesQuery) {
        if !query.reply.is_closed() {
            let series = self.series(&query.names, query.kind, query.span, query.since);
            // The asker may stop waiting meanwhile.
            let _ = query.reply.send(series);
        }
    }

    /// Forgets a node's history: its series, if the Recorder has it, starts again from
    /// nothing with no write ([`NodeSeries::forget`]), and its files go. A tick that
    /// `borrowed` the node before takes no row of it, since the node may be gone, and its
    /// folder with it. Between ticks none is needed: a node removed has left the list
    /// already, which the next tick follows, and a node still listed gets its row.
    fn forget(&mut self, files: &SeriesFiles, borrowed: bool) -> Result<(), (PathBuf, io::Error)> {
        if let Some(node) = self
            .nodes
            .iter_mut()
            .find(|node| node.series.files.dir == files.dir)
        {
            node.forget();
            node.forgotten |= borrowed;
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
            .min()
    }

    /// Deletes the tier files past their retention, then the oldest over the cap.
    fn prune(&mut self, now: u64) {
        let mut dirs: Vec<PathBuf> = Vec::new();
        self.for_each_series(|series| dirs.push(series.files.dir.clone()));
        let pruned = store::prune(&dirs, now, store::CAP_BYTES);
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
