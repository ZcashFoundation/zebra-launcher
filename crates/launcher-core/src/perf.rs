//! Perf probing (docs/PERF.md). While a network is measured and a synced node is in its probe
//! set ([`PerfPlan`]), the node's Monitor runs a prober: it asks the node's tip
//! (`getbestblockheightandhash`) on a grid of ticks that every prober of this Zeal shares, one
//! probe at a time, and `getblock <hash> 1` once per new block, beside the probes. It publishes
//! what it sees in the node's [`ProbeTip`], which wakes the Monitor, and sends one [`Sighting`]
//! per new block to the Alerts task, whose [`ProbeSet`]s decide what is probed and whose
//! [`tracker`] turns the sightings into one record per block. [`stats`] holds perf.zfnd.org's
//! statistics, which [`summary`] sums the records with.

pub mod stats;
pub mod summary;
pub mod tracker;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{Network, NodeId, Phase, RpcProblemKind, at_tip};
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

/// What a network's probers do. Alerts publishes one per network and is its only writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfPlan {
    /// Whether the network is measured.
    pub measure: bool,
    /// The time between two probes of a node.
    pub tick: Duration,
    /// The start of the grid every prober of this Zeal shares.
    pub epoch: Instant,
    /// The nodes probed.
    pub probe: Arc<BTreeSet<NodeId>>,
}

impl PerfPlan {
    /// Measuring nothing, on a 1 s grid from now.
    pub fn off() -> Self {
        PerfPlan {
            measure: false,
            tick: Duration::from_secs(1),
            epoch: Instant::now(),
            probe: Arc::default(),
        }
    }

    /// Whether `node` is probed.
    pub fn probes(&self, node: &NodeId) -> bool {
        self.measure && self.probe.contains(node)
    }

    /// The tick of the grid `at` falls in.
    pub fn tick_at(&self, at: Instant) -> u64 {
        grid(self.epoch, self.tick.max(MIN_TICK), at).0
    }
}

/// Each network's plan, as every node's Monitor gets it.
#[derive(Clone, Debug)]
pub struct PerfPlans {
    pub mainnet: watch::Receiver<PerfPlan>,
    pub testnet: watch::Receiver<PerfPlan>,
}

impl PerfPlans {
    /// The plan of `network`.
    pub fn of(&mut self, network: Network) -> &mut watch::Receiver<PerfPlan> {
        match network {
            Network::Mainnet => &mut self.mainnet,
            Network::Testnet => &mut self.testnet,
        }
    }
}

/// What every node's Monitor needs to probe it: the plans, the Alerts task's queue and its
/// counter of sightings dropped for a full queue, and the wall clock in Unix ms.
#[derive(Clone, Debug)]
pub struct PerfLink {
    pub plans: PerfPlans,
    pub sightings: mpsc::Sender<Sighting>,
    pub dropped: Arc<AtomicU64>,
    pub wall: fn() -> u64,
}

/// The Alerts task's end of [`PerfLink`]: it writes the plans, Mainnet's then Testnet's, takes
/// the sightings, and publishes the figures.
#[derive(Debug)]
pub struct PerfEnds {
    pub plans: [watch::Sender<PerfPlan>; 2],
    pub sightings: mpsc::Receiver<Sighting>,
    pub dropped: Arc<AtomicU64>,
    pub state: watch::Sender<Arc<summary::PerfState>>,
}

/// The plans, both measuring nothing on one 1 s grid from now, and the sightings' queue
/// ([`SIGHTINGS`]): the monitors' end and the Alerts task's.
pub fn link() -> (PerfLink, PerfEnds) {
    let plan = PerfPlan::off();
    let (mainnet, mainnet_rx) = watch::channel(plan.clone());
    let (testnet, testnet_rx) = watch::channel(plan);
    let (sightings, received) = mpsc::channel(SIGHTINGS);
    let dropped = Arc::<AtomicU64>::default();
    let link = PerfLink {
        plans: PerfPlans {
            mainnet: mainnet_rx,
            testnet: testnet_rx,
        },
        sightings,
        dropped: dropped.clone(),
        wall: wall_ms,
    };
    let ends = PerfEnds {
        plans: [mainnet, testnet],
        sightings: received,
        dropped,
        state: watch::Sender::new(Arc::default()),
    };
    (link, ends)
}

/// A network's probe set (docs/PERF.md, "The probe set"), which the Alerts task steps on each
/// of its ticks. A node enters after 2 good ticks in a row: `Running`, ready (`/ready` 200, or
/// at the tip without a health port) and within 2 blocks of the network's top. It leaves at
/// once when it leaves `Running` or restarts, and after 3 bad ticks in a row: not ready,
/// statistics stale, or more than 6 blocks below the top.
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

/// What a node's prober last saw. One per node, kept across its probers; the prober is its
/// only writer, and each new one clears `failing` and `unsupported`, which held for an earlier
/// run. Its counters change silently: receivers wake only on a new hash, a finished
/// `getblock`, a probe failing or answering again, a node without the method, or every
/// [`WAKE_EVERY`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeTip {
    /// The tick of the last answer: ticks since the plan's epoch.
    pub tick: u64,
    pub height: u32,
    pub hash: [u8; 32],
    /// The `getblock` of `hash` ended, or was skipped.
    pub block_done: bool,
    /// The last probe failed, and how.
    pub failing: Option<ProbeFailure>,
    /// The node answered `-32601`: it has no `getbestblockheightandhash`, and is not probed.
    pub unsupported: bool,
    pub counts: ProbeCounts,
}

/// A failed probe, as the Monitor shows it in `rpc_error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeFailure {
    pub kind: RpcProblemKind,
    pub message: String,
}

/// A node's probes and `getblock` calls since Zeal started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeCounts {
    pub ok: u64,
    pub errors: u64,
    pub timeouts: u64,
    /// The round trips of the `ok` probes, summed, in µs.
    pub rtt_us: u64,
    pub getblock_errors: u64,
    pub getblock_timeouts: u64,
    pub getblock_skipped: u64,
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
    /// The node's peer count, from its last `getinfo`.
    pub peers: Option<u16>,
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

/// One prober's node, run and plan, and where it reports.
#[derive(Debug)]
pub struct ProberConfig<P> {
    pub rpc: P,
    pub node: NodeId,
    pub run: u64,
    pub tick: Duration,
    pub epoch: Instant,
    pub link: PerfLink,
    pub tip: Arc<watch::Sender<ProbeTip>>,
    /// The node's peer count, which its Monitor keeps.
    pub peers: watch::Receiver<Option<u16>>,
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
/// has no such method.
async fn probe<P: Probe>(config: ProberConfig<P>) {
    let tick = config.tick.max(MIN_TICK);
    let epoch = config.epoch;
    let mut ticks = tokio::time::interval_at(first_tick(epoch, tick, Instant::now()), tick);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let getblocks = Arc::new(Semaphore::new(GETBLOCKS));
    let mut calls = JoinSet::new();
    // The last probe sent on time and answered fast, its tick, monotonic and wall times; the
    // last hash seen.
    let (mut clean, mut seen): (Option<(u64, Instant, u64)>, _) = (None, None);
    let mut woke = Instant::now();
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
                    Ok(Err(err)) => (err.kind(), err.to_string()),
                    _ => (RpcProblemKind::Timeout, "the probe timed out".to_string()),
                };
                let woken = config.tip.send_if_modified(|tip| {
                    match kind {
                        RpcProblemKind::Timeout => tip.counts.timeouts += 1,
                        _ => tip.counts.errors += 1,
                    }
                    let new = tip.failing.is_none();
                    tip.failing = Some(ProbeFailure { kind, message });
                    new || due
                });
                if woken {
                    woke = Instant::now();
                }
                continue;
            }
        };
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
            (tip.tick, tip.height, tip.hash) = (k, best.height, best.hash);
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
            peers: *config.peers.borrow(),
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

/// Counts how `sighting`'s `getblock` ended, marks its block done while it is still the tip,
/// and sends it to Alerts, or counts it dropped when the queue is full or gone.
fn finish(sighting: Sighting, tip: &watch::Sender<ProbeTip>, link: &PerfLink) {
    let (hash, failed) = (sighting.hash, sighting.block.err());
    tip.send_if_modified(|tip| {
        let counts = &mut tip.counts;
        match failed {
            Some(RpcFail::Error) => counts.getblock_errors += 1,
            Some(RpcFail::Timeout) => counts.getblock_timeouts += 1,
            Some(RpcFail::Skipped) => counts.getblock_skipped += 1,
            None => {}
        }
        let done = tip.hash == hash && !tip.block_done;
        tip.block_done |= done;
        done
    });
    if link.sightings.try_send(sighting).is_err() {
        link.dropped.fetch_add(1, Ordering::Relaxed);
    }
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
