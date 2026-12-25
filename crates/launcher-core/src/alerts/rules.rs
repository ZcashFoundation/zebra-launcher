//! The alert rules (docs/ALERTS.md, "Rules", "Time" and "State across restarts"):
//! [`Rules::step`] turns one [`Observation`] into the alerts it raises. It does no I/O and reads
//! no clock: the caller passes a [`Clock`], so the tests drive it with fake ones.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::SystemTime,
};

use launcher_types::{
    ExitClass, ExitInfo, Network, NodeId, NodeStats, Phase, ReleaseInfo, ReleaseState,
    RpcProblemKind, STALE_AFTER, VolumeUsage,
    alerts::{Alert, AlertKind},
    at_tip,
    herd::{BlockRef, Split},
    history::Row,
    thousands, unix_secs,
};
use serde::{Deserialize, Serialize};

use crate::peers::PeerSample;

/// The rules' thresholds (docs/ALERTS.md, "Rules", whose tables give each), in seconds unless
/// named otherwise. The tests shorten them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thresholds {
    pub split_confirm: u32,
    pub chain_stall_mainnet: u64,
    pub chain_stall_testnet: u64,
    pub stall: u64,
    pub stall_starting: u64,
    pub sync_timeout: u64,
    pub eos_window: u64,
    /// The most monotonic seconds one step counts, should a platform's clock count a suspend.
    pub max_step: u64,
    pub disk_floor: u64,
    pub disk_percent: u64,
    pub disk_critical: u64,
    pub disk_for: u64,
    pub recorder_failing: u64,
    pub webhook_failing: u64,
    pub zeal_error_every: u64,
    pub no_outbound: u64,
    pub peers_ok: u64,
    pub crowd_min: u16,
    pub concentrated: u64,
    pub unreachable: u64,
    /// docs/PERF.md, "Records" and "Figures".
    pub perf_warmup: u64,
    pub perf_close: u64,
    pub perf_min_n: usize,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            split_confirm: 2,
            chain_stall_mainnet: 30 * 60,
            chain_stall_testnet: 60 * 60,
            stall: 30 * 60,
            stall_starting: 2 * 3_600,
            sync_timeout: 96 * 3_600,
            eos_window: 14 * 86_400,
            max_step: 120,
            disk_floor: 50 << 30,
            disk_percent: 5,
            disk_critical: 10 << 30,
            disk_for: 5 * 60,
            recorder_failing: 5 * 60,
            webhook_failing: 3_600,
            zeal_error_every: 3_600,
            no_outbound: 10 * 60,
            peers_ok: 5 * 60,
            crowd_min: 8,
            concentrated: 30 * 60,
            unreachable: 6 * 3_600,
            perf_warmup: 10 * 60,
            perf_close: 10 * 60,
            perf_min_n: 100,
        }
    }
}

/// One node, as a step sees it: its supervisor's [`launcher_types::Status`], its statistics and
/// best header, the Recorder's newest row (`counters`) and its PeerWatch sample.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeObs {
    pub id: NodeId,
    pub network: Network,
    pub phase: Phase,
    pub run: u64,
    pub restarts: u32,
    pub stats: Option<NodeStats>,
    pub headers: Option<u64>,
    pub counters: Option<Row>,
    pub rpc_problem: Option<RpcProblemKind>,
    pub last_exit: Option<ExitInfo>,
    pub revive_at: Option<SystemTime>,
    pub stop_requested: bool,
    pub peers: Option<PeerSample>,
    /// A Zakura with P2P v2 connections, which its `getpeerinfo` leaves out: the peer-set rules
    /// skip it.
    pub v2_peers: bool,
}

/// What one step sees (docs/ALERTS.md, "Rules"). A network's top is its nodes' highest fresh
/// tip.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Observation {
    pub nodes: Vec<NodeObs>,
    pub splits: Vec<(Network, Split)>,
    pub volumes: Vec<VolumeUsage>,
    pub releases: Vec<ReleaseInfo>,
    pub zeal: ZealObs,
    pub load: Option<LoadAt>,
}

/// Zeal's own health (docs/ALERTS.md, "Disk, releases and Zeal").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZealObs {
    /// The shared counter of its tasks' restarts after a panic.
    pub restarts: u64,
    pub recorder_failing: bool,
    pub webhook_failing: bool,
}

/// The time of a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    /// Monotonic seconds since the previous step.
    pub elapsed: u64,
    /// The wall clock, in Unix seconds.
    pub wall: u64,
}

/// The load on the computer at one moment of a sync (docs/ALERTS.md, "Sync record").
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LoadAt {
    pub machine_cpu: f64,
    pub machine_secs: u64,
    pub cpu: Vec<(String, f64)>,
}

/// How a node's sync went (docs/ALERTS.md, "Sync record"), kept until
/// [`RuleState::forget_sync`] or [`RuleState::forget`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncRecord {
    pub first_started_at: u64,
    pub start_height: Option<u64>,
    pub at_start: Option<Row>,
    pub synced_at: Option<u64>,
    pub synced_height: Option<u64>,
    pub at_synced: Option<Row>,
    /// `None` in a record from before Zeal kept them.
    pub load_at_start: Option<LoadAt>,
    pub load_at_synced: Option<LoadAt>,
    pub timed_out: bool,
    /// Its first answer was at the tip: SYNCED is never raised.
    pub synced_before: bool,
}

/// What the rules remember between steps. Its serialized part is `alerts.json`; its timers
/// start again with Zeal.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleState {
    /// The conditions raised and not cleared yet: `stalled/<node>`, `chain_stalled/<network>`,
    /// `split/<network>/<height>:<hash>:<hash>/<ids>/<ids>` (the fork, its hashes sorted, then
    /// each side's ids sorted as the split was first seen), `no_outbound/<node>`,
    /// `concentrated/<node>`, `unreachable/<node>`, and `disk:<label>` with the volume's label's
    /// `/` and `,` as `|`: a key about a volume, a release or Zeal has no `/` or `,`, after
    /// which [`RuleState::forget`] looks for node ids.
    pub open: BTreeSet<String>,
    /// Evaluations in a row a split has been seen while closed, or missed while open; and a
    /// node's polls in a row at the tip (`at_tip/<node>`).
    pub streaks: BTreeMap<String, u32>,
    /// The value an alert raised once per value was last raised for: `eos/<node>` holds the
    /// end-of-support height, `retired/<node>` the height it retired at (the halt's exit time
    /// when that is not known), `gave_up/<node>` the failure's exit time,
    /// `zeal_error:<kind>` the wall time; `verify_failed:<kind>:<tag>` is there once raised.
    /// Besides: `halt/<node>`, each node's end-of-support height as its statistics last gave it
    /// (the Monitor drops a halted node's statistics, and RETIRED knows the halt by it); and
    /// `since:<split key>`, when each split in `open` was raised, in Unix seconds.
    pub once: BTreeMap<String, u64>,
    pub sync: BTreeMap<NodeId, SyncRecord>,
    /// Whether a node is reachable (docs/ALERTS.md, "Peer sets"); not known without an entry.
    pub reachable: BTreeMap<NodeId, bool>,
    #[serde(skip)]
    timers: BTreeMap<String, Timer>,
    /// How long each condition has held, in monotonic seconds ([`Rules::held`]). As in `open`,
    /// a key about a network or a volume (`quiet:<network>`, `disk_gone:<label>`, how long a
    /// volume Zeal knew has been missing) has no `/` or `,`.
    #[serde(skip)]
    held: BTreeMap<String, u64>,
    /// The shared restart counter at the last step.
    #[serde(skip)]
    restarts: u64,
}

impl RuleState {
    /// Drops `node`'s sync record and its polls at the tip, when its data is deleted or its
    /// network changes: its next start is a first start. What it raised stays, so a failure or
    /// an end of support it is still in raises nothing again.
    pub fn forget_sync(&mut self, node: &NodeId) {
        self.sync.remove(node);
        self.streaks.remove(&format!("at_tip/{node}"));
        self.rebase_chains();
    }

    /// Has each network's chain-stall timer take its next top as its baseline: the node that
    /// held the highest top may be the one that syncs again or was removed.
    fn rebase_chains(&mut self) {
        let chains = self.timers.iter_mut();
        let chains = chains.filter(|(key, _)| key.starts_with("chain_stalled/"));
        chains.for_each(|(_, timer)| timer.rebase = true);
    }

    /// Drops all the rules know of `node`, when it is removed, but for the splits it is in:
    /// their other nodes may still be on the fork, and [`watched`] passes over a node that is
    /// gone.
    pub fn forget(&mut self, node: &NodeId) {
        // A key's first part is its rule, never a node; node ids have no `/` or `,`.
        let split = |key: &String| key.starts_with("split/") || key.starts_with("since:split/");
        let ours = |key: &String| {
            !split(key) && key.split(['/', ',']).skip(1).any(|id| id == node.as_str())
        };
        self.open.retain(|key| !ours(key));
        self.streaks.retain(|key, _| !ours(key));
        self.once.retain(|key, _| !ours(key));
        self.timers.retain(|key, _| !ours(key));
        self.held.retain(|key, _| !ours(key));
        self.sync.remove(node);
        self.reachable.remove(node);
        self.rebase_chains();
    }

    /// When CHAIN SPLIT was raised for `split` on `network`, while it is open.
    pub fn split_since(&self, network: Network, split: &Split) -> Option<u64> {
        let since = format!("since:{}", fork_key(network, split));
        let mut raised = self.once.iter();
        raised
            .find(|(key, _)| key.starts_with(&since))
            .map(|(_, &at)| at)
    }

    /// Sets `key` to `value` in `once`; whether it held another value or none.
    fn first(&mut self, key: String, value: u64) -> bool {
        self.once.insert(key, value) != Some(value)
    }
}

/// How long a height (and a header height) has not risen above the highest seen, in monotonic
/// seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Timer {
    /// The highest values seen: a value that falls is no new baseline.
    last: Option<(u64, u64)>,
    secs: u64,
    /// The node's run the heights are from.
    run: u64,
    /// A new run started: its first answer is the new baseline, above the last run's or not.
    rebase: bool,
}

impl Timer {
    /// Takes `now` (`None` while unknown) `elapsed` seconds after the previous step; returns
    /// whether it rose above the highest value known before. A first value starts the count
    /// at 0.
    fn advance(&mut self, now: Option<(u64, u64)>, elapsed: u64) -> bool {
        let rose = matches!((self.last, now), (Some((h, d)), Some((nh, nd))) if nh > h || nd > d);
        self.secs = match rose || (self.last.is_none() && now.is_some()) {
            true => 0,
            false => self.secs.saturating_add(elapsed),
        };
        self.last = match (self.last, now) {
            (Some((h, d)), Some((nh, nd))) if !self.rebase => Some((h.max(nh), d.max(nd))),
            (last, now) => now.or(last),
        };
        self.rebase &= now.is_none();
        rose
    }
}

/// The alert rules and what they remember.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rules {
    pub thresholds: Thresholds,
    pub state: RuleState,
}

impl Rules {
    /// The alerts `obs` raises at `now`.
    pub fn step(&mut self, obs: &Observation, now: Clock) -> Vec<Alert> {
        let now = Clock {
            elapsed: now.elapsed.min(self.thresholds.max_step),
            ..now
        };
        let mut out = Vec::new();
        for node in &obs.nodes {
            let top = top(obs, node.network, now.wall);
            out.extend(self.sync(node, obs.load.as_ref(), now.wall));
            self.lifecycle(node, top, now.wall, &mut out);
            out.extend(self.stall(node, top, now));
            self.peer_set(node, now, &mut out);
        }
        for network in [Network::Mainnet, Network::Testnet] {
            out.extend(self.chain_stall(obs, network, now));
            self.reach(obs, network, now, &mut out);
        }
        self.splits(obs, now.wall, &mut out);
        self.disk(&obs.volumes, now, &mut out);
        self.verify(&obs.releases, now.wall, &mut out);
        self.zeal(obs.zeal, now, &mut out);
        out
    }

    /// The sync record, SYNCED and SYNC TIMEOUT (docs/ALERTS.md, "Rules").
    fn sync(&mut self, node: &NodeObs, load: Option<&LoadAt>, wall: u64) -> Option<Alert> {
        let RuleState { sync, streaks, .. } = &mut self.state;
        let first = SyncRecord {
            first_started_at: wall,
            load_at_start: load.cloned(),
            ..SyncRecord::default()
        };
        let record = match sync.get_mut(&node.id) {
            Some(record) => record,
            None if node.phase.is_active() => sync.entry(node.id.clone()).or_insert(first),
            None => return None,
        };
        let stats = fresh(node, wall);
        if record.start_height.is_none()
            && let Some(s) = stats
        {
            let synced = at_tip(s.height, s.estimated_height, s.verification_progress);
            record.synced_before = s.ready == Some(true) || synced;
        }
        record.start_height = record.start_height.or(stats.map(|s| s.height));
        // A starting node's first rows have no height yet: Efficiency counts blocks from the
        // first row with one, and a heightless row stays only until then, or until SYNCED,
        // after which the record stays as it was.
        let high = |row: &Row| row.height.is_some() || record.synced_at.is_some();
        let start = record.at_start.filter(high);
        record.at_start = start
            .or(node.counters.filter(high))
            .or(record.at_start)
            .or(node.counters);
        if record.synced_at.is_some() || record.synced_before {
            return None;
        }
        let (id, key) = (&node.id, format!("at_tip/{}", node.id));
        let running = stats.filter(|_| node.phase == Phase::Running);
        let polling = running.is_some_and(|s| {
            let synced = at_tip(s.height, s.estimated_height, s.verification_progress);
            s.ready.is_none() && synced
        });
        let polls = streak(streaks, &key, polling);
        if let Some(s) = running.filter(|s| s.ready == Some(true) || polls >= 2) {
            streak(streaks, &key, false);
            record.synced_at = Some(wall);
            record.synced_height = Some(s.height);
            record.at_synced = node.counters;
            record.load_at_synced = load.cloned();
            let text = synced_text(id, record);
            return Some(alert(wall, AlertKind::Synced, node, text));
        }
        let limit = self.thresholds.sync_timeout;
        // A start dated while the clock was ahead counts from when it was set right.
        record.first_started_at = record.first_started_at.min(wall);
        let late = wall.saturating_sub(record.first_started_at) >= limit;
        if record.timed_out || record.start_height != Some(0) || !node.phase.is_active() || !late {
            return None;
        }
        record.timed_out = true;
        let text = format!("{id}: not synced {} after its first start", dur(limit));
        Some(alert(wall, AlertKind::SyncTimeout, node, text))
    }

    /// END OF SUPPORT, RETIRED and GAVE UP (docs/ALERTS.md, "Rules").
    fn lifecycle(&mut self, node: &NodeObs, top: Option<u64>, wall: u64, out: &mut Vec<Alert>) {
        let (id, state) = (&node.id, &mut self.state);
        let eos = node.stats.as_ref().and_then(|s| s.eos.as_ref());
        if let Some(eos) = eos {
            state.once.insert(format!("halt/{id}"), eos.block_height);
            let left = unix_secs(eos.estimated_time).saturating_sub(wall);
            let window = left <= self.thresholds.eos_window;
            if window && state.first(format!("eos/{id}"), eos.block_height) {
                let (height, left) = (thousands(eos.block_height), dur(left));
                let text = format!("{id}: its release halts at block {height} in about {left}");
                out.push(alert(wall, AlertKind::EndOfSupport, node, text));
            }
        }
        let halted = matches!(node.phase, Phase::Failed { class } if class == ExitClass::EosHalt);
        let passed = eos.zip(top).is_some_and(|(e, top)| top > e.block_height);
        let exit = node.last_exit.as_ref();
        let exited = exit.map_or(0, |e| unix_secs(e.at));
        // Run ids start again at 1 with Zeal, and `alerts.json` outlives them: a retirement is
        // known by its end-of-support height, or by its halt's time when that is not known.
        let retired = state.once.get(&format!("halt/{id}")).copied();
        let (retired, run) = (retired.or(halted.then_some(exited)), node.run);
        if let Some(retired) = retired.filter(|_| halted || passed)
            && state.first(format!("retired/{id}"), retired)
        {
            let text = format!("{id}: run {run} reached its release's end of support");
            out.push(alert(wall, AlertKind::Retired, node, text));
        }
        let requested = node.stop_requested || exit.is_some_and(|e| e.requested);
        if let Phase::Failed { class } = node.phase
            && class != ExitClass::EosHalt
            && !requested
            && state.first(format!("gave_up/{id}"), exited)
        {
            let (class, restarts) = (wire(&class), node.restarts);
            // Status.restarts counts since Zeal started, revives included, not this failure's.
            let mut text =
                format!("{id}: {class}, {restarts} automatic restarts since Zeal started");
            if let Some(at) = node.revive_at {
                let secs = unix_secs(at) % 86_400;
                let (hour, minute) = (secs / 3_600, secs / 60 % 60);
                text.push_str(&format!("; revive at {hour:02}:{minute:02} UTC"));
            }
            let detail = exit.and_then(|e| e.detail.as_deref());
            out.push(Alert {
                detail: detail.map(|d| d[..d.floor_char_boundary(MAX_DETAIL)].to_owned()),
                ..alert(wall, AlertKind::GaveUp, node, text)
            });
        }
    }

    /// STALLED and RECOVERED (docs/ALERTS.md, "Rules").
    fn stall(&mut self, node: &NodeObs, top: Option<u64>, now: Clock) -> Option<Alert> {
        let (id, key) = (&node.id, format!("stalled/{}", node.id));
        let timers = &mut self.state.timers;
        if !node.phase.is_active() {
            timers.remove(&key);
            return None;
        }
        let stats = fresh(node, now.wall);
        let (t, starting) = (&self.thresholds, node.phase == Phase::Starting);
        // Behind Zeal's other nodes, or by its own statistics, as a lone node syncing is.
        let behind = stats.is_none_or(|s| {
            let below = top.is_some_and(|top| top.saturating_sub(s.height) > 3);
            let at = at_tip(s.height, s.estimated_height, s.verification_progress);
            below || !at
        });
        let timer = timers.entry(key.clone()).or_default();
        // A restart is no progress: the count goes on, and the new run's first answer is its
        // baseline, so a run that comes back lower clears it at its first rise.
        if timer.run != node.run {
            (timer.run, timer.rebase) = (node.run, true);
        }
        let heights = stats.map(|s| (s.height, node.headers.unwrap_or(0)));
        let rose = timer.advance(heights, now.elapsed);
        // Only a step that stalls counts: a node at its tip in a lull has no progress to make.
        if !(starting || behind) {
            timer.secs = 0;
        }
        let block = match timer.last {
            Some((height, _)) => format!("block {}", thousands(height)),
            None => "no block yet".to_owned(),
        };
        let limit = if starting { t.stall_starting } else { t.stall };
        let secs = timer.secs;
        if !self.flip(&key, Some((secs >= limit, rose)), now.elapsed, (0, 0))? {
            let text = format!("{id} ({block})");
            return Some(alert(now.wall, AlertKind::Recovered, node, text));
        }
        let phase = match node.phase {
            Phase::Starting => "starting",
            Phase::Backoff { .. } => "backoff",
            _ => "running",
        };
        let (secs, restarts) = (dur(secs), node.restarts);
        let rpc = node.rpc_problem.map(|k| format!(", rpc {}", wire(&k)));
        let rpc = rpc.unwrap_or_default();
        let text = format!(
            "{id}: no progress for {secs} ({phase}, {block}, {restarts} automatic restarts{rpc})"
        );
        Some(alert(now.wall, AlertKind::Stalled, node, text))
    }

    /// CHAIN STALLED and CHAIN RESUMED on `network` (docs/ALERTS.md, "Rules"). A step whose top
    /// is below the highest counts no time and acts on nothing, unless a node was forgotten
    /// since ([`RuleState::rebase_chains`]).
    fn chain_stall(&mut self, obs: &Observation, network: Network, now: Clock) -> Option<Alert> {
        let top = top(obs, network, now.wall)?;
        // A node at the tip now, not one that synced once: a syncing node that stalls is no
        // stalled chain.
        let tip = |s: &NodeStats| {
            let at = at_tip(s.height, s.estimated_height, s.verification_progress);
            s.height == top && (s.ready == Some(true) || at)
        };
        let ours = |n: &&NodeObs| n.network == network && n.phase.is_active();
        let synced = obs
            .nodes
            .iter()
            .filter(ours)
            .any(|n| fresh(n, now.wall).is_some_and(tip));
        let t = &self.thresholds;
        let limit = match network {
            Network::Mainnet => t.chain_stall_mainnet,
            Network::Testnet => t.chain_stall_testnet,
        };
        let key = format!("chain_stalled/{network}");
        let timer = self.state.timers.entry(key.clone()).or_default();
        if !timer.rebase && timer.last.is_some_and(|(highest, _)| top < highest) {
            return None;
        }
        let rose = timer.advance(Some((top, 0)), now.elapsed);
        let (secs, height) = (timer.secs, thousands(top));
        let seen = Some((synced && secs >= limit, rose));
        let opened = self.flip(&key, seen, now.elapsed, (0, 0))?;
        let text = match opened {
            true => format!("{network}: no block above {height} for {}", dur(secs)),
            false => format!("{network} at block {height}"),
        };
        let kind = [AlertKind::ChainStalled, AlertKind::ChainResumed][usize::from(!opened)];
        Some(network_alert(now.wall, kind, network, text))
    }

    /// CHAIN SPLIT and SPLIT RESOLVED (docs/ALERTS.md, "Rules"): a split is known by its fork,
    /// and a miss counts only while every node its key names is [`watched`].
    fn splits(&mut self, obs: &Observation, wall: u64, out: &mut Vec<Alert>) {
        let RuleState {
            open,
            streaks,
            once,
            ..
        } = &mut self.state;
        let known = open.iter().chain(streaks.keys());
        let known = known.filter(|key| key.starts_with("split/"));
        let known: BTreeSet<String> = known.cloned().collect();
        let mut seen = BTreeMap::new();
        for (network, split) in &obs.splits {
            let fork = fork_key(*network, split);
            // A known fork keeps its key, whoever is on its sides now.
            let key = known.iter().find(|key| key.starts_with(&fork)).cloned();
            let key = key.unwrap_or_else(|| format!("{fork}{}", sides_key(split)));
            seen.entry(key).or_insert((*network, split));
        }
        let keys: BTreeSet<String> = known.into_iter().chain(seen.keys().cloned()).collect();
        for key in keys {
            let (sighted, raised) = (seen.contains_key(&key), open.contains(&key));
            if raised && !sighted && !watched(obs, &key, wall) {
                continue;
            }
            // A split's streak counts the evaluations in a row that disagree with its state; one
            // that agrees has none, and acts on nothing.
            let disagree = sighted != raised;
            if streak(streaks, &key, disagree) < self.thresholds.split_confirm.max(1) {
                continue;
            }
            streak(streaks, &key, false);
            if let Some(&(network, split)) = seen.get(&key) {
                let text = split_text(network, split);
                out.push(network_alert(wall, AlertKind::ChainSplit, network, text));
                once.insert(format!("since:{key}"), wall);
                open.insert(key);
                continue;
            }
            open.remove(&key);
            once.remove(&format!("since:{key}"));
            // After its fork, the key names the split's nodes by their ids, each side sorted.
            let networks = [Network::Mainnet, Network::Testnet].into_iter();
            let side = |n: Network| {
                let rest = key.strip_prefix(&format!("split/{n}/"))?;
                Some((n, rest.split_once('/')?.1))
            };
            if let Some((network, sides)) = networks.filter_map(side).next() {
                let sides = sides.replace('/', " vs ").replace(',', ", ");
                let text = format!("{network}: {sides}");
                out.push(network_alert(wall, AlertKind::SplitResolved, network, text));
            }
        }
    }

    /// NO OUTBOUND, PEERS OK, CONCENTRATED and SPREAD (docs/ALERTS.md, "Peer sets").
    fn peer_set(&mut self, node: &NodeObs, now: Clock, out: &mut Vec<Alert>) {
        let (t, id) = (self.thresholds, &node.id);
        if node.v2_peers {
            let closes = [
                ("no_outbound", AlertKind::PeersOk),
                ("concentrated", AlertKind::Spread),
                ("unreachable", AlertKind::Reachable),
                ("quiet", AlertKind::Reachable),
            ];
            for (rule, kind) in closes {
                let key = format!("{rule}/{id}");
                self.state.held.remove(&key);
                if self.state.open.remove(&key) {
                    let text = format!("{id}: has P2P v2 connections, which Zeal does not count");
                    out.push(alert(now.wall, kind, node, text));
                }
            }
            // [`Rules::reach`] skips it: what it knew of its reachability is not known any more.
            self.state.reachable.remove(id);
            return;
        }
        let running = node.phase == Phase::Running;
        let sample = sample(node, now.wall);
        let seen = |raise: Option<bool>| match running {
            true => raise.map(|raise| (raise, !raise)),
            false => Some((false, false)),
        };
        let crowded = |s: &PeerSample| {
            let half = 2 * u32::from(s.out_top_group) >= u32::from(s.outbound);
            node.network == Network::Mainnet && s.outbound >= t.crowd_min && half
        };
        let rules = [
            (
                "no_outbound",
                seen(sample.map(|s| s.outbound == 0)),
                (t.no_outbound, t.peers_ok),
                [AlertKind::NoOutbound, AlertKind::PeersOk],
            ),
            (
                "concentrated",
                seen(sample.map(crowded)),
                (t.concentrated, t.concentrated),
                [AlertKind::Concentrated, AlertKind::Spread],
            ),
        ];
        for (rule, seen, limits, kinds) in rules {
            let opened = self.flip(&format!("{rule}/{id}"), seen, now.elapsed, limits);
            let (Some(opened), Some(s)) = (opened, sample) else {
                continue;
            };
            let (outbound, top, inbound) = (s.outbound, s.out_top_group, s.inbound);
            let top = format!("{top} in its largest group");
            let text = format!("{id}: {outbound} outbound peers ({top}), {inbound} inbound");
            out.push(alert(now.wall, kinds[usize::from(!opened)], node, text));
        }
    }

    /// UNREACHABLE, REACHABLE and each node's [`RuleState::reachable`] on `network`
    /// (docs/ALERTS.md, "Peer sets"): `quiet/<node>` counts a node's Running seconds without an
    /// inbound peer, and `quiet:<network>` the seconds since any of its Running nodes had one.
    fn reach(&mut self, obs: &Observation, network: Network, now: Clock, out: &mut Vec<Alert>) {
        let limit = self.thresholds.unreachable;
        let ours = |n: &&NodeObs| n.network == network && !n.v2_peers;
        let nodes: Vec<&NodeObs> = obs.nodes.iter().filter(ours).collect();
        let (mut heard, mut read, mut silent) = (false, false, true);
        for node in &nodes {
            let running = node.phase == Phase::Running;
            let inbound = sample(node, now.wall).map(|s| s.inbound > 0);
            // Not Running ends the count; a sample it may not read holds it.
            let quiet = (!running).then_some(false).or(inbound.map(|i| !i));
            let secs = self.held(format!("quiet/{}", node.id), quiet, now.elapsed);
            let quiet = secs.is_some_and(|secs| secs >= limit);
            heard |= running && inbound == Some(true);
            read |= running && inbound.is_some();
            silent &= !running || quiet;
            if (running && inbound == Some(true)) || quiet {
                self.state.reachable.insert(node.id.clone(), !quiet);
            }
        }
        let quiet = read.then_some(!heard);
        let secs = self.held(format!("quiet:{network}"), quiet, now.elapsed);
        silent &= secs.is_some_and(|secs| secs >= limit);
        for node in nodes {
            let key = format!("unreachable/{}", node.id);
            let raise = silent && node.phase == Phase::Running;
            let Some(opened) = self.flip(&key, Some((raise, heard)), now.elapsed, (0, 0)) else {
                continue;
            };
            let text = match opened {
                true => format!("had no inbound peer in {}", dur(limit)),
                false => "have an inbound peer".to_owned(),
            };
            let kind = [AlertKind::Unreachable, AlertKind::Reachable][usize::from(!opened)];
            let text = format!("{}: Zeal's Running nodes on {network} {text}", node.id);
            out.push(alert(now.wall, kind, node, text));
        }
    }

    /// DISK LOW and DISK OK, per volume read within [`VOLUME_FRESH`] (docs/ALERTS.md, "Disk,
    /// releases and Zeal").
    fn disk(&mut self, volumes: &[VolumeUsage], now: Clock, out: &mut Vec<Alert>) {
        let t = self.thresholds;
        let name = |volume: &VolumeUsage| volume.label.replace(['/', ','], "|");
        let seen: BTreeSet<String> = volumes.iter().map(name).collect();
        let RuleState { open, held, .. } = &self.state;
        let known = open.iter().chain(held.keys());
        let known = known.filter_map(|key| key.strip_prefix("disk:"));
        let gone = known.filter(|label| !seen.contains(*label));
        let gone: BTreeSet<String> = gone.map(Into::into).collect();
        for label in gone {
            let secs = self.held(format!("disk_gone:{label}"), Some(true), now.elapsed);
            if secs.is_some_and(|secs| secs >= t.disk_for) {
                let key = format!("disk:{label}");
                self.state.open.remove(&key);
                self.state.held.remove(&key);
                self.state.held.remove(&format!("disk_gone:{label}"));
            }
        }
        for volume in volumes {
            let (free, total) = (volume.free_bytes, volume.total_bytes);
            let share = (total / 100).saturating_mul(t.disk_percent);
            let low = share.max(t.disk_floor);
            let fresh = unix_secs(volume.measured_at).saturating_add(VOLUME_FRESH) >= now.wall;
            let seen = fresh.then_some((free < low, free > low.saturating_add(low / 4)));
            let critical = free < t.disk_critical;
            let limits = (if critical { 0 } else { t.disk_for }, t.disk_for);
            let label = name(volume);
            self.state.held.remove(&format!("disk_gone:{label}"));
            let key = format!("disk:{label}");
            let Some(opened) = self.flip(&key, seen, now.elapsed, limits) else {
                continue;
            };
            let names: Vec<&str> = volume.nodes.iter().map(NodeId::as_str).collect();
            let (names, free, total) = (names.join(", "), bytes(free), bytes(total));
            let critical = [", critical", ""][usize::from(!(critical && opened))];
            let kind = [AlertKind::DiskLow, AlertKind::DiskOk][usize::from(!opened)];
            let text = format!("{names}: {free} free of {total}{critical}");
            out.push(zeal_alert(now.wall, kind, text, None));
        }
    }

    /// VERIFY FAILED, once per rejected release.
    fn verify(&mut self, releases: &[ReleaseInfo], wall: u64, out: &mut Vec<Alert>) {
        for release in releases {
            let ReleaseState::Rejected { why } = &release.state else {
                continue;
            };
            let (kind, tag) = (wire(&release.kind), tag(&release.tag));
            let key = format!("verify_failed:{kind}:{tag}");
            if self.state.first(key, 1) {
                let text = format!("{kind} {tag}: Zeal will not run it");
                out.push(zeal_alert(wall, AlertKind::VerifyFailed, text, Some(why)));
            }
        }
    }

    /// ZEAL ERROR (docs/ALERTS.md, "Disk, releases and Zeal").
    fn zeal(&mut self, zeal: ZealObs, now: Clock, out: &mut Vec<Alert>) {
        let (t, n) = (self.thresholds, zeal.restarts);
        let rose = n > self.state.restarts;
        self.state.restarts = n;
        let restarted = format!("a task restarted after a panic ({n} since Zeal started)");
        let mut errors = vec![("restart", rose.then_some(restarted))];
        for (kind, failing, limit) in [
            ("recorder", zeal.recorder_failing, t.recorder_failing),
            ("webhook", zeal.webhook_failing, t.webhook_failing),
        ] {
            let secs = self.held(format!("zeal_error:{kind}"), Some(failing), now.elapsed);
            let failed = secs.filter(|&secs| secs >= limit).map(dur);
            errors.push((kind, failed.map(|secs| format!("failing for {secs}"))));
        }
        for (kind, text) in errors {
            let key = format!("zeal_error:{kind}");
            let last = self.state.once.get(&key).copied();
            // One raised while the clock was ahead is no reason to wait.
            let due = last.is_none_or(|last| {
                last > now.wall || now.wall.saturating_sub(last) >= t.zeal_error_every
            });
            let Some(text) = text.filter(|_| due) else {
                continue;
            };
            self.state.once.insert(key, now.wall);
            let text = format!("{kind}: {text}");
            out.push(zeal_alert(now.wall, AlertKind::ZealError, text, None));
        }
    }

    /// How long `holds` has held for `key`, in monotonic seconds: from 0 at the first step it
    /// holds, ended at one where it does not, and standing still while it is unknown (`None`).
    fn held(&mut self, key: String, holds: Option<bool>, elapsed: u64) -> Option<u64> {
        let held = &mut self.state.held;
        match holds {
            Some(true) => {
                let add = |secs: &mut u64| *secs = secs.saturating_add(elapsed);
                Some(*held.entry(key).and_modify(add).or_insert(0))
            }
            Some(false) => {
                held.remove(&key);
                None
            }
            None => held.get(&key).copied(),
        }
    }

    /// Opens or closes `key` once what disagrees with its state, the first of `seen` while it
    /// is closed or the second while open, has held `limits.0` or `limits.1`; `None` in `seen`
    /// is unknown. Whether it opened (`Some(true)`) or closed, if it did either.
    fn flip(
        &mut self,
        key: &str,
        seen: Option<(bool, bool)>,
        elapsed: u64,
        limits: (u64, u64),
    ) -> Option<bool> {
        let open = self.state.open.contains(key);
        let disagree = seen.map(|(raise, clear)| if open { clear } else { raise });
        let limit = if open { limits.1 } else { limits.0 };
        let secs = self.held(key.to_owned(), disagree, elapsed);
        if disagree != Some(true) || secs.is_none_or(|secs| secs < limit) {
            return None;
        }
        self.state.held.remove(key);
        if !self.state.open.remove(key) {
            self.state.open.insert(key.to_owned());
        }
        Some(!open)
    }
}

/// Counts one more evaluation of `key`'s streak while it `holds`, or ends it; its length.
fn streak(streaks: &mut BTreeMap<String, u32>, key: &str, holds: bool) -> u32 {
    if !holds {
        streaks.remove(key);
        return 0;
    }
    let streak = streaks.entry(key.to_owned()).or_insert(0);
    *streak = streak.saturating_add(1);
    *streak
}

/// The most bytes of free text an alert's `detail` carries.
const MAX_DETAIL: usize = 1_000;
/// How old a volume's reading may be for DISK LOW; the reader reads them every minute.
const VOLUME_FRESH: u64 = 5 * 60;
/// How old a PeerWatch sample may be for the peer-set rules; PeerWatch polls every minute.
const SAMPLE_FRESH: u64 = 5 * 60;

/// An alert about `node`; `text` follows the kind's label.
fn alert(at: u64, kind: AlertKind, node: &NodeObs, text: String) -> Alert {
    Alert {
        node: Some(node.id.clone()),
        ..network_alert(at, kind, node.network, text)
    }
}

/// An alert about no network; `text` follows the kind's label, its wire name in capitals.
pub(crate) fn labelled(at: u64, kind: AlertKind, text: String) -> Alert {
    let label = wire(&kind).to_uppercase().replace('_', " ");
    Alert {
        at,
        kind,
        network: None,
        node: None,
        text: format!("{label} {text}"),
        detail: None,
    }
}

/// An alert about `network`.
pub(crate) fn network_alert(at: u64, kind: AlertKind, network: Network, text: String) -> Alert {
    Alert {
        network: Some(network),
        ..labelled(at, kind, text)
    }
}

/// An alert about Zeal or a volume, with what the system said in `detail`.
fn zeal_alert(at: u64, kind: AlertKind, text: String, detail: Option<&str>) -> Alert {
    Alert {
        detail: detail.map(|d| d[..d.floor_char_boundary(MAX_DETAIL)].to_owned()),
        ..labelled(at, kind, text)
    }
}

/// `node`'s PeerWatch sample, if the peer-set rules may read it: of its current run, not stale,
/// and taken within [`SAMPLE_FRESH`]. A sample they may not read never counts as 0 peers.
pub(super) fn sample(node: &NodeObs, wall: u64) -> Option<&PeerSample> {
    let fresh = |s: &&PeerSample| unix_secs(s.at).saturating_add(SAMPLE_FRESH) >= wall;
    let ours = |s: &&PeerSample| s.run == node.run && !s.stale;
    node.peers.as_ref().filter(ours).filter(fresh)
}

/// The highest tip of `network`'s nodes that should run and answered within [`STALE_AFTER`].
fn top(obs: &Observation, network: Network, wall: u64) -> Option<u64> {
    let ours = |n: &&NodeObs| n.network == network && n.phase.is_active();
    let tips = obs.nodes.iter().filter(ours).filter_map(|n| fresh(n, wall));
    tips.map(|s| s.height).max()
}

/// `node`'s statistics, if their tip answered within [`STALE_AFTER`] of `wall`.
pub(crate) fn fresh(node: &NodeObs, wall: u64) -> Option<&NodeStats> {
    let fresh =
        |s: &&NodeStats| unix_secs(s.updated_at).saturating_add(STALE_AFTER.as_secs()) >= wall;
    node.stats.as_ref().filter(fresh)
}

/// The start of `split`'s key, which names its fork: `split/<network>/<height>:<hash>:<hash>/`,
/// the first divergent height and both sides' hashes there, sorted.
fn fork_key(network: Network, split: &Split) -> String {
    let (at, a, b) = &split.first_divergent;
    let (a, b) = (hex(a).to_ascii_lowercase(), hex(b).to_ascii_lowercase());
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    format!("split/{network}/{at}:{a}:{b}/")
}

/// The rest of `split`'s key: each side's sorted ids, the lesser side first.
fn sides_key(split: &Split) -> String {
    let side = |ids: &[NodeId]| {
        let mut ids: Vec<&str> = ids.iter().map(NodeId::as_str).collect();
        ids.sort_unstable();
        ids.join(",")
    };
    let (a, b) = (side(&split.a), side(&split.b));
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    format!("{a}/{b}")
}

/// Whether every node split `key` names is Running with fresh statistics, so that the herd's
/// split check sees them all; a node no longer in Zeal (removed) is passed over.
fn watched(obs: &Observation, key: &str, wall: u64) -> bool {
    let ids = key.splitn(4, '/').nth(3).unwrap_or_default();
    let up = |n: &NodeObs| n.phase == Phase::Running && fresh(n, wall).is_some();
    let known = |id: &str| obs.nodes.iter().find(|n| n.id.as_str() == id);
    ids.split(['/', ',']).all(|id| known(id).is_none_or(up))
}

/// "Mainnet: zakura-a (tip 3,551,204 1a2b3c4d) vs zebrad-b (tip …): last common block …".
fn split_text(network: Network, split: &Split) -> String {
    let names = |ids: &[NodeId]| {
        ids.iter()
            .map(NodeId::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let side = |ids: &[NodeId], tip: &BlockRef| {
        let (height, hash) = (thousands(tip.height), short(&tip.hash));
        format!("{} (tip {height} {hash})", names(ids))
    };
    let common = match &split.last_common {
        Some(b) => format!("last common block {} {}", thousands(b.height), hex(&b.hash)),
        None => "no common block, not even at genesis".to_owned(),
    };
    let (at, hash_a, hash_b) = &split.first_divergent;
    let first = |ids: &[NodeId], hash: &str| {
        format!("{}={}", ids.first().map_or("?", NodeId::as_str), hex(hash))
    };
    let (a, b) = (side(&split.a, &split.tip_a), side(&split.b, &split.tip_b));
    let at = thousands(*at);
    let (first_a, first_b) = (first(&split.a, hash_a), first(&split.b, hash_b));
    let past = [", past the 1,000-block rollback window", ""][usize::from(!split.past_rollback)];
    format!(
        "{network}: {a} vs {b}: {common}, first divergent block {at}: {first_a} \
         {first_b}{past}"
    )
}

/// A hash a node gave, if it is hex as hashes are, else "?": an alert's text carries nothing
/// else a node wrote.
fn hex(hash: &str) -> &str {
    let hex = !hash.is_empty() && hash.len() <= 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    if hex { hash } else { "?" }
}

/// A release tag if it looks like one (letters, digits and `._+-`, at most 64 bytes), else "?".
fn tag(tag: &str) -> &str {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b"._+-".contains(&b);
    let tagged = !tag.is_empty() && tag.len() <= 64 && tag.bytes().all(ok);
    if tagged { tag } else { "?" }
}

/// A hash's first 8 hex digits.
fn short(hash: &str) -> &str {
    let hash = hex(hash);
    hash.get(..8).unwrap_or(hash)
}

/// The snake_case name a typed value has on the wire: `port_in_use`, `refused`, `status 401`.
pub(super) fn wire(value: &impl Serialize) -> String {
    let json = serde_json::to_string(value).unwrap_or_default();
    json.replace(['"', '{', '}'], "").replace(':', " ")
}

/// "zakura-a in 4h31m (running 4h20m, 9,800 CPU-s, 41 GB written, tip H[, partial from S])".
fn synced_text(id: &NodeId, r: &SyncRecord) -> String {
    let wall = dur(r.synced_at.unwrap_or(0).saturating_sub(r.first_started_at));
    let costs = r.at_start.zip(r.at_synced).map(|(start, end)| {
        // A float cast saturates, and the difference of two finite counters is finite.
        let cpu = thousands((end.cpu_secs - start.cpu_secs).max(0.0).round() as u64);
        let up = dur(end.up_secs.saturating_sub(start.up_secs));
        let written = bytes(end.written.saturating_sub(start.written));
        format!("running {up}, {cpu} CPU-s, {written} written, ")
    });
    let partial = r.start_height.filter(|&start| start > 0);
    let partial = partial.map(|start| format!(", partial from {}", thousands(start)));
    let (costs, partial) = (costs.unwrap_or_default(), partial.unwrap_or_default());
    let tip = thousands(r.synced_height.unwrap_or(0));
    format!("{id} in {wall} ({costs}tip {tip}{partial})")
}

/// `secs` in short words: "45s", "12m", "4h05m", "2d3h".
pub(super) fn dur(secs: u64) -> String {
    let (days, hours, mins) = (secs / 86_400, secs / 3_600 % 24, secs / 60 % 60);
    match (days, hours, mins) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, _) => format!("{mins}m"),
        (0, _, _) => format!("{hours}h{mins:02}m"),
        _ => format!("{days}d{hours}h"),
    }
}

/// Bytes in round decimal units: "41 GB", "730 MB".
fn bytes(bytes: u64) -> String {
    match bytes / 1_000_000_000 {
        0 => format!("{} MB", bytes / 1_000_000),
        gb => format!("{} GB", thousands(gb)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use launcher_types::{EosInfo, NodeKind};

    use super::*;

    const T0: u64 = 1_765_000_000;
    const MIN: u64 = 60;
    const HOUR: u64 = 3_600;
    const DAY: u64 = 86_400;

    fn id(name: &str) -> NodeId {
        NodeId::new(name).expect("test ids are valid slugs")
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// A tip of `height` against an estimated `tip`, answered at `wall`.
    fn stats(height: u64, tip: u64, wall: u64) -> NodeStats {
        NodeStats {
            height,
            estimated_height: tip,
            best: None,
            verification_progress: 0.0,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: at(wall),
        }
    }

    fn node(name: &str, phase: Phase) -> NodeObs {
        NodeObs {
            id: id(name),
            network: Network::Mainnet,
            phase,
            run: 1,
            restarts: 0,
            stats: None,
            headers: None,
            counters: None,
            rpc_problem: None,
            last_exit: None,
            revive_at: None,
            stop_requested: false,
            peers: None,
            v2_peers: false,
        }
    }

    /// `node` Running at `height` of `tip`, answered at `wall`.
    fn running(name: &str, height: u64, tip: u64, wall: u64) -> NodeObs {
        NodeObs {
            stats: Some(stats(height, tip, wall)),
            ..node(name, Phase::Running)
        }
    }

    fn look(nodes: Vec<NodeObs>) -> Observation {
        Observation {
            nodes,
            ..Observation::default()
        }
    }

    /// PeerWatch's sample of run 1 taken at `wall`: `inbound` and `outbound` peers, `top` of
    /// the outbound ones in one group.
    fn peers(inbound: u16, outbound: u16, top: u16, wall: u64) -> PeerSample {
        PeerSample {
            serial: 1,
            run: 1,
            at: at(wall),
            inbound,
            outbound,
            out_top_group: top,
            churn: [0; 4],
            stale: false,
            counts: Default::default(),
            rtt_ms: None,
            ping_stalled: 0,
        }
    }

    /// `name` Running on `network` with `peers`, at a tip that rises a block every 30 s, so no
    /// other rule fires.
    fn peered(name: &str, network: Network, peers: PeerSample, wall: u64) -> NodeObs {
        let tip = wall / 30;
        NodeObs {
            network,
            stats: Some(stats(tip, tip, wall)),
            peers: Some(peers),
            ..node(name, Phase::Running)
        }
    }

    fn texts(alerts: Vec<Alert>) -> Vec<String> {
        alerts.into_iter().map(|alert| alert.text).collect()
    }

    fn exit(class: ExitClass, requested: bool, secs: u64, detail: &str) -> ExitInfo {
        ExitInfo {
            code: Some(1),
            class,
            detail: Some(detail.into()),
            at: at(secs),
            requested,
            spawned: true,
        }
    }

    fn split(a: &[&str], b: &[&str]) -> Split {
        let block = |height, hash: &str| BlockRef {
            height,
            hash: hash.into(),
        };
        Split {
            a: a.iter().map(|name| id(name)).collect(),
            b: b.iter().map(|name| id(name)).collect(),
            tip_a: block(3_551_204, "1a2b3c4d5e6f"),
            tip_b: block(3_551_203, "9f8e7d6c5b4a"),
            last_common: Some(block(3_551_190, "00cc")),
            first_divergent: (3_551_191, "00dd".into(), "00ee".into()),
            past_rollback: false,
        }
    }

    fn kinds(alerts: &[Alert]) -> Vec<AlertKind> {
        alerts.iter().map(|alert| alert.kind).collect()
    }

    /// Rules on both fake clocks, from `T0`.
    struct Fake {
        rules: Rules,
        wall: u64,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                rules: Rules::default(),
                wall: T0,
            }
        }

        /// A step `secs` later on both clocks, of what `obs` makes at that wall time.
        fn step(&mut self, secs: u64, obs: impl Fn(u64) -> Observation) -> Vec<Alert> {
            self.wall += secs;
            let obs = obs(self.wall);
            self.rules.step(
                &obs,
                Clock {
                    elapsed: secs,
                    wall: self.wall,
                },
            )
        }

        /// Steps of 30 s for `secs`, every alert they raise.
        fn run(&mut self, secs: u64, obs: impl Fn(u64) -> Observation) -> Vec<Alert> {
            (0..secs / 30).flat_map(|_| self.step(30, &obs)).collect()
        }
    }

    #[test]
    fn a_suspend_fires_nothing() {
        let mut fake = Fake::new();
        // alpha is Starting; bravo answers 10 blocks behind; charlie is ready at the top.
        let herd = |wall| {
            look(vec![
                node("alpha", Phase::Starting),
                running("bravo", 100, 110, wall),
                NodeObs {
                    stats: Some(NodeStats {
                        ready: Some(true),
                        ..stats(110, 110, wall)
                    }),
                    ..node("charlie", Phase::Running)
                },
            ])
        };
        // charlie synced before Zeal saw it: no SYNCED, but it counts for CHAIN STALLED.
        assert_eq!(fake.step(0, herd), []);
        assert_eq!(fake.run(25 * MIN, herd), []);
        // The computer sleeps 8 hours: the wall clock jumps, the monotonic one stands still.
        fake.wall += 8 * HOUR;
        assert_eq!(fake.step(0, herd), []);
        assert_eq!(fake.run(4 * MIN + 30, herd), []);
        // The timers went on from 25 minutes, not from 8 hours.
        let alerts = fake.step(30, herd);
        assert_eq!(
            kinds(&alerts),
            [AlertKind::Stalled, AlertKind::ChainStalled]
        );
        assert_eq!(
            alerts[0].text,
            "STALLED bravo: no progress for 30m (running, block 100, 0 automatic restarts)"
        );
        assert_eq!(
            alerts[1].text,
            "CHAIN STALLED Mainnet: no block above 110 for 30m"
        );
        assert_eq!(alerts[1].node, None);
    }

    #[test]
    fn starting_stalls_after_two_hours_not_one() {
        let mut fake = Fake::new();
        let starting = |_| {
            look(vec![NodeObs {
                rpc_problem: Some(RpcProblemKind::Refused),
                ..node("alpha", Phase::Starting)
            }])
        };
        assert_eq!(fake.run(HOUR, starting), []);
        let alerts = fake.run(HOUR, starting);
        assert_eq!(kinds(&alerts), [AlertKind::Stalled]);
        assert_eq!(
            alerts[0].text,
            "STALLED alpha: no progress for 2h00m (starting, no block yet, 0 automatic restarts, \
             rpc refused)"
        );
        // Its first answer is no recovery; a rise is.
        assert_eq!(
            fake.run(MIN, |wall| look(vec![running("alpha", 50, 900, wall)])),
            []
        );
        let alerts = fake.step(30, |wall| look(vec![running("alpha", 51, 900, wall)]));
        assert_eq!(alerts[0].text, "RECOVERED alpha (block 51)");
    }

    #[test]
    fn synced_fires_once_with_its_times_and_costs() {
        let mut fake = Fake::new();
        let row = |up_secs, cpu_secs, written| Row {
            up_secs,
            cpu_secs,
            written,
            ..Row::default()
        };
        let load = |machine_cpu, bravo| LoadAt {
            machine_cpu,
            machine_secs: 100,
            cpu: vec![("bravo".into(), bravo)],
        };
        let first = |_| Observation {
            load: Some(load(10.0, 1.0)),
            ..look(vec![NodeObs {
                counters: Some(row(1_000, 500.0, 2_000_000_000)),
                ..node("alpha", Phase::Starting)
            }])
        };
        assert_eq!(fake.step(0, first), []);
        assert_eq!(
            fake.step(30, |wall| look(vec![running("alpha", 0, 3_000_000, wall)])),
            []
        );
        // 4 h 31 min after its first start it is ready, having run 4 h 20 min of them.
        let ready = |wall| Observation {
            load: Some(load(90.0, 7.0)),
            ..look(vec![NodeObs {
                stats: Some(NodeStats {
                    ready: Some(true),
                    ..stats(3_000_000, 3_000_000, wall)
                }),
                counters: Some(row(1_000 + 4 * HOUR + 20 * MIN, 10_300.4, 43_000_000_000)),
                ..node("alpha", Phase::Running)
            }])
        };
        let alerts = fake.step(4 * HOUR + 31 * MIN - 30, ready);
        assert_eq!(kinds(&alerts), [AlertKind::Synced]);
        assert_eq!(
            alerts[0].text,
            "SYNCED alpha in 4h31m (running 4h20m, 9,800 CPU-s, 41 GB written, tip 3,000,000)"
        );
        let record = &fake.rules.state.sync[&id("alpha")];
        assert_eq!(record.synced_at, Some(T0 + 4 * HOUR + 31 * MIN));
        // The load beside it, at its first step and at its sync.
        assert_eq!(record.load_at_start, Some(load(10.0, 1.0)));
        assert_eq!(record.load_at_synced, Some(load(90.0, 7.0)));
        assert_eq!(fake.run(10 * MIN, ready), []);

        // Without a health port, the second poll in a row at the tip; partial from its start.
        let mut fake = Fake::new();
        assert_eq!(
            fake.step(0, |wall| look(vec![running(
                "bravo", 1_000_000, 3_000_000, wall
            )])),
            []
        );
        let at_tip = |wall| look(vec![running("bravo", 3_000_000, 3_000_000, wall)]);
        assert_eq!(fake.step(30, at_tip), []);
        let alerts = fake.step(30, at_tip);
        assert_eq!(
            alerts[0].text,
            "SYNCED bravo in 1m (tip 3,000,000, partial from 1,000,000)"
        );
        assert_eq!(fake.run(10 * MIN, at_tip), []);
        // Forgetting its sync (its data deleted) makes its next sync, from genesis, a first one.
        fake.rules.state.forget_sync(&id("bravo"));
        let saved = serde_json::to_value(&fake.rules.state).unwrap();
        assert_eq!(saved, serde_json::to_value(RuleState::default()).unwrap());
        let genesis = |wall| look(vec![running("bravo", 0, 3_000_000, wall)]);
        assert_eq!(fake.step(30, genesis), []);
        assert_eq!(fake.step(30, at_tip), []);
        assert_eq!(kinds(&fake.step(30, at_tip)), [AlertKind::Synced]);
    }

    #[test]
    fn the_sync_record_starts_at_the_first_row_with_a_height() {
        // A fresh node's first rows, while it starts, have no height: the record's start row
        // is the first one with a height, so Efficiency can count blocks from it.
        let mut fake = Fake::new();
        let at = |phase, height, cpu_secs, stats| NodeObs {
            stats,
            counters: Some(Row {
                height,
                cpu_secs,
                ..Row::default()
            }),
            ..node("alpha", phase)
        };
        assert_eq!(
            fake.step(0, |_| look(vec![at(Phase::Starting, None, 1.0, None)])),
            []
        );
        let syncing = |wall| {
            look(vec![at(
                Phase::Running,
                Some(0),
                10.0,
                Some(stats(0, 3_000_000, wall)),
            )])
        };
        assert_eq!(fake.step(30, syncing), []);
        let record = &fake.rules.state.sync[&id("alpha")];
        assert_eq!(
            record.at_start.map(|row| (row.height, row.cpu_secs)),
            Some((Some(0), 10.0))
        );
        // A later row does not move it.
        let later = |wall| {
            look(vec![at(
                Phase::Running,
                Some(5_000),
                90.0,
                Some(stats(5_000, 3_000_000, wall)),
            )])
        };
        assert_eq!(fake.step(30, later), []);
        let record = &fake.rules.state.sync[&id("alpha")];
        assert_eq!(
            record.at_start.map(|row| (row.height, row.cpu_secs)),
            Some((Some(0), 10.0))
        );
    }

    #[test]
    fn a_synced_record_keeps_its_start_row() {
        // A record saved after SYNCED keeps its start row, even a heightless one an older build
        // saved: a later row would come after its sync row and empty the sync's spans.
        let mut fake = Fake::new();
        let heightless = Row {
            cpu_secs: 1.0,
            ..Row::default()
        };
        fake.rules.state.sync.insert(
            id("alpha"),
            SyncRecord {
                start_height: Some(0),
                synced_at: Some(600),
                at_start: Some(heightless),
                ..SyncRecord::default()
            },
        );
        let later = |wall| {
            look(vec![NodeObs {
                stats: Some(stats(3_000_000, 3_000_000, wall)),
                counters: Some(Row {
                    height: Some(3_000_000),
                    cpu_secs: 900.0,
                    ..Row::default()
                }),
                ..node("alpha", Phase::Running)
            }])
        };
        assert_eq!(fake.step(30, later), []);
        let record = &fake.rules.state.sync[&id("alpha")];
        assert_eq!(
            record.at_start.map(|row| (row.height, row.cpu_secs)),
            Some((None, 1.0))
        );
    }

    #[test]
    fn sync_timeout_counts_wall_time_from_a_genesis_start() {
        let mut fake = Fake::new();
        let syncing = |wall| look(vec![running("alpha", 0, 3_000_000, wall)]);
        assert_eq!(fake.step(0, syncing), []);
        fake.wall += 95 * HOUR;
        assert_eq!(fake.step(30, syncing), []);
        fake.wall += HOUR;
        let alerts = fake.step(30, syncing);
        assert_eq!(
            alerts[0].text,
            "SYNC TIMEOUT alpha: not synced 4d0h after its first start"
        );
        assert_eq!(fake.step(30, syncing), []);
    }

    /// Review wave R28: a computer that booted with its clock a year ahead stored its times
    /// then, and once the clock was set right, `now - then` read 0 for a year: SYNC TIMEOUT
    /// and ZEAL ERROR were not raised again until it passed. A time after now is taken as now.
    #[test]
    fn a_time_stored_while_the_clock_was_ahead_does_not_silence_a_rule() {
        const YEAR: u64 = 365 * DAY;
        let mut fake = Fake::new();
        let syncing = |wall| look(vec![running("alpha", 0, 3_000_000, wall)]);
        fake.wall += YEAR;
        assert_eq!(fake.step(0, syncing), []);
        fake.wall -= YEAR;
        assert_eq!(fake.step(30, syncing), []);
        fake.wall += 96 * HOUR;
        assert_eq!(kinds(&fake.step(30, syncing)), [AlertKind::SyncTimeout]);

        let mut fake = Fake::new();
        let zeal = |restarts| {
            move |_| Observation {
                zeal: ZealObs {
                    restarts,
                    ..ZealObs::default()
                },
                ..Observation::default()
            }
        };
        fake.wall += YEAR;
        assert_eq!(kinds(&fake.step(0, zeal(1))), [AlertKind::ZealError]);
        fake.wall -= YEAR;
        assert_eq!(fake.step(30, zeal(1)), []);
        assert_eq!(kinds(&fake.step(30, zeal(2))), [AlertKind::ZealError]);
    }

    #[test]
    fn end_of_support_warns_once_per_node_and_height() {
        let mut fake = Fake::new();
        let with_eos = |name: &str, height, wall| NodeObs {
            stats: Some(NodeStats {
                eos: Some(EosInfo {
                    block_height: height,
                    estimated_time: at(T0 + 20 * DAY),
                }),
                ..stats(100, 100, wall)
            }),
            ..node(name, Phase::Running)
        };
        let eos = |alerts: Vec<Alert>| {
            let warned = alerts
                .into_iter()
                .filter(|a| a.kind == AlertKind::EndOfSupport);
            warned.map(|alert| alert.text).collect::<Vec<_>>()
        };
        assert_eq!(
            eos(fake.step(0, |wall| look(vec![with_eos("alpha", 3_700_000, wall)]))),
            [""; 0]
        );
        fake.wall += 7 * DAY;
        assert_eq!(
            eos(fake.run(HOUR, |wall| look(vec![with_eos("alpha", 3_700_000, wall)]))),
            ["END OF SUPPORT alpha: its release halts at block 3,700,000 in about 12d23h"]
        );
        let both = |height| {
            move |wall| {
                look(vec![
                    with_eos("alpha", height, wall),
                    with_eos("bravo", height, wall),
                ])
            }
        };
        assert_eq!(
            kinds(&fake.step(30, both(3_700_000))),
            [AlertKind::EndOfSupport]
        );
        assert_eq!(eos(fake.run(HOUR, both(3_700_000))), [""; 0]);
        assert_eq!(eos(fake.step(30, both(3_800_000))).len(), 2);
    }

    #[test]
    fn retired_fires_once_when_the_top_passes_its_end_of_support() {
        let mut fake = Fake::new();
        let with_eos = |name: &str, height, run, wall| NodeObs {
            run,
            stats: Some(NodeStats {
                eos: Some(EosInfo {
                    block_height: 100,
                    estimated_time: at(T0 + 100 * DAY),
                }),
                ..stats(height, height, wall)
            }),
            ..node(name, Phase::Running)
        };
        let retired = |alerts: Vec<Alert>| {
            let retired = alerts.into_iter().filter(|a| a.kind == AlertKind::Retired);
            retired.map(|alert| alert.text).collect::<Vec<_>>()
        };
        let passed = |wall| {
            look(vec![
                with_eos("alpha", 100, 1, wall),
                running("bravo", 101, 101, wall),
            ])
        };
        assert_eq!(
            retired(fake.step(0, passed)),
            ["RETIRED alpha: run 1 reached its release's end of support"]
        );
        assert_eq!(retired(fake.run(HOUR, passed)), [""; 0]);
        // It halts there in that run or a later one, which the Monitor shows without its
        // statistics, at its halt's time: the same retirement.
        let halted = |run| {
            move |wall| {
                let mut obs = passed(wall);
                obs.nodes[0].run = run;
                obs.nodes[0].stats = None;
                obs.nodes[0].last_exit = Some(exit(ExitClass::EosHalt, false, wall, ""));
                obs.nodes[0].phase = Phase::Failed {
                    class: ExitClass::EosHalt,
                };
                obs
            }
        };
        assert_eq!(retired(fake.run(HOUR, halted(1))), [""; 0]);
        assert_eq!(retired(fake.run(HOUR, halted(2))), [""; 0]);
        // Its data is deleted while it is halted: the same retirement.
        fake.rules.state.forget_sync(&id("alpha"));
        assert_eq!(retired(fake.run(HOUR, halted(2))), [""; 0]);
    }

    #[test]
    fn gave_up_skips_user_stops_and_end_of_support() {
        let mut fake = Fake::new();
        let failed = |name: &str, class, last_exit| NodeObs {
            last_exit: Some(last_exit),
            ..node(name, Phase::Failed { class })
        };
        let herd = |secs: u64| {
            move |_| {
                look(vec![
                    failed(
                        "alpha",
                        ExitClass::EosHalt,
                        exit(ExitClass::EosHalt, false, T0, ""),
                    ),
                    failed(
                        "bravo",
                        ExitClass::Crash,
                        exit(ExitClass::Crash, true, T0, ""),
                    ),
                    NodeObs {
                        stop_requested: true,
                        ..failed(
                            "charlie",
                            ExitClass::Crash,
                            exit(ExitClass::Crash, false, T0, ""),
                        )
                    },
                    NodeObs {
                        restarts: 4,
                        ..failed(
                            "delta",
                            ExitClass::PortInUse,
                            exit(ExitClass::PortInUse, false, secs, "in use"),
                        )
                    },
                ])
            }
        };
        let gave_up = |alerts: Vec<Alert>| {
            let gave_up = alerts.into_iter().filter(|a| a.kind == AlertKind::GaveUp);
            gave_up
                .map(|alert| (alert.text, alert.detail))
                .collect::<Vec<_>>()
        };
        let delta = (
            "GAVE UP delta: port_in_use, 4 automatic restarts since Zeal started".to_owned(),
            Some("in use".to_owned()),
        );
        assert_eq!(
            gave_up(fake.step(0, herd(T0))),
            std::slice::from_ref(&delta)
        );
        assert_eq!(gave_up(fake.run(HOUR, herd(T0))), []);
        // Its data is deleted before a start: the same failure.
        fake.rules.state.forget_sync(&id("delta"));
        assert_eq!(gave_up(fake.run(HOUR, herd(T0))), []);
        // A start fails again: a new failure.
        assert_eq!(gave_up(fake.step(30, herd(T0 + 2 * HOUR))), [delta]);
    }

    /// D2 (headless): GAVE UP names the revive's time, in UTC.
    #[test]
    fn gave_up_names_the_next_revive() {
        let mut fake = Fake::new();
        let failed = |_| {
            look(vec![NodeObs {
                last_exit: Some(exit(ExitClass::Crash, false, T0, "")),
                revive_at: Some(at(T0 + HOUR)),
                restarts: 4,
                ..node(
                    "delta",
                    Phase::Failed {
                        class: ExitClass::Crash,
                    },
                )
            }])
        };
        let alerts = fake.step(0, failed).into_iter();
        let texts: Vec<_> = alerts
            .filter(|a| a.kind == AlertKind::GaveUp)
            .map(|a| a.text)
            .collect();
        // T0 + 1 h is 06:46:40 UTC.
        let text =
            "GAVE UP delta: crash, 4 automatic restarts since Zeal started; revive at 06:46 UTC";
        assert_eq!(texts, [text]);
    }

    #[test]
    fn a_split_is_confirmed_named_and_resolved() {
        let mut fake = Fake::new();
        let herd = |splits: Vec<Split>| {
            move |wall| Observation {
                nodes: ["zakura-a", "zebrad-b", "zebrad-c"]
                    .into_iter()
                    .map(|name| running(name, 3_551_204, 3_551_204, wall))
                    .collect(),
                splits: splits
                    .iter()
                    .map(|s| (Network::Mainnet, s.clone()))
                    .collect(),
                ..Observation::default()
            }
        };
        let forked = Split {
            past_rollback: true,
            ..split(&["zakura-a"], &["zebrad-b", "zebrad-c"])
        };
        let splits = |alerts: Vec<Alert>| {
            let kept = alerts
                .into_iter()
                .filter(|a| matches!(a.kind, AlertKind::ChainSplit | AlertKind::SplitResolved));
            kept.map(|alert| alert.text).collect::<Vec<_>>()
        };
        assert_eq!(splits(fake.step(30, herd(vec![forked.clone()]))), [""; 0]);
        assert_eq!(
            splits(fake.step(30, herd(vec![forked.clone()]))),
            [
                "CHAIN SPLIT Mainnet: zakura-a (tip 3,551,204 1a2b3c4d) vs zebrad-b, zebrad-c (tip \
                 3,551,203 9f8e7d6c): last common block 3,551,190 00cc, first divergent block \
                 3,551,191: zakura-a=00dd zebrad-b=00ee, past the 1,000-block rollback window"
            ]
        );
        // The status document's `since`: when it was raised, found by its fork whoever is on
        // its sides now.
        let since =
            |fake: &Fake, split: &Split| fake.rules.state.split_since(Network::Mainnet, split);
        let fewer = split(&["zakura-a"], &["zebrad-b"]);
        assert_eq!(
            (since(&fake, &forked), since(&fake, &fewer)),
            (Some(T0 + 60), Some(T0 + 60))
        );
        assert_eq!(splits(fake.step(30, herd(Vec::new()))), [""; 0]);
        assert_eq!(splits(fake.step(30, herd(vec![forked.clone()]))), [""; 0]);
        assert_eq!(splits(fake.step(30, herd(Vec::new()))), [""; 0]);
        assert_eq!(
            splits(fake.step(30, herd(Vec::new()))),
            ["SPLIT RESOLVED Mainnet: zakura-a vs zebrad-b, zebrad-c"]
        );
        assert_eq!(since(&fake, &forked), None);
    }

    #[test]
    fn a_split_outlives_the_removal_of_one_of_its_nodes() {
        let mut fake = Fake::new();
        let herd = |names: &'static [&'static str], splits: Vec<Split>| {
            move |wall| Observation {
                nodes: names
                    .iter()
                    .map(|name| running(name, 3_551_204, 3_551_204, wall))
                    .collect(),
                splits: splits
                    .iter()
                    .map(|s| (Network::Mainnet, s.clone()))
                    .collect(),
                ..Observation::default()
            }
        };
        let splits = |alerts: Vec<Alert>| {
            let kept = alerts
                .into_iter()
                .filter(|a| matches!(a.kind, AlertKind::ChainSplit | AlertKind::SplitResolved));
            kept.map(|alert| alert.text).collect::<Vec<_>>()
        };
        let all = &["alpha", "bravo", "charlie"];
        let forked = split(&["alpha", "bravo"], &["charlie"]);
        fake.step(30, herd(all, vec![forked.clone()]));
        assert_eq!(
            splits(fake.step(30, herd(all, vec![forked.clone()]))).len(),
            1
        );
        let raised = fake.wall;
        // alpha is removed: the same fork, now bravo vs charlie, is the same split.
        fake.rules.state.forget(&id("alpha"));
        let left = &["bravo", "charlie"];
        let fewer = split(&["bravo"], &["charlie"]);
        assert_eq!(
            splits(fake.run(5 * MIN, herd(left, vec![fewer.clone()]))),
            [""; 0]
        );
        let since = fake.rules.state.split_since(Network::Mainnet, &fewer);
        assert_eq!(since, Some(raised));
        // Then bravo is removed too, and the split ends: its nodes that are left resolve it.
        fake.rules.state.forget(&id("bravo"));
        let alone = &["charlie"];
        fake.step(30, herd(alone, Vec::new()));
        assert_eq!(
            splits(fake.step(30, herd(alone, Vec::new()))),
            ["SPLIT RESOLVED Mainnet: alpha, bravo vs charlie"]
        );
    }

    #[test]
    fn testnet_stalls_after_an_hour_and_resumes() {
        let mut fake = Fake::new();
        let at_height = |height| {
            move |wall| {
                look(vec![NodeObs {
                    network: Network::Testnet,
                    ..running("alpha", height, height, wall)
                }])
            }
        };
        assert_eq!(fake.run(MIN, at_height(10)), []);
        assert_eq!(fake.run(59 * MIN, at_height(10)), []);
        assert_eq!(
            kinds(&fake.step(30, at_height(10))),
            [AlertKind::ChainStalled]
        );
        assert_eq!(
            fake.step(30, at_height(11))[0].text,
            "CHAIN RESUMED Testnet at block 11"
        );
    }

    #[test]
    fn a_chain_stall_resumes_after_the_top_node_syncs_again() {
        let mut fake = Fake::new();
        let at_height = |height| {
            move |wall| {
                look(vec![NodeObs {
                    network: Network::Testnet,
                    ..running("alpha", height, height, wall)
                }])
            }
        };
        let alerts = fake.run(61 * MIN, at_height(10));
        assert_eq!(kinds(&alerts), [AlertKind::ChainStalled]);
        // Its data is deleted, and it syncs again from genesis.
        fake.rules.state.forget_sync(&id("alpha"));
        assert_eq!(fake.step(30, at_height(1)), []);
        assert_eq!(
            fake.step(30, at_height(2))[0].text,
            "CHAIN RESUMED Testnet at block 2"
        );
    }

    #[test]
    fn a_restored_state_sends_nothing_again() {
        let mut fake = Fake::new();
        let herd = |wall| Observation {
            nodes: vec![
                NodeObs {
                    stats: Some(NodeStats {
                        ready: Some(wall > T0 + 30),
                        eos: Some(EosInfo {
                            block_height: 50,
                            estimated_time: at(T0),
                        }),
                        ..stats(40, 200, wall)
                    }),
                    ..node("alpha", Phase::Running)
                },
                running("bravo", 200, 200, wall),
                NodeObs {
                    last_exit: Some(exit(ExitClass::Crash, false, T0, "boom")),
                    ..node(
                        "charlie",
                        Phase::Failed {
                            class: ExitClass::Crash,
                        },
                    )
                },
            ],
            splits: vec![(Network::Mainnet, split(&["alpha"], &["bravo"]))],
            ..Observation::default()
        };
        let raised = kinds(&fake.run(HOUR, herd));
        for kind in [
            AlertKind::Synced,
            AlertKind::EndOfSupport,
            AlertKind::Retired,
            AlertKind::GaveUp,
            AlertKind::Stalled,
            AlertKind::ChainSplit,
        ] {
            assert!(raised.contains(&kind), "{kind:?} in {raised:?}");
        }
        let saved = serde_json::to_string(&fake.rules.state).unwrap();
        fake.rules = Rules {
            thresholds: Thresholds::default(),
            state: serde_json::from_str(&saved).unwrap(),
        };
        assert_eq!(fake.run(2 * HOUR, herd), []);
    }

    #[test]
    fn no_text_carries_what_a_node_or_the_system_wrote() {
        const RPC: &str = "SENTINEL-RPC-ERROR";
        const EXIT: &str = "SENTINEL-EXIT-DETAIL";
        let mut fake = Fake::new();
        let herd = |wall| Observation {
            nodes: vec![
                NodeObs {
                    stats: Some(NodeStats {
                        warning: Some(RPC.into()),
                        chain: RPC.into(),
                        zebrad_version: RPC.into(),
                        ..stats(10, 100, wall)
                    }),
                    rpc_problem: Some(RpcProblemKind::Status(401)),
                    ..node("alpha", Phase::Running)
                },
                running("bravo", 100, 100, wall),
                NodeObs {
                    last_exit: Some(exit(ExitClass::Crash, false, T0, EXIT)),
                    ..node(
                        "charlie",
                        Phase::Failed {
                            class: ExitClass::Crash,
                        },
                    )
                },
            ],
            splits: vec![(
                Network::Mainnet,
                Split {
                    tip_a: BlockRef {
                        height: 9,
                        hash: RPC.into(),
                    },
                    first_divergent: (2, EXIT.into(), RPC.into()),
                    ..split(&["alpha"], &["bravo"])
                },
            )],
            ..Observation::default()
        };
        let alerts = fake.run(HOUR, herd);
        let raised = kinds(&alerts);
        for kind in [AlertKind::Stalled, AlertKind::GaveUp, AlertKind::ChainSplit] {
            assert!(raised.contains(&kind), "{kind:?} in {raised:?}");
        }
        for alert in &alerts {
            assert!(!alert.text.contains("SENTINEL"), "{}", alert.text);
        }
        assert!(alerts.iter().any(|a| a.text.contains("rpc status 401")));
        assert!(alerts.iter().any(|a| a.detail.as_deref() == Some(EXIT)));
    }

    const GIB: u64 = 1 << 30;

    #[test]
    fn disk_low_waits_5_minutes_unless_critical_and_clears_above_1_25_times() {
        let mut fake = Fake::new();
        // 2,000 GiB: low under 100 GiB (5 %), and DISK OK over 125 GiB.
        let volume = |free: u64, measured: u64| {
            move |wall: u64| Observation {
                volumes: vec![VolumeUsage {
                    label: "/mnt/zcash".into(),
                    total_bytes: 2_000 * GIB,
                    free_bytes: free * GIB,
                    nodes: vec![id("alpha"), id("bravo")],
                    measured_at: at(wall - measured),
                }],
                ..Observation::default()
            }
        };
        assert_eq!(fake.step(0, volume(99, 0)), []);
        assert_eq!(fake.run(4 * MIN + 30, volume(99, 0)), []);
        assert_eq!(
            texts(fake.step(30, volume(99, 0))),
            ["DISK LOW alpha, bravo: 106 GB free of 2,147 GB"]
        );
        let open = BTreeSet::from(["disk:|mnt|zcash".to_owned()]);
        assert_eq!(fake.rules.state.open, open);
        // 1.25 times the threshold is not above it, however long.
        assert_eq!(fake.run(HOUR, volume(125, 0)), []);
        assert_eq!(fake.step(30, volume(126, 0)), []);
        assert_eq!(fake.run(4 * MIN + 30, volume(126, 0)), []);
        // A reading over 5 minutes old counts for nothing.
        assert_eq!(fake.run(HOUR, volume(126, 6 * MIN)), []);
        assert_eq!(kinds(&fake.step(30, volume(126, 0))), [AlertKind::DiskOk]);
        // Under 10 GiB is critical: at once.
        assert_eq!(
            texts(fake.step(30, volume(9, 0))),
            ["DISK LOW alpha, bravo: 9 GB free of 2,147 GB, critical"]
        );
        // A 500 GiB volume is low under 50 GiB, not under 5 % of it.
        let mut fake = Fake::new();
        let small = |free: u64| {
            move |wall: u64| Observation {
                volumes: vec![VolumeUsage {
                    total_bytes: 500 * GIB,
                    ..volume(free, 0)(wall).volumes.remove(0)
                }],
                ..Observation::default()
            }
        };
        assert_eq!(kinds(&fake.run(6 * MIN, small(49))), [AlertKind::DiskLow]);
    }

    #[test]
    fn a_disk_low_closes_once_its_volume_has_been_gone_5_minutes() {
        let mut fake = Fake::new();
        let low = |wall: u64| Observation {
            volumes: vec![VolumeUsage {
                label: "/mnt/zcash".into(),
                total_bytes: 2_000 * GIB,
                free_bytes: 99 * GIB,
                nodes: vec![id("alpha")],
                measured_at: at(wall),
            }],
            ..Observation::default()
        };
        let gone = |_| Observation::default();
        assert_eq!(kinds(&fake.run(6 * MIN, low)), [AlertKind::DiskLow]);
        // Missing for less than 5 minutes, as before its first reading after a Zeal start, the
        // volume keeps its DISK LOW, and raises it no second time.
        assert_eq!(fake.run(4 * MIN, gone), []);
        assert_eq!(fake.run(10 * MIN, low), []);
        // Its only node removed, it is gone for 5 minutes: the condition closes with no alert.
        assert_eq!(fake.run(5 * MIN + 30, gone), []);
        assert!(fake.rules.state.open.is_empty());
        assert!(fake.rules.state.held.is_empty());
        // A node added on it while it is still low raises DISK LOW again.
        assert_eq!(kinds(&fake.run(6 * MIN, low)), [AlertKind::DiskLow]);
    }

    #[test]
    fn verify_failed_fires_once_per_rejected_tag() {
        let mut fake = Fake::new();
        let release = |tag: &str, state| ReleaseInfo {
            kind: NodeKind::Zebrad,
            tag: tag.into(),
            published_at: 0,
            in_window: true,
            retired: false,
            state,
        };
        let rejected = |tag: &str| {
            let why = "SENTINEL: no signature".into();
            release(tag, ReleaseState::Rejected { why })
        };
        let list = |releases: Vec<ReleaseInfo>| {
            move |_| Observation {
                releases: releases.clone(),
                ..Observation::default()
            }
        };
        let listed = release("v7.2.0", ReleaseState::Listed);
        let alerts = fake.step(30, list(vec![rejected("v7.3.0"), listed]));
        let sent: Vec<_> = (alerts.iter())
            .map(|a| (a.text.as_str(), a.detail.as_deref(), a.network))
            .collect();
        assert_eq!(
            sent,
            [(
                "VERIFY FAILED zebrad v7.3.0: Zeal will not run it",
                Some("SENTINEL: no signature"),
                None
            )]
        );
        assert_eq!(fake.run(HOUR, list(vec![rejected("v7.3.0")])), []);
        let both = list(vec![rejected("v7.3.0"), rejected("v7.4.0")]);
        assert_eq!(kinds(&fake.step(30, both)), [AlertKind::VerifyFailed]);
        assert_eq!(
            texts(fake.step(30, list(vec![rejected("v8/../x")]))),
            ["VERIFY FAILED zebrad ?: Zeal will not run it"]
        );
    }

    #[test]
    fn zeal_error_fires_at_most_once_an_hour_per_kind() {
        let mut fake = Fake::new();
        let zeal = |restarts, failing| {
            move |_| Observation {
                zeal: ZealObs {
                    restarts,
                    recorder_failing: failing,
                    webhook_failing: failing,
                },
                ..Observation::default()
            }
        };
        assert_eq!(fake.step(0, zeal(0, true)), []);
        assert_eq!(fake.run(4 * MIN + 30, zeal(0, true)), []);
        assert_eq!(
            texts(fake.step(30, zeal(0, true))),
            ["ZEAL ERROR recorder: failing for 5m"]
        );
        assert_eq!(
            texts(fake.step(30, zeal(1, true))),
            ["ZEAL ERROR restart: a task restarted after a panic (1 since Zeal started)"]
        );
        assert_eq!(fake.rules.state.restarts, 1);
        // Another restart within the hour raises nothing; the webhook's hour does.
        assert_eq!(fake.run(54 * MIN, zeal(2, true)), []);
        assert_eq!(
            texts(fake.step(30, zeal(2, true))),
            ["ZEAL ERROR webhook: failing for 1h00m"]
        );
        // An hour after its first, the Recorder's again; then a restart.
        assert_eq!(
            texts(fake.run(5 * MIN, zeal(2, true))),
            ["ZEAL ERROR recorder: failing for 1h05m"]
        );
        assert_eq!(
            kinds(&fake.step(30, zeal(3, false))),
            [AlertKind::ZealError]
        );
        assert_eq!(fake.run(2 * HOUR, zeal(3, false)), []);
    }

    #[test]
    fn no_outbound_fires_at_10_minutes_and_a_stale_sample_does_not_count() {
        let mut fake = Fake::new();
        let alpha = |outbound, stale: bool| {
            move |wall| {
                let peers = PeerSample {
                    stale,
                    ..peers(3, outbound, outbound, wall)
                };
                look(vec![peered("alpha", Network::Mainnet, peers, wall)])
            }
        };
        // 5 minutes with none, an hour of stale samples, then 4 min 59 s with none.
        assert_eq!(fake.step(0, alpha(0, false)), []);
        assert_eq!(fake.run(5 * MIN, alpha(0, false)), []);
        assert_eq!(fake.run(HOUR, alpha(0, true)), []);
        assert_eq!(fake.run(4 * MIN + 30, alpha(0, false)), []);
        assert_eq!(fake.step(29, alpha(0, false)), []);
        assert_eq!(
            texts(fake.step(1, alpha(0, false))),
            ["NO OUTBOUND alpha: 0 outbound peers (0 in its largest group), 3 inbound"]
        );
        // PEERS OK after 5 minutes with one.
        assert_eq!(fake.run(5 * MIN, alpha(1, false)), []);
        assert_eq!(
            texts(fake.step(30, alpha(1, false))),
            ["PEERS OK alpha: 1 outbound peers (1 in its largest group), 3 inbound"]
        );
        // Starting, or Running with a sample of its last run, is not Running with none.
        let restarted = |phase: Phase, run, sampled| {
            move |wall| {
                let peers = PeerSample {
                    run: sampled,
                    ..peers(3, 0, 0, wall)
                };
                look(vec![NodeObs {
                    phase: phase.clone(),
                    run,
                    ..peered("alpha", Network::Mainnet, peers, wall)
                }])
            }
        };
        assert_eq!(fake.run(HOUR, restarted(Phase::Starting, 2, 2)), []);
        assert_eq!(fake.run(HOUR, restarted(Phase::Running, 3, 2)), []);
    }

    #[test]
    fn concentrated_fires_on_mainnet_only() {
        let mut fake = Fake::new();
        let herd = |outbound, top| {
            move |wall| {
                look(vec![
                    peered(
                        "alpha",
                        Network::Mainnet,
                        peers(1, outbound, top, wall),
                        wall,
                    ),
                    peered(
                        "bravo",
                        Network::Testnet,
                        peers(1, outbound, top, wall),
                        wall,
                    ),
                ])
            }
        };
        assert_eq!(fake.step(0, herd(9, 5)), []);
        assert_eq!(fake.run(29 * MIN + 30, herd(9, 5)), []);
        assert_eq!(
            texts(fake.step(30, herd(9, 5))),
            ["CONCENTRATED alpha: 9 outbound peers (5 in its largest group), 1 inbound"]
        );
        // 4 of 9 is under half: SPREAD after 30 minutes.
        assert_eq!(fake.run(30 * MIN, herd(9, 4)), []);
        assert_eq!(kinds(&fake.step(30, herd(9, 4))), [AlertKind::Spread]);
        // Under 8 outbound peers is never crowded.
        assert_eq!(fake.run(2 * HOUR, herd(7, 7)), []);
    }

    #[test]
    fn unreachable_needs_every_running_sibling_quiet_for_6_hours() {
        let mut fake = Fake::new();
        let node = |name: &str, network, inbound, wall| {
            peered(name, network, peers(inbound, 5, 1, wall), wall)
        };
        // alpha runs for 3 h with charlie on Testnet, which has inbound peers; then bravo joins.
        let herd = |bravo: Option<u16>| {
            move |wall| {
                let mut nodes = vec![
                    node("alpha", Network::Mainnet, 0, wall),
                    node("charlie", Network::Testnet, 2, wall),
                ];
                nodes.extend(bravo.map(|inbound| node("bravo", Network::Mainnet, inbound, wall)));
                look(nodes)
            }
        };
        let reachable = |fake: &Fake| serde_json::to_value(&fake.rules.state.reachable).unwrap();
        assert_eq!(fake.step(0, herd(None)), []);
        assert_eq!(fake.run(3 * HOUR, herd(None)), []);
        assert_eq!(reachable(&fake), serde_json::json!({"charlie": true}));
        // alpha has been quiet 6 h, bravo 3 h.
        assert_eq!(fake.run(3 * HOUR, herd(Some(0))), []);
        assert_eq!(
            reachable(&fake),
            serde_json::json!({"alpha": false, "charlie": true})
        );
        assert_eq!(fake.run(3 * HOUR, herd(Some(0))), []);
        assert_eq!(
            texts(fake.step(30, herd(Some(0)))),
            [
                "UNREACHABLE alpha: Zeal's Running nodes on Mainnet had no inbound peer in 6h00m",
                "UNREACHABLE bravo: Zeal's Running nodes on Mainnet had no inbound peer in 6h00m"
            ]
        );
        // One inbound peer on bravo clears both; alpha itself still has none.
        assert_eq!(
            texts(fake.step(30, herd(Some(1)))),
            [
                "REACHABLE alpha: Zeal's Running nodes on Mainnet have an inbound peer",
                "REACHABLE bravo: Zeal's Running nodes on Mainnet have an inbound peer"
            ]
        );
        assert_eq!(
            reachable(&fake),
            serde_json::json!({"alpha": false, "bravo": true, "charlie": true})
        );
        // bravo keeps its inbound peers: alpha stays unreachable, with no alert. Once bravo
        // stops, alpha is the network's only Running node, quiet for 6 h, but the network had
        // an inbound peer moments before: UNREACHABLE waits 6 h from bravo's last one.
        assert_eq!(fake.run(10 * HOUR, herd(Some(1))), []);
        let stopped = |wall| {
            let mut herd = herd(Some(1))(wall);
            herd.nodes[2].phase = Phase::Stopped;
            herd
        };
        assert_eq!(fake.run(6 * HOUR, stopped), []);
        assert_eq!(kinds(&fake.step(30, stopped)), [AlertKind::Unreachable]);
        // Saved, the peer rules keep node ids and flags only.
        let saved = serde_json::to_string(&fake.rules.state).unwrap();
        assert!(
            !saved.contains("192.") && saved.contains("unreachable/alpha"),
            "{saved}"
        );
    }

    #[test]
    fn unreachable_counts_from_the_last_inbound_peer_of_a_sibling_that_restarts() {
        let mut fake = Fake::new();
        // bravo holds the machine's inbound slots; alpha never has an inbound peer. Each
        // restart is a new run.
        let node = |name: &str, phase: &Phase, run, inbound, wall| {
            let sample = PeerSample {
                run,
                ..peers(inbound, 5, 1, wall)
            };
            NodeObs {
                phase: phase.clone(),
                run,
                ..peered(name, Network::Mainnet, sample, wall)
            }
        };
        let herd = |alpha: (Phase, u64), bravo: (Phase, u64, u16)| {
            move |wall| {
                let (a, b) = (&alpha, &bravo);
                let alpha = node("alpha", &a.0, a.1, 0, wall);
                look(vec![alpha, node("bravo", &b.0, b.1, b.2, wall)])
            }
        };
        let up = (Phase::Running, 1);
        let held = herd(up.clone(), (Phase::Running, 1, 3));
        assert_eq!(fake.step(0, &held), []);
        assert_eq!(fake.run(7 * HOUR, &held), []);
        // bravo restarts into a migration of nearly 2 h, crashes into Backoff for 1 h, then
        // runs with no inbound peer yet. alpha alone runs for 3 h of that, quiet for 10 h.
        let backoff = Phase::Backoff {
            until: at(T0),
            crashes: 1,
        };
        let starting = (Phase::Starting, 2, 0);
        assert_eq!(fake.run(2 * HOUR - MIN, herd(up.clone(), starting)), []);
        assert_eq!(fake.run(HOUR, herd(up.clone(), (backoff, 2, 0))), []);
        // 6 h after bravo's last inbound peer, bravo has run only 3 h of them without one.
        let quiet = herd(up.clone(), (Phase::Running, 3, 0));
        assert_eq!(fake.run(6 * HOUR, &quiet), []);
        assert_eq!(
            kinds(&fake.step(30, &quiet)),
            [AlertKind::Unreachable, AlertKind::Unreachable]
        );
        assert_eq!(
            kinds(&fake.step(30, herd(up.clone(), (Phase::Running, 3, 1)))),
            [AlertKind::Reachable, AlertKind::Reachable]
        );
        // With bravo stopped, an hour of alpha restarting is no time without an inbound peer:
        // with no Running node to read, the network's count stands still.
        let stopped = (Phase::Stopped, 3, 0);
        assert_eq!(fake.run(3 * HOUR, herd(up, stopped.clone())), []);
        let restarting = (Phase::Starting, 2);
        assert_eq!(fake.run(HOUR, herd(restarting, stopped.clone())), []);
        assert_eq!(fake.run(3 * HOUR, herd((Phase::Running, 2), stopped)), []);
        let quiet = fake.rules.state.held.get("quiet:Mainnet");
        assert_eq!(quiet, Some(&(6 * HOUR - 30)));
    }

    #[test]
    fn a_node_with_p2p_v2_connections_is_skipped() {
        let mut fake = Fake::new();
        let herd = |v2_peers| {
            move |wall| {
                let node = |name, peers| NodeObs {
                    v2_peers,
                    ..peered(name, Network::Mainnet, peers, wall)
                };
                look(vec![
                    node("alpha", peers(0, 0, 0, wall)),
                    node("bravo", peers(0, 12, 12, wall)),
                ])
            }
        };
        assert_eq!(fake.run(7 * HOUR, herd(true)), []);
        assert!(fake.rules.state.reachable.is_empty());
        // Without v2 connections in a network outage, then with only those: what was raised
        // closes, and the counts start again.
        let mut fake = Fake::new();
        use AlertKind::*;
        let raised = kinds(&fake.run(7 * HOUR, herd(false)));
        assert_eq!(raised, [NoOutbound, Concentrated, Unreachable, Unreachable]);
        let closed = fake.step(30, herd(true));
        assert_eq!(kinds(&closed), [PeersOk, Reachable, Spread, Reachable]);
        // Whether they are reachable is not known any more: no old "not reachable" stays.
        assert!(fake.rules.state.reachable.is_empty());
        assert_eq!(
            closed[0].text,
            "PEERS OK alpha: has P2P v2 connections, which Zeal does not count"
        );
        assert_eq!(fake.run(7 * HOUR, herd(true)), []);
        assert!(fake.rules.state.open.is_empty());
        assert!(!fake.rules.state.held.keys().any(|key| key.contains('/')));
    }

    #[test]
    fn a_falling_top_is_no_rise_of_the_chain() {
        let mut fake = Fake::new();
        // alpha is synced at `alpha`, or restarting (`None`); bravo syncs below it.
        let herd = |alpha: Option<u64>, bravo: u64| {
            move |wall| {
                let alpha = match alpha {
                    Some(height) => NodeObs {
                        stats: Some(NodeStats {
                            ready: Some(true),
                            ..stats(height, height, wall)
                        }),
                        ..node("alpha", Phase::Running)
                    },
                    None => node("alpha", Phase::Starting),
                };
                look(vec![alpha, running("bravo", bravo, 110, wall)])
            }
        };
        let chain = |alerts: Vec<Alert>| {
            let kept = alerts
                .into_iter()
                .filter(|a| matches!(a.kind, AlertKind::ChainStalled | AlertKind::ChainResumed));
            kept.map(|alert| alert.text).collect::<Vec<_>>()
        };
        // 20 minutes at 110, 5 with alpha away while bravo climbs, then 10 at 110 again: the
        // time away counts for nothing, and neither bravo's climb nor alpha's return is a rise.
        assert_eq!(chain(fake.run(20 * MIN, herd(Some(110), 50))), [""; 0]);
        assert_eq!(chain(fake.run(2 * MIN + 30, herd(None, 51))), [""; 0]);
        assert_eq!(chain(fake.run(2 * MIN + 30, herd(None, 52))), [""; 0]);
        assert_eq!(chain(fake.run(10 * MIN, herd(Some(110), 52))), [""; 0]);
        assert_eq!(
            chain(fake.step(30, herd(Some(110), 52))),
            ["CHAIN STALLED Mainnet: no block above 110 for 30m"]
        );
        // Stalled, alpha goes stale, then restarts, while bravo climbs: no resume.
        let stale_at = fake.wall;
        let stale = move |wall| {
            let mut obs = herd(Some(110), 53)(wall);
            obs.nodes[0].stats = Some(stats(110, 110, stale_at));
            obs
        };
        assert_eq!(chain(fake.run(2 * MIN, stale)), [""; 0]);
        assert_eq!(chain(fake.run(5 * MIN, herd(None, 54))), [""; 0]);
        // Back at 110 it is still stalled, and raised once.
        assert_eq!(chain(fake.run(HOUR, herd(Some(110), 54))), [""; 0]);
        assert_eq!(
            chain(fake.step(30, herd(Some(111), 54))),
            ["CHAIN RESUMED Mainnet at block 111"]
        );
    }

    #[test]
    fn a_split_holds_while_one_of_its_nodes_is_away() {
        let mut fake = Fake::new();
        // zakura-a left zebrad-b and zebrad-c's chain; a node Running is at the tip.
        let herd = |phases: [Phase; 3], splits: Vec<Split>| {
            move |wall| Observation {
                nodes: ["zakura-a", "zebrad-b", "zebrad-c"]
                    .into_iter()
                    .zip(phases.clone())
                    .map(|(name, phase)| match phase {
                        Phase::Running => running(name, 3_551_204, 3_551_204, wall),
                        phase => node(name, phase),
                    })
                    .collect(),
                splits: splits
                    .iter()
                    .map(|s| (Network::Mainnet, s.clone()))
                    .collect(),
                ..Observation::default()
            }
        };
        let splits = |alerts: Vec<Alert>| {
            let kept = alerts
                .into_iter()
                .filter(|a| matches!(a.kind, AlertKind::ChainSplit | AlertKind::SplitResolved));
            kept.map(|alert| alert.text).collect::<Vec<_>>()
        };
        let up = || [Phase::Running, Phase::Running, Phase::Running];
        let all = split(&["zakura-a"], &["zebrad-b", "zebrad-c"]);
        assert_eq!(
            splits(fake.run(MIN, herd(up(), vec![all.clone()]))).len(),
            1
        );
        // zebrad-b restarts: the herd shows the same fork without it, then nothing.
        let restarting = [Phase::Running, Phase::Starting, Phase::Running];
        let fewer = split(&["zakura-a"], &["zebrad-c"]);
        assert_eq!(
            splits(fake.run(2 * MIN, herd(restarting.clone(), vec![fewer]))),
            [""; 0]
        );
        assert_eq!(
            splits(fake.run(2 * MIN, herd(restarting, Vec::new()))),
            [""; 0]
        );
        // zebrad-b gave up, then zebrad-c is stale too: the herd shows nothing.
        let failed = Phase::Failed {
            class: ExitClass::Crash,
        };
        let gave_up = [Phase::Running, failed.clone(), Phase::Running];
        assert_eq!(
            splits(fake.run(2 * MIN, herd(gave_up.clone(), Vec::new()))),
            [""; 0]
        );
        let stale = move |wall| {
            let mut obs = herd(gave_up.clone(), Vec::new())(wall);
            obs.nodes[2].stats = Some(stats(3_551_204, 3_551_204, T0));
            obs
        };
        assert_eq!(splits(fake.run(2 * MIN, stale)), [""; 0]);
        // All back on their chains: still the one split; then healed, resolved once.
        assert_eq!(splits(fake.run(2 * MIN, herd(up(), vec![all]))), [""; 0]);
        assert_eq!(
            splits(fake.run(2 * MIN, herd(up(), Vec::new()))),
            ["SPLIT RESOLVED Mainnet: zakura-a vs zebrad-b, zebrad-c"]
        );
    }

    #[test]
    fn retired_fires_once_per_end_of_support_across_zeal_restarts() {
        let mut fake = Fake::new();
        // `name` runs at its release's end of support `eos` (`None`: never read) in `run`, then
        // halts there, seen at `exit_at`, without the statistics the Monitor drops.
        let node_at = |name: &'static str, eos: Option<u64>, run, exit_at: Option<u64>| {
            move |wall| {
                let phase = match exit_at {
                    Some(_) => Phase::Failed {
                        class: ExitClass::EosHalt,
                    },
                    None => Phase::Running,
                };
                look(vec![NodeObs {
                    run,
                    stats: eos.filter(|_| exit_at.is_none()).map(|height| NodeStats {
                        eos: Some(EosInfo {
                            block_height: height,
                            estimated_time: at(T0),
                        }),
                        ..stats(height, height, wall)
                    }),
                    last_exit: exit_at.map(|at| exit(ExitClass::EosHalt, false, at, "")),
                    ..node(name, phase)
                }])
            }
        };
        let retired = |alerts: Vec<Alert>| {
            (alerts.iter())
                .filter(|a| a.kind == AlertKind::Retired)
                .count()
        };
        let life = |fake: &mut Fake, name, eos, run, exit_at| {
            let ran = retired(fake.run(10 * MIN, node_at(name, eos, run, None)));
            ran + retired(fake.run(HOUR, node_at(name, eos, run, Some(exit_at))))
        };
        // Zeal starts again from its saved state, and its run ids start again at 1.
        let restart = |fake: &mut Fake| {
            let saved = serde_json::to_string(&fake.rules.state).unwrap();
            fake.rules.state = serde_json::from_str(&saved).unwrap();
        };
        assert_eq!(life(&mut fake, "alpha", Some(100), 3, T0), 1);
        restart(&mut fake);
        // Started again after the restart, it halts at the same height: nothing.
        assert_eq!(life(&mut fake, "alpha", Some(100), 1, T0 + DAY), 0);
        // An update brings a release with a later end of support, which halts in run 1 too.
        restart(&mut fake);
        assert_eq!(life(&mut fake, "alpha", Some(200), 1, T0 + 9 * DAY), 1);
        // Without the height, a halt is known by its time.
        let unknown = T0 + 20 * DAY;
        assert_eq!(life(&mut fake, "bravo", None, 1, unknown), 1);
        restart(&mut fake);
        assert_eq!(life(&mut fake, "bravo", None, 1, unknown), 0);
        assert_eq!(life(&mut fake, "bravo", None, 2, unknown + DAY), 1);
    }

    #[test]
    fn a_node_at_the_tip_when_first_seen_has_no_sync() {
        let mut fake = Fake::new();
        // alpha answers at the tip; bravo is ready; charlie starts from genesis.
        let herd = |charlie| {
            move |wall| {
                look(vec![
                    running("alpha", 3_700_000, 3_700_000, wall),
                    NodeObs {
                        stats: Some(NodeStats {
                            ready: Some(true),
                            ..stats(3_699_000, 3_700_000, wall)
                        }),
                        ..node("bravo", Phase::Running)
                    },
                    running("charlie", charlie, 3_700_000, wall),
                ])
            }
        };
        assert_eq!(fake.run(10 * MIN, herd(0)), []);
        let alerts = fake.run(MIN, herd(3_700_000));
        let synced: Vec<_> = (alerts.iter())
            .map(|a| (a.kind, a.node.as_ref().map(NodeId::as_str)))
            .collect();
        assert_eq!(synced, [(AlertKind::Synced, Some("charlie"))]);
        let before = |name| fake.rules.state.sync[&id(name)].synced_before;
        assert_eq!(
            [before("alpha"), before("bravo"), before("charlie")],
            [true, true, false]
        );
    }

    #[test]
    fn a_lone_node_that_stops_mid_sync_stalls() {
        let mut fake = Fake::new();
        let frozen = |wall| look(vec![running("alpha", 2_100_000, 3_700_000, wall)]);
        assert_eq!(fake.run(30 * MIN, frozen), []);
        assert_eq!(
            texts(fake.step(30, frozen)),
            ["STALLED alpha: no progress for 30m (running, block 2,100,000, 0 automatic restarts)"]
        );
        // A synced node in a Testnet lull: zebrad's estimate climbs a block every 75 s, and its
        // progress keeps it at the tip.
        let mut fake = Fake::new();
        let lull = |wall: u64| {
            look(vec![NodeObs {
                network: Network::Testnet,
                stats: Some(NodeStats {
                    verification_progress: 0.99999,
                    ..stats(3_000_000, 3_000_000 + (wall - T0) / 75, wall)
                }),
                ..node("alpha", Phase::Running)
            }])
        };
        let alerts = fake.run(2 * HOUR, lull);
        assert!(!kinds(&alerts).contains(&AlertKind::Stalled), "{alerts:?}");
        // Its RPC is slow once, then it crashes into Backoff: the lull was no stall.
        let slow = |wall: u64| {
            let mut obs = lull(wall);
            obs.nodes[0]
                .stats
                .as_mut()
                .expect("lull has statistics")
                .updated_at = at(wall - MIN);
            obs
        };
        assert_eq!(fake.step(30, slow), []);
        let backoff = Phase::Backoff {
            until: at(T0),
            crashes: 1,
        };
        let crashed = |_| look(vec![node("alpha", backoff.clone())]);
        assert_eq!(fake.run(10 * MIN, crashed), []);
    }

    /// A lone zebrad with no peer never gets its genesis block: height 0 of an estimate of 0,
    /// which `at_tip` never reads as the tip. It stalls all the same (seen in the M5 evidence
    /// run on Testnet).
    #[test]
    fn a_lone_node_that_never_gets_its_first_block_stalls() {
        let mut fake = Fake::new();
        let stuck = |wall| look(vec![running("alpha", 0, 0, wall)]);
        assert_eq!(fake.run(30 * MIN, stuck), []);
        assert_eq!(
            texts(fake.step(30, stuck)),
            ["STALLED alpha: no progress for 30m (running, block 0, 0 automatic restarts)"]
        );
    }

    #[test]
    fn a_node_that_crashes_at_one_block_stalls_across_its_restarts() {
        let mut fake = Fake::new();
        // alpha panics at the same block 3 minutes after each start: 30 s in Backoff, 30 s
        // Starting, then 2 minutes Running at that block, a new run each time.
        let cycle = |fake: &mut Fake, run: u64| {
            let phases = [
                Phase::Backoff {
                    crashes: 1,
                    until: at(T0),
                },
                Phase::Starting,
            ];
            let mut alerts: Vec<Alert> = (phases.into_iter())
                .flat_map(|phase| {
                    fake.step(30, |_| {
                        look(vec![NodeObs {
                            run,
                            ..node("alpha", phase.clone())
                        }])
                    })
                })
                .collect();
            let up = |wall| {
                look(vec![NodeObs {
                    run,
                    ..running("alpha", 2_100_000, 3_700_000, wall)
                }])
            };
            alerts.extend(fake.run(2 * MIN, up));
            alerts
        };
        let alerts: Vec<Alert> = (1..=11).flat_map(|run| cycle(&mut fake, run)).collect();
        assert_eq!(kinds(&alerts), [AlertKind::Stalled], "{alerts:?}");
        // A restart that comes back lower and climbs is progress.
        let back = |height| {
            move |wall| {
                look(vec![NodeObs {
                    run: 12,
                    ..running("alpha", height, 3_700_000, wall)
                }])
            }
        };
        assert_eq!(fake.step(30, back(2_099_950)), []);
        assert_eq!(
            kinds(&fake.step(30, back(2_099_960))),
            [AlertKind::Recovered]
        );
    }

    #[test]
    fn a_syncing_node_that_stalls_is_no_stalled_chain() {
        let mut fake = Fake::new();
        // alpha synced, then stops; Zeal starts again, and bravo stalls mid-sync alone.
        let alpha = |wall| look(vec![running("alpha", 3_700_000, 3_700_000, wall)]);
        assert_eq!(fake.run(10 * MIN, alpha), []);
        assert!(fake.rules.state.sync[&id("alpha")].synced_before);
        let saved = serde_json::to_string(&fake.rules.state).unwrap();
        fake.rules.state = serde_json::from_str(&saved).unwrap();
        let bravo = |wall| {
            look(vec![
                node("alpha", Phase::Stopped),
                running("bravo", 2_100_000, 3_700_000, wall),
            ])
        };
        assert_eq!(kinds(&fake.run(HOUR, bravo)), [AlertKind::Stalled]);
    }

    /// SplitMix64 (Steele, Lea and Flood 2014): seeded, so a failure replays.
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (z ^ (z >> 31)) % n
        }

        /// One of `from`.
        fn pick<T: Copy>(&mut self, from: &[T]) -> T {
            let len = u64::try_from(from.len()).expect("a short slice");
            from[usize::try_from(self.below(len)).expect("below a slice's length")]
        }
    }

    #[test]
    fn random_sequences_alternate_and_sync_once() {
        const NAMES: [&str; 3] = ["alpha", "bravo", "charlie"];
        // Each raise, and the clear that follows it.
        const PAIRS: [[AlertKind; 2]; 6] = [
            [AlertKind::ChainSplit, AlertKind::SplitResolved],
            [AlertKind::Stalled, AlertKind::Recovered],
            [AlertKind::DiskLow, AlertKind::DiskOk],
            [AlertKind::NoOutbound, AlertKind::PeersOk],
            [AlertKind::Concentrated, AlertKind::Spread],
            [AlertKind::Unreachable, AlertKind::Reachable],
        ];
        let mut rng = SplitMix64(0x5EED_A1E7);
        let pool = [
            split(&["alpha"], &["bravo"]),
            Split {
                first_divergent: (3_551_195, "00aa".into(), "00bb".into()),
                ..split(&["alpha", "charlie"], &["bravo"])
            },
        ];
        let thresholds = Thresholds {
            chain_stall_mainnet: 300,
            stall: 300,
            stall_starting: 600,
            disk_for: 150,
            no_outbound: 300,
            peers_ok: 150,
            concentrated: 300,
            unreachable: 900,
            ..Thresholds::default()
        };
        let (mut counts, mut synced) = ([[0u32; 2]; PAIRS.len()], 0);
        for _ in 0..40 {
            let mut rules = Rules {
                thresholds,
                state: RuleState::default(),
            };
            let (mut heights, mut runs, mut wall) = ([0u64; 3], [1u64; 3], T0);
            let mut phases = [Phase::Starting, Phase::Running, Phase::Running];
            // Each node's inbound and outbound peers, the outbound ones in one group or not,
            // and its P2P v2 connections; the volume's free GiB.
            let (mut sets, mut v2, mut free) = ([(0u16, 0u16, false); 3], [false; 3], 100);
            // The last alert of each pair and key, a raise or a clear: the split's nodes, the
            // volume's, or a node's id.
            let mut last: BTreeMap<(usize, Vec<String>), bool> = BTreeMap::new();
            let mut synced_nodes = BTreeSet::new();
            for _ in 0..300 {
                let elapsed = rng.below(90);
                wall += elapsed
                    + if rng.below(50) == 0 {
                        rng.below(10 * HOUR)
                    } else {
                        0
                    };
                if rng.below(10) == 0 {
                    free = rng.pick(&[5, 40, 55, 100]);
                }
                let mut nodes = Vec::new();
                for (index, name) in NAMES.into_iter().enumerate() {
                    if rng.below(10) == 0 {
                        let set = (rng.pick(&[0, 0, 2]), rng.pick(&[0, 3, 8, 12]));
                        sets[index] = (set.0, set.1, rng.below(2) == 0);
                    }
                    v2[index] ^= rng.below(40) == 0;
                    heights[index] += rng.below(3) * rng.below(2);
                    if rng.below(8) == 0 {
                        runs[index] += 1;
                        phases[index] = match rng.below(6) {
                            0 => Phase::Starting,
                            1 => Phase::Backoff {
                                until: at(wall),
                                crashes: 1,
                            },
                            2 => Phase::Stopped,
                            3 => Phase::Failed {
                                class: ExitClass::Crash,
                            },
                            _ => Phase::Running,
                        };
                    }
                    let top = heights.iter().max().copied().unwrap_or(0);
                    let ready =
                        [None, Some(false), Some(true)][usize::try_from(rng.below(3)).unwrap()];
                    let answered = wall.saturating_sub(rng.below(60));
                    let stats = (rng.below(4) != 0).then(|| NodeStats {
                        ready,
                        ..stats(heights[index], top, answered)
                    });
                    let (inbound, outbound, crowded) = sets[index];
                    let top = if crowded { outbound } else { outbound.min(1) };
                    let peers = (rng.below(12) != 0).then(|| PeerSample {
                        run: runs[index],
                        stale: rng.below(12) == 0,
                        ..peers(inbound, outbound, top, answered)
                    });
                    let phase = phases[index].clone();
                    nodes.push(NodeObs {
                        stats,
                        run: runs[index],
                        peers,
                        v2_peers: v2[index],
                        ..node(name, phase)
                    });
                }
                let splits = pool.iter().filter(|_| rng.below(2) == 0);
                let splits = splits
                    .map(|split| (Network::Mainnet, split.clone()))
                    .collect();
                let volumes = vec![VolumeUsage {
                    label: "/".into(),
                    total_bytes: 1_000 * GIB,
                    free_bytes: free * GIB,
                    nodes: vec![id("alpha")],
                    measured_at: at(wall),
                }];
                let obs = Observation {
                    nodes,
                    splits,
                    volumes,
                    ..Observation::default()
                };
                let clock = Clock { elapsed, wall };
                // Zeal restarting from the saved state raises nothing the running rules do not.
                let restored = (rng.below(10) == 0).then(|| {
                    let saved = serde_json::to_string(&rules.state).unwrap();
                    Rules {
                        thresholds,
                        state: serde_json::from_str(&saved).unwrap(),
                    }
                });
                let alerts = rules.step(&obs, clock);
                if let Some(mut restored) = restored {
                    for alert in restored.step(&obs, clock) {
                        assert!(alerts.contains(&alert), "{alert:?} not in {alerts:?}");
                    }
                }
                for alert in alerts {
                    if alert.kind == AlertKind::Synced {
                        assert!(synced_nodes.insert(alert.node.clone()), "{alert:?}");
                        synced += 1;
                        continue;
                    }
                    let side = |(pair, kinds): (usize, &[AlertKind; 2])| {
                        Some((pair, kinds.iter().position(|kind| *kind == alert.kind)?))
                    };
                    let Some((pair, side)) = PAIRS.iter().enumerate().find_map(side) else {
                        continue;
                    };
                    let names = NAMES.into_iter().filter(|name| alert.text.contains(name));
                    let names = names.map(String::from).collect();
                    let key = alert
                        .node
                        .as_ref()
                        .map_or(names, |node| vec![node.to_string()]);
                    counts[pair][side] += 1;
                    let (raise, before) = (side == 0, last.insert((pair, key), side == 0));
                    // A raise follows nothing or a clear, and a clear follows a raise.
                    assert_eq!(before.unwrap_or(false), !raise, "{alert:?}");
                }
            }
        }
        // The sequences reach every rule they check.
        for (pair, [raised, cleared]) in PAIRS.iter().zip(counts) {
            assert!(raised >= 3 && cleared >= 3, "{pair:?}: {raised} {cleared}");
        }
        assert!(synced > 20, "{synced}");
    }
}
