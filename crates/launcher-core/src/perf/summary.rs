//! Perf's figures (docs/PERF.md, "Storage" and "Figures"). Pure.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use launcher_types::{
    NodeId,
    herd::BuildTag,
    perf::{Flag, Outcome, PerfBlock, Rtt},
    status::{Fails, LagStatus, PerfComparison, PerfNode, PerfStatus, Probes},
};

use super::{
    ProbeCounts,
    stats::{distribution, lag_shares, mean, mean_diff, median, paired},
};

/// How long a [`Store`] keeps a record, in ms: 7 days.
pub const KEEP_MS: u64 = 7 * DAY_MS;
/// The slots of a node's probe health: 24 h of 10 minutes.
pub const HEALTH_SLOTS: usize = 144;
const DAY_MS: u64 = 86_400_000;
/// The most node ids a store names.
const MAX_IDS: usize = 1_024;

/// Each network's figures, Mainnet's then Testnet's, which the Alerts task publishes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerfState {
    pub nets: [Option<PerfStatus>; 2],
}

/// One network's records, each node named by its place in `ids`.
#[derive(Debug, Default)]
pub struct Store {
    ids: Vec<NodeId>,
    recs: VecDeque<Rec>,
    /// The records kept since the store was made.
    seq: u64,
    /// What the figures were last summed with ([`Self::changed`]).
    summed: Option<Summed>,
}

/// The records kept, the nodes with their builds, the baseline set, the probe set, and whether
/// the network is measured.
type Summed = (
    u64,
    Vec<(NodeId, Option<BuildTag>)>,
    Option<NodeId>,
    BTreeSet<NodeId>,
    bool,
);

#[derive(Debug)]
struct Rec {
    at_ms: u64,
    tick_ms: u32,
    busy: Option<f32>,
    flag: Option<Flag>,
    obs: Box<[Ob]>,
}

#[derive(Debug)]
struct Ob {
    node: u16,
    outcome: Outcome,
    lag_ms: Option<u32>,
    getblock: Option<Rtt>,
    peers: Option<u16>,
    build: Option<BuildTag>,
}

/// What [`Store::summary`] reads besides the records.
pub struct View<'a> {
    /// The network's nodes now, the zebrad nodes first, each kind in the list's order, with the
    /// build each runs: a node's figures restart at a new one.
    pub nodes: &'a [(NodeId, Option<BuildTag>)],
    /// The settings' baseline, if it names a node of the network; else the first node of
    /// `nodes` with figures.
    pub baseline: Option<&'a NodeId>,
    /// The nodes measured now (the probe set), whose `getblock` distributions share a block set.
    pub measured: BTreeSet<NodeId>,
    /// Each node's probes over the last 24 h ([`Health::day`]).
    pub probes: &'a BTreeMap<NodeId, ProbeCounts>,
    pub measuring: bool,
    pub tick_ms: u32,
    pub dropped: u64,
    pub min_n: usize,
}

impl Store {
    /// Keeps `block`, compact.
    pub fn push(&mut self, block: &PerfBlock) {
        let obs = (block.nodes.iter()).filter_map(|(id, o)| {
            Some(Ob {
                node: self.index(NodeId::new(id.as_str())?)?,
                outcome: o.outcome,
                lag_ms: o.lag_ms,
                getblock: o.getblock,
                peers: o.peers,
                build: o.build,
            })
        });
        let rec = Rec {
            at_ms: block.at_ms,
            tick_ms: block.tick_ms,
            busy: block.busy_cores,
            flag: block.flag,
            obs: obs.collect(),
        };
        self.recs.push_back(rec);
        self.seq = self.seq.saturating_add(1);
    }

    /// Whether `v` sums other figures than the last time this was asked, which it notes: a
    /// record came, or a node, its build (known only once its binary is hashed), the baseline
    /// set, the probe set or whether the network is measured changed.
    pub fn changed(&mut self, v: &View) -> bool {
        let (nodes, baseline) = (v.nodes.to_vec(), v.baseline.cloned());
        let now = Some((self.seq, nodes, baseline, v.measured.clone(), v.measuring));
        let changed = self.summed != now;
        self.summed = now;
        changed
    }

    /// Drops the records older than [`KEEP_MS`] before `now_ms`.
    pub fn prune(&mut self, now_ms: u64) {
        let since = now_ms.saturating_sub(KEEP_MS);
        self.recs.retain(|rec| rec.at_ms >= since);
    }

    fn index(&mut self, id: NodeId) -> Option<u16> {
        let at = match self.ids.iter().position(|known| *known == id) {
            Some(at) => at,
            None if self.ids.len() < MAX_IDS => {
                self.ids.push(id);
                self.ids.len() - 1
            }
            None => return None,
        };
        u16::try_from(at).ok()
    }

    /// The figures of the 24 h up to the newest record; `None` without a record. A node is shown
    /// with the records of the build it runs, or before its first spawn in this Zeal, when that
    /// is not known, of the build of its newest record; one without such a record is not.
    pub fn summary(&self, v: &View) -> Option<PerfStatus> {
        let newest = self.recs.iter().map(|rec| rec.at_ms).max()?;
        let from = newest.saturating_sub(DAY_MS);
        let day: Vec<&Rec> = self.recs.iter().filter(|r| r.at_ms >= from).collect();
        let kept: Vec<&Rec> = day.iter().copied().filter(|r| r.flag.is_none()).collect();
        let cols = self.columns(v.nodes, &kept);
        // The blocks every node measured now has a time for; another keeps its own blocks.
        let measured: Vec<_> = (cols.iter())
            .filter_map(|(id, col)| v.measured.contains(*id).then_some(col))
            .collect();
        let common: Vec<bool> = (0..kept.len())
            .map(|k| !measured.is_empty() && measured.iter().all(|col| ms(&col[k]).is_some()))
            .collect();
        let nodes = cols.iter().map(|(&id, col)| {
            let has = || col.iter().flatten();
            let outcome = |want| has().filter(|o| o.outcome == want).count();
            let failed = |want| has().filter(|o| o.getblock == Some(want)).count();
            let lags = kept.iter().zip(col);
            let lags: Vec<(u32, u32)> = lags
                .filter_map(|(r, o)| Some((o.as_ref()?.lag_ms?, r.tick_ms)))
                .collect();
            let lag_ms: Vec<f64> = lags.iter().map(|&(lag, _)| f64::from(lag)).collect();
            let peers: Vec<f64> = has().filter_map(|o| o.peers.map(f64::from)).collect();
            let own = !v.measured.contains(id);
            let times: Vec<f64> = (col.iter().zip(&common))
                .filter_map(|(o, &both)| ms(o).filter(|_| own || both))
                .collect();
            let p = v.probes.get(id).copied().unwrap_or_default();
            // Casts: counts and µs far below 2^53, exact enough as f64s for a mean.
            let rtt = (p.ok > 0).then(|| p.rtt_us as f64 / p.ok as f64 / 1_000.0);
            let node = PerfNode {
                seen: outcome(Outcome::Seen),
                untimed: outcome(Outcome::Untimed),
                missing: outcome(Outcome::Missing),
                peers_median: median(&peers),
                lag: LagStatus {
                    n: lags.len(),
                    mean_ms: mean(&lag_ms),
                    shares: lag_shares(lags),
                },
                getblock_ms: distribution(&times),
                getblock_fail: Fails {
                    errors: failed(Rtt::Error),
                    timeouts: failed(Rtt::Timeout),
                    skipped: failed(Rtt::Skipped),
                },
                probes: Probes {
                    ok: p.ok,
                    errors: p.errors,
                    timeouts: p.timeouts,
                    mean_rtt_ms: rtt,
                },
            };
            (id.clone(), node)
        });
        let shown = v
            .nodes
            .iter()
            .map(|(id, _)| id)
            .find(|id| cols.contains_key(id));
        let baseline = v.baseline.or(shown);
        let base = baseline.and_then(|id| cols.get(id));
        let others = cols.iter().filter(|(id, _)| Some(**id) != baseline);
        let comparisons =
            others.filter_map(|(&id, col)| Some((id.clone(), compare(base?.iter().zip(col)))));
        let busy: Vec<f64> = day.iter().filter_map(|r| r.busy.map(f64::from)).collect();
        let flagged = |flag| day.iter().filter(|r| r.flag == Some(flag)).count();
        Some(PerfStatus {
            measuring: v.measuring,
            tick_ms: v.tick_ms,
            baseline: baseline.cloned(),
            seq: self.seq,
            blocks: day.len(),
            common_n: common.iter().filter(|&&both| both).count(),
            window: [from / 1_000, newest / 1_000],
            busy_cores_median: median(&busy),
            stale: flagged(Flag::Stale),
            split: flagged(Flag::Split),
            dropped: v.dropped,
            min_n: v.min_n,
            nodes: nodes.collect(),
            comparisons: comparisons.collect(),
        })
    }

    /// Each of `nodes` with its part of each of `recs`, of the build it runs, or when that is
    /// not known, of the build of its newest record; one with no part is left out.
    fn columns<'r>(
        &'r self,
        nodes: &'r [(NodeId, Option<BuildTag>)],
        recs: &[&'r Rec],
    ) -> BTreeMap<&'r NodeId, Vec<Option<&'r Ob>>> {
        (nodes.iter())
            .filter_map(|(id, build)| {
                let at = self.ids.iter().position(|known| known == id)?;
                let newest = || {
                    let build = |r: &Rec| {
                        let mine = r.obs.iter().find(|o| usize::from(o.node) == at);
                        mine.map(|o| o.build)
                    };
                    let rec = self.recs.iter().filter(|r| build(r).is_some());
                    build(rec.max_by_key(|r| r.at_ms)?)?
                };
                let build = build.or_else(newest);
                let mine = |o: &&Ob| usize::from(o.node) == at && o.build == build;
                let col: Vec<_> = recs.iter().map(|r| r.obs.iter().find(mine)).collect();
                col.iter().any(Option::is_some).then_some((id, col))
            })
            .collect()
    }
}

/// A node's `getblock` time in a record, when it answered.
fn ms(o: &Option<&Ob>) -> Option<f64> {
    match o.and_then(|o| o.getblock) {
        Some(Rtt::Ms(ms)) => Some(ms),
        _ => None,
    }
}

/// A node's lag in a record.
fn lag(o: &Option<&Ob>) -> Option<f64> {
    o.and_then(|o| o.lag_ms).map(f64::from)
}

/// A comparator against the baseline over the records of `both`: each one's part of the
/// baseline, then of the comparator.
fn compare<'r>(
    both: impl Iterator<Item = (&'r Option<&'r Ob>, &'r Option<&'r Ob>)> + Clone,
) -> PerfComparison {
    let diffs: Vec<f64> = (both.clone())
        .filter_map(|(b, c)| Some(lag(c)? - lag(b)?))
        .collect();
    let times: Vec<(f64, f64)> = both.filter_map(|(b, c)| Some((ms(b)?, ms(c)?))).collect();
    PerfComparison {
        lag_diff_ms: mean_diff(&diffs),
        getblock: paired(&times),
    }
}

/// Each node's probe counts, taken every 10 minutes: the last [`HEALTH_SLOTS`].
#[derive(Debug, Default)]
pub struct Health(BTreeMap<NodeId, VecDeque<ProbeCounts>>);

impl Health {
    /// Takes the counts of the nodes listed `now`, forgetting the others. Counts that fell, of a
    /// node removed and added again under its id, start its ring again.
    pub fn take(&mut self, now: Vec<(NodeId, ProbeCounts)>) {
        self.0
            .retain(|id, _| now.iter().any(|(node, _)| node == id));
        for (id, counts) in now {
            let ring = self.0.entry(id).or_default();
            if ring.back().is_some_and(|last| fell(&counts, last)) {
                ring.clear();
            }
            ring.push_back(counts);
            if ring.len() > HEALTH_SLOTS {
                ring.pop_front();
            }
        }
    }

    /// `now` less `id`'s counts of 24 h before, or all of them while Zeal has run for less.
    pub fn day(&self, id: &NodeId, now: ProbeCounts) -> ProbeCounts {
        let ring = self
            .0
            .get(id)
            .filter(|ring| !ring.back().is_some_and(|l| fell(&now, l)));
        let full = ring.filter(|ring| ring.len() == HEALTH_SLOTS);
        let before = full.and_then(VecDeque::front).copied().unwrap_or_default();
        ProbeCounts {
            ok: now.ok.saturating_sub(before.ok),
            errors: now.errors.saturating_sub(before.errors),
            timeouts: now.timeouts.saturating_sub(before.timeouts),
            rtt_us: now.rtt_us.saturating_sub(before.rtt_us),
        }
    }
}

/// Whether `now` is below `last`: the probe's counts started again.
fn fell(now: &ProbeCounts, last: &ProbeCounts) -> bool {
    now.ok < last.ok || now.errors < last.errors || now.timeouts < last.timeouts
}

#[cfg(test)]
mod tests {
    use launcher_types::perf::Obs;

    use super::*;

    const AT: u64 = 1_765_195_210_000;
    const MIN: u64 = 60_000;

    fn id(name: &str) -> NodeId {
        NodeId::new(name).expect("a valid id")
    }

    /// A node's part of a record: seen, `lag_ms` late, its `getblock` in `ms`.
    fn seen(lag_ms: u32, ms: f64, build: u64) -> Obs {
        Obs {
            outcome: Outcome::Seen,
            lag_ms: Some(lag_ms),
            getblock: Some(Rtt::Ms(ms)),
            peers: Some(8),
            rtt_p50: None,
            build: Some(BuildTag(build)),
        }
    }

    fn block(at_ms: u64, nodes: Vec<(&str, Obs)>) -> PerfBlock {
        PerfBlock {
            height: 1,
            hash: "00".into(),
            at_ms,
            size: None,
            tx_count: None,
            tick_ms: 250,
            busy_cores: Some(1.5),
            flag: None,
            nodes: nodes.into_iter().map(|(n, o)| (n.into(), o)).collect(),
        }
    }

    const NO_PROBES: &BTreeMap<NodeId, ProbeCounts> = &BTreeMap::new();

    /// `nodes`, all measured, against `base`.
    fn view<'a>(nodes: &'a [(NodeId, Option<BuildTag>)], base: &'a NodeId) -> View<'a> {
        View {
            nodes,
            baseline: Some(base),
            measured: nodes.iter().map(|(id, _)| id.clone()).collect(),
            probes: NO_PROBES,
            measuring: true,
            tick_ms: 250,
            dropped: 3,
            min_n: 20,
        }
    }

    /// B shows each block 1,500 ms after A, and C answers `getblock` 20 times as slowly: A,
    /// the baseline, is 1,500 ms sooner than B and 20× faster than C.
    #[test]
    fn each_node_is_compared_with_the_baseline() {
        let mut store = Store::default();
        for k in 0..30 {
            let b_lag = if k % 2 == 0 { 1_250 } else { 1_750 };
            let nodes = vec![
                ("node-a", seen(0, 1.0, 1)),
                ("node-b", seen(b_lag, 1.0, 1)),
                ("node-c", seen(0, 20.0, 1)),
            ];
            store.push(&block(AT + k * MIN, nodes));
        }
        let nodes = ["node-a", "node-b", "node-c"].map(|n| (id(n), Some(BuildTag(1))));
        let base = id("node-a");
        let perf = store.summary(&view(&nodes, &base)).expect("records");
        assert_eq!(
            (perf.blocks, perf.common_n, perf.seq, perf.dropped),
            (30, 30, 30, 3)
        );
        assert_eq!(
            perf.window,
            [(AT + 29 * MIN) / 1_000 - 86_400, (AT + 29 * MIN) / 1_000]
        );
        assert_eq!(perf.busy_cores_median, Some(1.5));
        let b = perf.comparisons[&id("node-b")];
        let diff = b.lag_diff_ms.expect("30 blocks");
        assert_eq!((diff.n, diff.mean), (30, 1_500.0));
        assert!(diff.lo < 1_500.0 && diff.hi > 1_500.0, "{diff:?}");
        assert_eq!(b.getblock.ratio, Some(1.0));
        let c = perf.comparisons[&id("node-c")];
        assert_eq!(
            (c.getblock.ratio, c.getblock.saving),
            (Some(20.0), Some(19.0))
        );
        assert!(!perf.comparisons.contains_key(&id("node-a")));
        let a = &perf.nodes[&id("node-a")];
        assert_eq!((a.seen, a.untimed, a.missing), (30, 0, 0));
        assert_eq!(
            (a.lag.n, a.lag.mean_ms, a.lag.shares),
            (30, Some(0.0), Some([1.0, 0.0, 0.0, 0.0]))
        );
        assert_eq!(
            perf.nodes[&id("node-b")].lag.shares,
            Some([0.0, 0.0, 0.0, 1.0])
        );
        assert_eq!(a.getblock_ms.median, Some(1.0));
        assert_eq!(a.peers_median, Some(8.0));
    }

    /// A node's figures restart at a new build; a node not on the network now, or with no record
    /// of the build it runs, is not shown. Stale and split records are counted, and left out.
    #[test]
    fn figures_restart_at_a_build_and_leave_out_flagged_records() {
        let mut store = Store::default();
        for k in 0..10 {
            let b_build = if k < 4 { 1 } else { 2 };
            let mut rec = block(
                AT + k * MIN,
                vec![
                    ("node-a", seen(0, 1.0, 1)),
                    ("node-b", seen(250, 2.0, b_build)),
                ],
            );
            rec.flag = match k {
                8 => Some(Flag::Stale),
                9 => Some(Flag::Split),
                _ => None,
            };
            store.push(&rec);
        }
        store.push(&block(AT + 10 * MIN, vec![("gone", seen(0, 1.0, 1))]));
        let nodes =
            [("node-a", 1), ("node-b", 2), ("node-c", 1)].map(|(n, b)| (id(n), Some(BuildTag(b))));
        let base = id("node-a");
        let perf = store.summary(&view(&nodes, &base)).expect("records");
        assert_eq!((perf.blocks, perf.stale, perf.split), (11, 1, 1));
        assert_eq!(
            perf.nodes.keys().collect::<Vec<_>>(),
            [&id("node-a"), &id("node-b")]
        );
        assert_eq!(perf.nodes[&id("node-a")].seen, 8);
        assert_eq!(
            perf.nodes[&id("node-b")].seen,
            4,
            "build 2's unflagged records"
        );
        // The common block set: every node shown has a time; the gone node's record has none.
        assert_eq!(perf.common_n, 4);
        let b = perf.comparisons[&id("node-b")];
        assert_eq!(b.lag_diff_ms.map(|d| (d.n, d.mean)), Some((4, 250.0)));
        assert_eq!(b.getblock.n, 4);
    }

    /// After a restart of Zeal, a node that has not run yet has no build: it is shown with the
    /// records of the build of its newest, and stays the baseline.
    #[test]
    fn a_node_not_run_since_a_restart_keeps_its_figures() {
        let mut store = Store::default();
        for k in 0..30 {
            let a_build = if k < 10 { 1 } else { 2 };
            let nodes = vec![
                ("node-a", seen(0, 1.0, a_build)),
                ("node-b", seen(500, 1.0, 1)),
            ];
            store.push(&block(AT + k * MIN, nodes));
        }
        let nodes = [(id("node-a"), None), (id("node-b"), Some(BuildTag(1)))];
        let base = id("node-a");
        let perf = store.summary(&view(&nodes, &base)).expect("records");
        assert_eq!(perf.nodes[&id("node-a")].seen, 20, "build 2's records");
        let diff = perf.comparisons[&id("node-b")].lag_diff_ms;
        assert_eq!(diff.map(|d| (d.n, d.mean)), Some((20, 500.0)));
    }

    /// A node that stops being measured (stopped, halted or behind) keeps a distribution over
    /// its own blocks, and the common block set of the nodes measured now keeps growing without
    /// it.
    #[test]
    fn the_common_block_set_spans_the_nodes_measured_now() {
        let mut store = Store::default();
        for k in 0..40 {
            let mut nodes = vec![("node-a", seen(0, 1.0, 1)), ("node-b", seen(0, 2.0, 1))];
            if k < 15 {
                nodes.push(("node-c", seen(0, 3.0, 1)));
            }
            store.push(&block(AT + k * MIN, nodes));
        }
        let nodes = ["node-a", "node-b", "node-c"].map(|n| (id(n), Some(BuildTag(1))));
        let base = id("node-a");
        let view = View {
            measured: [id("node-a"), id("node-b")].into(),
            ..view(&nodes, &base)
        };
        let perf = store.summary(&view).expect("records");
        let n = |node: &str| perf.nodes[&id(node)].getblock_ms.n;
        assert_eq!(perf.common_n, 40);
        assert_eq!((n("node-a"), n("node-b"), n("node-c")), (40, 40, 15));
    }

    /// With no baseline set, the first zebrad node with figures is the baseline (`View::nodes`
    /// lists the zebrad nodes first), else the first node with figures: one listed first that
    /// has none, as it is syncing, is passed over. A baseline set is kept, figures or not.
    #[test]
    fn the_default_baseline_is_the_first_node_with_figures() {
        let mut store = Store::default();
        for k in 0..10 {
            let nodes = vec![
                ("zakura-a", seen(0, 1.0, 1)),
                ("zebrad-b", seen(250, 2.0, 1)),
                ("zebrad-c", seen(0, 1.0, 1)),
            ];
            store.push(&block(AT + k * MIN, nodes));
        }
        let listed = |names: &[&str]| -> Vec<_> {
            (names.iter()).map(|n| (id(n), Some(BuildTag(1)))).collect()
        };
        let nodes = listed(&["zebrad-syncing", "zebrad-b", "zebrad-c", "zakura-a"]);
        let syncing = id("zebrad-syncing");
        let default = View {
            baseline: None,
            ..view(&nodes, &syncing)
        };
        let perf = store.summary(&default).expect("records");
        assert_eq!(perf.baseline, Some(id("zebrad-b")));
        assert_eq!(
            perf.comparisons.keys().collect::<Vec<_>>(),
            [&id("zakura-a"), &id("zebrad-c")]
        );
        let zakura = listed(&["zebrad-syncing", "zakura-a"]);
        let perf = (store.summary(&View {
            baseline: None,
            ..view(&zakura, &syncing)
        }))
        .expect("records");
        assert_eq!(perf.baseline, Some(id("zakura-a")));
        let set = store.summary(&view(&nodes, &syncing)).expect("records");
        assert_eq!(set.baseline, Some(syncing));
        assert!(set.comparisons.is_empty(), "{:?}", set.comparisons);
    }

    /// The figures change only with a record or with what they are summed with, such as a
    /// node's build, which is not known at a start until its binary is hashed.
    #[test]
    fn figures_are_summed_again_when_a_record_or_the_view_changes() {
        let mut store = Store::default();
        store.push(&block(AT, vec![("node-a", seen(0, 1.0, 1))]));
        let base = id("node-a");
        let pending = [(base.clone(), None)];
        let known = [(base.clone(), Some(BuildTag(1)))];
        assert!(store.changed(&view(&pending, &base)), "the first sum");
        let perf = store.summary(&view(&pending, &base)).expect("a record");
        assert!(
            perf.nodes.contains_key(&base),
            "its newest record's: {perf:?}"
        );
        assert!(!store.changed(&view(&pending, &base)));
        assert!(store.changed(&view(&known, &base)), "the build is known");
        let perf = store.summary(&view(&known, &base)).expect("a record");
        assert!(perf.nodes.contains_key(&base), "{perf:?}");
        assert!(!store.changed(&view(&known, &base)));
        store.push(&block(AT + MIN, vec![("node-a", seen(0, 1.0, 1))]));
        assert!(store.changed(&view(&known, &base)), "a record came");
        let off = View {
            measuring: false,
            ..view(&known, &base)
        };
        assert!(store.changed(&off), "no longer measured");
        let left = View {
            measured: BTreeSet::new(),
            ..view(&known, &base)
        };
        assert!(store.changed(&left), "the probe set changed");
        let unset = View {
            baseline: None,
            ..view(&known, &base)
        };
        assert!(store.changed(&unset), "the baseline set changed");
    }

    /// The window is the 24 h up to the newest record, and the store keeps 7 days.
    #[test]
    fn the_window_is_a_day_and_the_store_keeps_a_week() {
        let mut store = Store::default();
        let day = 86_400_000;
        for at in [AT - 8 * day, AT - 2 * day, AT - day - 1, AT - day, AT] {
            store.push(&block(at, vec![("node-a", seen(0, 1.0, 1))]));
        }
        let nodes = [(id("node-a"), Some(BuildTag(1)))];
        let base = id("node-a");
        assert_eq!(
            store.summary(&view(&nodes, &base)).map(|p| p.blocks),
            Some(2)
        );
        store.prune(AT);
        assert_eq!(store.recs.len(), 4);
        assert_eq!(Store::default().summary(&view(&nodes, &base)), None);
    }

    /// A node's probes are those of the last 24 h once it has 144 takes, and since Zeal started
    /// before; a node no longer listed is forgotten.
    #[test]
    fn probe_health_spans_the_last_day() {
        let counts = |ok: u64| ProbeCounts {
            ok,
            rtt_us: ok * 300,
            ..ProbeCounts::default()
        };
        let (a, b) = (id("node-a"), id("node-b"));
        let mut health = Health::default();
        health.take(vec![(a.clone(), counts(0)), (b.clone(), counts(5))]);
        assert_eq!(health.day(&a, counts(600)).ok, 600);
        for k in 1..=u64::try_from(HEALTH_SLOTS).expect("144 fits") {
            health.take(vec![(a.clone(), counts(600 * k))]);
        }
        let day = health.day(&a, counts(600 * 145));
        assert_eq!((day.ok, day.rtt_us), (600 * 144, 600 * 144 * 300));
        assert!(!health.0.contains_key(&b));
        // node-a is removed and added again between two takes: its counts start again at 0,
        // and so does its day.
        assert_eq!(health.day(&a, counts(5)).ok, 5);
        health.take(vec![(a.clone(), counts(5))]);
        health.take(vec![(a.clone(), counts(600))]);
        assert_eq!(health.day(&a, counts(700)).ok, 700);
    }
}
