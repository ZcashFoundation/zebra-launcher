//! The perf tracker (docs/PERF.md, "Records"): the probers' sightings become one record per
//! block. It is pure: on each of its ticks the Alerts task gives it what arrived, the probe sets
//! and the tick of the plans' grid, and stores the records it finalizes.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::Duration,
};

use launcher_types::{
    Network, NodeId,
    herd::BuildTag,
    perf::{Flag, Obs, Outcome, PerfBlock, Rtt},
};

use super::{BlockFacts, RpcFail, Sighting};
use crate::rpc::hash_hex;

/// The blocks of each network whose parent the tracker keeps, the records it keeps open, and
/// the finalized blocks it remembers, at most.
pub const KEPT: usize = 200;

const NETWORKS: [Network; 2] = [Network::Mainnet, Network::Testnet];

/// The tracker's waits, in ticks of the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub tick_ms: u32,
    /// How old a sighting is before it is handled, since a `getblock` of up to 5 s can reorder
    /// them: 15 s.
    pub settle: u64,
    /// How long a node is in its probe set before it counts: 10 min by default.
    pub warmup: u64,
    /// The soonest a record that every node showed finalizes after `t0`: 15 s.
    pub early: u64,
    /// When a record finalizes otherwise: 10 min after `t0` by default.
    pub close: u64,
}

impl Timing {
    /// Those waits on a grid of `tick`, with a warm-up and a close of so many seconds.
    pub fn of(tick: Duration, warmup: u64, close: u64) -> Self {
        let tick_ms = u32::try_from(tick.as_millis()).unwrap_or(u32::MAX).max(1);
        let ticks = |secs: u64| secs.saturating_mul(1_000).div_ceil(u64::from(tick_ms));
        Timing {
            tick_ms,
            settle: ticks(15),
            warmup: ticks(warmup),
            early: ticks(15),
            close: ticks(close),
        }
    }
}

/// A node of a probe set, as an Alerts tick sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub node: NodeId,
    pub network: Network,
    /// Its run ([`launcher_types::Status::run`]).
    pub run: u64,
    /// The tick of the grid it entered the probe set at, in this run.
    pub since: u64,
    pub build: Option<BuildTag>,
    /// A Testnet node with a miner address, which shows its own blocks at once: it never sets
    /// `t0` and gets no lag.
    pub miner: bool,
    /// The median ping time of its peers, in ms.
    pub rtt_p50: Option<u16>,
    /// Its peer count, from its last `getinfo`.
    pub peers: Option<u16>,
}

/// What an Alerts tick tells the tracker.
#[derive(Clone, Debug, Default)]
pub struct Now {
    /// The tick of the grid now.
    pub tick: u64,
    /// The probe sets of the networks measured.
    pub members: Vec<Member>,
    /// The nodes Running outside their probe set, with their run.
    pub outside: Vec<(NodeId, u64)>,
    /// The networks whose herd reports a chain split.
    pub splits: Vec<Network>,
    /// The computer's busy cores over the last minute.
    pub busy_cores: Option<f32>,
}

/// The sightings not handled yet and the records still open.
#[derive(Debug)]
pub struct PerfTracker {
    timing: Timing,
    members: BTreeMap<NodeId, Member>,
    pending: Vec<(Network, Sighting)>,
    nets: [Net; 2],
}

/// One network's blocks and records.
#[derive(Debug, Default)]
struct Net {
    /// Each block's height and parent, as a `getblock` said, for the last [`KEPT`] blocks.
    parents: HashMap<[u8; 32], (u32, [u8; 32])>,
    order: VecDeque<[u8; 32]>,
    /// Each node's run and tip, as its handled sightings had them.
    tips: BTreeMap<NodeId, (u64, u32, [u8; 32])>,
    open: Vec<Rec>,
    /// The blocks finalized lately, which no sighting opens again.
    done: VecDeque<[u8; 32]>,
}

#[derive(Debug)]
struct Rec {
    height: u32,
    hash: [u8; 32],
    /// The tick of its first sighting, and of `t0`, the first timed one.
    opened: u64,
    t0: Option<u64>,
    at_ms: u64,
    facts: Option<(Option<u32>, Option<u32>)>,
    busy_cores: Option<f32>,
    flag: Option<Flag>,
    /// The eligible nodes.
    slots: BTreeMap<NodeId, Slot>,
}

#[derive(Debug)]
struct Slot {
    run: u64,
    miner: bool,
    build: Option<BuildTag>,
    rtt_p50: Option<u16>,
    /// The tick it was credited at, and whether that was timed.
    credit: Option<(u64, bool)>,
    peers: Option<u16>,
    getblock: Option<Rtt>,
}

impl PerfTracker {
    pub fn new(timing: Timing) -> Self {
        PerfTracker {
            timing,
            members: BTreeMap::new(),
            pending: Vec::new(),
            nets: Default::default(),
        }
    }

    /// One Alerts tick: takes the sightings that `arrived` of the probe sets' nodes, handles
    /// those at least [`Timing::settle`] old in (tick, node) order, and returns the records
    /// it finalized.
    pub fn tick(&mut self, now: &Now, arrived: Vec<Sighting>) -> Vec<(Network, PerfBlock)> {
        let members = (now.members.iter()).map(|member| (member.node.clone(), member.clone()));
        let before = std::mem::replace(&mut self.members, members.collect());
        // A node keeps its run's tip and the records it was not credited for while it is probed,
        // and while it runs outside its set, where finalize scores them from that tip: a node
        // that stalls is missing. Restarted, stopped, or in a set not measured, it leaves them;
        // back in its set, it starts again from its first sighting, as after any new prober.
        let (members, outside) = (&self.members, &now.outside);
        let keeps = |id: &NodeId, run: u64| {
            members.get(id).is_some_and(|m| m.run == run)
                || outside.iter().any(|(node, at)| node == id && *at == run)
        };
        for net in &mut self.nets {
            net.tips.retain(|id, (run, ..)| {
                keeps(id, *run) && (before.contains_key(id) || !members.contains_key(id))
            });
            for rec in &mut net.open {
                rec.slots
                    .retain(|id, slot| slot.credit.is_some() || keeps(id, slot.run));
            }
        }
        for sighting in arrived {
            let Some(member) = self.members.get(&sighting.node) else {
                continue;
            };
            if let Ok(BlockFacts {
                prev: Some(prev), ..
            }) = sighting.block
            {
                self.nets[index(member.network)].link(sighting.hash, sighting.height, prev);
            }
            self.pending.push((member.network, sighting));
        }
        let ready = now.tick.saturating_sub(self.timing.settle);
        let (mut settled, pending) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, sighting)| sighting.tick <= ready);
        self.pending = pending;
        settled.sort_by(|(_, a), (_, b)| (a.tick, &a.node).cmp(&(b.tick, &b.node)));
        for group in settled.chunk_by(|(_, a), (_, b)| a.tick == b.tick) {
            for (network, sighting) in group {
                let net = &mut self.nets[index(*network)];
                let ctx = (&self.members, &self.timing, group, now.busy_cores);
                net.handle(*network, sighting, ctx);
            }
        }
        let mut out = Vec::new();
        for (net, network) in self.nets.iter_mut().zip(NETWORKS) {
            let split = now.splits.contains(&network);
            let done = net.finalize(now.tick, split, &self.timing);
            out.extend(done.into_iter().map(|block| (network, block)));
        }
        out
    }
}

/// What handling a sighting reads besides its network: the members, the timing, the
/// sightings of its tick and the busy cores.
type Ctx<'a> = (
    &'a BTreeMap<NodeId, Member>,
    &'a Timing,
    &'a [(Network, Sighting)],
    Option<f32>,
);

impl Net {
    /// Keeps `hash`'s height and parent, the oldest going past [`KEPT`].
    fn link(&mut self, hash: [u8; 32], height: u32, parent: [u8; 32]) {
        if self.parents.insert(hash, (height, parent)).is_none() {
            self.order.push_back(hash);
        }
        while self.order.len() > KEPT {
            if let Some(old) = self.order.pop_front() {
                self.parents.remove(&old);
            }
        }
    }

    /// The credit walk: from the sighting's tip back along the parents, credits its node with
    /// each open record it was not credited for, opening one for a block above its last tip.
    /// It stops at a record it was credited for, at a block at or below its last tip with no
    /// record, or where a parent is missing. A block above its last tip takes the sighting's
    /// tick and timing; one at or below it came through a reorg, and is untimed.
    fn handle(&mut self, network: Network, s: &Sighting, ctx: Ctx) {
        let tip = (self.tips.get(&s.node))
            .filter(|(run, ..)| *run == s.run)
            .map(|&(_, height, _)| height);
        let (mut hash, mut height) = (s.hash, s.height);
        for _ in 0..KEPT {
            let new = tip.is_none_or(|tip| height > tip);
            if new && !self.done.contains(&hash) && !self.open.iter().any(|r| r.hash == hash) {
                self.open_record(network, hash, height, s, ctx);
            }
            match self.open.iter_mut().find(|rec| rec.hash == hash) {
                Some(rec) => match rec.slots.get_mut(&s.node) {
                    Some(slot) if slot.credit.is_some() => break,
                    Some(slot) if slot.run == s.run => {
                        let timed = new && s.timed;
                        let peers = ctx.0.get(&s.node).and_then(|m| m.peers);
                        (slot.credit, slot.peers) = (Some((s.tick, timed)), peers);
                        if timed && !slot.miner && rec.t0.is_none() {
                            (rec.t0, rec.at_ms) = (Some(s.tick), s.wall_ms);
                        }
                    }
                    _ => {}
                },
                None if !new => break,
                None => {}
            }
            // A node's first sighting of a run credits its tip alone.
            if tip.is_none() {
                break;
            }
            match self.parents.get(&hash) {
                Some(&(at, parent)) if at == height && height > 0 => {
                    (hash, height) = (parent, height - 1);
                }
                _ => break,
            }
        }
        if let Some(rec) = self.open.iter_mut().find(|rec| rec.hash == s.hash) {
            if let Ok(facts) = &s.block {
                rec.facts = rec.facts.or(Some((facts.size, facts.tx)));
            }
            if let Some(slot) = rec.slots.get_mut(&s.node) {
                slot.getblock = slot.getblock.or(Some(rtt(&s.block)));
            }
        }
        self.tips.insert(s.node.clone(), (s.run, s.height, s.hash));
    }

    /// Opens the record of `hash` at `height`, first seen by `s`. Its eligible nodes are the
    /// network's members that have been in their set for the warm-up and whose tip, with the
    /// sightings of this tick, is at `height − 1` or above: a node further behind is catching
    /// up, and its lag would count its backlog.
    fn open_record(
        &mut self,
        network: Network,
        hash: [u8; 32],
        height: u32,
        s: &Sighting,
        ctx: Ctx,
    ) {
        let (members, timing, group, busy_cores) = ctx;
        let tip = |member: &Member| {
            let now = (group.iter())
                .filter(|(_, g)| g.node == member.node && g.run == member.run)
                .map(|(_, g)| g.height);
            let before = (self.tips.get(&member.node))
                .filter(|(run, ..)| *run == member.run)
                .map(|&(_, height, _)| height);
            now.chain(before).max()
        };
        let eligible = |member: &&Member| {
            member.network == network
                && member.since.saturating_add(timing.warmup) <= s.tick
                && tip(member).is_some_and(|tip| tip.saturating_add(1) >= height)
        };
        let slots = (members.values().filter(eligible))
            .map(|member| {
                let slot = Slot {
                    run: member.run,
                    miner: member.miner,
                    build: member.build,
                    rtt_p50: member.rtt_p50,
                    credit: None,
                    peers: None,
                    getblock: None,
                };
                (member.node.clone(), slot)
            })
            .collect();
        self.open.push(Rec {
            height,
            hash,
            opened: s.tick,
            t0: None,
            at_ms: s.wall_ms,
            facts: None,
            busy_cores,
            flag: None,
            slots,
        });
        if self.open.len() > KEPT {
            self.open.remove(0);
        }
    }

    /// Finalizes each record that is due: once every eligible node is credited, no sooner than
    /// [`Timing::early`] after `t0`, or else [`Timing::close`] after it. A record open while
    /// the herd reports a split is flagged.
    fn finalize(&mut self, now: u64, split: bool, timing: &Timing) -> Vec<PerfBlock> {
        let mut done = Vec::new();
        let mut i = 0;
        while let Some(rec) = self.open.get_mut(i) {
            if split {
                rec.flag = Some(Flag::Split);
            }
            let all = rec.slots.values().all(|slot| slot.credit.is_some());
            let wait = if all { timing.early } else { timing.close };
            if now < rec.t0.unwrap_or(rec.opened).saturating_add(wait) {
                i += 1;
                continue;
            }
            let rec = self.open.remove(i);
            self.done.push_back(rec.hash);
            if self.done.len() > KEPT {
                self.done.pop_front();
            }
            done.extend(self.record(rec, timing.tick_ms));
        }
        done
    }

    /// `rec` as stored; `None` when no node was eligible. A record not every node showed is
    /// checked first: when the highest eligible tip has another block at its height, it is
    /// stale and the nodes that did not show it are left out. Otherwise such a node showed it
    /// untimed when its chain reaches it or breaks off before, and missed it when its chain has
    /// another block there or its tip is below.
    fn record(&self, mut rec: Rec, tick_ms: u32) -> Option<PerfBlock> {
        let tip = |id: &NodeId, slot: &Slot| {
            (self.tips.get(id))
                .filter(|(run, ..)| *run == slot.run)
                .map(|&(_, height, hash)| (height, hash))
        };
        let below = |(height, hash)| self.at_height(height, hash, rec.height);
        if rec.flag.is_none() && rec.slots.values().any(|slot| slot.credit.is_none()) {
            let top = (rec.slots.iter()).filter_map(|(id, slot)| tip(id, slot));
            let top = top.max_by_key(|(height, _)| *height);
            if top.and_then(below).is_some_and(|hash| hash != rec.hash) {
                rec.flag = Some(Flag::Stale);
            }
        }
        let stale = rec.flag == Some(Flag::Stale);
        let mut nodes = BTreeMap::new();
        for (id, slot) in &rec.slots {
            let outcome = match slot.credit {
                Some((_, true)) => Outcome::Seen,
                Some((_, false)) => Outcome::Untimed,
                None if stale => continue,
                None => match tip(id, slot) {
                    Some(tip) if tip.0 >= rec.height => match below(tip) {
                        Some(hash) if hash != rec.hash => Outcome::Missing,
                        _ => Outcome::Untimed,
                    },
                    _ => Outcome::Missing,
                },
            };
            let lag_ms = match (slot.credit, rec.t0) {
                (Some((tick, true)), Some(t0)) if !slot.miner => tick.checked_sub(t0).map(|d| {
                    u32::try_from(d.saturating_mul(u64::from(tick_ms))).unwrap_or(u32::MAX)
                }),
                _ => None,
            };
            let obs = Obs {
                outcome,
                lag_ms,
                getblock: slot.getblock,
                peers: slot.peers,
                rtt_p50: slot.rtt_p50,
                build: slot.build,
            };
            nodes.insert(id.to_string(), obs);
        }
        let (size, tx_count) = rec.facts.unwrap_or_default();
        (!nodes.is_empty()).then(|| PerfBlock {
            height: rec.height,
            hash: hash_hex(&rec.hash),
            at_ms: rec.at_ms,
            size,
            tx_count,
            tick_ms,
            busy_cores: rec.busy_cores,
            flag: rec.flag,
            nodes,
        })
    }

    /// The block at `height` on the chain of `hash` at `from`, by the parents kept; `None`
    /// where one is missing.
    fn at_height(&self, from: u32, mut hash: [u8; 32], height: u32) -> Option<[u8; 32]> {
        for at in (height..=from).rev() {
            if at == height {
                return Some(hash);
            }
            match self.parents.get(&hash) {
                Some(&(linked, parent)) if linked == at => hash = parent,
                _ => return None,
            }
        }
        None
    }
}

/// How a sighting's `getblock` went.
fn rtt(block: &Result<BlockFacts, RpcFail>) -> Rtt {
    match block {
        Ok(facts) => Rtt::Ms(f64::from(facts.getblock_us) / 1_000.0),
        Err(RpcFail::Error) => Rtt::Error,
        Err(RpcFail::Timeout) => Rtt::Timeout,
        Err(RpcFail::Skipped) => Rtt::Skipped,
    }
}

/// `network`'s place in the tracker's networks and in [`crate::perf::PerfLink::plans`].
pub fn index(network: Network) -> usize {
    match network {
        Network::Mainnet => 0,
        Network::Testnet => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tick of 1 s, with a warm-up of 50 ticks.
    const TIMING: Timing = Timing {
        tick_ms: 1_000,
        settle: 15,
        warmup: 50,
        early: 15,
        close: 600,
    };
    const H: u32 = 3_000_000;

    fn id(name: &str) -> NodeId {
        NodeId::new(name).expect("a valid id")
    }

    /// The hash of the block at `height` on chain `fork`, where 0 is the main chain.
    fn hash(height: u32, fork: u8) -> [u8; 32] {
        let mut hash = [fork; 32];
        hash[..4].copy_from_slice(&height.to_be_bytes());
        hash
    }

    fn member(name: &str) -> Member {
        Member {
            node: id(name),
            network: Network::Mainnet,
            run: 1,
            since: 0,
            build: Some(BuildTag(1)),
            miner: false,
            rtt_p50: Some(40),
            peers: Some(8),
        }
    }

    /// `name` shows `block` with parent `parent` at `tick`, its `getblock` answered in 2 ms.
    fn shows(name: &str, tick: u64, block: [u8; 32], parent: [u8; 32], timed: bool) -> Sighting {
        let height = u32::from_be_bytes(block[..4].try_into().expect("4 bytes"));
        Sighting {
            node: id(name),
            run: 1,
            tick,
            wall_ms: 1_700_000_000_000 + tick * 1_000,
            timed,
            height,
            hash: block,
            block: Ok(BlockFacts {
                size: Some(1_500),
                tx: Some(2),
                prev: Some(parent),
                getblock_us: 2_000,
            }),
        }
    }

    /// `name` shows the main chain's block at `height` at `tick`.
    fn main(name: &str, tick: u64, height: u32, timed: bool) -> Sighting {
        shows(name, tick, hash(height, 0), hash(height - 1, 0), timed)
    }

    /// A tracker over `members` on Mainnet, ticked every 10 ticks.
    struct Sim {
        tracker: PerfTracker,
        members: Vec<Member>,
        outside: Vec<(NodeId, u64)>,
        splits: Vec<Network>,
        tick: u64,
        out: Vec<PerfBlock>,
    }

    impl Sim {
        fn new(members: &[Member]) -> Self {
            Sim {
                tracker: PerfTracker::new(TIMING),
                members: members.to_vec(),
                outside: Vec::new(),
                splits: Vec::new(),
                tick: 0,
                out: Vec::new(),
            }
        }

        /// One tick at `tick`, with what `arrived`.
        fn at(&mut self, tick: u64, arrived: Vec<Sighting>) {
            self.tick = tick;
            let now = Now {
                tick,
                members: self.members.clone(),
                outside: self.outside.clone(),
                splits: self.splits.clone(),
                busy_cores: Some(1.5),
            };
            let done = self.tracker.tick(&now, arrived);
            self.out.extend(done.into_iter().map(|(_, block)| block));
        }

        /// Ticks every 10 ticks up to `tick`.
        fn run_to(&mut self, tick: u64) {
            while self.tick + 10 <= tick {
                self.at(self.tick + 10, Vec::new());
            }
            if self.tick < tick {
                self.at(tick, Vec::new());
            }
        }

        /// The record of `block`, once.
        fn record(&self, block: [u8; 32]) -> &PerfBlock {
            let hex = hash_hex(&block);
            let mut found = self.out.iter().filter(|b| b.hash == hex);
            let record = found.next().expect("the record is finalized");
            assert!(found.next().is_none(), "one record per block");
            record
        }
    }

    fn obs(record: &PerfBlock, name: &str) -> Option<(Outcome, Option<u32>)> {
        (record.nodes.get(name)).map(|obs| (obs.outcome, obs.lag_ms))
    }

    /// Every node at the main chain's `height` at tick 1,000.
    fn at_tips(sim: &mut Sim, names: &[&str], height: u32) {
        let tips = names.iter().map(|name| main(name, 1_000, height, true));
        sim.at(1_000, tips.collect());
    }

    #[test]
    fn aligned_ticks_give_exact_lags_and_ties_give_0() {
        let mut sim = Sim::new(&[member("a"), member("b"), member("c")]);
        at_tips(&mut sim, &["a", "b", "c"], H - 1);
        let arrived = vec![
            main("a", 1_100, H, true),
            main("b", 1_100, H, true),
            main("c", 1_102, H, true),
        ];
        sim.at(1_102, arrived);
        sim.run_to(1_200);
        let record = sim.record(hash(H, 0));
        assert_eq!(obs(record, "a"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(record, "b"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(record, "c"), Some((Outcome::Seen, Some(2_000))));
        let a = &record.nodes["a"];
        assert_eq!(a.getblock, Some(Rtt::Ms(2.0)));
        assert_eq!(
            (a.peers, a.rtt_p50, a.build),
            (Some(8), Some(40), Some(BuildTag(1)))
        );
        assert_eq!(
            (record.size, record.tx_count, record.tick_ms),
            (Some(1_500), Some(2), 1_000)
        );
        assert_eq!(
            (record.height, record.flag, record.busy_cores),
            (H, None, Some(1.5))
        );
        assert_eq!(record.at_ms, 1_700_000_000_000 + 1_100_000);
    }

    #[test]
    fn an_untimed_sighting_never_shifts_t0() {
        let mut sim = Sim::new(&[member("a"), member("b"), member("c")]);
        at_tips(&mut sim, &["a", "b", "c"], H - 1);
        let arrived = vec![
            main("a", 1_100, H, false),
            main("b", 1_101, H, true),
            main("c", 1_102, H, true),
        ];
        sim.at(1_102, arrived);
        sim.run_to(1_200);
        let record = sim.record(hash(H, 0));
        assert_eq!(obs(record, "a"), Some((Outcome::Untimed, None)));
        assert_eq!(obs(record, "b"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(record, "c"), Some((Outcome::Seen, Some(1_000))));
        assert_eq!(record.at_ms, 1_700_000_000_000 + 1_101_000);
    }

    /// `b` is 2 blocks behind at `t0` and `c` entered its set too lately: only `a` counts.
    #[test]
    fn a_node_catching_up_or_warming_up_is_left_out() {
        let late = Member {
            since: 1_060,
            ..member("c")
        };
        let mut sim = Sim::new(&[member("a"), member("b"), late]);
        sim.at(
            1_000,
            vec![main("a", 1_000, H - 1, true), main("b", 1_000, H - 2, true)],
        );
        sim.at(1_000, vec![main("c", 1_000, H - 1, true)]);
        let arrived = vec![
            main("a", 1_100, H, true),
            main("b", 1_101, H - 1, true),
            main("b", 1_102, H, true),
            main("c", 1_100, H, true),
        ];
        sim.at(1_102, arrived);
        sim.run_to(1_800);
        let record = sim.record(hash(H, 0));
        assert_eq!(record.nodes.keys().collect::<Vec<_>>(), ["a"]);
        // At H − 1, `b` was 1 behind: it counts, and showed it at 1,101.
        let before = sim.record(hash(H - 1, 0));
        assert_eq!(obs(before, "b"), Some((Outcome::Seen, Some(101_000))));
    }

    /// `b` is on Y, a sibling of X, then moves to X + 1: X is untimed for it, X + 1 timed, and
    /// Y, which lost, is stale with nobody missing.
    #[test]
    fn the_winner_of_a_race_is_credited_and_the_loser_is_stale() {
        let mut sim = Sim::new(&[member("a"), member("b")]);
        at_tips(&mut sim, &["a", "b"], H - 1);
        let (x, y, x1) = (hash(H, 0), hash(H, 1), hash(H + 1, 0));
        let arrived = vec![
            shows("a", 1_100, x, hash(H - 1, 0), true),
            shows("b", 1_100, y, hash(H - 1, 0), true),
            shows("a", 1_170, x1, x, true),
            shows("b", 1_171, x1, x, true),
        ];
        sim.at(1_171, arrived);
        sim.run_to(1_800);
        let won = sim.record(x);
        assert_eq!(obs(won, "a"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(won, "b"), Some((Outcome::Untimed, None)));
        let next = sim.record(x1);
        assert_eq!(obs(next, "b"), Some((Outcome::Seen, Some(1_000))));
        let lost = sim.record(y);
        assert_eq!(lost.flag, Some(Flag::Stale));
        assert_eq!(obs(lost, "b"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(lost, "a"), None, "nobody is missing");
    }

    /// `b` jumps from H to H + 3 while `a` shows each block: `b` is credited with all three,
    /// timed, at its tick.
    #[test]
    fn a_jump_credits_every_block_between() {
        let mut sim = Sim::new(&[member("a"), member("b")]);
        at_tips(&mut sim, &["a", "b"], H);
        let arrived = vec![
            main("a", 1_100, H + 1, true),
            main("b", 1_100, H + 3, true),
            main("a", 1_101, H + 2, true),
            main("a", 1_102, H + 3, true),
        ];
        sim.at(1_102, arrived);
        sim.run_to(1_200);
        // At H + 3's `t0`, `a` was at H + 1, 2 behind: it is left out of that one.
        let a = [Some(Some(0)), Some(Some(1_000)), None];
        for (height, a_lag) in [H + 1, H + 2, H + 3].into_iter().zip(a) {
            let record = sim.record(hash(height, 0));
            assert_eq!(obs(record, "b"), Some((Outcome::Seen, Some(0))), "{height}");
            let a = a_lag.map(|lag| (Outcome::Seen, lag));
            assert_eq!(obs(record, "a"), a, "{height}");
        }
        assert_eq!(sim.record(hash(H + 2, 0)).nodes["b"].getblock, None);
    }

    /// `b`'s sighting of X is lost and its next block has no parent: untimed at the 10 min
    /// check. `c` never leaves H − 1: missing.
    #[test]
    fn a_broken_chain_gives_untimed_and_no_credit_gives_missing() {
        let mut sim = Sim::new(&[member("a"), member("b"), member("c")]);
        at_tips(&mut sim, &["a", "b", "c"], H - 1);
        let mut orphan = main("b", 1_175, H + 1, true);
        orphan.block = Err(RpcFail::Timeout);
        sim.at(1_175, vec![main("a", 1_100, H, true), orphan]);
        sim.run_to(1_699);
        assert!(
            sim.out.iter().all(|b| b.height != H),
            "open until 10 min after t0"
        );
        sim.run_to(1_700);
        let record = sim.record(hash(H, 0));
        assert_eq!(record.flag, None);
        assert_eq!(obs(record, "a"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(record, "b"), Some((Outcome::Untimed, None)));
        assert_eq!(obs(record, "c"), Some((Outcome::Missing, None)));
        sim.run_to(1_800);
        let next = sim.record(hash(H + 1, 0));
        assert_eq!(next.nodes["b"].getblock, Some(Rtt::Timeout));
        assert_eq!(obs(next, "a"), Some((Outcome::Missing, None)));
    }

    #[test]
    fn a_record_finalizes_as_soon_as_every_node_showed_it_and_a_split_is_flagged() {
        let mut sim = Sim::new(&[member("a"), member("b")]);
        at_tips(&mut sim, &["a", "b"], H - 1);
        sim.at(
            1_101,
            vec![main("a", 1_100, H, true), main("b", 1_101, H, true)],
        );
        sim.at(1_115, Vec::new());
        assert!(
            sim.out.iter().all(|b| b.height != H),
            "b's sighting is not settled yet"
        );
        sim.splits = vec![Network::Mainnet];
        sim.at(1_116, Vec::new());
        let record = sim.record(hash(H, 0));
        assert_eq!(record.flag, Some(Flag::Split));
        assert_eq!(obs(record, "b"), Some((Outcome::Seen, Some(1_000))));
    }

    /// `b` stalls at H − 1 and leaves its set in its run (not ready, or too far behind), and `c`
    /// stops, before X finalizes: `b` is missing, and `c` leaves X. `a`, alone in its set, is not
    /// probed. Back in their set, `a`'s and `b`'s first sightings credit their tips alone: no
    /// record opens for H + 1, which `b`'s walk from H − 1 would reach.
    #[test]
    fn a_node_that_stalls_and_leaves_its_set_is_missing() {
        let mut sim = Sim::new(&[member("a"), member("b"), member("c")]);
        at_tips(&mut sim, &["a", "b", "c"], H - 1);
        sim.at(1_100, vec![main("a", 1_100, H, true)]);
        sim.run_to(1_430);
        (sim.members, sim.outside) = (Vec::new(), vec![(id("b"), 1)]);
        sim.run_to(1_700);
        let record = sim.record(hash(H, 0));
        assert_eq!(obs(record, "a"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(record, "b"), Some((Outcome::Missing, None)));
        assert_eq!(obs(record, "c"), None, "a stopped node leaves the record");
        let back = Member {
            since: 1_710,
            ..member("b")
        };
        (sim.members, sim.outside) = (vec![member("a"), back], Vec::new());
        let first = |name| main(name, 1_710, H + 2, false);
        sim.at(1_710, vec![first("a"), first("b")]);
        sim.run_to(2_400);
        assert!(sim.out.iter().all(|record| record.height != H + 1));
        let next = sim.record(hash(H + 2, 0));
        assert_eq!(obs(next, "a"), Some((Outcome::Untimed, None)));
    }

    /// `b` restarts before `a` shows X, and `a`, alone in its set, is no longer probed: it
    /// leaves X, which finalizes with `b` alone.
    #[test]
    fn a_node_no_longer_probed_leaves_the_records_it_did_not_show() {
        let mut sim = Sim::new(&[member("a"), member("b")]);
        at_tips(&mut sim, &["a", "b"], H - 1);
        sim.at(1_100, vec![main("b", 1_100, H, true)]);
        sim.run_to(1_120);
        (sim.members, sim.outside) = (Vec::new(), vec![(id("b"), 2)]);
        sim.run_to(1_800);
        let record = sim.record(hash(H, 0));
        assert_eq!(record.nodes.keys().collect::<Vec<_>>(), ["b"]);
    }

    /// `c` moves to Y, a sibling of X, and on to Y + 1, while `a` and `b` reach X + 2: X is not
    /// stale, and `c`, whose chain has Y at X's height, missed it.
    #[test]
    fn another_block_at_the_height_gives_missing() {
        let mut sim = Sim::new(&[member("a"), member("b"), member("c")]);
        at_tips(&mut sim, &["a", "b", "c"], H - 1);
        let y = hash(H, 1);
        let mut arrived = vec![
            shows("c", 1_100, y, hash(H - 1, 0), true),
            shows("c", 1_170, hash(H + 1, 1), y, true),
        ];
        for name in ["a", "b"] {
            let ticks = [1_100, 1_170, 1_240].into_iter().zip(H..);
            arrived.extend(ticks.map(|(tick, height)| main(name, tick, height, true)));
        }
        sim.at(1_240, arrived);
        sim.run_to(1_800);
        let record = sim.record(hash(H, 0));
        assert_eq!(record.flag, None);
        assert_eq!(obs(record, "a"), Some((Outcome::Seen, Some(0))));
        assert_eq!(obs(record, "c"), Some((Outcome::Missing, None)));
    }

    /// `b` restarts on another build while X is open: it leaves X, which finalizes without it,
    /// and once warm again its records carry its new build; `a`'s keep its own.
    #[test]
    fn a_build_change_restarts_only_that_nodes_history() {
        let mut sim = Sim::new(&[member("a"), member("b")]);
        at_tips(&mut sim, &["a", "b"], H - 1);
        sim.at(1_100, vec![main("a", 1_100, H, true)]);
        sim.run_to(1_115);
        assert!(
            sim.out.iter().all(|b| b.height != H),
            "open while b may show it"
        );
        let restarted = Member {
            run: 2,
            since: 1_110,
            build: Some(BuildTag(2)),
            ..member("b")
        };
        sim.members[1] = restarted;
        sim.run_to(1_125);
        assert_eq!(
            sim.record(hash(H, 0)).nodes.keys().collect::<Vec<_>>(),
            ["a"]
        );
        let mut again = main("b", 1_200, H + 1, true);
        again.run = 2;
        sim.at(1_200, vec![main("a", 1_200, H + 1, true), again]);
        sim.run_to(1_300);
        let record = sim.record(hash(H + 1, 0));
        assert_eq!(record.nodes["a"].build, Some(BuildTag(1)));
        assert_eq!(record.nodes["b"].build, Some(BuildTag(2)));
        assert_eq!(obs(record, "b"), Some((Outcome::Seen, Some(0))));
    }

    /// A Testnet miner shows its own block first: it gets no lag and `t0` is the other's.
    #[test]
    fn a_testnet_miner_gets_no_lag_and_never_sets_t0() {
        let testnet = |name, miner| Member {
            network: Network::Testnet,
            miner,
            ..member(name)
        };
        let mut sim = Sim::new(&[testnet("a", true), testnet("b", false)]);
        at_tips(&mut sim, &["a", "b"], H - 1);
        sim.at(
            1_102,
            vec![main("a", 1_100, H, true), main("b", 1_102, H, true)],
        );
        sim.run_to(1_200);
        let record = sim.record(hash(H, 0));
        assert_eq!(obs(record, "a"), Some((Outcome::Seen, None)));
        assert_eq!(obs(record, "b"), Some((Outcome::Seen, Some(0))));
        assert_eq!(record.at_ms, 1_700_000_000_000 + 1_102_000);
    }

    /// A sighting lost to a full queue never makes its node missing: its next sighting's walk
    /// credits the block, at its own tick.
    #[test]
    fn a_lost_sighting_is_credited_by_the_next_walk() {
        let mut sim = Sim::new(&[member("a"), member("b")]);
        at_tips(&mut sim, &["a", "b"], H - 1);
        sim.at(
            1_102,
            vec![main("a", 1_100, H, true), main("b", 1_102, H + 1, true)],
        );
        sim.run_to(1_200);
        let record = sim.record(hash(H, 0));
        assert_eq!(obs(record, "b"), Some((Outcome::Seen, Some(2_000))));
    }

    /// SplitMix64 (Steele, Lea and Flood 2014): seeded, so a failure replays.
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        /// Uniform in [0, 1).
        fn unit(&mut self) -> f64 {
            // 53 bits, which an f64 holds exactly.
            (self.next() >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// The mean of `errors` and its standard error.
    fn mean_se(errors: &[f64]) -> (f64, f64) {
        // A count of blocks, exact in an f64.
        let n = errors.len() as f64;
        let mean = errors.iter().sum::<f64>() / n;
        let var = errors.iter().map(|e| (e - mean).powi(2)).sum::<f64>() / (n - 1.0);
        (mean, (var / n).sqrt())
    }

    /// 20,000 blocks at uniform phases on the grid, each node's true lag uniform in [0, 2.5)
    /// ticks. `b` is busy: it misses the tick after a block with p = 0.3, and 10 % of its answers
    /// take 300 ms. Through the tracker, the timed rule's mean lag difference is within 3
    /// standard errors of the truth; the old rule (gaps of up to 2 ticks, the answer's time) is
    /// biased by more than 3.
    #[test]
    fn the_timed_rule_is_unbiased_and_the_old_rule_is_not() {
        const BLOCKS: u32 = 20_000;
        const SPACING: u64 = 30;
        let mut rng = SplitMix64(0x005E_ED0F_7E5F);
        let mut sim = Sim::new(&[member("a"), member("b")]);
        let (mut sightings, mut truth, mut old) = (Vec::new(), BTreeMap::new(), Vec::new());
        for i in 0..BLOCKS {
            let height = H + i;
            // The block's time, in ticks, at a uniform phase; a tick below 2^53 is exact.
            let at = (1_000 + u64::from(i) * SPACING) as f64 + rng.unit();
            let (lag_a, lag_b) = (2.5 * rng.unit(), 2.5 * rng.unit());
            // The first probe at or after each shows it; a whole tick, exact in an f64.
            let tick_a = (at + lag_a).ceil() as u64;
            let mut tick_b = (at + lag_b).ceil() as u64;
            let missed = rng.unit() < 0.3;
            let slow = rng.unit() < 0.1;
            // The old rule takes the answer's time, after a missed tick too.
            let rtt_b = if slow { 0.3 } else { 0.002 };
            // Ticks below 2^53, exact in an f64.
            let (a, b) = (tick_a as f64, tick_b as f64);
            let old_b = b + f64::from(u8::from(missed)) + rtt_b;
            old.push(old_b - (a + 0.002) - (lag_b - lag_a));
            truth.insert(hash(height, 0), lag_b - lag_a);
            tick_b += u64::from(missed);
            sightings.push(main("a", tick_a, height, true));
            sightings.push(main("b", tick_b, height, !missed && !slow));
        }
        sightings.sort_by_key(|s| s.tick);
        let mut queue = sightings.into_iter().peekable();
        let end = 1_000 + u64::from(BLOCKS) * SPACING + 700;
        for tick in (1_000..=end).step_by(10) {
            let arrived = std::iter::from_fn(|| queue.next_if(|s| s.tick <= tick)).collect();
            sim.at(tick, arrived);
        }
        let mut timed = Vec::new();
        for record in &sim.out {
            let lag = |name| record.nodes.get(name).and_then(|obs| obs.lag_ms);
            if let (Some(a), Some(b)) = (lag("a"), lag("b")) {
                let block = parse_hash(&record.hash);
                let diff = (f64::from(b) - f64::from(a)) / 1_000.0;
                timed.push(diff - truth[&block]);
            }
        }
        assert!(timed.len() > 10_000, "{}", timed.len());
        let (error, se) = mean_se(&timed);
        assert!(
            error.abs() < 3.0 * se,
            "timed: error {error} ticks, SE {se}"
        );
        let (bias, se) = mean_se(&old);
        println!("the old rule's bias: {bias:.3} ticks (SE {se:.4})");
        assert!(bias > 3.0 * se, "old: bias {bias} ticks, SE {se}");
    }

    fn parse_hash(hex: &str) -> [u8; 32] {
        crate::rpc::parse_hash(hex).expect("a hash the tracker wrote")
    }
}
