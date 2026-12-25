//! Perf probing (docs/PERF.md, "The plan" to "The monitor while a node is probed"): the
//! [`ProbeSet`]s, the prober each probed node's Monitor runs, and what it sees ([`ProbeTip`],
//! [`Sighting`]). [`tracker`] turns the sightings into records, which [`summary`] sums.

pub mod summary;
pub mod tracker;

pub use launcher_types::perf::stats;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{NodeId, Phase, RpcProblemKind, at_tip};
use tokio::{
    sync::{Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::{Instant, MissedTickBehavior},
};

use crate::{
    alerts::{NodeObs, rules::fresh},
    monitor::METHOD_NOT_FOUND,
    rpc::{BestBlock, BlockSummary, RpcClient, RpcError, hash_hex},
};

/// How long a probe may take: M3's tip timeout.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a `getblock` may take.
pub const GETBLOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// How many sightings the Alerts task's queue holds.
pub const SIGHTINGS: usize = 256;
/// The longest a prober whose probes succeed lets its [`ProbeTip`]'s receivers sleep.
pub const WAKE_EVERY: Duration = Duration::from_secs(10);
/// How many `getblock` calls one node has in flight at most.
const GETBLOCKS: usize = 2;
/// The longest round trip of a timed probe.
const TIMED_RTT: Duration = Duration::from_millis(100);
/// The latest after its tick a timed probe is sent.
const TIMED_LATE: Duration = Duration::from_millis(50);
/// How much the wall-clock and monotonic gaps between two timed probes may differ.
const CLOCK_SLIP: Duration = Duration::from_millis(500);
/// The shortest tick: a grid of zero ticks has no tick to wait for.
const MIN_TICK: Duration = Duration::from_millis(10);
/// The most ticks a prober waits after failed probes ([`backoff`]): about a minute on the 1 s grid.
pub const MAX_BACKOFF: u32 = 64;
/// The failed probes in a row after which the next waits [`MAX_BACKOFF`] ticks: 6, about a minute
/// in on the 1 s grid. The prober wakes the [`ProbeTip`]'s receivers when its probes reach it,
/// and the Monitor warns, once per run, of probes that fail this many times in a row, whatever
/// the failure.
pub const KEPT_FAILING: u32 = MAX_BACKOFF.ilog2();
/// The most characters of a failure's text a [`ProbeFailure`] keeps: a node's error message, or
/// the JSON error of an answer Zeal cannot read, can quote up to a whole answer (1 MiB).
const MAX_MESSAGE: usize = 200;

/// What a network's probers do. Alerts publishes one per network and is its only writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfPlan {
    /// Whether the network is measured.
    pub measure: bool,
    /// The nodes probed.
    pub probe: Arc<BTreeSet<NodeId>>,
}

impl PerfPlan {
    /// Measuring nothing.
    pub fn off() -> Self {
        PerfPlan {
            measure: false,
            probe: Arc::default(),
        }
    }

    /// Whether `node` is probed.
    pub fn probes(&self, node: &NodeId) -> bool {
        self.measure && self.probe.contains(node)
    }
}

/// The grid every prober of this Zeal probes on, and the Alerts task numbers the sightings by:
/// one for both networks, fixed while Zeal runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    /// The time between two probes of a node.
    pub tick: Duration,
    /// The grid's start.
    pub epoch: Instant,
}

impl Grid {
    /// A grid of `tick` from now.
    pub fn new(tick: Duration) -> Self {
        Grid {
            tick,
            epoch: Instant::now(),
        }
    }

    /// The tick of the grid `at` falls in.
    pub fn tick_at(&self, at: Instant) -> u64 {
        grid(self.epoch, self.tick.max(MIN_TICK), at).0
    }
}

/// What every node's Monitor needs to probe it: the grid, each network's plan
/// ([`tracker::index`]), the Alerts task's queue, its drop counter and the wall clock in Unix
/// ms.
#[derive(Clone, Debug)]
pub struct PerfLink {
    pub grid: Grid,
    pub plans: [watch::Receiver<PerfPlan>; 2],
    pub sightings: mpsc::Sender<Sighting>,
    pub dropped: Arc<AtomicU64>,
    pub wall: fn() -> u64,
}

/// The Alerts task's end of [`PerfLink`].
#[derive(Debug)]
pub struct PerfEnds {
    pub grid: Grid,
    pub plans: [watch::Sender<PerfPlan>; 2],
    pub sightings: mpsc::Receiver<Sighting>,
    pub dropped: Arc<AtomicU64>,
}

/// Both ends, the plans measuring nothing, on a 1 s grid from now.
pub fn link() -> (PerfLink, PerfEnds) {
    link_on(Grid::new(Duration::from_secs(1)))
}

/// Both ends on `grid`, the plans measuring nothing.
pub fn link_on(grid: Grid) -> (PerfLink, PerfEnds) {
    let (mainnet, mainnet_rx) = watch::channel(PerfPlan::off());
    let (testnet, testnet_rx) = watch::channel(PerfPlan::off());
    let (sightings, received) = mpsc::channel(SIGHTINGS);
    let dropped = Arc::<AtomicU64>::default();
    let link = PerfLink {
        grid,
        plans: [mainnet_rx, testnet_rx],
        sightings,
        dropped: dropped.clone(),
        wall: wall_ms,
    };
    let ends = PerfEnds {
        grid,
        plans: [mainnet, testnet],
        sightings: received,
        dropped,
    };
    (link, ends)
}

/// A network's probe set (docs/PERF.md, "The probe set"), which the Alerts task steps each tick.
#[derive(Clone, Debug, Default)]
pub struct ProbeSet(BTreeMap<NodeId, Streak>);

#[derive(Clone, Debug, Default)]
struct Streak {
    run: u64,
    good: u8,
    bad: u8,
    /// The tick it entered the set at.
    since: Option<u64>,
}

impl ProbeSet {
    /// One tick, at `tick` of the grid, over one network's `nodes` as the rules see them at
    /// `wall` (Unix seconds).
    pub fn step(&mut self, nodes: &[&NodeObs], wall: u64, tick: u64) {
        let running = |node: &NodeObs| node.phase == Phase::Running;
        let tips = nodes
            .iter()
            .filter(|n| running(n))
            .filter_map(|n| fresh(n, wall));
        let top = tips.map(|stats| stats.height).max().unwrap_or(0);
        self.0
            .retain(|id, _| nodes.iter().any(|node| node.id == *id));
        for node in nodes {
            let streak = self.0.entry(node.id.clone()).or_default();
            if !running(node) || streak.run != node.run {
                *streak = Streak {
                    run: node.run,
                    ..Streak::default()
                };
            }
            let stats = fresh(node, wall).filter(|_| running(node));
            let synced = |s: &launcher_types::NodeStats| {
                (s.ready).unwrap_or_else(|| {
                    at_tip(s.height, s.estimated_height, s.verification_progress)
                })
            };
            let ready = stats.is_some_and(synced);
            let height = stats.map_or(0, |stats| stats.height);
            let good = ready && height.saturating_add(2) >= top;
            let bad = !ready || height.saturating_add(6) < top;
            streak.good = if good {
                streak.good.saturating_add(1)
            } else {
                0
            };
            streak.bad = if bad { streak.bad.saturating_add(1) } else { 0 };
            if streak.since.is_none() && streak.good >= 2 {
                streak.since = Some(tick);
            }
            if !running(node) || streak.bad >= 3 {
                streak.since = None;
            }
        }
    }

    /// The nodes in the set, with the tick each entered at.
    pub fn members(&self) -> impl Iterator<Item = (&NodeId, u64)> {
        (self.0.iter()).filter_map(|(id, streak)| streak.since.map(|since| (id, since)))
    }
}

/// The wall clock in Unix ms; 0 before 1970.
pub fn wall_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// What a node's prober last saw (docs/PERF.md, "The prober"): one per node, kept across its
/// probers, each its only writer. Its counters change silently.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeTip {
    /// The last answer's.
    pub hash: [u8; 32],
    /// The `getblock` of `hash` ended, or was skipped.
    pub block_done: bool,
    /// The last probe failed, and how.
    pub failing: Option<ProbeFailure>,
    /// The node answered `-32601`: it has no `getbestblockheightandhash`, and is not probed.
    pub unsupported: bool,
    pub counts: ProbeCounts,
}

impl ProbeTip {
    /// Whether the node's probes tell nothing to compare: it has no
    /// `getbestblockheightandhash`, or they failed [`KEPT_FAILING`] times in a row.
    pub fn tells_nothing(&self) -> bool {
        let kept_failing = (self.failing.as_ref()).is_some_and(|f| f.in_a_row >= KEPT_FAILING);
        self.unsupported || kept_failing
    }
}

/// A failed probe, which the Monitor logs and shows nowhere else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeFailure {
    pub kind: RpcProblemKind,
    /// What failed, as printable ASCII, cut to [`MAX_MESSAGE`] characters.
    pub message: String,
    /// The probes that failed in a row, this one included: [`KEPT_FAILING`] or more once they
    /// have backed off to [`MAX_BACKOFF`].
    pub in_a_row: u32,
}

/// A node's probes since Zeal started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeCounts {
    pub ok: u64,
    pub errors: u64,
    pub timeouts: u64,
    /// The round trips of the `ok` probes, summed, in µs.
    pub rtt_us: u64,
}

/// A new block a node showed, sent to Alerts once its `getblock` ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sighting {
    pub node: NodeId,
    /// The supervisor's run (`Status::run`).
    pub run: u64,
    /// The tick of the probe that saw it.
    pub tick: u64,
    /// The wall clock when the probe was sent, in Unix ms.
    pub wall_ms: u64,
    /// The probe's tick is the block's time on this node (docs/PERF.md, "Timed").
    pub timed: bool,
    pub height: u32,
    pub hash: [u8; 32],
    pub block: Result<BlockFacts, RpcFail>,
}

/// What `getblock <hash> 1` said of a block, and how long it took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockFacts {
    pub size: Option<u32>,
    pub tx: Option<u32>,
    pub prev: Option<[u8; 32]>,
    pub getblock_us: u32,
}

/// Why a block has no [`BlockFacts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcFail {
    Error,
    Timeout,
    /// Two `getblock` calls were in flight already.
    Skipped,
}

/// What a prober asks a node: its [`RpcClient`], or a test's script.
pub trait Probe: Clone + Send + Sync + 'static {
    /// `getbestblockheightandhash`, within `timeout`.
    fn tip(&self, timeout: Duration) -> impl Future<Output = Result<BestBlock, RpcError>> + Send;
    /// `getblock <hash> 1`, within `timeout`.
    fn block(
        &self,
        hash: [u8; 32],
        timeout: Duration,
    ) -> impl Future<Output = Result<BlockSummary, RpcError>> + Send;
}

impl Probe for RpcClient {
    fn tip(&self, timeout: Duration) -> impl Future<Output = Result<BestBlock, RpcError>> + Send {
        self.call_timeout("getbestblockheightandhash", serde_json::json!([]), timeout)
    }

    fn block(
        &self,
        hash: [u8; 32],
        timeout: Duration,
    ) -> impl Future<Output = Result<BlockSummary, RpcError>> + Send {
        self.call_timeout("getblock", serde_json::json!([hash_hex(&hash), 1]), timeout)
    }
}

/// One prober's node and run, and where it reports, on its link's grid.
#[derive(Debug)]
pub struct ProberConfig<P> {
    pub rpc: P,
    pub node: NodeId,
    pub run: u64,
    pub link: PerfLink,
    pub tip: Arc<watch::Sender<ProbeTip>>,
}

/// A running prober, stopped when dropped, its `getblock` calls with it.
#[derive(Debug)]
pub struct Prober(JoinHandle<()>);

impl Drop for Prober {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts a prober, first clearing what an earlier one saw of the node's failures, silently.
/// Must be called inside a Tokio runtime.
pub fn spawn<P: Probe>(config: ProberConfig<P>) -> Prober {
    config.tip.send_if_modified(|tip| {
        (tip.failing, tip.unsupported) = (None, false);
        false
    });
    Prober(tokio::spawn(probe(config)))
}

/// The prober: one probe a tick, awaited before the next tick, until the node answers that it
/// has no such method. After failed probes it waits longer ([`backoff`]).
async fn probe<P: Probe>(config: ProberConfig<P>) {
    let tick = config.link.grid.tick.max(MIN_TICK);
    let epoch = config.link.grid.epoch;
    let mut ticks = tokio::time::interval_at(first_tick(epoch, tick, Instant::now()), tick);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let getblocks = Arc::new(Semaphore::new(GETBLOCKS));
    let mut calls = JoinSet::new();
    // The last probe sent on time and answered fast, its tick, monotonic and wall times; the
    // last hash seen.
    let (mut clean, mut seen): (Option<(u64, Instant, u64)>, _) = (None, None);
    let mut woke = Instant::now();
    // The probes failed in a row.
    let mut failures = 0u32;
    loop {
        ticks.tick().await;
        while calls.try_join_next().is_some() {}
        let (sent, wall_ms) = (Instant::now(), (config.link.wall)());
        let (k, late) = grid(epoch, tick, sent);
        let answer = tokio::time::timeout(PROBE_TIMEOUT, config.rpc.tip(PROBE_TIMEOUT)).await;
        let rtt = sent.elapsed();
        let due = woke.elapsed() >= WAKE_EVERY;
        let best = match answer {
            Ok(Ok(best)) => best,
            Ok(Err(RpcError::Rpc {
                code: METHOD_NOT_FOUND,
                ..
            })) => {
                config.tip.send_modify(|tip| tip.unsupported = true);
                return;
            }
            failed => {
                clean = None;
                let (kind, message) = match failed {
                    Ok(Err(err)) => (err.kind(), printable(&err.to_string())),
                    _ => (RpcProblemKind::Timeout, "the probe timed out".to_string()),
                };
                failures = failures.saturating_add(1);
                let woken = config.tip.send_if_modified(|tip| {
                    match kind {
                        RpcProblemKind::Timeout => tip.counts.timeouts += 1,
                        _ => tip.counts.errors += 1,
                    }
                    let new = tip.failing.is_none();
                    tip.failing = Some(ProbeFailure {
                        kind,
                        message,
                        in_a_row: failures,
                    });
                    new || due || failures == KEPT_FAILING
                });
                if woken {
                    woke = Instant::now();
                }
                let wait = tick.saturating_mul(backoff(failures) - 1);
                ticks.reset_at(first_tick(epoch, tick, Instant::now()) + wait);
                continue;
            }
        };
        failures = 0;
        let on_time = rtt <= TIMED_RTT && late <= TIMED_LATE;
        let timed = on_time
            && clean.is_some_and(|(tick, mono, wall)| {
                tick.checked_add(1) == Some(k)
                    && wall_ms.checked_sub(wall).is_some_and(|wall| {
                        Duration::from_millis(wall).abs_diff(sent - mono) < CLOCK_SLIP
                    })
            });
        clean = on_time.then_some((k, sent, wall_ms));
        let new = seen != Some(best.hash);
        let woken = config.tip.send_if_modified(|tip| {
            let failed = tip.failing.take().is_some() | std::mem::take(&mut tip.unsupported);
            tip.counts.ok += 1;
            let rtt_us = u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX);
            tip.counts.rtt_us = tip.counts.rtt_us.saturating_add(rtt_us);
            tip.hash = best.hash;
            tip.block_done &= !new;
            new || failed || due
        });
        if woken {
            woke = Instant::now();
        }
        if !new {
            continue;
        }
        seen = Some(best.hash);
        let sighting = Sighting {
            node: config.node.clone(),
            run: config.run,
            tick: k,
            wall_ms,
            timed,
            height: best.height,
            hash: best.hash,
            block: Err(RpcFail::Skipped),
        };
        match Arc::clone(&getblocks).try_acquire_owned() {
            Ok(permit) => {
                let (rpc, tip, link) =
                    (config.rpc.clone(), config.tip.clone(), config.link.clone());
                calls.spawn(async move {
                    let sighting = fetch(&rpc, sighting).await;
                    drop(permit);
                    finish(sighting, &tip, &link);
                });
            }
            Err(_) => finish(sighting, &config.tip, &config.link),
        }
    }
}

/// `sighting` with what `getblock` said of its block, within [`GETBLOCK_TIMEOUT`].
async fn fetch<P: Probe>(rpc: &P, mut sighting: Sighting) -> Sighting {
    let asked = Instant::now();
    let answer =
        tokio::time::timeout(GETBLOCK_TIMEOUT, rpc.block(sighting.hash, GETBLOCK_TIMEOUT)).await;
    let getblock_us = u32::try_from(asked.elapsed().as_micros()).unwrap_or(u32::MAX);
    sighting.block = match answer {
        Ok(Ok(block)) => Ok(BlockFacts {
            size: block.size,
            tx: block.tx,
            prev: block.prev,
            getblock_us,
        }),
        Ok(Err(err)) if err.kind() != RpcProblemKind::Timeout => Err(RpcFail::Error),
        _ => Err(RpcFail::Timeout),
    };
    sighting
}

/// Marks `sighting`'s block done while it is still the tip, and sends it to Alerts, or counts
/// it dropped when the queue is full or gone.
fn finish(sighting: Sighting, tip: &watch::Sender<ProbeTip>, link: &PerfLink) {
    let hash = sighting.hash;
    tip.send_if_modified(|tip| {
        let done = tip.hash == hash && !tip.block_done;
        tip.block_done |= done;
        done
    });
    if link.sightings.try_send(sighting).is_err() {
        link.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// After `failures` failed probes in a row (1 or more), how many ticks of the grid after the last
/// one's tick the next probe is sent: 2, 4, 8, and so on, at most [`MAX_BACKOFF`]. That holds
/// for a probe that ended within its tick; after one that ran past it, as a timeout does, the
/// next probe is sent that many ticks less 1 after the first tick after it ended. On the 1 s
/// grid a node whose probes keep failing quickly is probed at 0, 2, 6, 14, 30 and 62 s, then
/// every 64 s: 5 probes in the first minute, then about one a minute. One answer starts the
/// count again.
pub fn backoff(failures: u32) -> u32 {
    (1u32.checked_shl(failures))
        .unwrap_or(MAX_BACKOFF)
        .clamp(1, MAX_BACKOFF)
}

/// `text` as printable ASCII, anything else as `?`, cut to [`MAX_MESSAGE`] characters: a log line
/// that quotes it cannot be disguised or flooded.
fn printable(text: &str) -> String {
    let ascii = |c: char| if (' '..='~').contains(&c) { c } else { '?' };
    text.chars().map(ascii).take(MAX_MESSAGE).collect()
}

/// The tick `at` falls in, and how long after the tick's start.
fn grid(epoch: Instant, tick: Duration, at: Instant) -> (u64, Duration) {
    let since = at.saturating_duration_since(epoch).as_nanos();
    // At least MIN_TICK, so never 0.
    let tick = tick.as_nanos();
    let into = u64::try_from(since % tick).unwrap_or(u64::MAX);
    (
        u64::try_from(since / tick).unwrap_or(u64::MAX),
        Duration::from_nanos(into),
    )
}

/// The first tick of the grid at or after `now`.
fn first_tick(epoch: Instant, tick: Duration, now: Instant) -> Instant {
    match grid(epoch, tick, now) {
        _ if now <= epoch => epoch,
        (_, into) if into.is_zero() => now,
        (_, into) => now + (tick - into),
    }
}
