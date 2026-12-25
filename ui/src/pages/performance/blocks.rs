//! The Performance page's parts by block (docs/PERF.md, "The Performance page"): the tables by
//! size and by transactions over the week, and the latest 10 blocks.

use std::iter::once;

use launcher_types::{
    NodeId,
    perf::{BinRow, Flag, LatestBlock, MeanDiff, Outcome, PerfView, Rtt},
};
use leptos::prelude::*;

use super::{Rows, count, ms, node_name, node_table};
use crate::app::AppState;
use launcher_types::thousands;

fn dash() -> String {
    "—".to_owned()
}

/// A pair's mean lag difference (`diff`, the comparator's lag less the baseline's) as the
/// headline words it, short: how much sooner or later the baseline shows a block on average,
/// "no clear difference" when its 95 % interval spans 0, and "—" under `min_n` blocks.
fn lag_words(diff: Option<&MeanDiff>, min_n: usize) -> String {
    let Some(d) = diff.filter(|d| d.n >= min_n) else {
        return dash();
    };
    if d.lo <= 0.0 && d.hi >= 0.0 {
        return "no clear difference".to_owned();
    }
    let word = if d.mean > 0.0 { "sooner" } else { "later" };
    // Cast: `as` saturates, and the rounded magnitude is not negative.
    let ms = d.mean.abs().round() as u64;
    format!("{} ms {word}", thousands(ms))
}

/// A table by size or by transactions: per bin with a figure, its blocks (those every measured
/// node has a `getblock` time for, which may be none), each node's median `getblock` and mean
/// lag, then each of `others` against the baseline: the ratio's words, and its [`lag_words`].
fn bins(rows: &[BinRow], ids: &[NodeId], others: &[&NodeId], min_n: usize) -> Rows {
    let shown = |row: &&BinRow| row.nodes.values().flatten().any(Option::is_some);
    let row = |row: &BinRow| {
        let node = |id| {
            let figures = |[getblock, lag]: &[Option<f64>; 2]| {
                format!("{} · {}", ms(*getblock, 2), ms(*lag, 0))
            };
            row.nodes.get(id).map_or_else(dash, figures)
        };
        let other = |id: &&NodeId| {
            let words = |(ratio, diff): &(String, Option<MeanDiff>)| {
                format!("{ratio} · {}", lag_words(diff.as_ref(), min_n))
            };
            row.comparisons.get(*id).map_or_else(dash, words)
        };
        let cells = once(count(row.n)).chain(ids.iter().map(node));
        let cells = cells.chain(others.iter().map(other));
        (row.bin.clone(), cells.collect())
    };
    rows.iter().filter(shown).map(row).collect()
}

/// A node's lag in a latest block: in s, "missing" when the block never reached its chain.
fn lag_text(outcome: Outcome, lag: Option<u32>) -> String {
    match (lag, outcome) {
        (Some(lag), _) => format!("{} s", f64::from(lag) / 1_000.0),
        (None, Outcome::Missing) => "missing".to_owned(),
        (None, _) => dash(),
    }
}

fn rtt_text(rtt: Option<Rtt>) -> String {
    match rtt {
        Some(Rtt::Ms(ms)) => format!("{ms:.2} ms"),
        Some(Rtt::Error) => "error".to_owned(),
        Some(Rtt::Timeout) => "timeout".to_owned(),
        Some(Rtt::Skipped) => "skipped".to_owned(),
        None => dash(),
    }
}

/// The latest blocks, newest first: the height with a stale or split mark, the size in kB, then
/// per node its lag and `getblock`, "—" where neither was measured.
fn latest(blocks: &[LatestBlock], ids: &[NodeId]) -> Rows {
    let row = |b: &LatestBlock| {
        let mark = match b.flag {
            Some(Flag::Stale) => " stale",
            Some(Flag::Split) => " split",
            None => "",
        };
        let kb = |size| format!("{:.3}", f64::from(size) / 1_000.0);
        let node = |id| match b.nodes.get(id) {
            Some((outcome, lag, rtt)) if lag.is_some() || rtt.is_some() => {
                format!("{} · {}", lag_text(*outcome, *lag), rtt_text(*rtt))
            }
            Some((outcome, ..)) => lag_text(*outcome, None),
            None => dash(),
        };
        let cells = once(b.size.map_or_else(dash, kb)).chain(ids.iter().map(node));
        let height = thousands(u64::from(b.height));
        (format!("{height}{mark}"), cells.collect())
    };
    blocks.iter().map(row).collect()
}

/// The tables by size and by transactions, and the latest blocks.
pub fn tables(state: AppState, view: &PerfView) -> AnyView {
    let names: Vec<String> = view.ids.iter().map(|id| node_name(state, id)).collect();
    let summary = &view.summary;
    let base = summary.baseline.as_ref();
    let others: Vec<&NodeId> = (view.ids.iter())
        .filter(|id| base.is_some_and(|base| base != *id))
        .collect();
    let versus = |id: &&NodeId| {
        let base = base.map(|base| node_name(state, base)).unwrap_or_default();
        format!("{base} vs {}", node_name(state, id))
    };
    let columns = once("Blocks".to_owned()).chain(names.iter().cloned());
    let columns: Vec<String> = columns.chain(others.iter().map(versus)).collect();
    let bins = |rows: &[BinRow]| bins(rows, &view.ids, &others, summary.min_n);
    let latest_columns = once("kB".to_owned()).chain(names).collect();
    view! {
        <section class="card overview-table overview-wide" aria-labelledby="perf-bins">
            <h3 id="perf-bins">"By size and by transactions (7 days)"</h3>
            <p class="muted">
                "Blocks: those every measured node has a getblock time for, as in the distribution. Per node: median getblock over them (a node not measured now, over its own) · mean lag over its own. Baseline vs each other node, as the headline words it: getblock's ratio · how much sooner or later the baseline shows a block on average."
            </p>
            {node_table("Size", columns.clone(), bins(&view.by_size))}
            {node_table("Transactions", columns, bins(&view.by_tx))}
        </section>
        <section class="card overview-table overview-wide" aria-labelledby="perf-latest">
            <h3 id="perf-latest">"Latest 10 blocks"</h3>
            <p class="muted">
                "Per node: lag · getblock. Stale and split blocks are left out of every figure."
            </p>
            {node_table("Height", latest_columns, latest(&view.latest, &view.ids))}
        </section>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn id(id: &str) -> NodeId {
        NodeId::new(id).expect("the tests' ids are valid slugs")
    }

    /// A table by size or by transactions leaves out a bin without a figure, but shows one
    /// with no block that every measured node timed (audit of M6), and the view's words; a mean lag
    /// difference reads as the headline's, with the baseline sooner or later, and over fewer
    /// than `min_n` blocks it is "—".
    #[test]
    fn the_bin_tables_hide_empty_rows_and_show_the_view_s_texts() {
        let (a, b, c) = (id("a"), id("b"), id("c"));
        let between = |n, mean, lo, hi| MeanDiff { n, mean, lo, hi };
        let diff = |n| between(n, 240.4, 200.0, 280.0);
        let row = |bin: &str, n, figures: [Option<f64>; 2], d| BinRow {
            bin: bin.to_owned(),
            n,
            nodes: BTreeMap::from([(a.clone(), figures), (b.clone(), [Some(2.0), None])]),
            comparisons: BTreeMap::from([(b.clone(), ("1.31× faster".to_owned(), Some(d)))]),
        };
        let later = between(150, -1_234.6, -1_500.0, -900.0);
        let unclear = between(120, 35.0, -10.0, 80.0);
        let mut no_figure = row("2–10", 40, [None, None], diff(40));
        no_figure.nodes.remove(&b);
        let rows = [
            row("All sizes", 300, [Some(1.234), Some(1_000.0)], diff(300)),
            row("<20 kB", 0, [Some(1.0), Some(0.0)], diff(0)),
            no_figure,
            row(">300 kB", 30, [Some(3.0), None], diff(30)),
            row("20–300 kB", 150, [Some(1.5), None], later),
            row("11–100", 120, [Some(1.5), None], unclear),
        ];
        let table = bins(&rows, &[a.clone(), b.clone(), c], &[&b], 100);
        let labels: Vec<&str> = table.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(
            labels,
            ["All sizes", "<20 kB", ">300 kB", "20–300 kB", "11–100"]
        );
        assert_eq!(table[1].1[0], "0");
        let table = [&table[..1], &table[2..]].concat();
        assert_eq!(
            table[0].1,
            [
                "300",
                "1.23 ms · 1,000 ms",
                "2.00 ms · —",
                "—",
                "1.31× faster · 240 ms sooner"
            ]
        );
        assert_eq!(table[1].1[4], "1.31× faster · —", "30 blocks, under 100");
        assert_eq!(table[2].1[4], "1.31× faster · 1,235 ms later");
        assert_eq!(
            table[3].1[4], "1.31× faster · no clear difference",
            "the interval spans 0"
        );
    }

    /// The latest blocks mark the stale and split ones, and show "—" where nothing was measured.
    #[test]
    fn the_latest_blocks_mark_stale_and_split_ones_and_dash_what_was_not_measured() {
        let (a, b, gone) = (id("a"), id("b"), id("gone"));
        let block = |height, flag, b_node| LatestBlock {
            height,
            size: (height % 2 == 0).then_some(12_345),
            flag,
            nodes: BTreeMap::from([
                (
                    a.clone(),
                    (Outcome::Seen, Some(1_250), Some(Rtt::Ms(1.416))),
                ),
                (b.clone(), b_node),
            ]),
        };
        let blocks = [
            block(3_000_002, None, (Outcome::Untimed, None, None)),
            block(3_000_001, Some(Flag::Stale), (Outcome::Missing, None, None)),
            block(
                3_000_000,
                Some(Flag::Split),
                (Outcome::Seen, None, Some(Rtt::Timeout)),
            ),
        ];
        let rows = latest(&blocks, &[a, b, gone]);
        assert_eq!(rows[0].0, "3,000,002");
        assert_eq!(rows[0].1, ["12.345", "1.25 s · 1.42 ms", "—", "—"]);
        assert_eq!(rows[1].0, "3,000,001 stale");
        assert_eq!(rows[1].1[..3], ["—", "1.25 s · 1.42 ms", "missing"]);
        assert_eq!(rows[2].0, "3,000,000 split");
        assert_eq!(rows[2].1[2], "— · timeout");
    }
}
