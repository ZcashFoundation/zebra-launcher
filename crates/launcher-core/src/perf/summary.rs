//! Perf's figures and the Performance page (docs/PERF.md, "Figures"). Pure.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

use launcher_types::{
    Network, NodeId,
    herd::BuildTag,
    perf::{
        BinRow, Flag, Headline, LATEST, LatestBlock, Outcome, POINTS, PerfBlock, PerfView, Point,
        Rtt,
    },
    status::{Fails, LagStatus, PerfComparison, PerfNode, PerfStatus, Probes},
};

use super::{
    ProbeCounts,
    stats::{
        ALL_SIZES, SIZE_BINS, TX_BINS, comparison_text, distribution, lag_shares, mean, mean_diff,
        median, paired, rolling_means, rolling_medians, saving_text, size_bin, tx_bin,
    },
    tracker::index,
};
use crate::alerts::{digest::arrival_of, rules::thousands};

/// How long a [`Store`] keeps a record, in ms: 7 days.
pub const KEEP_MS: u64 = 7 * DAY_MS;
/// The slots of a node's probe health: 24 h of 10 minutes.
pub const HEALTH_SLOTS: usize = 144;
const DAY_MS: u64 = 86_400_000;
/// The most node ids a store names.
const MAX_IDS: usize = 1_024;

/// Each network's Performance page, with its figures, Mainnet's then Testnet's, which the
/// Alerts task publishes.
pub type PerfPages = [Option<Arc<PerfView>>; 2];

/// One network's records, each node named by its place in `ids`.
#[derive(Debug, Default)]
pub struct Store {
    ids: Vec<NodeId>,
    recs: VecDeque<Rec>,
    /// The records kept since the store was made.
    seq: u64,
    /// The pages' [`PerfView::rev`].
    rev: u64,
    /// What the figures were last summed with ([`Self::changed`]): the records kept, and the
    /// rest.
    summed: Option<(u64, Summed)>,
    /// The last page's tables, and the records kept when they were built.
    tables: Option<(u64, Tables)>,
}

/// The nodes with their builds, the baseline set, the probe set, the miners, and whether the
/// network is measured.
type Summed = (
    Vec<(NodeId, Option<BuildTag>)>,
    Option<NodeId>,
    [BTreeSet<NodeId>; 2],
    bool,
);

/// A page's rows by size and by transactions.
type Tables = (Vec<BinRow>, Vec<BinRow>);

/// Each node's part of each of some records ([`Store::columns`]).
type Columns<'r> = BTreeMap<&'r NodeId, Vec<Option<&'r Ob>>>;

/// A record, whose seq is its place: the store's `seq` is its newest's.
#[derive(Debug)]
struct Rec {
    height: u32,
    at_ms: u64,
    size: Option<u32>,
    tx: Option<u32>,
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
    /// The Testnet nodes whose run mines, whose arrival is never compared.
    pub mines: BTreeSet<NodeId>,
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
            height: block.height,
            at_ms: block.at_ms,
            size: block.size,
            tx: block.tx_count,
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
    /// set, the probe set, the miners or whether the network is measured changed. Each but a
    /// record changes the pages' `rev`.
    pub fn changed(&mut self, v: &View) -> bool {
        let with = (
            v.nodes.to_vec(),
            v.baseline.cloned(),
            [v.measured.clone(), v.mines.clone()],
            v.measuring,
        );
        let (records, rest) = match self.summed.take() {
            Some((seq, last)) => (seq != self.seq, last != with),
            None => (true, true),
        };
        self.rev = self.rev.wrapping_add(u64::from(rest));
        self.summed = Some((self.seq, with));
        records || rest
    }

    /// Drops the records older than [`KEEP_MS`] before `now_ms`, from the oldest kept on, so
    /// that each other record keeps its place.
    pub fn prune(&mut self, now_ms: u64) {
        let since = now_ms.saturating_sub(KEEP_MS);
        while self.recs.front().is_some_and(|rec| rec.at_ms < since) {
            self.recs.pop_front();
        }
    }

    /// The page of `v` once its figures changed ([`Self::changed`]), pruned to `now_ms`; `None`
    /// while they did not. A store's `rev` starts at the `now_ms` of its first page, so that each
    /// start of the task has its own, and changes when a point a client may hold is pruned. The
    /// tables, over the week, are built again only once at least a hundredth of the records kept
    /// are new since they were, or when `rev` changed.
    pub fn refresh(&mut self, v: &View, now_ms: u64) -> Option<Option<PerfView>> {
        if self.summed.is_none() {
            self.rev = now_ms;
        }
        let rev = self.rev;
        if !self.changed(v) {
            return None;
        }
        let kept = |store: &Self| store.recs.iter().filter(|r| r.flag.is_none()).count();
        let before = kept(self);
        self.prune(now_ms);
        // The points are the newest POINTS kept: fewer are left, so a pruned one was a point.
        if kept(self) < before.min(POINTS) {
            self.rev = self.rev.wrapping_add(1);
        }
        let (seq, same) = (self.seq, self.rev == rev);
        let len = u64::try_from(self.recs.len()).unwrap_or(u64::MAX);
        let fresh =
            |&(built, _): &(u64, Tables)| seq.saturating_sub(built).saturating_mul(100) < len;
        let tables = self.tables.take().filter(|tables| same && fresh(tables));
        let built = tables.as_ref().map_or(seq, |&(built, _)| built);
        let Some(page) = self.page(v, tables.map(|(_, tables)| tables)) else {
            return Some(None);
        };
        self.tables = Some((built, (page.by_size.clone(), page.by_tx.clone())));
        Some(Some(page))
    }

    /// The Performance page of `v` ([`PerfView`]), with `tables` when given, else its own;
    /// `None` without a record.
    pub fn page(&self, v: &View, tables: Option<Tables>) -> Option<PerfView> {
        let summary = self.summary(v)?;
        let len = u64::try_from(self.recs.len()).unwrap_or(u64::MAX);
        let numbered = (self.seq.saturating_sub(len).saturating_add(1)..).zip(&self.recs);
        let mut kept: Vec<(u64, &Rec)> = numbered.filter(|(_, r)| r.flag.is_none()).collect();
        let (by_size, by_tx) = tables.unwrap_or_else(|| {
            let week: Vec<&Rec> = kept.iter().map(|&(_, r)| r).collect();
            self.bins(v, &week, summary.baseline.as_ref())
        });
        kept.sort_by_key(|(_, r)| r.at_ms);
        let mut latest: Vec<&Rec> = self.recs.iter().collect();
        latest.sort_by_key(|r| std::cmp::Reverse(r.at_ms));
        let latest = latest.into_iter().take(LATEST).map(|r| LatestBlock {
            height: r.height,
            size: r.size,
            flag: r.flag,
            nodes: (r.obs.iter())
                .filter_map(|o| {
                    let id = self.ids.get(usize::from(o.node))?.clone();
                    Some((id, (o.outcome, o.lag_ms, o.getblock)))
                })
                .collect(),
        });
        Some(PerfView {
            rev: self.rev,
            headline: headline(&summary),
            summary,
            ids: v.nodes.iter().map(|(id, _)| id.clone()).collect(),
            points: self.points(v.nodes, &kept[kept.len().saturating_sub(POINTS)..]),
            by_size,
            by_tx,
            latest: latest.collect(),
        })
    }

    /// The chart points of `newest`, with each of `nodes`' values and trends over them.
    fn points(&self, nodes: &[(NodeId, Option<BuildTag>)], newest: &[(u64, &Rec)]) -> Vec<Point> {
        let recs: Vec<&Rec> = newest.iter().map(|&(_, r)| r).collect();
        let cols = self.columns(nodes, &recs);
        let mut points: Vec<Point> = (newest.iter())
            .map(|&(seq, r)| Point {
                seq,
                at_ms: r.at_ms,
                height: r.height,
                nodes: Vec::with_capacity(nodes.len()),
            })
            .collect();
        for (id, _) in nodes {
            let Some(col) = cols.get(id) else {
                points.iter_mut().for_each(|point| point.nodes.push(None));
                continue;
            };
            let means = trend(&recs, col, lag, rolling_means);
            let medians = trend(&recs, col, ms, rolling_medians);
            for (k, point) in points.iter_mut().enumerate() {
                let node = [lag(&col[k]), means[k], ms(&col[k]), medians[k]];
                let shown = node[0].is_some() || node[2].is_some();
                point.nodes.push(shown.then(|| node.map(hundredths)));
            }
        }
        points
    }

    /// The rows by size, "All sizes" first, and by transactions of `week`, each with a block.
    /// As in the distribution ([`Self::summary`]), a node measured now has its median `getblock`
    /// over the row's blocks every node measured now has a time for, which the row's `n` counts,
    /// and another over its own; lags are each node's own.
    fn bins(
        &self,
        v: &View,
        week: &[&Rec],
        baseline: Option<&NodeId>,
    ) -> (Vec<BinRow>, Vec<BinRow>) {
        let cols = self.columns(v.nodes, week);
        let shared = shared(&cols, &v.measured, week.len());
        // A bin's records: those `key` puts in it, or all of them for "All sizes".
        let row = |bin: &str, key: fn(&Rec) -> Option<&'static str>| {
            let mine = |r: &Rec| bin == ALL_SIZES || key(r) == Some(bin);
            let at: Vec<usize> = (0..week.len()).filter(|&k| mine(week[k])).collect();
            let common: Vec<usize> = at.iter().copied().filter(|&k| shared[k]).collect();
            let pick = |col: &[Option<&Ob>], value: Value, at: &[usize]| {
                at.iter()
                    .filter_map(|&k| value(&col[k]))
                    .collect::<Vec<f64>>()
            };
            let each = cols.iter().map(|(&id, col)| {
                let times = if v.measured.contains(id) {
                    &common
                } else {
                    &at
                };
                let figures = [median(&pick(col, ms, times)), mean(&pick(col, lag, &at))];
                (id.clone(), figures)
            });
            let base = baseline.and_then(|id| cols.get(id));
            let others = cols.iter().filter(|(id, _)| Some(**id) != baseline);
            let comparisons = others.filter_map(|(&id, col)| {
                let (base, both) = (base?, at.iter());
                let c = compare(both.map(|&k| (&base[k], &col[k])));
                let text = comparison_text(c.getblock.ratio);
                Some((id.clone(), (text, c.lag_diff_ms)))
            });
            (!at.is_empty()).then(|| BinRow {
                bin: bin.to_owned(),
                n: common.len(),
                nodes: each.collect(),
                comparisons: comparisons.collect(),
            })
        };
        let by_size = [ALL_SIZES].into_iter().chain(SIZE_BINS);
        let by_size = by_size.filter_map(|bin| row(bin, |r| r.size.map(size_bin)));
        let by_tx = TX_BINS.map(|bin| row(bin, |r| r.tx.map(tx_bin)));
        (by_size.collect(), by_tx.into_iter().flatten().collect())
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
        // A node measured now has its times over these blocks; another keeps its own blocks.
        let common = shared(&cols, &v.measured, kept.len());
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
                mines: v.mines.contains(id),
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
    ) -> Columns<'r> {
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

/// `network`'s page with only the points after `since`, as `get_perf_view` answers it. A `since`
/// of another `rev` (Zeal started again) means nothing: the client asks again without one.
pub fn page_since(pages: &PerfPages, network: Network, since: Option<u64>) -> Option<PerfView> {
    let page = pages[index(network)].as_ref()?;
    let after = |point: &&Point| point.seq > since.unwrap_or(0);
    Some(PerfView {
        rev: page.rev,
        summary: page.summary.clone(),
        headline: page.headline.clone(),
        ids: page.ids.clone(),
        points: page.points.iter().filter(after).cloned().collect(),
        by_size: page.by_size.clone(),
        by_tx: page.by_tx.clone(),
        latest: page.latest.clone(),
    })
}

/// Each comparator's headline against the baseline, in the digest's words.
fn headline(perf: &PerfStatus) -> BTreeMap<NodeId, Headline> {
    let each = perf.comparisons.iter().map(|(id, c)| {
        let n = thousands(u64::try_from(c.getblock.saving_n).unwrap_or(u64::MAX));
        let headline = Headline {
            arrival: arrival_of(perf, id, c),
            getblock: comparison_text(c.getblock.ratio),
            saving: format!("{} (median of {n} blocks)", saving_text(c.getblock.saving)),
        };
        (id.clone(), headline)
    });
    each.collect()
}

/// [`rolling_means`] or [`rolling_medians`], and a node's value in a record ([`ms`], [`lag`]).
type Rolling = fn(&[(u64, f64)]) -> Vec<(u64, Option<f64>)>;
type Value = fn(&Option<&Ob>) -> Option<f64>;

/// `stat` over `col`'s values by `value`, at each of `recs`' places: `None` where it has none.
fn trend(recs: &[&Rec], col: &[Option<&Ob>], value: Value, stat: Rolling) -> Vec<Option<f64>> {
    let series: Vec<(u64, f64)> = (recs.iter().zip(col))
        .filter_map(|(r, o)| Some((r.at_ms, value(o)?)))
        .collect();
    // A break row is the only one without a value: the others are the points', in order.
    let mut trend = stat(&series).into_iter().filter_map(|(_, v)| v);
    col.iter()
        .map(|o| value(o).and_then(|_| trend.next()))
        .collect()
}

/// Whether each of `len` records has a `getblock` time of every node of `cols` in `measured`
/// (the probe set): the blocks their distributions share, none without such a node.
fn shared(cols: &Columns, measured: &BTreeSet<NodeId>, len: usize) -> Vec<bool> {
    let measured: Vec<_> = (cols.iter())
        .filter_map(|(id, col)| measured.contains(*id).then_some(col))
        .collect();
    (0..len)
        .map(|k| !measured.is_empty() && measured.iter().all(|col| ms(&col[k]).is_some()))
        .collect()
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

/// A value in ms to 0.01, as a point carries it.
fn hundredths(ms: Option<f64>) -> Option<f32> {
    // Cast: a lag (a record closes 10 min after t0) or a `getblock` time (5 s at most) is under
    // 2^20 ms, where an f32 is within 0.07 ms; a larger stored value only loses digits.
    ms.map(|ms| ((ms * 100.0).round() / 100.0) as f32)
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
            mines: BTreeSet::new(),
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

    /// `nodes`' page, against the first.
    fn page(store: &Store, nodes: &[(NodeId, Option<BuildTag>)]) -> PerfView {
        store
            .page(&view(nodes, &nodes[0].0), None)
            .expect("records")
    }

    /// The charts get the newest 720 records not flagged, ordered by time though each pair
    /// finalized in the other order, each numbered by its place among the records kept.
    #[test]
    fn the_points_are_the_newest_720_records_not_flagged_by_time() {
        let mut store = Store::default();
        for k in 0..800_u64 {
            let j = k ^ 1;
            let mut rec = block(AT + j * MIN, vec![("node-a", seen(0, 1.0, 1))]);
            rec.height = u32::try_from(j).expect("small");
            rec.flag = (j % 100 == 6).then_some(Flag::Stale);
            store.push(&rec);
        }
        let page = page(&store, &[(id("node-a"), Some(BuildTag(1)))]);
        let shown: Vec<u64> = (0..800).filter(|j| j % 100 != 6).collect();
        let at: Vec<u64> = page.points.iter().map(|p| (p.at_ms - AT) / MIN).collect();
        assert_eq!(at, shown[shown.len() - POINTS..]);
        for p in &page.points {
            let j = (p.at_ms - AT) / MIN;
            assert_eq!((p.seq, u64::from(p.height)), ((j ^ 1) + 1, j));
        }
    }

    /// A point names no node: its values follow the page's `ids`, each to 0.01 ms, with `None`
    /// for a node without a value. With 4 nodes the 720 points of a first answer are under 120
    /// KB of JSON, where an id and full f64s in each point made about 190 KB.
    #[test]
    fn the_points_follow_the_ids_to_a_hundredth_of_a_ms() {
        let names = [
            "zebrad-mainnet",
            "zebrad-main-2",
            "zakura-mainnet",
            "zakura-main-2",
        ];
        let mut store = Store::default();
        for k in 0..800_u32 {
            let each = names.iter().zip(0_u32..).map(|(&name, j)| {
                let ms = 1.0 + f64::from((k + j) % 7) / 3.0;
                (name, seen((k * 7 + j * 3) % 4 * 250, ms, 1))
            });
            let mut nodes: Vec<_> = each.collect();
            if k == 799 {
                nodes.pop();
            }
            store.push(&block(AT + u64::from(k) * MIN, nodes));
        }
        let mut listed: Vec<_> = names.map(|n| (id(n), Some(BuildTag(1)))).into();
        listed.push((id("zebrad-syncing"), None));
        let page = page(&store, &listed);
        let ids: Vec<NodeId> = listed.iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(page.ids, ids);
        let newest = &page.points[POINTS - 1].nodes;
        assert_eq!(newest.len(), 5);
        assert_eq!(newest[0].map(|n| n[2]), Some(Some(1.33)), "k = 799: 4/3 ms");
        assert_eq!((newest[3], newest[4]), (None, None));
        let json = serde_json::to_vec(&page.points).expect("points serialize");
        println!("{} B of points", json.len());
        assert!(json.len() < 120_000, "{} B", json.len());
    }

    /// Each node's trends are `rolling_means` of its lags and `rolling_medians` of its
    /// `getblock` times over the same points, across a gap that starts them again.
    #[test]
    fn the_trends_are_the_rolling_statistics_of_the_points() {
        let mut store = Store::default();
        for k in 0..60_u32 {
            let at = AT + u64::from(k) * MIN + if k >= 30 { 20 * MIN } else { 0 };
            let mut nodes = vec![("node-a", seen(k * 7 % 13 * 100, f64::from(k % 9) + 0.5, 1))];
            if k % 3 != 0 {
                let b = seen(k * 11 % 17 * 50, f64::from(k % 5) + 1.0, 1);
                nodes.push(("node-b", b));
            }
            store.push(&block(at, nodes));
        }
        let page = page(
            &store,
            &["node-a", "node-b"].map(|n| (id(n), Some(BuildTag(1)))),
        );
        assert_eq!(page.ids, ["node-a", "node-b"].map(id));
        for j in 0..2 {
            let mine: Vec<(u64, [Option<f32>; 4])> = (page.points.iter())
                .filter_map(|p| Some((p.at_ms, p.nodes[j]?)))
                .collect();
            // Whole ms and halves, which an f32 keeps exactly.
            let value = |at: u64, v: Option<f32>| Some((at, f64::from(v?)));
            let lags: Vec<(u64, f64)> = (mine.iter())
                .filter_map(|(at, n)| value(*at, n[0]))
                .collect();
            let times: Vec<(u64, f64)> = (mine.iter())
                .filter_map(|(at, n)| value(*at, n[2]))
                .collect();
            let (means, medians) = (rolling_means(&lags), rolling_medians(&times));
            assert_eq!(means.len(), lags.len() + 1, "one break");
            let values = |trend: Vec<(u64, Option<f64>)>| -> Vec<Option<f32>> {
                trend
                    .into_iter()
                    .filter(|(_, v)| v.is_some())
                    .map(|(_, v)| hundredths(v))
                    .collect()
            };
            let shown: Vec<Option<f32>> = mine.iter().map(|(_, n)| n[1]).collect();
            assert_eq!(shown, values(means));
            let shown: Vec<Option<f32>> = mine.iter().map(|(_, n)| n[3]).collect();
            assert_eq!(shown, values(medians));
        }
    }

    /// `get_perf_view` keeps the points after `since`; one past the newest seq (of another
    /// start, which `rev` tells) keeps none, a network without records has no page, and a record
    /// keeps its seq when older ones are dropped.
    #[test]
    fn since_keeps_the_points_after_it() {
        let mut store = Store::default();
        for k in 0..30 {
            store.push(&block(AT + k * MIN, vec![("node-a", seen(0, 1.0, 1))]));
        }
        let nodes = [(id("node-a"), Some(BuildTag(1)))];
        let pages: PerfPages = [Some(Arc::new(page(&store, &nodes))), None];
        let seqs = |since| {
            let page = page_since(&pages, Network::Mainnet, since)?;
            Some(page.points.iter().map(|p| p.seq).collect::<Vec<_>>())
        };
        assert_eq!(seqs(None), Some((1..=30).collect()));
        assert_eq!(seqs(Some(27)), Some(vec![28, 29, 30]));
        assert_eq!(seqs(Some(30)), Some(vec![]));
        assert_eq!(seqs(Some(31)), Some(vec![]));
        assert_eq!(page_since(&pages, Network::Testnet, None), None);
        store.prune(AT + KEEP_MS + 10 * MIN);
        let first = page(&store, &nodes).points.first().map(|p| p.seq);
        assert_eq!(first, Some(11), "k = 10, after 10 dropped");
    }

    /// `rev` starts at the first page's clock and stays with a new record. It changes with the
    /// baseline, with a node's build (whose old values the points then leave out), and with a
    /// point pruned, which only happens while fewer than 720 are kept; a store made later (a
    /// start of the task) has another.
    #[test]
    fn rev_changes_with_all_but_a_new_record() {
        let push = |store: &mut Store, k: u64, b_build: u64| {
            let b = seen(500, 2.0, b_build);
            store.push(&block(
                AT + k * MIN,
                vec![("node-a", seen(0, 1.0, 1)), ("node-b", b)],
            ));
        };
        let refresh = |store: &mut Store, v: &View, now: u64| {
            let page = store.refresh(v, now).expect("changed");
            page.expect("records")
        };
        let mut store = Store::default();
        (0..10).for_each(|k| push(&mut store, k, 1));
        let (a, b) = (id("node-a"), id("node-b"));
        let nodes = [
            (a.clone(), Some(BuildTag(1))),
            (b.clone(), Some(BuildTag(1))),
        ];
        let first = refresh(&mut store, &view(&nodes, &a), AT + 10 * MIN).rev;
        push(&mut store, 10, 1);
        let page = refresh(&mut store, &view(&nodes, &a), AT + 11 * MIN);
        assert_eq!((page.rev, page.summary.seq), (first, 11), "a new record");
        let picked = refresh(&mut store, &view(&nodes, &b), AT + 11 * MIN);
        assert_ne!(picked.rev, first, "another baseline");
        assert_eq!(picked.summary.seq, 11);
        push(&mut store, 11, 2);
        let built = [
            (a.clone(), Some(BuildTag(1))),
            (b.clone(), Some(BuildTag(2))),
        ];
        let page = refresh(&mut store, &view(&built, &b), AT + 12 * MIN);
        assert_ne!(page.rev, picked.rev, "node-b's build");
        assert_eq!(page.ids, [a.clone(), b.clone()]);
        let shown = |page: &PerfView| page.points.iter().filter(|p| p.nodes[1].is_some()).count();
        assert_eq!(shown(&page), 1, "only build 2's record");
        push(&mut store, 12, 2);
        let pruned = refresh(&mut store, &view(&built, &b), AT + KEEP_MS + MIN / 2);
        assert_eq!(pruned.points.first().map(|p| p.seq), Some(2));
        assert_ne!(
            pruned.rev, page.rev,
            "the record at AT, a point, was pruned"
        );
        let mut later = Store::default();
        push(&mut later, 0, 1);
        let other = refresh(&mut later, &view(&nodes, &a), AT + 13 * MIN).rev;
        assert!(![first, picked.rev, page.rev, pruned.rev].contains(&other));
        // Of 731 kept, pruning the oldest 5 leaves 726, so no point a client holds goes.
        let mut full = Store::default();
        (0..730).for_each(|k| push(&mut full, k, 1));
        let rev = refresh(&mut full, &view(&nodes, &a), AT).rev;
        push(&mut full, 730, 1);
        let page = refresh(
            &mut full,
            &view(&nodes, &a),
            AT + KEEP_MS + 4 * MIN + MIN / 2,
        );
        assert_eq!((page.rev, page.points.len()), (rev, POINTS));
    }

    /// The tables by size and by transactions span the 7 days kept, not the day, and leave out
    /// flagged records and the bins without a block.
    #[test]
    fn the_bins_span_the_week_and_hide_empty_ones() {
        let mut store = Store::default();
        let (day, hour) = (86_400_000, 3_600_000);
        let old = block(AT - 8 * day, vec![("node-a", seen(0, 1.0, 1))]);
        store.push(&old);
        for k in (0..40_u64).rev() {
            let b_ms = if k % 2 == 0 { 2.0 } else { 3.0 };
            let nodes = vec![("node-a", seen(0, 1.0, 1)), ("node-b", seen(500, b_ms, 1))];
            let mut rec = block(AT - k * 3 * hour, nodes);
            rec.size = Some(if k % 2 == 0 { 1_500 } else { 50_000 });
            rec.tx_count = Some(if k % 4 == 0 { 1 } else { 5 });
            if k == 39 {
                (rec.size, rec.flag) = (Some(500_000), Some(Flag::Stale));
            }
            store.push(&rec);
        }
        let nodes = ["node-a", "node-b"].map(|n| (id(n), Some(BuildTag(1))));
        let v = view(&nodes, &nodes[0].0);
        let page = store
            .refresh(&v, AT)
            .expect("a first build")
            .expect("records");
        assert_eq!(page.summary.blocks, 9, "the day: k from 0 to 8");
        let row = |rows: &[BinRow]| -> Vec<(String, usize)> {
            rows.iter().map(|r| (r.bin.clone(), r.n)).collect()
        };
        let bins = |names: &[(&str, usize)]| -> Vec<(String, usize)> {
            names.iter().map(|&(b, n)| (b.to_owned(), n)).collect()
        };
        let sizes = [(ALL_SIZES, 39), (SIZE_BINS[0], 20), (SIZE_BINS[1], 19)];
        assert_eq!(row(&page.by_size), bins(&sizes));
        assert_eq!(
            row(&page.by_tx),
            bins(&[(TX_BINS[0], 10), (TX_BINS[1], 29)])
        );
        let [all, small, mid] = [0, 1, 2].map(|i| &page.by_size[i]);
        assert_eq!(all.nodes[&id("node-a")], [Some(1.0), Some(0.0)]);
        assert_eq!(all.nodes[&id("node-b")], [Some(2.0), Some(500.0)]);
        let b = |row: &BinRow| row.comparisons[&id("node-b")].clone();
        assert_eq!(b(small).0, "2.00× faster");
        assert_eq!(b(mid).0, "3.00× faster");
        let diff = b(mid).1.expect("19 lags");
        assert_eq!((diff.n, diff.mean), (19, 500.0));
        assert!(
            !small.comparisons.contains_key(&id("node-a")),
            "the baseline"
        );
    }

    /// The tables span the week, so they are built again only once at least a hundredth of the
    /// records kept are new since they were, and at once when `rev` changes (here, with the
    /// baseline); the summary with each record.
    #[test]
    fn the_tables_wait_for_a_hundredth_of_the_records_or_a_new_rev() {
        let push = |store: &mut Store, k: u64| {
            let nodes = vec![("node-a", seen(0, 1.0, 1)), ("node-b", seen(250, 2.0, 1))];
            store.push(&block(AT + k * MIN, nodes));
        };
        let nodes = ["node-a", "node-b"].map(|n| (id(n), Some(BuildTag(1))));
        let (a, b) = (&nodes[0].0, &nodes[1].0);
        let mut store = Store::default();
        (0..200).for_each(|k| push(&mut store, k));
        let mut built = Vec::new();
        for k in 200..204 {
            let page = store.refresh(&view(&nodes, a), AT + k * MIN);
            let page = page.expect("a record came").expect("records");
            built.push((page.summary.seq, page.summary.blocks, page.by_size[0].n));
            push(&mut store, k);
        }
        let shown = [
            (200, 200, 200),
            (201, 201, 200),
            (202, 202, 200),
            (203, 203, 203),
        ];
        assert_eq!(built, shown);
        let picked = store.refresh(&view(&nodes, b), AT + 204 * MIN);
        let picked = picked.expect("another baseline").expect("records");
        assert_eq!((picked.summary.seq, picked.by_size[0].n), (204, 204));
        assert!(
            picked.by_size[0].comparisons.contains_key(a),
            "against node-b"
        );
    }

    /// Audit of M6: a bin's medians follow the distribution's block set. node-b timed out on
    /// the first 20 blocks, so node-a's median is over the 20 both have a time for, which `n`
    /// counts, not over its 40; node-c, not measured now, keeps its own blocks, and lags are
    /// each node's own.
    #[test]
    fn a_bins_medians_span_the_blocks_every_measured_node_has_a_time_for() {
        let mut store = Store::default();
        for k in 0..40 {
            let b = Obs {
                getblock: Some(Rtt::Timeout),
                ..seen(500, 0.0, 1)
            };
            let mut nodes = vec![
                ("node-a", seen(0, if k < 20 { 1.0 } else { 3.0 }, 1)),
                ("node-b", if k < 20 { b } else { seen(500, 2.0, 1) }),
            ];
            if k < 10 {
                nodes.push(("node-c", seen(0, 5.0, 1)));
            }
            store.push(&block(AT + k * MIN, nodes));
        }
        let nodes = ["node-a", "node-b", "node-c"].map(|n| (id(n), Some(BuildTag(1))));
        let view = View {
            measured: [id("node-a"), id("node-b")].into(),
            ..view(&nodes, &nodes[0].0)
        };
        let page = store.page(&view, None).expect("records");
        let all = &page.by_size[0];
        assert_eq!(all.n, 20);
        assert_eq!(all.nodes[&id("node-a")], [Some(3.0), Some(0.0)]);
        assert_eq!(all.nodes[&id("node-b")], [Some(2.0), Some(500.0)]);
        assert_eq!(all.nodes[&id("node-c")], [Some(5.0), Some(0.0)]);
        assert_eq!(page.summary.common_n, all.n, "the distribution's block set");
    }

    /// The latest 10 are the newest records by time, newest first, with stale and split ones
    /// marked and each node's outcome, lag and `getblock`.
    #[test]
    fn the_latest_ten_are_newest_first_and_marked() {
        let mut store = Store::default();
        for k in (0..13).chain([14, 13]) {
            let b = if k == 13 {
                Obs {
                    outcome: Outcome::Missing,
                    lag_ms: None,
                    getblock: None,
                    ..seen(0, 0.0, 1)
                }
            } else {
                seen(250, 2.0, 1)
            };
            let mut rec = block(
                AT + k * MIN,
                vec![("node-a", seen(0, 1.0, 1)), ("node-b", b)],
            );
            (rec.height, rec.size) = (100 + u32::try_from(k).expect("small"), Some(1_000));
            rec.flag = [(14, Flag::Stale), (12, Flag::Split)]
                .into_iter()
                .find_map(|(at, flag)| (at == k).then_some(flag));
            store.push(&rec);
        }
        let page = page(
            &store,
            &["node-a", "node-b"].map(|n| (id(n), Some(BuildTag(1)))),
        );
        let heights: Vec<u32> = page.latest.iter().map(|b| b.height).collect();
        assert_eq!(heights, (105..=114).rev().collect::<Vec<_>>());
        let flags: Vec<Option<Flag>> = page.latest[..3].iter().map(|b| b.flag).collect();
        assert_eq!(flags, [Some(Flag::Stale), None, Some(Flag::Split)]);
        let b = |i: usize| page.latest[i].nodes[&id("node-b")];
        assert_eq!(b(1), (Outcome::Missing, None, None));
        assert_eq!(b(3), (Outcome::Seen, Some(250), Some(Rtt::Ms(2.0))));
        assert_eq!(page.latest[0].size, Some(1_000));
    }

    /// The headline's texts are the digest's for the same figures.
    #[test]
    fn the_headline_is_worded_as_the_digest() {
        let mut store = Store::default();
        for k in 0..30 {
            let nodes = vec![
                ("node-a", seen(0, 1.0, 1)),
                ("node-b", seen(1_500, 1.0, 1)),
                ("node-c", seen(0, 20.0, 1)),
            ];
            store.push(&block(AT + k * MIN, nodes));
        }
        let page = page(
            &store,
            &["node-a", "node-b", "node-c"].map(|n| (id(n), Some(BuildTag(1)))),
        );
        let (perf, headline) = (&page.summary, &page.headline);
        assert_eq!(
            headline.keys().collect::<Vec<_>>(),
            perf.comparisons.keys().collect::<Vec<_>>()
        );
        for (id, c) in &perf.comparisons {
            let saving = format!("{} (median of 30 blocks)", saving_text(c.getblock.saving));
            let words = Headline {
                arrival: crate::alerts::digest::arrival_text(c.lag_diff_ms.as_ref(), perf.min_n),
                getblock: comparison_text(c.getblock.ratio),
                saving,
            };
            assert_eq!(headline[id], words);
        }
        let c = &headline[&id("node-c")];
        assert_eq!(
            (c.getblock.as_str(), c.saving.as_str()),
            ("20× faster", "Saves 19 ms per block (median of 30 blocks)")
        );
    }

    /// Audit of M6: a Testnet miner gets no lag, so a pair with it, as the baseline or as the
    /// comparator, reads "mines: arrival not compared", where "Needs 100 blocks (0 so far)"
    /// would never move; its node carries the mark, and a new miner changes the page.
    #[test]
    fn a_pair_with_a_miner_says_its_arrival_is_not_compared() {
        let mut store = Store::default();
        for k in 0..30 {
            let a = Obs {
                lag_ms: None,
                ..seen(0, 1.0, 1)
            };
            let nodes = vec![
                ("node-a", a),
                ("node-b", seen(0, 2.0, 1)),
                ("node-c", seen(250, 2.0, 1)),
            ];
            store.push(&block(AT + k * MIN, nodes));
        }
        let nodes = ["node-a", "node-b", "node-c"].map(|n| (id(n), Some(BuildTag(1))));
        let plain = view(&nodes, &nodes[0].0);
        assert!(store.changed(&plain));
        let mining = View {
            mines: [id("node-a")].into(),
            ..view(&nodes, &nodes[0].0)
        };
        assert!(store.changed(&mining), "a new miner");
        let page = store.page(&mining, None).expect("records");
        assert!(page.summary.nodes[&id("node-a")].mines);
        assert!(!page.summary.nodes[&id("node-b")].mines);
        for id in [id("node-b"), id("node-c")] {
            assert_eq!(page.headline[&id].arrival, crate::alerts::digest::MINES);
        }
        let against_b = View {
            baseline: Some(&nodes[1].0),
            ..mining
        };
        let page = store.page(&against_b, None).expect("records");
        assert_eq!(
            page.headline[&id("node-a")].arrival,
            crate::alerts::digest::MINES
        );
        assert_ne!(
            page.headline[&id("node-c")].arrival,
            crate::alerts::digest::MINES
        );
    }

    /// The page is built again only when the figures change ([`Store::changed`]).
    #[test]
    fn the_page_is_built_again_only_when_the_figures_change() {
        let mut store = Store::default();
        let nodes = [(id("node-a"), Some(BuildTag(1)))];
        let v = view(&nodes, &nodes[0].0);
        assert_eq!(store.refresh(&v, AT), Some(None), "no record yet");
        store.push(&block(AT, vec![("node-a", seen(0, 1.0, 1))]));
        let page = store
            .refresh(&v, AT)
            .expect("a record came")
            .expect("a record");
        assert_eq!(page.points.len(), 1);
        assert_eq!(store.refresh(&v, AT), None);
        store.push(&block(AT + MIN, vec![("node-a", seen(0, 1.0, 1))]));
        let page = store
            .refresh(&v, AT)
            .expect("a record came")
            .expect("records");
        assert_eq!(page.points.len(), 2);
        assert_eq!(store.refresh(&v, AT + MIN), None);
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
