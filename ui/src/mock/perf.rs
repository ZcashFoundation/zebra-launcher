//! The mock's Performance page (`get_perf_view`): each network with 2 nodes or more (`?herd`)
//! has a block every 25 s, made up from its seq alone, so that every call agrees on the blocks
//! it shares with the one before. The baseline is the one Settings name for the network (the
//! Performance page's picker), else the zebrad node listed first, and a new baseline makes a new
//! `rev`; Settings' `perf.enabled` is whether the network is measured: while it is off no block
//! comes after the one it was turned off at, and the page has another `rev`, as the backend's.
//! Every node draws its lags and `getblock` times from one distribution, each with its own noise,
//! and has the same reliability figures, so that no node reads as faster than another (the public
//! PR's screenshots come from the mock); the texts follow the backend's rules for either sign.
//! Every 97th block is stale. The tables by size and by transactions span the charted blocks, and
//! no block is over 300 kB, so that bin is left out. Among the latest blocks, the last node
//! showed every 7th only untimed, so its cell reads "—" there.

use std::{
    collections::{BTreeMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::atomic::Ordering,
    time::UNIX_EPOCH,
};

use launcher_types::{
    Network, NodeId, NodeKind,
    perf::{
        BinRow, Distribution, Flag, Headline, LATEST, LatestBlock, MeanDiff, Outcome, POINTS,
        Paired, PerfView, Point, Rtt,
    },
    status::{Fails, LagStatus, PerfComparison, PerfNode, PerfStatus, Probes},
};
use leptos::prelude::WithUntracked;

use super::{nodes, sleep};
use crate::clock;
use launcher_types::thousands;

const BLOCK_MS: u64 = 25_000;
/// The block before seq 1, counted in blocks since 1970.
const FIRST: u64 = 70_600_000;
const HEIGHT: u64 = 3_400_000;
const STALE_EVERY: u64 = 97;
/// The trends' window, as the backend's.
const WINDOW: usize = 15;

/// One made-up block: its seq, time, height, size, transactions and flag, and each node's lag
/// and `getblock` time.
struct Block {
    seq: u64,
    at_ms: u64,
    height: u32,
    size: u32,
    tx: u32,
    flag: Option<Flag>,
    nodes: Vec<(u32, f64)>,
}

/// A number in [0, 1) from `seq` and `salt`, always the same (SplitMix64).
fn noise(seq: u64, salt: u64) -> f64 {
    let mut z = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    // The top 53 bits, exact as an f64.
    (z >> 11) as f64 / (1_u64 << 53) as f64
}

fn block(seq: u64, nodes: usize) -> Block {
    let size_at = noise(seq, 1);
    let size = if size_at < 0.7 {
        2_000.0 + 17_000.0 * size_at
    } else {
        20_000.0 + 280_000.0 * (size_at - 0.7) / 0.3
    };
    let nodes = (0..nodes).map(|j| {
        // Casts: `j` is below MAX_NODES, and the products are small and not negative.
        let lag = 1_000 * (noise(seq, 10 + j as u64) * 1.15).floor() as u32;
        let ms = 1.4 * (0.8 + 0.6 * noise(seq, 20 + j as u64)) + size / 200_000.0;
        (lag, ms)
    });
    Block {
        seq,
        at_ms: (FIRST + seq) * BLOCK_MS + 140,
        // Casts: the seq is far below 2^32 for centuries, and sizes and counts are small.
        height: (HEIGHT + seq) as u32,
        size: size as u32,
        tx: 1 + (noise(seq, 2).powi(3) * 150.0) as u32,
        flag: seq.is_multiple_of(STALE_EVERY).then_some(Flag::Stale),
        nodes: nodes.collect(),
    }
}

fn mean(values: &[f64]) -> Option<f64> {
    // Cast: a slice's length is exact as an f64.
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        n if n % 2 == 1 => Some(sorted[mid]),
        _ => Some((sorted[mid - 1] + sorted[mid]) / 2.0),
    }
}

/// The backend's arrival words (`alerts::digest::arrival_text`) for `d`, the comparator's lag
/// less the baseline's: the baseline is "sooner" when it is above 0.
fn arrival(d: &MeanDiff) -> String {
    // Cast: a length fits a u64.
    let n = thousands(d.n as u64);
    if d.lo <= 0.0 && d.hi >= 0.0 {
        return format!(
            "No clear difference ({:.0} to {:.0} ms, {n} blocks)",
            d.lo, d.hi
        );
    }
    let (word, near, far) = if d.mean > 0.0 {
        ("sooner", d.lo, d.hi)
    } else {
        ("later", d.hi, d.lo)
    };
    let (mean, near, far) = (d.mean.abs(), near.abs(), far.abs());
    format!("{mean:.0} ms {word} on average (95 % interval {near:.0}–{far:.0} ms, {n} blocks)")
}

/// The backend's words for a `getblock` ratio, comparator over baseline (`comparison_text`).
fn ratio_text(ratio: Option<f64>) -> String {
    match ratio {
        None => "—".into(),
        Some(r) if r >= 1.1 => format!("{r:.2}× faster"),
        Some(r) if r > 0.0 && r <= 1.0 / 1.1 => format!("{:.2}× slower", 1.0 / r),
        Some(_) => "Within 10%".into(),
    }
}

/// The backend's words for a median saving, comparator less baseline (`saving_text`).
fn saving_text(saving: f64) -> String {
    match saving.abs() {
        m if m < 0.05 => "Median difference < 0.05 ms per block".into(),
        m => format!(
            "{} {m:.2} ms per block",
            if saving > 0.0 { "Saves" } else { "Adds" }
        ),
    }
}

/// The trailing [`WINDOW`]'s `stat` at each value.
fn rolling(values: &[f64], stat: fn(&[f64]) -> Option<f64>) -> Vec<Option<f64>> {
    let mut window = VecDeque::new();
    let each = values.iter().map(|&value| {
        if window.len() == WINDOW {
            window.pop_front();
        }
        window.push_back(value);
        stat(window.make_contiguous())
    });
    each.collect()
}

/// A page's `rev`. The blocks follow from their seq alone, so only the node list (the baseline
/// first, with each node's kind) and measuring change the page otherwise, as the backend's
/// `Store::changed` notes them.
fn rev(ids: &[(NodeId, NodeKind)], measuring: bool) -> u64 {
    let mut hasher = DefaultHasher::new();
    (ids, measuring).hash(&mut hasher);
    hasher.finish()
}

/// The mock's clock in ms since 1970.
pub(super) fn clock_ms() -> Option<u64> {
    let now = clock::now().duration_since(UNIX_EPOCH).ok()?;
    // Cast: ms since 1970 fit a u64 for millions of years.
    Some(now.as_millis() as u64)
}

/// `network`'s page at the mock's clock, with only the points after `since`; `None` with fewer
/// than 2 nodes on it.
pub async fn get_perf_view(network: Network, since: Option<u64>) -> Option<PerfView> {
    sleep(50).await;
    let mut ids: Vec<(NodeId, NodeKind)> = (nodes::list().into_iter())
        .filter(|info| info.network == network)
        .map(|info| (info.id, info.kind))
        .collect();
    ids.sort_by_key(|(_, kind)| *kind != NodeKind::Zebrad);
    if ids.len() < 2 {
        return None;
    }
    let mock = super::mock();
    let perf = mock
        .settings
        .with_untracked(|settings| settings.perf.clone());
    let set = perf.baseline.of(network);
    let picked = ids.iter().position(|(id, _)| Some(id) == set).unwrap_or(0);
    let baseline = ids.remove(picked);
    ids.insert(0, baseline);
    let now_ms = match mock.perf_off_at.load(Ordering::Relaxed) {
        0 => clock_ms()?,
        off_at => off_at,
    };
    let newest = (now_ms / BLOCK_MS).saturating_sub(FIRST);
    // Cast: 720 fits a u64.
    let blocks: Vec<Block> = (newest.saturating_sub(POINTS as u64 + 10)..=newest)
        .map(|seq| block(seq, ids.len()))
        .collect();
    let mut kept: Vec<&Block> = blocks.iter().filter(|b| b.flag.is_none()).collect();
    kept.drain(..kept.len().saturating_sub(POINTS));
    let col = |j: usize, of: fn(&(u32, f64)) -> f64| -> Vec<f64> {
        kept.iter().map(|b| of(&b.nodes[j])).collect()
    };
    let lags: Vec<Vec<f64>> = (0..ids.len()).map(|j| col(j, |n| f64::from(n.0))).collect();
    let times: Vec<Vec<f64>> = (0..ids.len()).map(|j| col(j, |n| n.1)).collect();
    let trends: Vec<_> = (0..ids.len())
        .map(|j| (rolling(&lags[j], mean), rolling(&times[j], median)))
        .collect();
    let since = since.unwrap_or(0);
    let points = (kept.iter().enumerate())
        .filter(|(_, b)| b.seq > since)
        .map(|(k, b)| Point {
            seq: b.seq,
            at_ms: b.at_ms,
            height: b.height,
            nodes: (0..ids.len())
                .map(|j| {
                    let (lag, ms) = (f64::from(b.nodes[j].0), b.nodes[j].1);
                    let node = [Some(lag), trends[j].0[k], Some(ms), trends[j].1[k]];
                    // Cast: the backend's points carry ms to 0.01 as f32s.
                    Some(node.map(|v| v.map(|v| ((v * 100.0).round() / 100.0) as f32)))
                })
                .collect(),
        });
    let n = kept.len();
    let distribution = |values: &[f64]| {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        // Casts: a length exact as an f64, and an index into the sorted values.
        let tail = |p: f64| {
            sorted
                .get((p * n.saturating_sub(1) as f64) as usize)
                .copied()
        };
        Distribution {
            n,
            mean: mean(values),
            median: median(values),
            mode: median(values).map(|m| m * 0.95),
            p95: tail(0.95),
            p99: tail(0.99),
        }
    };
    let nodes = ids.iter().enumerate().map(|(j, (id, _))| {
        // Casts: counts, exact as f64s.
        let zero = lags[j].iter().filter(|&&lag| lag == 0.0).count() as f64 / n as f64;
        let node = PerfNode {
            mines: false,
            seen: n,
            untimed: 2,
            missing: 0,
            peers_median: Some(8.0),
            lag: LagStatus {
                n,
                mean_ms: mean(&lags[j]),
                shares: Some([zero, 1.0 - zero, 0.0, 0.0]),
            },
            getblock_ms: distribution(&times[j]),
            getblock_fail: Fails::default(),
            probes: Probes {
                ok: 86_390,
                errors: 0,
                timeouts: 1,
                mean_rtt_ms: Some(0.31),
            },
        };
        (id.clone(), node)
    });
    // A comparator against the baseline over `at`, the places of the blocks it spans.
    let compare = |j: usize, at: &[usize]| {
        let diffs: Vec<f64> = at.iter().map(|&k| lags[j][k] - lags[0][k]).collect();
        let mean = mean(&diffs).unwrap_or_default();
        let squares: f64 = diffs.iter().map(|d| (d - mean).powi(2)).sum();
        // Casts: lengths exact as f64s.
        let sd = (squares / (at.len().max(2) - 1) as f64).sqrt();
        let half = 1.96 * sd / (at.len().max(1) as f64).sqrt();
        let ratios: Vec<f64> = at.iter().map(|&k| times[j][k] / times[0][k]).collect();
        let savings: Vec<f64> = at.iter().map(|&k| times[j][k] - times[0][k]).collect();
        let diff = MeanDiff {
            n: at.len(),
            mean,
            lo: mean - half,
            hi: mean + half,
        };
        let paired = Paired {
            ratio: median(&ratios),
            n: at.len(),
            saving: median(&savings),
            saving_n: at.len(),
        };
        PerfComparison {
            lag_diff_ms: (at.len() >= 2).then_some(diff),
            getblock: paired,
        }
    };
    let every: Vec<usize> = (0..n).collect();
    let comparisons =
        (ids.iter().enumerate().skip(1)).map(|(j, (id, _))| (id.clone(), compare(j, &every)));
    let comparisons: BTreeMap<NodeId, PerfComparison> = comparisons.collect();
    let headline: BTreeMap<NodeId, Headline> = comparisons
        .iter()
        .map(|(id, c)| {
            let (d, p) = (c.lag_diff_ms.expect("hundreds of blocks"), c.getblock);
            // Cast: a length fits a u64.
            let blocks = thousands(d.n as u64);
            let saving = saving_text(p.saving.unwrap_or_default());
            let headline = Headline {
                arrival: arrival(&d),
                getblock: ratio_text(p.ratio),
                saving: format!("{saving} (median of {blocks} blocks)"),
            };
            (id.clone(), headline)
        })
        .collect();
    let row = |bin: &str, at: Vec<usize>| {
        let pick = |values: &[f64]| at.iter().map(|&k| values[k]).collect::<Vec<f64>>();
        let nodes = (ids.iter().enumerate()).map(|(j, (id, _))| {
            (
                id.clone(),
                [median(&pick(&times[j])), mean(&pick(&lags[j]))],
            )
        });
        let comparisons = (ids.iter().enumerate().skip(1)).map(|(j, (id, _))| {
            let c = compare(j, &at);
            (id.clone(), (ratio_text(c.getblock.ratio), c.lag_diff_ms))
        });
        (!at.is_empty()).then(|| BinRow {
            bin: bin.to_owned(),
            n: at.len(),
            nodes: nodes.collect(),
            comparisons: comparisons.collect(),
        })
    };
    let bins = |names: &[&str], of: fn(&Block) -> usize| -> Vec<BinRow> {
        let at = |i: usize| (0..n).filter(|&k| of(kept[k]) == i).collect();
        (names.iter().enumerate())
            .filter_map(|(i, name)| row(name, at(i)))
            .collect()
    };
    let mut by_size = Vec::from_iter(row("All sizes", every.clone()));
    by_size.extend(bins(&["<20 kB", "20–300 kB", ">300 kB"], |b| {
        match b.size {
            0..20_000 => 0,
            20_000..=300_000 => 1,
            _ => 2,
        }
    }));
    let by_tx = bins(
        &["coinbase only", "2–10", "11–100", "over 100"],
        |b| match b.tx {
            0..=1 => 0,
            2..=10 => 1,
            11..=100 => 2,
            _ => 3,
        },
    );
    let latest = blocks.iter().rev().take(LATEST).map(|b| LatestBlock {
        height: b.height,
        size: Some(b.size),
        flag: b.flag,
        nodes: (ids.iter().zip(&b.nodes).enumerate())
            .map(|(j, ((id, _), &(lag, ms)))| {
                let measured = (Outcome::Seen, Some(lag), Some(Rtt::Ms(ms)));
                let untimed = j + 1 == ids.len() && b.seq.is_multiple_of(7);
                let obs = if untimed {
                    (Outcome::Untimed, None, None)
                } else {
                    measured
                };
                (id.clone(), obs)
            })
            .collect(),
    });
    let (first, last) = (kept.first()?.at_ms / 1_000, kept.last()?.at_ms / 1_000);
    let summary = PerfStatus {
        measuring: perf.enabled,
        tick_ms: 1_000,
        baseline: Some(ids[0].0.clone()),
        seq: newest,
        blocks: blocks.len(),
        common_n: n,
        window: [first, last],
        busy_cores_median: Some(1.4),
        stale: blocks.iter().filter(|b| b.flag.is_some()).count(),
        split: 0,
        dropped: 0,
        min_n: 100,
        nodes: nodes.collect(),
        comparisons,
    };
    Some(PerfView {
        rev: rev(&ids, perf.enabled),
        summary,
        headline,
        ids: ids.iter().map(|(id, _)| id.clone()).collect(),
        points: points.collect(),
        by_size,
        by_tx,
        latest: latest.collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No node of the mock is faster than another: over 10,000 blocks, each node's mean lag and
    /// mean `getblock` time are the first node's within a few percent.
    #[test]
    fn every_node_draws_from_one_distribution() {
        let blocks: Vec<Block> = (1..=10_000).map(|seq| block(seq, 4)).collect();
        let means = |j: usize| {
            let lags: Vec<f64> = blocks.iter().map(|b| f64::from(b.nodes[j].0)).collect();
            let times: Vec<f64> = blocks.iter().map(|b| b.nodes[j].1).collect();
            (mean(&lags).expect("blocks"), mean(&times).expect("blocks"))
        };
        let (lag, ms) = means(0);
        for j in 1..4 {
            let (other_lag, other_ms) = means(j);
            assert!(
                (other_lag - lag).abs() < 0.15 * lag,
                "{j}: {other_lag} ms, not {lag}"
            );
            assert!(
                (other_ms - ms).abs() < 0.02 * ms,
                "{j}: {other_ms} ms, not {ms}"
            );
        }
    }

    /// Audit of M6: the `rev` follows the node list as the backend's does, so a node added or
    /// removed on the shown network makes the page drop its points, whose `nodes` follow `ids`.
    #[test]
    fn the_rev_follows_the_node_list_and_measuring() {
        let node = |id: &str, kind| (NodeId::new(id).expect("a valid id"), kind);
        let (a, b) = (
            node("zebrad-a", NodeKind::Zebrad),
            node("zakura-b", NodeKind::Zakura),
        );
        let two = [a.clone(), b.clone()];
        assert_eq!(rev(&two, true), rev(&two, true));
        let revs = [
            rev(&two, false),
            rev(&[b.clone(), a.clone()], true),
            rev(
                &[a.clone(), b.clone(), node("zakura-c", NodeKind::Zakura)],
                true,
            ),
            rev(&[a, node("zakura-b", NodeKind::Zebrad)], true),
        ];
        assert!(!revs.contains(&rev(&two, true)), "{revs:?}");
    }

    /// The texts follow the backend's rules for either sign.
    #[test]
    fn the_texts_word_either_sign_as_the_backend() {
        let diff = |mean: f64| MeanDiff {
            n: 700,
            mean,
            lo: mean - 30.0,
            hi: mean + 30.0,
        };
        assert_eq!(
            arrival(&diff(5.0)),
            "No clear difference (-25 to 35 ms, 700 blocks)"
        );
        assert_eq!(
            arrival(&diff(90.0)),
            "90 ms sooner on average (95 % interval 60–120 ms, 700 blocks)"
        );
        assert_eq!(
            arrival(&diff(-90.0)),
            "90 ms later on average (95 % interval 60–120 ms, 700 blocks)"
        );
        assert_eq!(ratio_text(Some(1.25)), "1.25× faster");
        assert_eq!(ratio_text(Some(0.8)), "1.25× slower");
        assert_eq!(ratio_text(Some(1.05)), "Within 10%");
        assert_eq!(saving_text(0.5), "Saves 0.50 ms per block");
        assert_eq!(saving_text(-0.5), "Adds 0.50 ms per block");
        assert_eq!(saving_text(0.01), "Median difference < 0.05 ms per block");
    }
}
