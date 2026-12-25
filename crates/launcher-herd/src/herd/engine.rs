//! The agreement engine, one per network (docs/HERD.md, Agreement). Sans-IO: a round starts
//! with the nodes' facts ([`Engine::begin`]), asks for probes and takes their answers
//! ([`Engine::answer`]) until it needs no more, then classifies the nodes and the herd
//! ([`Engine::finish`]). It has no clock of its own: durations come from [`Now::mono`], and
//! [`Now::wall`] only judges how old the statistics are and detects a wake.
//!
//! Once the round's own probes are answered, the same round runs the split check
//! ([`HerdView::splits`]): every pair of chains its nodes are on, syncing nodes included,
//! searched down to genesis. Its probes share the round's budget and come after the engine's,
//! and its answers are kept apart, so the agreement is the same with it or without it. A split
//! it can't check again in a round stays as the last round showed it.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime},
};

use launcher_types::{
    ExitClass, Level, Network, NodeId, NodeKind, NodeStats, Phase, STALE_AFTER, SYNCED_PROGRESS,
    herd::{
        BlockRef, Branch, BuildTag, ExcludedWhy, Family, HerdState, HerdView, NodeInHerd, Relation,
        Side, Split as ChainSplit,
    },
};

use super::{
    roles::family,
    search::{Answers, Fork, Outcome, Placed, Placement, Probe, ProbeResult, fork_search, place},
    spacing::{
        DEBOUNCE, MAX_REORG, PROBATION, SHORT_PROBATION, SpacingMeter, Thresholds, target_spacing,
    },
    verdict,
};

/// The most probes one round asks, the split check's included; the rest wait for the next
/// round.
pub const MAX_PROBES: usize = 64;

/// The most split-check hints kept, one for each pair of nodes on two sides of a split.
const MAX_SPLIT_HINTS: usize = 256;

/// A round this much later by the wall clock than by the monotonic one followed a sleep.
const WAKE_SLACK: Duration = Duration::from_secs(30);

/// Rounds come every 10 s: one this long after the last by the monotonic clock followed a
/// time nobody looked, such as a sleep where that clock counts it (Windows).
const WAKE_GAP: Duration = Duration::from_secs(60);

/// A node not answering this long wants a look.
const UNKNOWN_ATTENTION: Duration = Duration::from_secs(30);

/// How long a catching-up node's check against the main branch holds while its tip moves up:
/// each new tip would otherwise cost the main branch's top node a `getblockhash` every round,
/// about six a minute for each node that syncs, on top of Zeal's own polls of it.
pub const CATCHING_CHECK_EVERY: Duration = Duration::from_secs(5 * 60);

/// A node whose probes failed for two rounds is set aside this long, so the others are
/// placed without it, and then asked again.
const ASIDE_FOR: Duration = Duration::from_secs(30);

/// What the engine needs to know of one node for a round.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberFacts {
    pub id: NodeId,
    pub name: String,
    pub kind: NodeKind,
    /// Its program for people ([`launcher_types::NodeProgram::label`]).
    pub program: String,
    /// The build its current run executes ([`launcher_types::BuildId::tag`]), once hashed.
    pub build: Option<BuildTag>,
    pub phase: Phase,
    /// When its current run was spawned ([`launcher_types::Status::started_at`]): another
    /// time is another run, also one whose start and end no round saw.
    pub started_at: Option<SystemTime>,
    /// Its newest statistics, with [`NodeStats::best`].
    pub stats: Option<NodeStats>,
}

/// The time of a round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Now {
    /// A monotonic clock, for every duration.
    pub mono: Duration,
    /// The wall clock, for the statistics' age and wake detection.
    pub wall: SystemTime,
}

/// What the engine remembers of a node between rounds.
#[derive(Clone, Debug, Default)]
struct Memory {
    tip: Option<BlockRef>,
    /// When its tip last changed, and the main branch's top height then.
    tip_since: Duration,
    main_at_tip: u32,
    /// When its tip last moved from one it had before: not set when it is first seen.
    moved_at: Option<Duration>,
    /// Since when it has been more than the tolerance behind.
    behind_since: Option<Duration>,
    /// Since when it has been more than [`Thresholds::lag_problem_blocks`] behind.
    far_behind_since: Option<Duration>,
    /// Probation: when this run was first seen, whether it was already within tolerance
    /// then, since when it has been within tolerance, and whether it is through.
    seen_at: Option<Duration>,
    short_probation: bool,
    near_since: Option<Duration>,
    through: bool,
    /// It ran with fresh statistics this session: a start is then a restart.
    ran: bool,
    /// The run it was last seen in, by [`MemberFacts::started_at`].
    run: Option<SystemTime>,
    /// It has had fresh statistics in its current run.
    in_run: bool,
    failed_rounds: u32,
    /// Not placed until then: its probes kept failing.
    aside_until: Option<Duration>,
    /// While catching up: when its tip was last checked against the main branch, the tip's
    /// height then, and whether it was on it ([`CATCHING_CHECK_EVERY`]).
    checked: Option<(Duration, u32, bool)>,
    unknown_since: Option<Duration>,
    /// While catching up: where the split check holds it.
    split_tip: Option<SplitHold>,
    shown: Option<Relation>,
    /// A state waiting for the debounce: its kind, since when, and in how many rounds.
    pending: Option<(&'static str, Duration, u32)>,
}

/// Where the split check holds a catching-up node while its tip climbs, for
/// [`CATCHING_CHECK_EVERY`]: at one tip, with the other nodes' hashes it read at the heights
/// that place it and find its forks. Their new tips would drop those answers within
/// [`MAX_REORG`] and ask them again in every round; held, they are the node's check for the
/// hold, as the engine's own check of it is.
#[derive(Clone, Debug)]
struct SplitHold {
    since: Duration,
    tip: BlockRef,
    read: BTreeMap<(NodeId, u32), String>,
}

impl Memory {
    /// Ends a run no round saw stop, as a round that saw it would have: the next run starts
    /// its probation, its stall timer, its count of failed probes and the state it shows
    /// afresh.
    fn end_unseen_run(&mut self) {
        self.in_run = false;
        self.failed_rounds = 0;
        self.aside_until = None;
        self.checked = None;
        self.split_tip = None;
        self.seen_at = None;
        self.near_since = None;
        self.through = false;
        self.behind_since = None;
        self.far_behind_since = None;
        self.unknown_since = None;
        self.shown = None;
        self.pending = None;
    }
}

/// Where a node goes this round, before placement.
#[derive(Clone, Debug, PartialEq)]
enum Lane {
    Out(ExcludedWhy),
    /// It suddenly reports the genesis block.
    Genesis,
    /// Syncing, or far below while its tip moves: one placement read.
    Catching(BlockRef, f64),
    /// Placed among the others.
    Near(BlockRef, f64),
    /// Its probes kept failing: not placed for a while, so it holds up no one.
    Aside,
}

#[derive(Clone, Debug)]
struct Member {
    id: NodeId,
    name: String,
    family: Family,
    program: String,
    lane: Lane,
    tip: Option<BlockRef>,
    /// Its tip differs from the one it had when last seen: a block new to it.
    new_tip: bool,
}

#[derive(Clone, Debug, Default)]
struct Round {
    now: Option<Now>,
    members: Vec<Member>,
    asked: BTreeSet<Probe>,
    /// The split check's nodes and the tips it places them at.
    split_tips: Vec<(NodeId, BlockRef)>,
    /// The probes only the split check asked: their answers are its own.
    split_asked: BTreeSet<Probe>,
    /// How many of the nodes run: with fewer than two the herd is off.
    running: usize,
}

/// What the answers so far say.
#[derive(Clone, Debug, Default)]
struct Analysis {
    placement: Placement,
    /// For each branch but the main one (index 0), where it splits from the main one, once
    /// found.
    forks: Vec<Option<Fork>>,
    /// For each catching-up node, whether its tip is on the main branch.
    checks: BTreeMap<NodeId, Option<bool>>,
    /// The checks this round made, by node, with the height checked: not those it kept.
    checked: Vec<(NodeId, u32, bool)>,
    needs: Vec<Probe>,
    /// The split check's splits and probes, once the engine needs none.
    splits: Vec<ChainSplit>,
    split_needs: Vec<Probe>,
    /// Once the split check placed its nodes: the branch each is on.
    split_branch: Option<BTreeMap<NodeId, usize>>,
    /// The pairs of those branches it finished, with whether they split; a pair missing
    /// waits for a probe that failed or that the next round asks.
    split_pairs: BTreeMap<(usize, usize), bool>,
}

/// The engine of one network's herd.
#[derive(Clone, Debug)]
pub struct Engine {
    network: Network,
    answers: Answers,
    round: Round,
    memory: BTreeMap<NodeId, Memory>,
    /// The last fork found for each pair of branch tops, tried first next round.
    forks: BTreeMap<(NodeId, NodeId), u32>,
    /// The split check's answers: the engine's, and those of its own probes, under the tips
    /// it holds its catching-up nodes at.
    split_answers: Answers,
    /// The split check's last fork for each pair of nodes on two sides of a split.
    split_forks: BTreeMap<(NodeId, NodeId), u32>,
    /// The splits the last round showed, for those the next one can't check again.
    last_splits: Vec<ChainSplit>,
    /// When each competing branch, by its fork height, was first seen.
    branch_since: BTreeMap<u32, Duration>,
    meter: SpacingMeter,
    /// The main branch's top, when a witness at the top last took a block, and the highest
    /// top it reached: a node back on a block the herd already had brings no new one.
    top: Option<(BlockRef, Duration, u32)>,
    /// No herd stall before the grace has passed since this time: the first round or a wake.
    grace_from: Option<Duration>,
    last: Option<Now>,
}

impl Engine {
    pub fn new(network: Network) -> Self {
        Engine {
            network,
            answers: Answers::default(),
            round: Round::default(),
            memory: BTreeMap::new(),
            forks: BTreeMap::new(),
            split_answers: Answers::default(),
            split_forks: BTreeMap::new(),
            last_splits: Vec::new(),
            branch_since: BTreeMap::new(),
            meter: SpacingMeter::default(),
            top: None,
            grace_from: None,
            last: None,
        }
    }

    pub fn network(&self) -> Network {
        self.network
    }

    /// Starts a round with the nodes' `facts` at `now` and returns the first probes.
    pub fn begin(&mut self, facts: Vec<MemberFacts>, now: Now) -> Vec<Probe> {
        self.wake_check(now);
        let running = facts
            .iter()
            .filter(|fact| fact.phase == Phase::Running)
            .count();
        self.grace_from.get_or_insert(now.mono);
        let top_height = self.top.as_ref().map(|(top, ..)| top.height);
        let network = self.network;
        let mut members: Vec<Member> = facts
            .into_iter()
            .map(|fact| {
                let memory = self.memory.entry(fact.id.clone()).or_default();
                // Another run than the last round saw: the one before ended with no round to
                // see it, while the network had too few running nodes for rounds or within
                // one round's coalescing. It ends now, with the answers kept for it.
                if memory.run != fact.started_at {
                    if memory.run.is_some() {
                        memory.end_unseen_run();
                        self.answers.forget(&fact.id);
                        self.split_answers.forget(&fact.id);
                    }
                    memory.run = fact.started_at;
                }
                let lane = lane_of(&fact, memory, network, now);
                let lane = match lane {
                    Lane::Near(..) if memory.aside_until.is_some_and(|until| now.mono < until) => {
                        Lane::Aside
                    }
                    lane => lane,
                };
                let tip = match &lane {
                    Lane::Catching(tip, _) | Lane::Near(tip, _) => Some(tip.clone()),
                    Lane::Out(_) | Lane::Genesis | Lane::Aside => None,
                };
                let new_tip = tip.is_some() && memory.tip.as_ref() != tip.as_ref();
                match &lane {
                    Lane::Catching(..) | Lane::Near(..) => {
                        let new_run = !memory.in_run;
                        memory.ran = true;
                        memory.in_run = true;
                        if new_tip && memory.tip.is_some() {
                            memory.moved_at = Some(now.mono);
                        }
                        // A new run's stall timer starts afresh, even on the block it had: the
                        // time it was away never reads as stuck.
                        if new_tip || new_run {
                            memory.tip_since = now.mono;
                            memory.main_at_tip =
                                top_height.unwrap_or_else(|| tip.as_ref().map_or(0, |t| t.height));
                        }
                    }
                    Lane::Out(why) => {
                        // A run that ended starts its probation, and its count of failed
                        // probes, again.
                        if !matches!(why, ExcludedWhy::NoStats) {
                            memory.in_run = false;
                            memory.failed_rounds = 0;
                            memory.aside_until = None;
                            memory.checked = None;
                        }
                        memory.seen_at = None;
                        memory.near_since = None;
                        memory.through = false;
                        memory.behind_since = None;
                        memory.far_behind_since = None;
                    }
                    Lane::Genesis | Lane::Aside => {}
                }
                Member {
                    id: fact.id,
                    name: fact.name,
                    family: family(fact.kind, fact.build),
                    program: fact.program,
                    lane,
                    tip,
                    new_tip,
                }
            })
            .collect();
        // Far below the others while its tip moves: catching up, unless it is stuck. Its tip
        // changes at its own poll, not in every round, so it moves while its tip changed
        // within the stall time; past it, it may be stalled.
        let highest = members
            .iter()
            .filter_map(|member| member.tip.as_ref().map(|tip| tip.height))
            .max()
            .unwrap_or(0);
        let spacing = target_spacing(self.network, top_height.unwrap_or(highest));
        let stall = Thresholds::new(self.network, self.meter.effective(spacing)).stall;
        for member in &mut members {
            if let Lane::Near(tip, progress) = &member.lane {
                let memory = &self.memory[&member.id];
                let moving = memory
                    .moved_at
                    .is_some_and(|at| now.mono.saturating_sub(at) < stall);
                let stuck = matches!(memory.shown, Some(Relation::Stalled { .. }));
                if highest - tip.height > MAX_REORG && moving && !stuck {
                    member.lane = Lane::Catching(tip.clone(), *progress);
                }
            }
        }
        for member in &members {
            let memory = self.memory.get_mut(&member.id).expect("added above");
            if member.tip.is_some() {
                memory.tip.clone_from(&member.tip);
            }
        }
        let present: BTreeSet<NodeId> = members.iter().map(|member| member.id.clone()).collect();
        self.memory.retain(|id, _| present.contains(id));
        self.answers.begin(members.iter().filter_map(|member| {
            member
                .tip
                .as_ref()
                .map(|tip| (member.id.clone(), tip.clone()))
        }));
        let split_tips = self.split_tips(&members, now);
        self.split_answers.begin(split_tips.iter().cloned());
        self.round = Round {
            now: Some(now),
            members,
            asked: BTreeSet::new(),
            split_tips,
            split_asked: BTreeSet::new(),
            running,
        };
        self.restore_held_reads();
        self.step()
    }

    /// The split check's nodes, with the tips it places them at: every node at the tip or
    /// catching up, above height 3 (consmon's rule), but not one set aside or running another
    /// network. A catching-up node is held at one tip while its tip climbs, for
    /// [`CATCHING_CHECK_EVERY`], with the answers that place it ([`SplitHold`]), so neither its
    /// new tips nor the top node's cost the top node a `getblockhash` in every round.
    fn split_tips(&mut self, members: &[Member], now: Now) -> Vec<(NodeId, BlockRef)> {
        let mut tips = Vec::new();
        for member in members {
            let memory = self
                .memory
                .get_mut(&member.id)
                .expect("every member is remembered");
            let (tip, catching) = match &member.lane {
                Lane::Near(tip, _) if tip.height > 3 => (tip, false),
                Lane::Catching(tip, _) if tip.height > 3 => (tip, true),
                _ => {
                    memory.split_tip = None;
                    continue;
                }
            };
            if !catching {
                memory.split_tip = None;
                tips.push((member.id.clone(), tip.clone()));
                continue;
            }
            let held = memory.split_tip.take().filter(|hold| {
                tip.height >= hold.tip.height
                    && now.mono.saturating_sub(hold.since) < CATCHING_CHECK_EVERY
            });
            let hold = memory.split_tip.insert(held.unwrap_or_else(|| SplitHold {
                since: now.mono,
                tip: tip.clone(),
                read: BTreeMap::new(),
            }));
            tips.push((member.id.clone(), hold.tip.clone()));
        }
        tips
    }

    /// Gives the split check back the answers its catching-up nodes hold
    /// ([`SplitHold::read`]), after [`Answers::begin`] dropped them for the new tips. A node
    /// out of this round, or now at or below a height, loses those it gave: its chain may have
    /// changed.
    fn restore_held_reads(&mut self) {
        let tips: BTreeMap<&NodeId, u32> = self
            .round
            .split_tips
            .iter()
            .map(|(id, tip)| (id, tip.height))
            .collect();
        let holds = self.memory.values_mut();
        for hold in holds.filter_map(|memory| memory.split_tip.as_mut()) {
            hold.read
                .retain(|(node, height), _| tips.get(node).is_some_and(|tip| tip > height));
            for ((node, height), hash) in &hold.read {
                let probe = Probe {
                    node: node.clone(),
                    height: *height,
                };
                self.split_answers
                    .record(probe, ProbeResult::Hash(hash.clone()));
            }
        }
    }

    /// Keeps, in each catching-up node's hold, the other nodes' hashes this round read at its
    /// held height, which places it, and at the heights of its forks' hints, which find them.
    fn keep_held_reads(&mut self) {
        let tips = &self.round.split_tips;
        for (id, _) in tips {
            let Some(hold) = self
                .memory
                .get_mut(id)
                .and_then(|memory| memory.split_tip.as_mut())
            else {
                continue;
            };
            let mut heights = vec![hold.tip.height];
            for ((x, y), at) in &self.split_forks {
                if x == id || y == id {
                    heights.push(*at);
                    heights.extend(at.checked_sub(1));
                }
            }
            for (node, tip) in tips.iter().filter(|(node, _)| node != id) {
                for &height in heights.iter().filter(|&&height| height < tip.height) {
                    if let Some(hash) = self.split_answers.hash(node, height) {
                        hold.read.insert((node.clone(), height), hash.to_owned());
                    }
                }
            }
        }
    }

    /// Takes answers to this round's probes and returns the next ones; none when the round
    /// can finish. Answers to probes this round did not ask are ignored.
    pub fn answer(&mut self, answers: Vec<(Probe, ProbeResult)>) -> Vec<Probe> {
        for (probe, result) in answers {
            if self.round.split_asked.contains(&probe) {
                self.split_answers.record(probe, result);
            } else if self.round.asked.contains(&probe) {
                self.split_answers.record(probe.clone(), result.clone());
                self.answers.record(probe, result);
            }
        }
        self.step()
    }

    /// Runs a whole round, answering each probe with `ask`: for the browser mock and tests.
    pub fn round(
        &mut self,
        facts: Vec<MemberFacts>,
        now: Now,
        mut ask: impl FnMut(&Probe) -> ProbeResult,
    ) -> HerdView {
        let mut probes = self.begin(facts, now);
        while !probes.is_empty() {
            let answers = probes
                .into_iter()
                .map(|probe| {
                    let result = ask(&probe);
                    (probe, result)
                })
                .collect();
            probes = self.answer(answers);
        }
        self.finish()
    }

    fn step(&mut self) -> Vec<Probe> {
        let analysis = self.analyse();
        let mut next = Vec::new();
        // The split check's probes wait until the engine needs none.
        let split = analysis.needs.is_empty();
        let needs = if split {
            analysis.split_needs
        } else {
            analysis.needs
        };
        let round = &mut self.round;
        for probe in needs {
            if round.asked.len() + round.split_asked.len() >= MAX_PROBES {
                break;
            }
            let new = if split {
                !round.asked.contains(&probe) && round.split_asked.insert(probe.clone())
            } else {
                round.asked.insert(probe.clone())
            };
            if new {
                next.push(probe);
            }
        }
        next
    }

    /// The engine's analysis, then the split check's once the engine needs no probe.
    fn analyse(&self) -> Analysis {
        let mut analysis = self.analyse_herd();
        if analysis.needs.is_empty() {
            self.check_splits(&mut analysis);
        }
        analysis
    }

    /// The split check (docs/HERD.md, Splits): its nodes placed on chains, and each pair of
    /// chains searched down to genesis, a split when they differ more than 3 blocks below the
    /// lower top.
    fn check_splits(&self, analysis: &mut Analysis) {
        let placement = place(&self.split_answers, &self.round.split_tips);
        if !placement.needs.is_empty() {
            analysis.split_needs = placement.needs;
            return;
        }
        let branches = &placement.branches;
        let branch_of = branches.iter().enumerate().flat_map(|(index, placed)| {
            placed
                .members
                .iter()
                .map(move |(id, _)| (id.clone(), index))
        });
        analysis.split_branch = Some(branch_of.collect());
        for (i, a) in branches.iter().enumerate() {
            for (j, b) in branches.iter().enumerate().skip(i + 1) {
                let hi = a.top.height.min(b.top.height);
                let hint = self
                    .split_forks
                    .get(&pair(&a.top_node, &b.top_node))
                    .copied();
                let search =
                    fork_search(&self.split_answers, &a.top_node, &b.top_node, hi, hint, 0);
                let found = match search {
                    Outcome::Done(fork) if fork.at.saturating_add(3) <= hi => {
                        let split = self.split(a, b, fork.at);
                        let found = split.is_some();
                        analysis.splits.extend(split);
                        found.then_some(true)
                    }
                    // A race at the tips.
                    Outcome::Done(_) => Some(false),
                    Outcome::Need(probes) => {
                        analysis.split_needs.extend(probes);
                        None
                    }
                    Outcome::Failed => None,
                };
                if let Some(found) = found {
                    analysis.split_pairs.insert((i, j), found);
                }
            }
        }
    }

    /// This round's splits, and the last round's that it could not check again
    /// (docs/HERD.md, Splits): one of its nodes was set aside, is restarting or not
    /// answering, or a probe its pair needs failed or waits for the next round. A split goes
    /// when a finished check finds its sides joined or racing, when one of its nodes left
    /// (below), and when fewer than two nodes run, as the herd then shows none. Carried, it
    /// takes the place of this round's splits of fewer of its nodes, so it keeps its name.
    fn carry_splits(&self, analysis: &Analysis, mut splits: Vec<ChainSplit>) -> Vec<ChainSplit> {
        if self.round.running < 2 {
            return splits;
        }
        for old in &self.last_splits {
            if old.a.iter().chain(&old.b).any(|id| self.left_splits(id)) {
                continue;
            }
            let mut unknown = false;
            let mut apart = true;
            for x in &old.a {
                for y in &old.b {
                    match split_between(analysis, x, y) {
                        Some(split) => apart &= split,
                        None => unknown = true,
                    }
                }
            }
            if !unknown || !apart {
                continue;
            }
            let side = |ids: &[NodeId]| ids.iter().cloned().collect::<BTreeSet<_>>();
            let (a, b) = (side(&old.a), side(&old.b));
            let within = |new: &ChainSplit| {
                let (na, nb) = (side(&new.a), side(&new.b));
                (na.is_subset(&a) && nb.is_subset(&b)) || (na.is_subset(&b) && nb.is_subset(&a))
            };
            splits.retain(|new| !within(new));
            splits.push(old.clone());
        }
        splits
    }

    /// Whether node `id` left the split check this round: it is no longer one of the herd's
    /// nodes, it stopped, halted or runs another network, or its chain starts again from
    /// genesis (at or below height 3, as [`Engine::split_tips`] has it). One set aside,
    /// restarting or not answering is only not checked.
    fn left_splits(&self, id: &NodeId) -> bool {
        let Some(member) = self.member(id) else {
            return true;
        };
        match &member.lane {
            Lane::Out(why) => !matches!(
                why,
                ExcludedWhy::NoStats | ExcludedWhy::Starting | ExcludedWhy::Restarting
            ),
            Lane::Near(tip, _) | Lane::Catching(tip, _) => tip.height <= 3,
            Lane::Aside | Lane::Genesis => false,
        }
    }

    /// The split of chains `a` and `b`, which first differ at `at`, from the hashes the search
    /// read to find it: both at `at` and the common one below. Without them, as with a probe
    /// that failed, the pair waits for the next round.
    fn split(&self, a: &Placed, b: &Placed, at: u32) -> Option<ChainSplit> {
        let hash =
            |node: &NodeId, height: u32| self.split_answers.hash(node, height).map(str::to_owned);
        let last_common = match at.checked_sub(1) {
            Some(height) => Some(BlockRef {
                height,
                hash: hash(&a.top_node, height)?,
            }),
            None => None,
        };
        let nodes = |placed: &Placed| placed.members.iter().map(|(id, _)| id.clone()).collect();
        Some(ChainSplit {
            a: nodes(a),
            b: nodes(b),
            tip_a: a.top.clone(),
            tip_b: b.top.clone(),
            last_common,
            first_divergent: (at, hash(&a.top_node, at)?, hash(&b.top_node, at)?),
            past_rollback: a.top.height.min(b.top.height).saturating_sub(at) >= MAX_REORG,
        })
    }

    fn analyse_herd(&self) -> Analysis {
        let near: Vec<(NodeId, BlockRef)> = self
            .round
            .members
            .iter()
            .filter_map(|member| match &member.lane {
                Lane::Near(tip, _) => Some((member.id.clone(), tip.clone())),
                _ => None,
            })
            .collect();
        let placement = place(&self.answers, &near);
        let mut analysis = Analysis {
            needs: placement.needs.clone(),
            placement,
            ..Analysis::default()
        };
        if !analysis.needs.is_empty() {
            return analysis;
        }
        let Some(main) = analysis.placement.branches.first().cloned() else {
            return analysis;
        };
        analysis.forks.push(None);
        for branch in analysis.placement.branches.iter().skip(1) {
            let hi = main.top.height.min(branch.top.height);
            let hint = self
                .forks
                .get(&pair(&main.top_node, &branch.top_node))
                .copied();
            let floor = hi.saturating_sub(MAX_REORG);
            match fork_search(
                &self.answers,
                &main.top_node,
                &branch.top_node,
                hi,
                hint,
                floor,
            ) {
                Outcome::Done(fork) => analysis.forks.push(Some(fork)),
                Outcome::Need(probes) => {
                    analysis.needs.extend(probes);
                    analysis.forks.push(None);
                }
                Outcome::Failed => analysis.forks.push(None),
            }
        }
        let now = self.round.now.map(|now| now.mono);
        for member in &self.round.members {
            if let Lane::Catching(tip, _) = &member.lane {
                // A check of a lower tip within CATCHING_CHECK_EVERY holds: the node climbs
                // the chain it was on. A tip lower than the one checked is a new look.
                let kept = self
                    .memory
                    .get(&member.id)
                    .and_then(|memory| memory.checked)
                    .filter(|&(at, height, _)| {
                        tip.height >= height
                            && now.is_some_and(|now| now.saturating_sub(at) < CATCHING_CHECK_EVERY)
                    })
                    .map(|(_, _, same)| same);
                let same = if tip.height > main.top.height {
                    None
                } else if kept.is_some() {
                    kept
                } else {
                    match self.answers.holds(&main.top_node, tip) {
                        Outcome::Done(same) => {
                            analysis.checked.push((member.id.clone(), tip.height, same));
                            Some(same)
                        }
                        Outcome::Need(probes) => {
                            analysis.needs.extend(probes);
                            None
                        }
                        Outcome::Failed => None,
                    }
                };
                analysis.checks.insert(member.id.clone(), same);
            }
        }
        analysis
    }

    /// Classifies the nodes and the herd with what the round found.
    pub fn finish(&mut self) -> HerdView {
        let Some(now) = self.round.now else {
            return HerdView::off(self.network, SystemTime::UNIX_EPOCH);
        };
        let mut analysis = self.analyse();
        let found = std::mem::take(&mut analysis.splits);
        for split in &found {
            for (a, b) in split
                .a
                .iter()
                .flat_map(|a| split.b.iter().map(move |b| (a, b)))
            {
                self.split_forks.insert(pair(a, b), split.first_divergent.0);
            }
        }
        if self.split_forks.len() > MAX_SPLIT_HINTS {
            self.split_forks.clear();
        }
        self.keep_held_reads();
        let chain_splits = self.carry_splits(&analysis, found);
        self.last_splits.clone_from(&chain_splits);
        for (id, height, same) in &analysis.checked {
            if let Some(memory) = self.memory.get_mut(id) {
                memory.checked = Some((now.mono, *height, *same));
            }
        }
        let branches = &analysis.placement.branches;
        let main = branches.first();

        // The main top, and the spacing the time rules use. With no node placed (every one
        // stopped, starting or not answering) nobody watches the top: its quiet time starts
        // again when a node is back, so the time away never reads as a herd stall. The top
        // drops while its node is away; only blocks above the highest top are new to the
        // herd, and a node back on the block it had takes none.
        if let Some(main) = main {
            let took_block = main.members.iter().any(|(id, height)| {
                *height == main.top.height && self.member(id).is_some_and(|member| member.new_tip)
            });
            match &mut self.top {
                Some((top, since, high)) if main.top.height > top.height => {
                    if main.top.height > *high {
                        self.meter
                            .record(now.mono.saturating_sub(*since), main.top.height - *high);
                        *high = main.top.height;
                        *since = now.mono;
                    } else if took_block {
                        *since = now.mono;
                    }
                    *top = main.top.clone();
                }
                Some((top, ..)) => *top = main.top.clone(),
                None => self.top = Some((main.top.clone(), now.mono, main.top.height)),
            }
        } else {
            self.top = None;
        }
        let reference = self.top.as_ref().map(|(top, ..)| top.height).or_else(|| {
            self.round
                .members
                .iter()
                .filter_map(|member| member.tip.as_ref().map(|tip| tip.height))
                .max()
        });
        let target = target_spacing(self.network, reference.unwrap_or(0));
        let rules = Thresholds::new(self.network, self.meter.effective(target));

        // Probation, against the top of each node's own branch.
        let branch_of = |id: &NodeId| {
            branches
                .iter()
                .position(|branch| branch.members.iter().any(|(member, _)| member == id))
        };
        for member in &self.round.members {
            let memory = self
                .memory
                .get_mut(&member.id)
                .expect("every member is remembered");
            let Lane::Near(tip, _) = &member.lane else {
                continue;
            };
            let Some(index) = branch_of(&member.id) else {
                continue;
            };
            let within = branches[index].top.height - tip.height <= rules.tolerance;
            if memory.seen_at.is_none() {
                memory.seen_at = Some(now.mono);
                memory.short_probation = within;
            }
            if within {
                let since = *memory.near_since.get_or_insert(now.mono);
                let needed = if memory.short_probation {
                    SHORT_PROBATION
                } else {
                    PROBATION
                };
                if now.mono.saturating_sub(since) >= needed {
                    memory.through = true;
                }
            } else {
                memory.near_since = None;
            }
        }

        // The splits: which side each real fork's nodes are on.
        let at_tip = self
            .round
            .members
            .iter()
            .filter(|member| {
                matches!(member.lane, Lane::Near(..)) && self.memory[&member.id].through
            })
            .count();
        let mut splits: Vec<Option<Split>> = vec![None; branches.len()];
        if let Some(main) = main {
            for (index, branch) in branches.iter().enumerate().skip(1) {
                let Some(fork) = analysis.forks.get(index).copied().flatten() else {
                    continue;
                };
                let since = *self.branch_since.entry(fork.at).or_insert(now.mono);
                let side_len = branch.top.height + 1 - fork.at;
                let main_len = main.top.height + 1 - fork.at;
                let longer = side_len.max(main_len);
                let race = longer <= rules.race_blocks
                    || (longer == rules.race_blocks + 1
                        && now.mono.saturating_sub(since) < rules.race_for);
                let above = |placed: &super::search::Placed| -> Vec<NodeId> {
                    placed
                        .members
                        .iter()
                        .filter(|(id, height)| *height >= fork.at && self.memory[id].through)
                        .map(|(id, _)| id.clone())
                        .collect()
                };
                let (main_side, other_side) = (above(main), above(branch));
                let families = |ids: &[NodeId]| -> Vec<Family> {
                    ids.iter()
                        .filter_map(|id| self.member(id))
                        .map(|member| member.family)
                        .collect()
                };
                let (main_families, other_families) = (families(&main_side), families(&other_side));
                let disjoint = main_families
                    .iter()
                    .all(|family| !other_families.contains(family));
                let side = if !main_side.is_empty() && !other_side.is_empty() && disjoint {
                    Side::Implementations
                } else if main_side.len() > at_tip / 2 {
                    Side::Minority
                } else {
                    Side::NoMajority
                };
                splits[index] = Some(Split {
                    fork,
                    race,
                    side,
                    side_len,
                    main_len,
                    main_side,
                });
            }
        }
        let live_forks: BTreeSet<u32> =
            splits.iter().flatten().map(|split| split.fork.at).collect();
        self.branch_since.retain(|at, _| live_forks.contains(at));
        // The main branch's nodes on the far side of a split nobody wins. A branch of one
        // block is a block the others replaced: its node is stuck on it, and the main
        // branch's nodes are not on a fork.
        let contested: Vec<&Split> = splits
            .iter()
            .flatten()
            .filter(|split| !split.race && split.side != Side::Minority && split.side_len >= 2)
            .collect();

        // Each node's state this round, then debounced.
        let main_top = main.map(|branch| branch.top.height);
        let mut nodes = Vec::new();
        for member in self.round.members.clone() {
            let failed = self.answers.failed_for(&member.id);
            let memory = self.memory.get_mut(&member.id).expect("remembered");
            match &member.lane {
                Lane::Aside => {}
                _ if failed => {
                    memory.failed_rounds += 1;
                    if memory.failed_rounds >= 2 {
                        memory.aside_until = Some(now.mono + ASIDE_FOR);
                    }
                }
                Lane::Near(..) => {
                    memory.failed_rounds = 0;
                    memory.aside_until = None;
                }
                _ => {}
            }
            let raw = match &member.lane {
                Lane::Out(why) => Some(Relation::Excluded { why: *why }),
                Lane::Genesis | Lane::Aside => Some(Relation::Unknown),
                Lane::Catching(_, progress) => Some(Relation::CatchingUp {
                    progress: *progress,
                    same_chain: analysis.checks.get(&member.id).copied().flatten(),
                }),
                Lane::Near(tip, progress) => match branch_of(&member.id) {
                    _ if memory.failed_rounds >= 2 => Some(Relation::Unknown),
                    None => None,
                    Some(index) if !memory.through => Some(Relation::CatchingUp {
                        progress: *progress,
                        // Another chain only on a real fork, with a branch of its own at
                        // least 2 blocks long: a competing block or one the others replaced
                        // is no sign of another network.
                        same_chain: if index == 0 {
                            Some(true)
                        } else {
                            match &splits[index] {
                                Some(split) if !split.race && tip.height > split.fork.at => {
                                    Some(false)
                                }
                                _ => None,
                            }
                        },
                    }),
                    Some(0) => {
                        let main_top = main_top.unwrap_or(tip.height);
                        match contested
                            .iter()
                            .find(|split| split.main_side.contains(&member.id))
                        {
                            Some(split) => Some(Relation::Forked {
                                at: split.fork.at,
                                own: split.main_len,
                                main: split.side_len,
                                side: split.side,
                                deep: split.fork.deep || split.main_len > MAX_REORG,
                                bound: split.fork.deep,
                            }),
                            None => behind(memory, tip.height, main_top, false, &rules, now),
                        }
                    }
                    Some(index) => match &splits[index] {
                        None => None,
                        Some(split) if tip.height < split.fork.at => behind(
                            memory,
                            tip.height,
                            main_top.unwrap_or(0),
                            false,
                            &rules,
                            now,
                        ),
                        Some(split) if split.race => Some(Relation::Racing { at: split.fork.at }),
                        Some(split) => {
                            let own = tip.height + 1 - split.fork.at;
                            if own >= 2 {
                                Some(Relation::Forked {
                                    at: split.fork.at,
                                    own,
                                    main: split.main_len,
                                    side: split.side,
                                    deep: split.fork.deep || own > MAX_REORG,
                                    bound: split.fork.deep,
                                })
                            } else {
                                // One block the others replaced: judged like a node at the
                                // fork point, and until it is stuck it keeps its state.
                                match behind(
                                    memory,
                                    split.fork.at.saturating_sub(1),
                                    main_top.unwrap_or(0),
                                    true,
                                    &rules,
                                    now,
                                ) {
                                    Some(stalled @ Relation::Stalled { .. }) => Some(stalled),
                                    _ => None,
                                }
                            }
                        }
                    },
                },
            };
            let shown = settle(memory, raw, now.mono);
            if matches!(shown, Relation::Unknown) {
                memory.unknown_since.get_or_insert(now.mono);
            } else {
                memory.unknown_since = None;
            }
            let level = node_level(&shown, memory, &rules, now.mono);
            let (word, sentence) = verdict::describe(&member.name, &shown);
            nodes.push(NodeInHerd {
                id: member.id.clone(),
                name: member.name.clone(),
                family: member.family,
                program: member.program.clone(),
                tip: member.tip.clone(),
                relation: shown,
                level,
                word,
                sentence,
            });
        }

        // Remember the forks for the next round.
        if let Some(main) = main {
            for (index, branch) in branches.iter().enumerate().skip(1) {
                if let Some(fork) = analysis.forks.get(index).copied().flatten() {
                    self.forks
                        .insert(pair(&main.top_node, &branch.top_node), fork.at);
                }
            }
        }
        if self.forks.len() > 64 {
            self.forks.clear();
        }

        // The herd.
        let witnesses: Vec<&NodeInHerd> = nodes.iter().collect();
        let at_tip_nodes: Vec<&NodeInHerd> = witnesses
            .iter()
            .copied()
            .filter(|node| {
                !matches!(
                    node.relation,
                    Relation::Excluded { .. } | Relation::CatchingUp { .. } | Relation::Unknown
                )
            })
            .collect();
        let running: Vec<&NodeInHerd> = witnesses
            .iter()
            .copied()
            .filter(|node| counts_in_n(node))
            .collect();
        let quiet_for = self.top.as_ref().map_or(Duration::ZERO, |(_, since, _)| {
            now.mono.saturating_sub(*since)
        });
        let past_grace = self
            .grace_from
            .is_some_and(|from| now.mono.saturating_sub(from) >= rules.grace);
        // The worst level among the running witnesses that do not agree: one on another chain
        // or not answering is a problem or wants a look, however many others are at the tip.
        let worst = running
            .iter()
            .filter(|node| !agrees(node))
            .map(|node| node.level)
            .max()
            .unwrap_or(Level::Neutral)
            .max(Level::Neutral);
        let (state, level) = if witnesses.len() < 2 {
            (HerdState::Off, Level::Neutral)
        } else if at_tip_nodes.is_empty() {
            (HerdState::Checking, Level::Neutral)
        } else if nodes
            .iter()
            .any(|node| matches!(node.relation, Relation::Forked { .. }))
        {
            (HerdState::Split, Level::Problem)
        } else if past_grace && quiet_for >= rules.herd_stall {
            let problem = rules
                .herd_stall_problem
                .is_some_and(|after| quiet_for >= after);
            (
                HerdState::Stalled,
                if problem {
                    Level::Problem
                } else {
                    Level::Attention
                },
            )
        } else if at_tip_nodes.len() == 1 {
            (HerdState::Single, worst)
        } else if running.iter().filter(|node| agrees(node)).count() < running.len() {
            (HerdState::Degraded, worst)
        } else {
            (HerdState::Agreed, Level::Healthy)
        };
        let top = main.map(|branch| branch.top.clone());
        let view_branches: Vec<Branch> = branches
            .iter()
            .enumerate()
            .map(|(index, branch)| {
                let fork = analysis.forks.get(index).copied().flatten();
                Branch {
                    fork_at: fork.map(|fork| fork.at),
                    deep: fork.is_some_and(|fork| fork.deep),
                    top: branch.top.clone(),
                    nodes: branch.members.iter().map(|(id, _)| id.clone()).collect(),
                }
            })
            .collect();
        let headline = verdict::headline(&verdict::Herd {
            network: self.network,
            state,
            top: top.as_ref(),
            nodes: &nodes,
            branches: &view_branches,
            quiet_for,
        });
        let view = HerdView {
            network: self.network,
            state,
            level,
            top,
            spacing_secs: secs(target),
            effective_spacing_secs: secs(rules.spacing),
            headline,
            branches: view_branches,
            nodes,
            splits: chain_splits,
            updated_at: now.wall,
        };
        self.last = Some(now);
        view
    }

    fn member(&self, id: &NodeId) -> Option<&Member> {
        self.round.members.iter().find(|member| &member.id == id)
    }

    /// A round much later by the wall clock than by the monotonic one followed a sleep, and
    /// so did one long after the last by the monotonic clock, which counts a sleep on Windows:
    /// the timers start again, and the herd gets its grace.
    fn wake_check(&mut self, now: Now) {
        let Some(last) = self.last else {
            return;
        };
        let wall = now.wall.duration_since(last.wall).unwrap_or_default();
        let mono = now.mono.saturating_sub(last.mono);
        if wall > mono + WAKE_SLACK || mono > WAKE_GAP {
            self.grace_from = Some(now.mono);
            if let Some((_, since, _)) = &mut self.top {
                *since = now.mono;
            }
            for memory in self.memory.values_mut() {
                memory.tip_since = now.mono;
                memory.behind_since = None;
                memory.far_behind_since = None;
            }
        }
    }
}

/// A real or racing split of one branch from the main one.
#[derive(Clone, Debug)]
struct Split {
    fork: Fork,
    race: bool,
    side: Side,
    side_len: u32,
    main_len: u32,
    /// The main branch's nodes through probation above the fork.
    main_side: Vec<NodeId>,
}

/// Whether a node agrees with the main branch: on it within the tolerance, or racing.
pub(super) fn agrees(node: &NodeInHerd) -> bool {
    matches!(
        node.relation,
        Relation::InAgreement { .. } | Relation::Racing { .. }
    )
}

/// Whether a witness counts in the herd's "of n": every one but those stopped, stopping,
/// starting for the first time or halted. A node restarting or whose RPC stopped answering
/// is still one the user runs, so the others can't read as all of them agreeing.
pub(super) fn counts_in_n(node: &NodeInHerd) -> bool {
    match node.relation {
        Relation::Excluded { why } => {
            matches!(why, ExcludedWhy::Restarting | ExcludedWhy::NoStats)
        }
        _ => true,
    }
}

/// Whether this round's split check found nodes `x` and `y` on chains that split; `None` when
/// it can't tell: one was not placed, or a probe their pair needs failed or waits.
fn split_between(analysis: &Analysis, x: &NodeId, y: &NodeId) -> Option<bool> {
    let branch = analysis.split_branch.as_ref()?;
    let (i, j) = (*branch.get(x)?, *branch.get(y)?);
    if i == j {
        return Some(false);
    }
    analysis.split_pairs.get(&(i.min(j), i.max(j))).copied()
}

fn pair(a: &NodeId, b: &NodeId) -> (NodeId, NodeId) {
    if a <= b {
        (a.clone(), b.clone())
    } else {
        (b.clone(), a.clone())
    }
}

fn secs(duration: Duration) -> u32 {
    u32::try_from(duration.as_secs()).unwrap_or(u32::MAX)
}

/// The name zebrad gives `network` in `getblockchaininfo`'s `chain` ([`NodeStats::chain`]).
fn chain_name(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "main",
        Network::Testnet => "test",
    }
}

/// Where a node goes this round, from its facts, in `network`'s herd.
fn lane_of(fact: &MemberFacts, memory: &Memory, network: Network, now: Now) -> Lane {
    let start = if memory.ran {
        ExcludedWhy::Restarting
    } else {
        ExcludedWhy::Starting
    };
    match &fact.phase {
        Phase::Running => {}
        Phase::Starting | Phase::Backoff { .. } => return Lane::Out(start),
        Phase::Stopping => return Lane::Out(ExcludedWhy::Stopping),
        Phase::Failed {
            class: ExitClass::EosHalt,
        } => return Lane::Out(ExcludedWhy::EndOfSupport),
        Phase::Failed { .. } | Phase::Stopped => return Lane::Out(ExcludedWhy::Stopped),
    }
    // A sample from a clock that runs ahead counts as fresh.
    let fresh = |stats: &NodeStats| match now.wall.duration_since(stats.updated_at) {
        Ok(age) => age <= STALE_AFTER,
        Err(_) => true,
    };
    // A run that has not answered yet is still starting.
    let silent = Lane::Out(if memory.in_run {
        ExcludedWhy::NoStats
    } else {
        start
    });
    let Some(stats) = fact.stats.as_ref().filter(|stats| fresh(stats)) else {
        return silent;
    };
    // Its tips are no witness of this network when zebrad runs another one: its spec names
    // this network, but the zebrad.toml it started with names another. An empty name is
    // unknown.
    if !stats.chain.is_empty() && stats.chain != chain_name(network) {
        return Lane::Out(ExcludedWhy::OtherNetwork);
    }
    let Some(tip) = stats.best.clone() else {
        return silent;
    };
    let progress = stats.verification_progress;
    // Only within one run: a node started again from an empty state reports genesis while it
    // syncs from scratch.
    if tip.height == 0 && memory.in_run && memory.tip.as_ref().is_some_and(|known| known.height > 0)
    {
        return Lane::Genesis;
    }
    // Progress keeps a node in probation catching up. Past it block counts decide: zebrad's
    // progress is its height over one estimated from the clock, so it also drops for a node
    // that is stuck or behind, which must stay stalled or lagging. The rule of 1,000 blocks
    // in `begin` is a node's only way back.
    if progress < SYNCED_PROGRESS && !memory.through {
        Lane::Catching(tip, progress)
    } else {
        Lane::Near(tip, progress)
    }
}

/// The state of a node on the main branch at `height` below its top `main_top`: agreeing
/// within the tolerance, stalled when its tip has not moved for the stall time while the top
/// gained 3 blocks, lagging when more than the tolerance behind for the lag time, and
/// otherwise still agreeing while its word shows how far behind it is. It also times how long
/// the node has been more than [`Thresholds::lag_problem_blocks`] behind, for its level.
fn behind(
    memory: &mut Memory,
    height: u32,
    main_top: u32,
    replaced_block: bool,
    rules: &Thresholds,
    now: Now,
) -> Option<Relation> {
    let blocks = main_top.saturating_sub(height);
    if blocks > rules.lag_problem_blocks {
        memory.far_behind_since.get_or_insert(now.mono);
    } else {
        memory.far_behind_since = None;
    }
    if blocks <= rules.tolerance && !replaced_block {
        memory.behind_since = None;
        return Some(Relation::InAgreement { behind: blocks });
    }
    let since = *memory.behind_since.get_or_insert(now.mono);
    let unchanged = now.mono.saturating_sub(memory.tip_since);
    if unchanged >= rules.stall && main_top.saturating_sub(memory.main_at_tip) >= 3 {
        return Some(Relation::Stalled {
            at: if replaced_block { height + 1 } else { height },
            replaced_block,
        });
    }
    if blocks > rules.tolerance && now.mono.saturating_sub(since) >= rules.lag {
        return Some(Relation::Lagging { blocks });
    }
    Some(Relation::InAgreement { behind: blocks })
}

/// The kind of a relation, for the debounce.
fn kind(relation: &Relation) -> &'static str {
    match relation {
        Relation::Excluded { .. } => "excluded",
        Relation::CatchingUp { .. } => "catching_up",
        Relation::InAgreement { .. } => "in_agreement",
        Relation::Racing { .. } => "racing",
        Relation::Lagging { .. } => "lagging",
        Relation::Stalled { .. } => "stalled",
        Relation::Forked { .. } => "forked",
        Relation::Unknown => "unknown",
    }
}

/// The state a node shows: a new kind of state only once it held for [`DEBOUNCE`] across
/// two rounds, except a node leaving or entering Excluded, leaving probation (which was its
/// debounce) or not answering (which took two rounds already). `raw` `None` keeps the
/// state.
fn settle(memory: &mut Memory, raw: Option<Relation>, now: Duration) -> Relation {
    let Some(raw) = raw else {
        return memory.shown.clone().unwrap_or(Relation::Excluded {
            why: ExcludedWhy::NoStats,
        });
    };
    let at_once = match &memory.shown {
        None => true,
        Some(shown) => {
            kind(shown) == kind(&raw)
                || matches!(
                    shown,
                    Relation::Excluded { .. } | Relation::CatchingUp { .. }
                )
                || matches!(raw, Relation::Excluded { .. } | Relation::Unknown)
        }
    };
    if at_once {
        memory.pending = None;
        memory.shown = Some(raw.clone());
        return raw;
    }
    let (rounds, since) = match memory.pending {
        Some((pending, since, rounds)) if pending == kind(&raw) => (rounds + 1, since),
        _ => (1, now),
    };
    if rounds >= 2 && now.saturating_sub(since) >= DEBOUNCE {
        memory.pending = None;
        memory.shown = Some(raw.clone());
        return raw;
    }
    memory.pending = Some((kind(&raw), since, rounds));
    memory.shown.clone().expect("checked above")
}

/// How grave a node's state is.
fn node_level(relation: &Relation, memory: &Memory, rules: &Thresholds, now: Duration) -> Level {
    match relation {
        Relation::InAgreement { .. } | Relation::Racing { .. } => Level::Healthy,
        Relation::Excluded { .. } => Level::Neutral,
        Relation::CatchingUp {
            same_chain: Some(false),
            ..
        } => Level::Problem,
        Relation::CatchingUp { .. } => Level::Neutral,
        Relation::Lagging { blocks } => {
            let long = memory
                .far_behind_since
                .is_some_and(|since| now.saturating_sub(since) >= rules.lag_problem);
            if *blocks > rules.lag_problem_blocks && long {
                Level::Problem
            } else {
                Level::Attention
            }
        }
        Relation::Stalled { .. } => {
            let stuck = now.saturating_sub(memory.tip_since);
            if rules.stall_problem.is_some_and(|after| stuck >= after) {
                Level::Problem
            } else {
                Level::Attention
            }
        }
        Relation::Forked { .. } => Level::Problem,
        Relation::Unknown => {
            if memory
                .unknown_since
                .is_some_and(|since| now.saturating_sub(since) >= UNKNOWN_ATTENTION)
            {
                Level::Attention
            } else {
                Level::Neutral
            }
        }
    }
}
