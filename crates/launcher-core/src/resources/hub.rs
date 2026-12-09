//! The ResourceHub (docs/RESOURCES.md): one actor that samples the process trees of every node
//! it tracks, and Zeal's own, in one pass per tick.
//!
//! ```text
//!   HubHandle::track(spec, probe) ──▶ hub actor ──spawn_blocking──▶ Reader::trees
//!   Zeal's own process, from the start ──▶ │ a Fold per node run    (one call per tick)
//!                                          │ and Zeal's
//!                                          ▼
//!                       watch<Option<NodeResources>> per node, and HubHandle::zeal
//! ```
//!
//! - A node's new run is read at once, alone. After that it is read on the shared tick, every
//!   `every`, in one [`Reader::trees`] call with the runs of every other node.
//! - A tick leaves out a run whose last reading was read less than half an interval before
//!   it: a new run read just before the tick joins the next one. Two readings milliseconds
//!   apart would give a rate of a clock tick or two of CPU, or a burst of I/O, over those
//!   milliseconds.
//! - Every [`DESCRIPTORS_EVERY`]th tick asks for the open files. Between those ticks the
//!   Linux reader lists no `fd` folder, and the fold keeps the last count.
//! - The actor awaits each read before it takes anything else, so a slow reader delays the
//!   next tick instead of piling reads up.
//! - A reading that spans a change of its node's probe belongs to a run that is over: it is
//!   dropped.
//! - A failed read logs one warning per run, then debug lines, and is tried again on the next
//!   tick. A reader panic stops that node's reads until its next run: when a call for several
//!   nodes panics, each node is read alone to find which. An unsupported platform ends the
//!   hub, and every node's samples with it.
//! - A node is dropped when its probe's sender closes or every receiver of its samples is
//!   gone.
//! - The final reading of a run (Linux): once a run's process has exited, and before it is
//!   reaped, its supervisor asks for it through the node's [`FinalReadings`]. The hub reads
//!   that run's tree at once, without the open files, gives the exited root the I/O its exit
//!   reported ([`ExitIo`]), folds and publishes the reading, then answers. It takes one final
//!   reading per run, and only while the probe names the run. The run is still read on the
//!   ticks until its probe changes, for what outlives the root.
//! - A run's last sample is kept for those who read the samples only now and then: when the
//!   hub withdraws a node's sample (its run ended, or its reader panicked) or replaces it with
//!   a newer run's, it first publishes that sample as the run's last
//!   ([`Registration::ended`]). The bridge's tick reads the samples every 5 s, and the final
//!   reading is followed by the run's `None` within milliseconds.
//! - What the hub logs about a node goes in a `node` span built as it logs, from the node's
//!   spec as it is then, so a renamed node's lines carry its new id. The hub logs in no span
//!   of its caller.
//! - Zeal's own row (docs/RESOURCES.md, "Zeal's own row") is read like a node's run that
//!   starts with the hub and never ends: run 0 of Zeal's own process, read at once and then
//!   on every tick with the nodes. Its reading leaves out the trees of the nodes, which have
//!   rows of their own, and the CPU time of the children Zeal reaped ([`without_nodes`]). Its
//!   first sample has no rate. On Windows it is not measured.
//! - The history Recorder (`crate::recorder`), when the hub has its sender: once per run of a
//!   node, the hub sends [`RecMsg::RunClosed`] with the run's last sample. `exact` is true
//!   after the run's final reading, and false when the run ends without one (the probe
//!   changed first, the final read failed, or the platform takes none). It is sent before the
//!   hub publishes any reading of the node's next run, so the Recorder, which reads the
//!   channel after the samples, finds a run's close before any sample of the next run, and
//!   no lifetime counter of its falls. After each read that publishes
//!   samples, the hub sends their memory in one [`RecMsg::Memory`], so the Recorder's `mx` is
//!   the highest of every sample, not only of those it borrows every 10 s.

#[cfg(not(windows))]
use std::time::{Instant, SystemTime};
use std::{
    future::{Future, poll_fn},
    io,
    pin::Pin,
    sync::Arc,
    task::Poll,
    time::Duration,
};

use launcher_types::NodeResources;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinError,
    time::MissedTickBehavior,
};

use super::{
    Denied, ExitIo, Identity, Reader, TreeReading, TreeRequest, fold::Fold, log_denied, platform,
};
use crate::{
    log_span,
    nodes::NodeSpec,
    process::TreeProbe,
    recorder::{MemoryReading, RecMsg, RecorderSender, Whose},
};

/// Every how many ticks the hub asks for the open files: every 30 s at the 5 s interval.
/// Listing a member's `fd` folder reads an entry per open file, and the count moves slowly.
pub const DESCRIPTORS_EVERY: u64 = 6;

/// How many final requests a node's channel holds: its supervisor sends one per run and waits
/// for the answer, so the second place is for a request whose answer came too late.
const FINAL_REQUESTS: usize = 2;

/// Starts the hub, which reads with `reader` every `every`, which must not be zero, and reads
/// Zeal's own process from the start ([`HubHandle::zeal`]). Must be called inside a Tokio
/// runtime. The hub runs until the platform proves unsupported, or until every handle and
/// every tracked node is gone, Zeal's row counting as tracked while a receiver of it lives.
pub fn spawn_hub(reader: Arc<dyn Reader>, every: Duration) -> HubHandle {
    spawn_hub_with(reader, every, None)
}

/// [`spawn_hub`], which also tells `recorder`, when it is set, of each node's closed runs and
/// of the memory it reads ([`RecMsg::RunClosed`], [`RecMsg::Memory`]).
pub fn spawn_hub_with(
    reader: Arc<dyn Reader>,
    every: Duration,
    recorder: Option<RecorderSender>,
) -> HubHandle {
    start(reader, every, own_probe(), recorder)
}

/// Zeal's own process as the hub reads it: this process, as run 0, from now. On Windows,
/// where the reader reads a node's job and Zeal is in none, Zeal's row is not measured.
fn own_probe() -> Option<TreeProbe> {
    #[cfg(not(windows))]
    {
        Some(TreeProbe {
            run: 0,
            pid: std::process::id(),
            spawned_at: SystemTime::now(),
            spawned: Instant::now(),
        })
    }
    #[cfg(windows)]
    {
        None
    }
}

/// Starts the hub, reading the process of `own` as Zeal's row when it is set.
fn start(
    reader: Arc<dyn Reader>,
    every: Duration,
    own: Option<TreeProbe>,
    recorder: Option<RecorderSender>,
) -> HubHandle {
    // Unbounded, so `track` needs no await: each node's runtime tracks its node once, and the
    // actor takes each track as it comes, so at most MAX_NODES + 1 (the nodes and Zeal) wait.
    let (cmds, rx) = mpsc::unbounded_channel();
    // Without `own`, the sender goes at once: the row stays `None`, and its receiver closed.
    let (tx, zeal) = watch::channel(None);
    if let Some(probe) = own {
        let (probe_tx, probe) = watch::channel(Some(probe));
        // The first track the actor takes: Zeal is read at once, as a node's new run is.
        let _ = cmds.send(Track {
            who: Who::Zeal { _probe: probe_tx },
            probe,
            tx,
            ended: watch::Sender::new(None),
            finals: None,
        });
    }
    let hub = Hub {
        reader,
        every,
        nodes: Vec::new(),
        ticks: 0,
        recorder,
        memory: Vec::new(),
    };
    tokio::spawn(hub.run(rx));
    HubHandle { cmds, zeal }
}

/// Tracks nodes on the hub, and gives Zeal's own row. Cheap to clone.
#[derive(Clone, Debug)]
pub struct HubHandle {
    cmds: mpsc::UnboundedSender<Track>,
    zeal: watch::Receiver<Option<NodeResources>>,
}

impl HubHandle {
    /// Registers the node whose spec `spec` follows, before its supervisor exists: the
    /// supervisor takes the registration's [`FinalReadings`], and [`Registration::track`]
    /// then follows the supervisor's probe. What the hub logs about the node carries `spec`'s
    /// id as it is then.
    pub fn register(&self, spec: watch::Receiver<NodeSpec>) -> Registration {
        let (finals, requests) = FinalReadings::channel();
        Registration {
            cmds: self.cmds.clone(),
            spec,
            finals,
            requests,
            ended: watch::Sender::new(None),
        }
    }

    /// [`Registration::track`] for a node registered now, whose runs get no final reading.
    pub fn track(
        &self,
        spec: watch::Receiver<NodeSpec>,
        probe: watch::Receiver<Option<TreeProbe>>,
    ) -> watch::Receiver<Option<NodeResources>> {
        self.register(spec).track(probe)
    }

    /// Zeal's own row (docs/RESOURCES.md, "Zeal's own row"): Zeal's process and those of its
    /// descendants that are in no node's tree, read from the hub's start as run 0, at once
    /// and then on every tick with the nodes. Its CPU and I/O leave out what the nodes Zeal
    /// reaped used. Its first sample has no `cpu_cores`, since Zeal's CPU before the hub
    /// started is not one interval. `None` before the first reading, on Windows, where it is
    /// not measured, after a reader panic, and once the hub has ended.
    pub fn zeal(&self) -> watch::Receiver<Option<NodeResources>> {
        self.zeal.clone()
    }
}

/// A node on the hub before its supervisor exists ([`HubHandle::register`]). Its supervisor
/// takes [`Self::final_readings`], and [`Self::track`] then follows the supervisor's probe.
#[derive(Debug)]
pub struct Registration {
    cmds: mpsc::UnboundedSender<Track>,
    spec: watch::Receiver<NodeSpec>,
    finals: FinalReadings,
    requests: mpsc::Receiver<FinalReq>,
    ended: watch::Sender<Option<NodeResources>>,
}

impl Registration {
    /// Where the node's supervisor asks for the final reading of each run.
    pub fn final_readings(&self) -> FinalReadings {
        self.finals.clone()
    }

    /// The last sample of the node's newest run whose sample the hub withdrew (the run ended,
    /// or its reader panicked) or replaced with a newer run's, published just before that.
    /// The samples of [`Self::track`] hold only the newest, so one who reads them now and
    /// then, as the bridge's tick does every 5 s, would see a run's final reading turn into
    /// `None` within milliseconds and miss it; this keeps it. `None` until a run's sample is
    /// withdrawn; closed when the node is dropped.
    pub fn ended(&self) -> watch::Receiver<Option<NodeResources>> {
        self.ended.subscribe()
    }

    /// Samples the tree of each run `probe` names, from its spawn until the probe is `None`,
    /// and publishes the samples to the receiver it returns. That holds `None` between runs,
    /// after a reader panic until the next run, and once the platform proved unsupported. A
    /// run's final reading, asked through [`Self::final_readings`], is read at once.
    ///
    /// The node is dropped when the probe's sender closes or every receiver of its samples is
    /// gone. A hub that has ended returns a closed receiver holding `None`.
    pub fn track(
        self,
        probe: watch::Receiver<Option<TreeProbe>>,
    ) -> watch::Receiver<Option<NodeResources>> {
        let (tx, rx) = watch::channel(None);
        // A hub that has ended drops the track, and with it the sender.
        let _ = self.cmds.send(Track {
            who: Who::Node(self.spec),
            probe,
            tx,
            ended: self.ended,
            finals: Some(self.requests),
        });
        rx
    }
}

/// Where a node's supervisor asks the hub for the final reading of a run: on Linux, once the
/// run's process has exited and before it is reaped. One per node
/// ([`Registration::final_readings`]); cheap to clone.
#[derive(Clone, Debug)]
pub struct FinalReadings(mpsc::Sender<FinalReq>);

/// A request for the final reading of a run ([`FinalReadings::read`]).
#[derive(Debug)]
pub struct FinalReq {
    /// The run whose process exited.
    pub run: u64,
    /// What the run's root read and wrote until its exit, which a reading of the exited root
    /// does not give.
    pub io: Option<ExitIo>,
    /// Answered once the final reading is published, or at once when there is none to take.
    pub ack: oneshot::Sender<()>,
}

impl FinalReadings {
    /// A sender and the receiver of its requests, not tied to a hub:
    /// [`HubHandle::register`] gives the receiver to the hub, and a test can answer the
    /// requests itself.
    pub fn channel() -> (Self, mpsc::Receiver<FinalReq>) {
        let (tx, rx) = mpsc::channel(FINAL_REQUESTS);
        (Self(tx), rx)
    }

    /// Asks for the final reading of `run`, whose process exited with `io`, and waits for the
    /// answer at most `limit`. Whether it came in time: the reading is then published. A hub
    /// or a node that is gone answers false at once.
    pub async fn read(&self, run: u64, io: Option<ExitIo>, limit: Duration) -> bool {
        let (ack, acked) = oneshot::channel();
        let request = FinalReq { run, io, ack };
        tokio::time::timeout(limit, async {
            self.0.send(request).await.is_ok() && acked.await.is_ok()
        })
        .await
        .unwrap_or(false)
    }
}

/// A tree to sample.
struct Track {
    who: Who,
    probe: watch::Receiver<Option<TreeProbe>>,
    tx: watch::Sender<Option<NodeResources>>,
    /// Its runs' last samples ([`Registration::ended`]); nobody reads Zeal's.
    ended: watch::Sender<Option<NodeResources>>,
    /// The requests for its runs' final readings; `None` for Zeal's own process.
    finals: Option<mpsc::Receiver<FinalReq>>,
}

/// Whose tree a tracked entry is.
enum Who {
    /// A node, by its spec as it is now: what the hub logs about it names its current id.
    Node(watch::Receiver<NodeSpec>),
    /// Zeal's own process. Its probe never changes; its sender lives here, so the probe never
    /// closes.
    Zeal {
        _probe: watch::Sender<Option<TreeProbe>>,
    },
}

impl Who {
    fn is_zeal(&self) -> bool {
        matches!(self, Who::Zeal { .. })
    }

    /// Whose series the Recorder files it in: a node's by its id as it is now.
    fn whose(&self) -> Whose {
        match self {
            Who::Node(spec) => Whose::Node(spec.borrow().id.clone()),
            Who::Zeal { .. } => Whose::Zeal,
        }
    }

    /// The span of a line about it: a node's, built from its spec as it is now. Zeal's lines
    /// go in none, so they reach the launcher's log.
    fn span(&self) -> tracing::Span {
        match self {
            Who::Node(spec) => node_span(spec),
            Who::Zeal { .. } => tracing::Span::none(),
        }
    }

    /// Whose tree it is, in the hub's lines.
    fn tree(&self) -> &'static str {
        match self {
            Who::Node(_) => "the node's",
            Who::Zeal { .. } => "Zeal's own",
        }
    }
}

/// This platform has no reader: the hub stops.
struct Unsupported;

/// The actor's state.
struct Hub {
    reader: Arc<dyn Reader>,
    every: Duration,
    nodes: Vec<Node>,
    /// The ticks so far, which pick the ones that count the open files.
    ticks: u64,
    /// Where each node's closed runs and the memory read go, when Zeal records its history.
    recorder: Option<RecorderSender>,
    /// The memory of the samples published since the last [`RecMsg::Memory`].
    memory: Vec<MemoryReading>,
}

/// A tracked node, or Zeal's own process.
struct Node {
    who: Who,
    probe: watch::Receiver<Option<TreeProbe>>,
    tx: watch::Sender<Option<NodeResources>>,
    /// Its runs' last samples, published through [`publish`].
    ended: watch::Sender<Option<NodeResources>>,
    /// Wakes the actor for this node; armed when it is polled, and spent when it wakes.
    wake: Option<WakeFuture>,
    /// The requests for its runs' final readings, until every sender is gone.
    finals: Option<mpsc::Receiver<FinalReq>>,
    /// The run the probe names, from the probe's `Some` until it changes.
    run: Option<Run>,
    /// The fields whose refusal was logged.
    logged: Denied,
}

/// One run of a node.
struct Run {
    probe: TreeProbe,
    fold: Fold,
    /// A failed read was logged as a warning; later ones log at debug.
    warned: bool,
    /// The reader panicked on this run's tree: it is not read again.
    stopped: bool,
    /// Its final reading was asked for: no other is taken.
    closed: bool,
    /// Its final reading was folded and published.
    final_taken: bool,
    /// The Recorder was told the run is closed ([`Hub::report_closed`]): it is told once.
    reported: bool,
    /// When the read of its last folded reading started, on the hub's clock.
    read_at: Option<tokio::time::Instant>,
}

impl Run {
    fn new(probe: TreeProbe) -> Self {
        Run {
            fold: Fold::new(&probe, platform()),
            probe,
            warned: false,
            stopped: false,
            closed: false,
            final_taken: false,
            reported: false,
            read_at: None,
        }
    }
}

/// Which reading [`Hub::take`] folds.
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// At a run's start or on a tick.
    Sample,
    /// The run's final reading, with what its root's exit reported.
    Final(Option<ExitIo>),
}

/// What woke the actor for a node.
enum Wake {
    /// Its probe changed.
    Probe,
    /// Its supervisor asks for the final reading of a run.
    Final(FinalReq),
    /// Its probe's sender, or every receiver of its samples, is gone.
    Gone,
}

type WakeFuture = Pin<Box<dyn Future<Output = Wake> + Send>>;

/// Waits for a change of `probe`, or for it or `tx` to close. It owns clones, so the actor
/// keeps it across loops; a clone of `probe` starts from what the actor has seen.
fn arm(
    probe: &watch::Receiver<Option<TreeProbe>>,
    tx: &watch::Sender<Option<NodeResources>>,
) -> WakeFuture {
    let mut probe = probe.clone();
    let tx = tx.clone();
    Box::pin(async move {
        tokio::select! {
            changed = probe.changed() => match changed {
                Ok(()) => Wake::Probe,
                Err(_) => Wake::Gone,
            },
            () = tx.closed() => Wake::Gone,
        }
    })
}

/// The next node that wakes, by its index, and why.
fn next_wake(nodes: &mut [Node]) -> impl Future<Output = (usize, Wake)> + '_ {
    poll_fn(move |cx| {
        for (i, node) in nodes.iter_mut().enumerate() {
            // Before the probe, so a run that ends before the hub followed it is read once.
            if let Some(requests) = &mut node.finals {
                match requests.poll_recv(cx) {
                    Poll::Ready(Some(request)) => return Poll::Ready((i, Wake::Final(request))),
                    Poll::Ready(None) => node.finals = None,
                    Poll::Pending => {}
                }
            }
            let wake = match &mut node.wake {
                Some(wake) => wake,
                slot @ None => slot.insert(arm(&node.probe, &node.tx)),
            };
            if let Poll::Ready(why) = wake.as_mut().poll(cx) {
                node.wake = None;
                return Poll::Ready((i, why));
            }
        }
        Poll::Pending
    })
}

/// The span of a line about a node, built from its spec as it is now.
fn node_span(spec: &watch::Receiver<NodeSpec>) -> tracing::Span {
    let id = spec.borrow().id.clone();
    log_span::node_span(&id)
}

/// The pids of the processes Zeal started for the nodes: each node's run, and the run its
/// probe names now, which the actor may not have followed yet.
fn node_roots(nodes: &[Node]) -> Vec<u32> {
    nodes
        .iter()
        .filter(|node| !node.who.is_zeal())
        .flat_map(|node| {
            [
                node.run.as_ref().map(|run| run.probe.pid),
                node.probe.borrow().as_ref().map(|probe| probe.pid),
            ]
        })
        .flatten()
        .collect()
}

/// Zeal's reading as its row counts it (docs/RESOURCES.md, "Zeal's own row"), before the fold.
///
/// - Each member whose pid is in `roots`, a node's process, is dropped with its descendants:
///   the node's tree has a row of its own. The reading is in tree order, so a parent comes
///   before its children.
/// - Zeal's own process `own` loses its rollup, which holds the CPU time of every node Zeal
///   reaped. A descendant of Zeal that is no node's, such as a webview helper, is counted
///   while it lives; when it leaves, its departure finds no growth in that rollup and settles
///   as lost, as last seen: only its last interval is missed.
fn without_nodes(reading: &mut TreeReading, own: u32, roots: &[u32]) {
    let mut dropped: Vec<Identity> = Vec::new();
    reading.members.retain_mut(|member| {
        let in_node = (member.id.pid != own && roots.contains(&member.id.pid))
            || dropped
                .iter()
                .any(|parent| parent.pid == member.ppid && parent.start <= member.id.start);
        if in_node {
            dropped.push(member.id);
        } else if member.id.pid == own {
            member.cpu_rollup = 0.0;
        }
        !in_node
    });
}

/// Publishes `next` on `tx`, a node's samples. A sample of another run that it replaces, with
/// `None` or with a newer run's sample, goes on `ended` first, as that run's last
/// ([`Registration::ended`]). `None` over `None` wakes no receiver.
fn publish(
    tx: &watch::Sender<Option<NodeResources>>,
    ended: &watch::Sender<Option<NodeResources>>,
    next: Option<NodeResources>,
) {
    let last = match (&*tx.borrow(), &next) {
        (None, None) => return,
        (Some(last), next) if next.as_ref().is_none_or(|next| next.run != last.run) => {
            Some(last.clone())
        }
        _ => None,
    };
    if last.is_some() {
        ended.send_replace(last);
    }
    tx.send_replace(next);
}

/// Whether `denied` holds a field whose refusal is not in `logged` yet.
fn unlogged(denied: Denied, logged: Denied) -> bool {
    (denied.cpu && !logged.cpu)
        || (denied.memory && !logged.memory)
        || (denied.io && !logged.io)
        || (denied.descriptors && !logged.descriptors)
}

/// Runs one [`Reader::trees`] call on a blocking thread.
async fn read_trees(
    reader: &Arc<dyn Reader>,
    requests: Vec<TreeRequest>,
) -> Result<Vec<io::Result<TreeReading>>, JoinError> {
    let reader = Arc::clone(reader);
    tokio::task::spawn_blocking(move || reader.trees(&requests)).await
}

impl Node {
    /// The request for its run, if it has one that is read.
    fn request(&self, descriptors: bool) -> Option<TreeRequest> {
        let run = self.run.as_ref().filter(|run| !run.stopped)?;
        Some(TreeRequest {
            probe: run.probe.clone(),
            sticky: run.fold.sticky(),
            descriptors,
            own_process: self.who.is_zeal(),
        })
    }

    /// Whether its run's last reading was read less than `gap` before `now`.
    fn read_within(&self, gap: Duration, now: tokio::time::Instant) -> bool {
        self.run
            .as_ref()
            .and_then(|run| run.read_at)
            .is_some_and(|at| now.saturating_duration_since(at) < gap)
    }
}

impl Hub {
    async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<Track>) {
        // The first tick is one interval in: a node tracked at the start is read at once.
        let mut ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + self.every, self.every);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Cleared once every handle is gone: no node can be added then.
        let mut open = true;
        loop {
            let next = tokio::select! {
                track = cmds.recv(), if open => match track {
                    Some(Track { who, probe, tx, ended, finals }) => {
                        let i = self.nodes.len();
                        self.nodes.push(Node {
                            who,
                            probe,
                            tx,
                            ended,
                            wake: None,
                            finals,
                            run: None,
                            logged: Denied::default(),
                        });
                        self.follow(i).await
                    }
                    None => {
                        open = false;
                        Ok(())
                    }
                },
                _ = ticker.tick() => self.tick().await,
                (i, why) = next_wake(&mut self.nodes) => match why {
                    Wake::Probe => self.follow(i).await,
                    Wake::Final(request) => self.close(i, request).await,
                    Wake::Gone => {
                        self.report_closed(i, false);
                        self.nodes.swap_remove(i);
                        Ok(())
                    }
                },
            };
            if next.is_err() {
                for i in 0..self.nodes.len() {
                    self.report_closed(i, false);
                    let node = &self.nodes[i];
                    publish(&node.tx, &node.ended, None);
                }
                return;
            }
            if !open && self.nodes.is_empty() {
                return;
            }
        }
    }

    /// Follows node `i`'s probe: `None` ends its run, and a new run gets a new fold and is
    /// read at once.
    /// The run that ends is reported to the Recorder first, unless it was already.
    async fn follow(&mut self, i: usize) -> Result<(), Unsupported> {
        let probe = self.nodes[i].probe.borrow_and_update().clone();
        let current = self.nodes[i].run.as_ref().map(|run| run.probe.run);
        match probe {
            None => {
                self.report_closed(i, false);
                let node = &mut self.nodes[i];
                node.run = None;
                publish(&node.tx, &node.ended, None);
                Ok(())
            }
            Some(probe) if current == Some(probe.run) => Ok(()),
            Some(probe) => {
                self.report_closed(i, false);
                self.nodes[i].run = Some(Run::new(probe));
                self.read(&[i], true).await
            }
        }
    }

    /// Tells the Recorder, once, that node `i`'s run is closed, with its last sample: `exact`
    /// after its final reading. Zeal's own row has no runs to close.
    fn report_closed(&mut self, i: usize, exact: bool) {
        let node = &mut self.nodes[i];
        let Who::Node(spec) = &node.who else {
            return;
        };
        let Some(run) = node.run.as_mut().filter(|run| !run.reported) else {
            return;
        };
        run.reported = true;
        let Some(recorder) = &self.recorder else {
            return;
        };
        let number = run.probe.run;
        // The run's newest sample, or its last one if it was withdrawn already.
        let totals = [&node.tx, &node.ended]
            .into_iter()
            .find_map(|samples| {
                samples
                    .borrow()
                    .clone()
                    .filter(|sample| sample.run == number)
            })
            .map(Box::new);
        // A Recorder that has ended takes nothing more.
        let _ = recorder.send(RecMsg::RunClosed {
            node: spec.borrow().id.clone(),
            run: number,
            spawned_at: run.probe.spawned_at,
            totals,
            exact,
        });
    }

    /// Sends the memory of the samples published since the last call, if any.
    fn send_memory(&mut self) {
        if self.memory.is_empty() {
            return;
        }
        let memory = std::mem::take(&mut self.memory);
        if let Some(recorder) = &self.recorder {
            let _ = recorder.send(RecMsg::Memory(memory));
        }
    }

    /// Takes the final reading of node `i`'s run `request.run`, whose process has exited and is
    /// not reaped yet, then answers. A run is closed once, and only while its probe names it: a
    /// request for a run that is over, or closed, is answered without a read. The open files
    /// are not listed: an exited process holds none, and the fold keeps the last count.
    async fn close(&mut self, i: usize, request: FinalReq) -> Result<(), Unsupported> {
        let FinalReq { run, io, ack } = request;
        let result = self.read_final(i, run, io).await;
        // Before the answer, which lets the supervisor reap the run and move on.
        if self.nodes[i]
            .run
            .as_ref()
            .is_some_and(|state| state.probe.run == run && state.final_taken)
        {
            self.report_closed(i, true);
        }
        self.send_memory();
        let _ = ack.send(());
        result
    }

    async fn read_final(
        &mut self,
        i: usize,
        run: u64,
        io: Option<ExitIo>,
    ) -> Result<(), Unsupported> {
        let node = &mut self.nodes[i];
        let Some(probe) = node.probe.borrow().clone().filter(|probe| probe.run == run) else {
            return Ok(());
        };
        if node.run.as_ref().map(|run| run.probe.run) != Some(run) {
            // The run ended before the hub followed its probe: its final reading is its first.
            self.report_closed(i, false);
            self.nodes[i].run = Some(Run::new(probe));
        }
        let node = &mut self.nodes[i];
        let Some(state) = node.run.as_mut().filter(|state| !state.closed) else {
            return Ok(());
        };
        state.closed = true;
        let Some(request) = node.request(false) else {
            return Ok(());
        };
        let started = tokio::time::Instant::now();
        match read_trees(&self.reader, vec![request]).await {
            Ok(readings) => match readings.into_iter().next() {
                Some(reading) => self.take(i, Some(reading), started, Kind::Final(io)),
                None => Ok(()),
            },
            Err(_) => self.take(i, None, started, Kind::Final(io)),
        }
    }

    /// Reads every node's run on the shared tick, except a run read less than half an interval
    /// ago: a new run read at once just before the tick, or while the tick was due. Its next
    /// reading waits for the following tick, so no rate is taken over a few milliseconds.
    async fn tick(&mut self) -> Result<(), Unsupported> {
        self.ticks = self.ticks.wrapping_add(1);
        let (gap, now) = (self.every / 2, tokio::time::Instant::now());
        let due: Vec<usize> = (0..self.nodes.len())
            .filter(|&i| !self.nodes[i].read_within(gap, now))
            .collect();
        self.read(&due, self.ticks.is_multiple_of(DESCRIPTORS_EVERY))
            .await
    }

    /// Reads the runs of the nodes `due` that have one in one call, then folds and publishes
    /// each reading.
    async fn read(&mut self, due: &[usize], descriptors: bool) -> Result<(), Unsupported> {
        let (due, requests): (Vec<usize>, Vec<TreeRequest>) = due
            .iter()
            .filter_map(|&i| Some((i, self.nodes[i].request(descriptors)?)))
            .unzip();
        if requests.is_empty() {
            return Ok(());
        }
        let started = tokio::time::Instant::now();
        let trees = requests.len();
        let result = self
            .read_due(&due, requests, descriptors, started, trees)
            .await;
        self.send_memory();
        result
    }

    /// [`Self::read`]'s call for `requests`, the runs of the nodes `due`, and its folds.
    async fn read_due(
        &mut self,
        due: &[usize],
        requests: Vec<TreeRequest>,
        descriptors: bool,
        started: tokio::time::Instant,
        trees: usize,
    ) -> Result<(), Unsupported> {
        match read_trees(&self.reader, requests).await {
            Ok(readings) => {
                tracing::debug!(
                    trees,
                    ms = started.elapsed().as_secs_f64() * 1000.0,
                    "read the nodes' process trees"
                );
                for (&i, reading) in due.iter().zip(readings) {
                    self.take(i, Some(reading), started, Kind::Sample)?;
                }
            }
            // A panic in the reader is a bug, which the panic hook has logged. Each node is
            // read alone, to stop only the one whose tree it was on.
            Err(_) if due.len() > 1 => {
                for &i in due {
                    let Some(request) = self.nodes[i].request(descriptors) else {
                        continue;
                    };
                    let started = tokio::time::Instant::now();
                    match read_trees(&self.reader, vec![request]).await {
                        Ok(readings) => {
                            if let Some(reading) = readings.into_iter().next() {
                                self.take(i, Some(reading), started, Kind::Sample)?;
                            }
                        }
                        Err(_) => self.take(i, None, started, Kind::Sample)?,
                    }
                }
            }
            Err(_) => {
                for &i in due {
                    self.take(i, None, started, Kind::Sample)?;
                }
            }
        }
        Ok(())
    }

    /// Takes node `i`'s reading of its run, from a read that started at `started`: `None` when
    /// the reader panicked on its tree. A final reading less than half an interval after the
    /// run's last keeps that one's rate: over a few milliseconds the fold's rate would be a
    /// clock tick or two of CPU.
    fn take(
        &mut self,
        i: usize,
        reading: Option<io::Result<TreeReading>>,
        started: tokio::time::Instant,
        kind: Kind,
    ) -> Result<(), Unsupported> {
        let gap = self.every / 2;
        let roots = if self.nodes[i].who.is_zeal() {
            node_roots(&self.nodes)
        } else {
            Vec::new()
        };
        let node = &mut self.nodes[i];
        let Some(run) = node.run.as_mut() else {
            return Ok(());
        };
        // A read that spans a probe change belongs to a run that is over; the actor follows
        // the change next.
        if node.probe.borrow().as_ref().map(|probe| probe.run) != Some(run.probe.run) {
            return Ok(());
        }
        let zeal = node.who.is_zeal();
        match reading {
            Some(Ok(mut reading)) => {
                if zeal {
                    without_nodes(&mut reading, run.probe.pid, &roots);
                }
                if let Kind::Final(Some(io)) = kind {
                    run.fold.exit_io(&mut reading, io);
                }
                if unlogged(reading.denied, node.logged) {
                    let denied = reading.denied;
                    node.who
                        .span()
                        .in_scope(|| log_denied(&mut node.logged, denied));
                }
                let mut sample = run.fold.fold(reading);
                // No rate on Zeal's first sample: its CPU before the hub started is not one
                // interval.
                if zeal && run.read_at.is_none() {
                    sample.cpu_cores = None;
                }
                let just_read = run
                    .read_at
                    .is_some_and(|at| started.saturating_duration_since(at) < gap);
                if matches!(kind, Kind::Final(_)) && just_read {
                    sample.cpu_cores = node.tx.borrow().as_ref().and_then(|last| last.cpu_cores);
                }
                if self.recorder.is_some() {
                    self.memory.push(MemoryReading {
                        whose: node.who.whose(),
                        run: sample.run,
                        bytes: sample.memory_bytes,
                    });
                }
                publish(&node.tx, &node.ended, Some(sample));
                run.read_at = Some(started);
                run.final_taken |= matches!(kind, Kind::Final(_));
            }
            Some(Err(err)) if err.kind() == io::ErrorKind::Unsupported => {
                tracing::debug!(%err, "the nodes' resources are not read on this platform");
                return Err(Unsupported);
            }
            Some(Err(err)) => {
                let span = node.who.span();
                let _entered = span.enter();
                let tree = node.who.tree();
                if run.warned {
                    tracing::debug!(%err, run = run.probe.run, "reading {tree} process tree failed");
                } else {
                    run.warned = true;
                    tracing::warn!(
                        %err,
                        run = run.probe.run,
                        "reading {tree} process tree failed; trying again every interval"
                    );
                }
            }
            None => {
                run.stopped = true;
                publish(&node.tx, &node.ended, None);
                node.who.span().in_scope(|| {
                    if zeal {
                        tracing::warn!("the resource reader failed; Zeal's own resources are not read again");
                    } else {
                        tracing::warn!(
                            run = run.probe.run,
                            "the resource reader failed; the node's resources are not read until its next run"
                        );
                    }
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicBool, AtomicU32, Ordering},
        time::Instant,
    };

    use launcher_types::{Network, NodeId};
    use tracing::{
        Event, Level, Subscriber,
        field::{Field, Visit},
        span,
    };
    use tracing_subscriber::{
        Layer,
        layer::{Context, SubscriberExt},
        registry::LookupSpan,
    };

    use super::*;
    use crate::resources::{Identity, JobTotals, MemberReading};

    /// Long enough for any wait here; the paused clock skips it at once.
    const LIMIT: Duration = Duration::from_secs(60);

    /// The hub's interval in the tests on the paused clock.
    const EVERY: Duration = Duration::from_secs(5);

    /// One request of a `trees` call, as the reader saw it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Asked {
        pid: u32,
        run: u64,
        descriptors: bool,
    }

    fn asked(pid: u32, run: u64, descriptors: bool) -> Asked {
        Asked {
            pid,
            run,
            descriptors,
        }
    }

    type Script = dyn Fn(u32, &TreeRequest) -> io::Result<TreeReading> + Send + Sync;

    /// A reader that answers each request from a script, given the number of requests it
    /// answered before and the request. It sends each `trees` call's requests, and counts the
    /// calls in flight.
    struct Fake {
        script: Box<Script>,
        answered: AtomicU32,
        calls: mpsc::UnboundedSender<Vec<Asked>>,
        in_flight: AtomicU32,
        most_in_flight: AtomicU32,
    }

    impl Fake {
        fn new(
            script: impl Fn(u32, &TreeRequest) -> io::Result<TreeReading> + Send + Sync + 'static,
        ) -> (Arc<Self>, mpsc::UnboundedReceiver<Vec<Asked>>) {
            let (calls, rx) = mpsc::unbounded_channel();
            let fake = Arc::new(Fake {
                script: Box::new(script),
                answered: AtomicU32::new(0),
                calls,
                in_flight: AtomicU32::new(0),
                most_in_flight: AtomicU32::new(0),
            });
            (fake, rx)
        }
    }

    /// Counts a call out of flight, even when the script panics.
    struct InFlight<'a>(&'a AtomicU32);

    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Reader for Fake {
        fn tree(&self, _probe: &TreeProbe, _sticky: &[Identity]) -> io::Result<TreeReading> {
            unreachable!("the hub reads with `trees`")
        }

        fn trees(&self, requests: &[TreeRequest]) -> Vec<io::Result<TreeReading>> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_in_flight.fetch_max(now, Ordering::SeqCst);
            let _flight = InFlight(&self.in_flight);
            let _ = self.calls.send(
                requests
                    .iter()
                    .map(|request| asked(request.probe.pid, request.probe.run, request.descriptors))
                    .collect(),
            );
            requests
                .iter()
                .map(|request| {
                    let n = self.answered.fetch_add(1, Ordering::SeqCst);
                    (self.script)(n, request)
                })
                .collect()
        }
    }

    /// The root alone, `5 × (n + 1)` seconds into the run with 2 cores' worth of CPU, 1 GiB
    /// of memory, and `400 + n` open files when they are asked for.
    fn steady(n: u32, request: &TreeRequest) -> io::Result<TreeReading> {
        let probe = &request.probe;
        let secs = 5 * (u64::from(n) + 1);
        let cpu = 2.0 * secs as f64;
        Ok(TreeReading {
            at: probe.spawned_at + Duration::from_secs(secs),
            mono: probe.spawned + Duration::from_secs(secs),
            members: vec![MemberReading {
                id: Identity {
                    pid: probe.pid,
                    start: 7,
                },
                ppid: 1,
                name: "zebrad".into(),
                started_at: probe.spawned_at,
                cpu_own: cpu,
                cpu_rollup: 0.0,
                memory: Some(1 << 30),
                peak: Some(1 << 30),
                committed: None,
                read: Some(0),
                written: Some(0),
                cancelled: Some(0),
                threads: Some(68),
                descriptors: request.descriptors.then_some(400 + n),
            }],
            denied: Denied::default(),
            job: Some(JobTotals {
                cpu,
                read: 0,
                written: 0,
            }),
        })
    }

    /// A hub without Zeal's row: the fake answers only the nodes' requests.
    fn nodes_only(reader: Arc<dyn Reader>, every: Duration) -> HubHandle {
        start(reader, every, None, None)
    }

    fn probe(pid: u32, run: u64) -> TreeProbe {
        TreeProbe {
            run,
            pid,
            spawned_at: std::time::SystemTime::now(),
            spawned: Instant::now(),
            #[cfg(windows)]
            job: std::sync::Weak::new(),
        }
    }

    fn spec_named(id: &str) -> NodeSpec {
        NodeSpec {
            id: NodeId::new(id).expect("an id"),
            ..NodeSpec::first(Network::Mainnet)
        }
    }

    fn spec(id: &str) -> watch::Receiver<NodeSpec> {
        watch::channel(spec_named(id)).1
    }

    /// A tracked node: its probe's sender and the receiver of its samples.
    struct Tracked {
        probe: watch::Sender<Option<TreeProbe>>,
        rx: watch::Receiver<Option<NodeResources>>,
    }

    fn track(hub: &HubHandle, id: &str, pid: u32, run: u64) -> Tracked {
        let (probe, probe_rx) = watch::channel(Some(self::probe(pid, run)));
        let rx = hub.track(spec(id), probe_rx);
        Tracked { probe, rx }
    }

    async fn next(rx: &mut watch::Receiver<Option<NodeResources>>) -> Option<NodeResources> {
        tokio::time::timeout(LIMIT, rx.changed())
            .await
            .expect("a sample in time")
            .expect("the hub is alive");
        rx.borrow_and_update().clone()
    }

    /// The calls made so far.
    fn drain(calls: &mut mpsc::UnboundedReceiver<Vec<Asked>>) -> Vec<Vec<Asked>> {
        std::iter::from_fn(|| calls.try_recv().ok()).collect()
    }

    /// The pids each call so far read.
    fn pids(calls: &mut mpsc::UnboundedReceiver<Vec<Asked>>) -> Vec<Vec<u32>> {
        drain(calls)
            .into_iter()
            .map(|call| call.iter().map(|asked| asked.pid).collect())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn three_nodes_cost_one_trees_call_per_tick() {
        let (reader, mut calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let mut nodes = [
            track(&hub, "zebrad-mainnet", 100, 1),
            track(&hub, "zebrad-testnet", 200, 1),
            track(&hub, "zakura-mainnet", 300, 1),
        ];
        for node in &mut nodes {
            assert_eq!(next(&mut node.rx).await.expect("a sample").run, 1);
        }
        assert_eq!(
            pids(&mut calls),
            [vec![100], vec![200], vec![300]],
            "each new run is read at once"
        );
        for _ in 0..4 {
            for node in &mut nodes {
                next(&mut node.rx).await.expect("a sample");
            }
        }
        assert_eq!(pids(&mut calls), vec![vec![100, 200, 300]; 4]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_without_a_run_has_no_sample_and_is_not_read() {
        let (reader, mut calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let (_probe, probe_rx) = watch::channel(None);
        let mut rx = hub.track(spec("zebrad-mainnet"), probe_rx);
        tokio::time::sleep(EVERY * 3).await;
        assert!(!rx.has_changed().expect("the hub is alive"));
        assert_eq!(*rx.borrow_and_update(), None);
        assert!(drain(&mut calls).is_empty(), "no run, no read");
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_run_is_read_at_once_then_on_the_shared_tick() {
        let start = tokio::time::Instant::now();
        let (reader, mut calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let mut a = track(&hub, "zebrad-mainnet", 100, 1);
        next(&mut a.rx).await.expect("a sample");
        assert_eq!(start.elapsed(), Duration::ZERO, "at once");
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut b = track(&hub, "zebrad-testnet", 200, 1);
        next(&mut b.rx).await.expect("a sample");
        assert_eq!(start.elapsed(), Duration::from_secs(2), "at once");
        // Both on the hub's tick, in one call.
        next(&mut a.rx).await.expect("a sample");
        next(&mut b.rx).await.expect("a sample");
        assert_eq!(start.elapsed(), EVERY);
        tokio::time::sleep(Duration::from_secs(2)).await;
        a.probe.send_replace(Some(probe(100, 2)));
        assert_eq!(next(&mut a.rx).await.expect("a sample").run, 2);
        assert_eq!(start.elapsed(), Duration::from_secs(7), "at once");
        next(&mut a.rx).await.expect("a sample");
        assert_eq!(start.elapsed(), EVERY * 2);
        assert_eq!(
            drain(&mut calls),
            [
                vec![asked(100, 1, true)],
                vec![asked(200, 1, true)],
                vec![asked(100, 1, false), asked(200, 1, false)],
                vec![asked(100, 2, true)],
                vec![asked(100, 2, false), asked(200, 1, false)],
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_read_just_before_a_tick_waits_for_the_next_one() {
        // Read again on that tick, B's second reading would come a millisecond after its
        // first: on Linux, CPU time moves in 10 ms steps, so its rate would read 0 or cores.
        let start = tokio::time::Instant::now();
        let (reader, mut calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let mut a = track(&hub, "zebrad-mainnet", 100, 1);
        next(&mut a.rx).await.expect("a sample");
        tokio::time::sleep(EVERY - Duration::from_millis(1)).await;
        let mut b = track(&hub, "zebrad-testnet", 200, 1);
        next(&mut b.rx).await.expect("a sample");
        let first = tokio::time::Instant::now();
        next(&mut b.rx).await.expect("a sample");
        let gap = first.elapsed();
        assert!(gap >= EVERY / 2, "{gap:?} between B's first two readings");
        assert_eq!(start.elapsed(), EVERY * 2, "B joins the following tick");
        assert_eq!(
            pids(&mut calls),
            [vec![100], vec![200], vec![100], vec![100, 200]],
            "the tick a millisecond after B's first read leaves B out"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_run_starts_a_new_fold() {
        // Run 1 has used far more CPU and memory than run 2 will: a fold carried over would
        // keep run 1's totals, which never fall within a fold.
        let (reader, _calls) = Fake::new(|n, request| {
            let mut reading = steady(n, request)?;
            if request.probe.run == 1 {
                let root = &mut reading.members[0];
                root.cpu_own += 10_000.0;
                root.memory = Some(4 << 30);
                root.peak = Some(4 << 30);
                // Windows takes the job's totals.
                if let Some(job) = &mut reading.job {
                    job.cpu += 10_000.0;
                }
            }
            Ok(reading)
        });
        let hub = nodes_only(reader, EVERY);
        let mut node = track(&hub, "zebrad-mainnet", 100, 1);
        let first = next(&mut node.rx).await.expect("run 1");
        assert!(first.cpu_secs > 10_000.0);
        next(&mut node.rx).await.expect("run 1 again");
        // The run is over: `None`, then the next run from zero.
        node.probe.send_replace(None);
        assert_eq!(next(&mut node.rx).await, None);
        node.probe.send_replace(Some(probe(100, 2)));
        let second = next(&mut node.rx).await.expect("run 2");
        assert_eq!(second.run, 2);
        assert_eq!(second.cpu_secs, 30.0, "its third answer: 15 s at 2 cores");
        assert_eq!(
            second.cpu_cores,
            Some(2.0),
            "its first rate is the average since the spawn"
        );
        assert_eq!(second.peak_memory_bytes, 1 << 30);
    }

    #[tokio::test]
    async fn a_read_that_spans_a_probe_change_is_dropped() {
        let reading = Arc::new(AtomicBool::new(false));
        let hold = Arc::new(AtomicBool::new(true));
        let (reader, mut calls) = Fake::new({
            let (reading, hold) = (Arc::clone(&reading), Arc::clone(&hold));
            move |n, request| {
                if request.probe.run == 1 {
                    reading.store(true, Ordering::SeqCst);
                    while hold.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                steady(n, request)
            }
        });
        // No tick in the test's time: only the reads of new runs.
        let hub = nodes_only(reader, Duration::from_secs(3600));
        let mut node = track(&hub, "zebrad-mainnet", 100, 1);
        tokio::time::timeout(LIMIT, async {
            while !reading.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("run 1 is being read");
        node.probe.send_replace(Some(probe(100, 2)));
        hold.store(false, Ordering::SeqCst);
        let sample = next(&mut node.rx).await.expect("a sample");
        assert_eq!(
            sample.run, 2,
            "run 1's reading finished after its run ended"
        );
        assert_eq!(
            drain(&mut calls),
            [vec![asked(100, 1, true)], vec![asked(100, 2, true)]]
        );
    }

    #[tokio::test]
    async fn a_slow_reader_does_not_pile_up_reads() {
        let (reader, _calls) = Fake::new(|n, request| {
            std::thread::sleep(Duration::from_millis(40));
            steady(n, request)
        });
        let hub = nodes_only(reader.clone(), Duration::from_millis(5));
        let _nodes = [
            track(&hub, "zebrad-mainnet", 100, 1),
            track(&hub, "zebrad-testnet", 200, 1),
        ];
        tokio::time::sleep(Duration::from_millis(400)).await;
        let answered = reader.answered.load(Ordering::SeqCst);
        assert_eq!(
            reader.most_in_flight.load(Ordering::SeqCst),
            1,
            "one read at a time"
        );
        // 40 ms per tree: at most 10 trees in 400 ms, whatever the 5 ms ticks asked.
        assert!((3..=11).contains(&answered), "{answered} trees read");
    }

    #[tokio::test(start_paused = true)]
    async fn errors_do_not_end_sampling_and_a_panic_waits_for_the_next_run() {
        // Node A's first run: 3 failed reads, one that succeeds, then a panic on every read.
        let a_reads = Arc::new(AtomicU32::new(0));
        let (reader, mut calls) = Fake::new({
            let a_reads = Arc::clone(&a_reads);
            move |n, request| {
                if (request.probe.pid, request.probe.run) == (100, 1) {
                    match a_reads.fetch_add(1, Ordering::SeqCst) {
                        0..3 => return Err(io::Error::other("malformed /proc text")),
                        3 => {}
                        _ => panic!("a reader bug"),
                    }
                }
                steady(n, request)
            }
        });
        let hub = nodes_only(reader, EVERY);
        let mut a = track(&hub, "zebrad-mainnet", 100, 1);
        let mut b = track(&hub, "zebrad-testnet", 200, 1);
        let sample = next(&mut a.rx).await.expect("a sample after the errors");
        assert_eq!(sample.run, 1);
        // B was read in the same call.
        b.rx.mark_unchanged();
        // The panic withdraws A's sample, and A is not read again in this run. Each node is
        // read alone to find whose tree the reader panicked on, so B keeps its sample.
        assert_eq!(next(&mut a.rx).await, None);
        let b_alone = next(&mut b.rx).await.expect("B, read alone");
        assert_eq!(
            pids(&mut calls)[5..],
            [vec![100, 200], vec![100], vec![200]],
            "the call that panicked, then each node alone"
        );
        for _ in 0..2 {
            let later = next(&mut b.rx).await.expect("B is still read");
            assert!(later.cpu_secs > b_alone.cpu_secs);
        }
        assert_eq!(pids(&mut calls), [vec![200], vec![200]]);
        assert!(a.rx.borrow().is_none());
        a.probe.send_replace(Some(probe(100, 2)));
        let sample = next(&mut a.rx).await.expect("the next run is read");
        assert_eq!(sample.run, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unsupported_platform_stops_sampling() {
        let (reader, mut calls) =
            Fake::new(|_, _| Err(io::Error::from(io::ErrorKind::Unsupported)));
        let hub = nodes_only(reader, EVERY);
        let mut nodes = [
            track(&hub, "zebrad-mainnet", 100, 1),
            track(&hub, "zebrad-testnet", 200, 1),
        ];
        for node in &mut nodes {
            tokio::time::timeout(LIMIT, async { while node.rx.changed().await.is_ok() {} })
                .await
                .expect("the node's samples ended");
            assert_eq!(*node.rx.borrow(), None);
        }
        assert_eq!(pids(&mut calls), [vec![100]], "one read, then none");
        let late = track(&hub, "zakura-mainnet", 300, 1);
        assert!(late.rx.has_changed().is_err(), "the hub has ended");
        assert_eq!(*late.rx.borrow(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn descriptors_are_listed_every_sixth_tick_and_kept_between() {
        let (reader, mut calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let mut node = track(&hub, "zebrad-mainnet", 100, 1);
        let mut counts = Vec::new();
        for _ in 0..=2 * DESCRIPTORS_EVERY {
            counts.push(next(&mut node.rx).await.expect("a sample").descriptors);
        }
        let listed: Vec<bool> = drain(&mut calls)
            .iter()
            .map(|call| call[0].descriptors)
            .collect();
        // At once, then ticks 1 to 12: ticks 6 and 12 list the fd folders.
        let mut expected = vec![true];
        expected.extend(
            (1..=2 * DESCRIPTORS_EVERY).map(|tick: u64| tick.is_multiple_of(DESCRIPTORS_EVERY)),
        );
        assert_eq!(listed, expected);
        let kept = |count| vec![Some(count); 5];
        assert_eq!(
            counts,
            [
                vec![Some(400)],
                kept(400),
                vec![Some(406)],
                kept(406),
                vec![Some(412)]
            ]
            .concat()
        );
    }

    /// Windows is left out: there the fold takes the job's totals, not the root's.
    #[cfg(not(windows))]
    #[tokio::test(start_paused = true)]
    async fn a_final_request_is_read_at_once_with_the_exit_io_before_its_answer() {
        // The root is read alive until it exits, then as a zombie: its `io` is root's to read,
        // and it holds no memory. It used 3 s of CPU more than `steady` gives by then.
        let zombie = Arc::new(AtomicBool::new(false));
        let (reader, mut calls) = Fake::new({
            let zombie = Arc::clone(&zombie);
            move |n, request| {
                let mut reading = steady(n, request)?;
                let root = &mut reading.members[0];
                if !zombie.load(Ordering::SeqCst) {
                    root.written = Some(1_000);
                    root.cancelled = Some(200);
                } else {
                    root.cpu_own += 3.0;
                    root.read = None;
                    root.written = None;
                    root.cancelled = None;
                    root.memory = Some(0);
                }
                Ok(reading)
            }
        });
        let hub = nodes_only(reader, EVERY);
        let registration = hub.register(spec("zebrad-mainnet"));
        let finals = registration.final_readings();
        let (probe_tx, probe_rx) = watch::channel(Some(probe(100, 1)));
        let mut rx = registration.track(probe_rx);
        let first = next(&mut rx).await.expect("run 1, read at once");
        let io = ExitIo {
            read: 5_000,
            written: 9_200,
        };
        zombie.store(true, Ordering::SeqCst);
        assert!(finals.read(1, Some(io), LIMIT).await, "answered");
        zombie.store(false, Ordering::SeqCst);
        let last = rx
            .borrow_and_update()
            .clone()
            .expect("published before the answer");
        assert_eq!(
            last.cpu_secs, 23.0,
            "the zombie's times: 10 s at 2 cores, and 3 s"
        );
        assert_eq!(last.read_bytes, Some(5_000));
        assert_eq!(
            last.written_bytes,
            Some(9_000),
            "net of the 200 B cancelled by the last reading"
        );
        assert_eq!(last.memory_bytes, 0);
        assert_eq!(
            last.cpu_cores, first.cpu_cores,
            "read right after run 1's first reading: no rate over no time"
        );
        // Once per run, and only for the run the probe names.
        assert!(finals.read(1, Some(io), LIMIT).await);
        assert!(finals.read(2, Some(io), LIMIT).await);
        assert!(!rx.has_changed().expect("the hub is alive"));
        assert_eq!(
            drain(&mut calls),
            [vec![asked(100, 1, true)], vec![asked(100, 1, false)]]
        );
        // A closed run is still read on the tick, for what outlives its root.
        next(&mut rx).await.expect("the tick");
        assert_eq!(pids(&mut calls), [vec![100]]);

        // Run 2 ends 3 s after its first reading: its final rate is over those 3 s, at the
        // zebrad-time of `steady`: 5 s apart.
        probe_tx.send_replace(Some(probe(100, 2)));
        let first = next(&mut rx).await.expect("run 2, read at once");
        tokio::time::sleep(Duration::from_secs(3)).await;
        zombie.store(true, Ordering::SeqCst);
        assert!(finals.read(2, None, LIMIT).await);
        let last = rx
            .borrow_and_update()
            .clone()
            .expect("run 2's final reading");
        assert_eq!(last.run, 2);
        assert_eq!(last.cpu_cores, Some((last.cpu_secs - first.cpu_secs) / 5.0));
        assert_eq!(last.written_bytes, first.written_bytes, "no exit I/O: kept");
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_ends_before_the_hub_follows_it_is_read_once() {
        let (reader, mut calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let registration = hub.register(spec("zebrad-mainnet"));
        let finals = registration.final_readings();
        let (probe_tx, probe_rx) = watch::channel(None);
        let mut rx = registration.track(probe_rx);
        // The hub takes the track, and finds no run.
        tokio::time::sleep(Duration::from_millis(1)).await;
        // The run starts and ends before the hub wakes: the request comes with the new probe.
        probe_tx.send_replace(Some(probe(100, 1)));
        assert!(finals.read(1, None, LIMIT).await);
        let sample = rx.borrow_and_update().clone().expect("its final reading");
        assert_eq!(sample.run, 1);
        assert_eq!(
            drain(&mut calls),
            [vec![asked(100, 1, false)]],
            "one read: the final one"
        );
    }

    /// One who reads the samples now and then, as the bridge's tick does, finds a run's final
    /// reading already turned into `None`: the hub keeps the run's last sample.
    #[tokio::test(start_paused = true)]
    async fn a_runs_last_sample_is_kept_when_it_is_withdrawn_or_replaced() {
        let (reader, _calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let registration = hub.register(spec("zebrad-mainnet"));
        let finals = registration.final_readings();
        let mut ended = registration.ended();
        let (probe_tx, probe_rx) = watch::channel(Some(probe(100, 1)));
        let mut rx = registration.track(probe_rx);
        next(&mut rx).await.expect("run 1, read at once");
        next(&mut rx).await.expect("run 1 on the tick");
        assert_eq!(*ended.borrow_and_update(), None, "no run ended yet");

        // The final reading, then the supervisor finalizes the run.
        assert!(finals.read(1, None, LIMIT).await, "answered");
        let last = rx.borrow_and_update().clone().expect("the final reading");
        assert!(
            !ended.has_changed().expect("the node is tracked"),
            "a sample of the run going on is not its last"
        );
        probe_tx.send_replace(None);
        assert_eq!(next(&mut rx).await, None);
        assert!(ended.has_changed().expect("the node is tracked"));
        assert_eq!(
            *ended.borrow_and_update(),
            Some(last),
            "the final reading is run 1's last"
        );

        // A run replaced by the next before the hub followed its end: the next run's first
        // sample replaces its last, which is kept.
        probe_tx.send_replace(Some(probe(100, 2)));
        next(&mut rx).await.expect("run 2, read at once");
        let last = rx.borrow().clone();
        probe_tx.send_replace(Some(probe(100, 3)));
        assert_eq!(next(&mut rx).await.expect("run 3").run, 3);
        assert_eq!(*ended.borrow_and_update(), last, "run 2's last");

        // Gone with the node.
        drop(probe_tx);
        tokio::time::timeout(LIMIT, ended.changed())
            .await
            .expect("closed in time")
            .expect_err("closed with the node");
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_whose_probe_closes_is_dropped() {
        let (reader, mut calls) = Fake::new(steady);
        let hub = nodes_only(reader, EVERY);
        let a = track(&hub, "zebrad-mainnet", 100, 1);
        let mut b = track(&hub, "zebrad-testnet", 200, 1);
        next(&mut b.rx).await.expect("a sample");
        let Tracked {
            probe: a_probe,
            rx: mut a_rx,
        } = a;
        drop(a_probe);
        tokio::time::timeout(LIMIT, async { while a_rx.changed().await.is_ok() {} })
            .await
            .expect("A's samples end with its probe");
        next(&mut b.rx).await.expect("B is still read");
        assert_eq!(pids(&mut calls), [vec![100], vec![200], vec![200]]);
        // Every receiver of B's samples is gone: B is dropped too, and nothing is read.
        let Tracked {
            probe: _b_probe,
            rx,
        } = b;
        drop(rx);
        tokio::time::sleep(EVERY * 4).await;
        assert!(drain(&mut calls).is_empty(), "no node is read");
    }

    /// A member of a crafted reading: `pid`, started at `start`, under `ppid`.
    fn member(pid: u32, ppid: u32, start: u64, cpu_own: f64, cpu_rollup: f64) -> MemberReading {
        MemberReading {
            id: Identity { pid, start },
            ppid,
            name: format!("p{pid}"),
            started_at: std::time::UNIX_EPOCH,
            cpu_own,
            cpu_rollup,
            memory: Some(1 << 20),
            peak: Some(1 << 20),
            committed: None,
            read: Some(0),
            written: Some(0),
            cancelled: Some(0),
            threads: Some(1),
            descriptors: None,
        }
    }

    #[test]
    fn zeals_row_drops_node_subtrees_and_their_rollup() {
        // Zeal (10) runs a webview helper (20, with a child of its own) and two nodes (100 and
        // 300). Node 100 has a child and a grandchild; 300 has none. 50 names 100 as its
        // parent but started before it: a link to a reused pid, not node 100's child.
        let mut reading = TreeReading {
            at: std::time::UNIX_EPOCH,
            mono: Instant::now(),
            members: vec![
                // Its rollup holds the CPU time of the node runs Zeal reaped.
                member(10, 1, 100, 5.0, 3000.0),
                member(20, 10, 150, 1.0, 2.0),
                member(21, 20, 160, 0.5, 0.0),
                member(100, 10, 200, 40.0, 7.0),
                member(101, 100, 210, 4.0, 0.0),
                member(102, 101, 220, 0.4, 0.0),
                member(300, 10, 400, 60.0, 0.0),
                member(50, 100, 190, 0.1, 0.0),
            ],
            denied: Denied::default(),
            job: None,
        };
        // 999 is a node whose process is not in Zeal's tree.
        without_nodes(&mut reading, 10, &[100, 300, 999]);
        let kept: Vec<(u32, f64)> = reading
            .members
            .iter()
            .map(|member| (member.id.pid, member.cpu_rollup))
            .collect();
        assert_eq!(
            kept,
            [(10, 0.0), (20, 2.0), (21, 0.0), (50, 0.0)],
            "the nodes' trees are gone, and only Zeal's own rollup is zeroed"
        );
        // A reading with no node in it loses only Zeal's rollup.
        let mut alone = TreeReading {
            members: vec![
                member(10, 1, 100, 5.0, 3000.0),
                member(20, 10, 150, 1.0, 2.0),
            ],
            ..reading
        };
        without_nodes(&mut alone, 10, &[]);
        assert_eq!(alone.members[0].cpu_rollup, 0.0);
        assert_eq!(alone.members[1].cpu_rollup, 2.0);
    }

    /// Windows is left out: Zeal's row is never read there (`own_probe`), and the fold takes
    /// the job's totals, not the members'.
    #[cfg(not(windows))]
    #[tokio::test(start_paused = true)]
    async fn zeals_row_is_read_with_the_nodes_and_its_first_sample_has_no_rate() {
        // Zeal (pid 10) at half a core, with a webview helper (20), and a rollup that grows by
        // 1,000 s a read: the node runs it reaped. From its second read on, node 100's process
        // and its child are in its tree too: the node started after the hub.
        let zeal_reads = Arc::new(AtomicU32::new(0));
        let (reader, mut calls) = Fake::new({
            let zeal_reads = Arc::clone(&zeal_reads);
            move |n, request| {
                if !request.own_process {
                    return steady(n, request);
                }
                let k = zeal_reads.fetch_add(1, Ordering::SeqCst);
                let secs = 5 * k;
                let mut reading = steady(0, request)?;
                reading.mono = request.probe.spawned + Duration::from_secs(u64::from(secs));
                reading.members = vec![
                    MemberReading {
                        cpu_own: 100.0 + 0.5 * f64::from(secs),
                        cpu_rollup: 1000.0 * f64::from(k + 1),
                        ..member(10, 1, 7, 0.0, 0.0)
                    },
                    member(20, 10, 8, 1.0, 0.0),
                ];
                if k > 0 {
                    reading
                        .members
                        .extend([member(100, 10, 9, 50.0, 0.0), member(101, 100, 9, 5.0, 0.0)]);
                }
                Ok(reading)
            }
        });
        let hub = start(reader, EVERY, Some(probe(10, 0)), None);
        let mut zeal = hub.zeal();
        let first = next(&mut zeal).await.expect("Zeal's first sample");
        assert_eq!(first.run, 0);
        assert_eq!(first.cpu_cores, None, "no interval before the hub's start");
        assert_eq!(
            first.cpu_secs, 101.0,
            "Zeal and its helper, no node, no rollup"
        );
        let members: Vec<u32> = first.members.iter().map(|member| member.pid).collect();
        assert_eq!(members, [10, 20]);
        let mut node = track(&hub, "zebrad-mainnet", 100, 1);
        next(&mut node.rx).await.expect("the node's first sample");
        let second = next(&mut zeal).await.expect("Zeal's second sample");
        assert_eq!(second.cpu_secs, 103.5);
        assert_eq!(second.cpu_cores, Some(0.5));
        assert_eq!(second.processes, 2);
        assert_eq!(
            pids(&mut calls),
            [vec![10], vec![100], vec![10, 100]],
            "Zeal at once, then on the shared tick with the node"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_hub_without_zeals_row_closes_it() {
        // Without Zeal's row, as on Windows, the row is `None` and its receiver closed.
        let (reader, _calls) = Fake::new(steady);
        let blind = nodes_only(reader, EVERY);
        assert!(blind.zeal().has_changed().is_err());
        assert_eq!(*blind.zeal().borrow(), None);
    }

    /// Sends, for each warning, the `node` of the innermost span that has one.
    struct WarningNodes(mpsc::UnboundedSender<Option<String>>);

    /// A span's `node` field.
    struct NodeField(String);

    #[derive(Default)]
    struct NodeVisitor(Option<String>);

    impl Visit for NodeVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "node" {
                self.0 = Some(format!("{value:?}"));
            }
        }
    }

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for WarningNodes {
        fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
            let mut node = NodeVisitor::default();
            attrs.record(&mut node);
            if let (Some(node), Some(span)) = (node.0, ctx.span(id)) {
                span.extensions_mut().insert(NodeField(node));
            }
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            if *event.metadata().level() != Level::WARN {
                return;
            }
            let node = ctx.event_scope(event).and_then(|mut scope| {
                scope.find_map(|span| span.extensions().get::<NodeField>().map(|n| n.0.clone()))
            });
            let _ = self.0.send(node);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_hubs_warnings_name_the_nodes_current_id() {
        // A first run renames its node when it moves the network (bugs-deferred row 21): the
        // hub's lines about the node must carry the id it has when they are logged.
        let (tx, mut warnings) = mpsc::unbounded_channel();
        let _default =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(WarningNodes(tx)));
        let (reader, _calls) = Fake::new(|_, _| Err(io::Error::other("malformed /proc text")));
        // Started in another node's span: the hub's lines still name their own node.
        let hub = tracing::info_span!("node", node = "zakura-mainnet")
            .in_scope(|| nodes_only(reader, EVERY));
        let (spec_tx, spec_rx) = watch::channel(spec_named("zebrad-mainnet"));
        let (probe_tx, probe_rx) = watch::channel(None);
        let _rx = hub.track(spec_rx, probe_rx);
        let mut runs = 0;
        assert_eq!(
            warning_of_a_new_run(&probe_tx, &mut runs, &mut warnings).await,
            Some("zebrad-mainnet".to_owned())
        );
        spec_tx.send_replace(spec_named("zebrad-testnet"));
        assert_eq!(
            warning_of_a_new_run(&probe_tx, &mut runs, &mut warnings).await,
            Some("zebrad-testnet".to_owned())
        );
    }

    /// Starts a new run, whose first read fails and warns, and returns the node that warning
    /// names. Other tests log from the same callsites on other threads, and one that registers
    /// a callsite while this test's subscriber is being set can leave the callsite's cached
    /// interest without it: its line is lost, or comes outside any span. So the cache is
    /// rebuilt and up to 3 runs are tried. A line logged outside the node's span fails all 3.
    async fn warning_of_a_new_run(
        probe: &watch::Sender<Option<TreeProbe>>,
        runs: &mut u64,
        warnings: &mut mpsc::UnboundedReceiver<Option<String>>,
    ) -> Option<String> {
        let mut node = None;
        for _ in 0..3 {
            tracing::callsite::rebuild_interest_cache();
            *runs += 1;
            probe.send_replace(Some(self::probe(100, *runs)));
            // The paused clock moves only once the read has ended and the hub has logged.
            if let Ok(seen) = tokio::time::timeout(Duration::from_secs(1), warnings.recv()).await {
                node = seen.expect("the layer is alive");
                if node.is_some() {
                    break;
                }
            }
        }
        node
    }
}
