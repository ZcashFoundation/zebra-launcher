//! perf.zfnd.org's statistics (docs/PERF.md, "Statistics"), ported from zebra-perf-stats' at
//! 37662c3e38. Pure. `tests/fixtures/perf-golden.json`, written once by `scripts/perf-golden.py`
//! with zebra-perf-stats' own functions, pins them to 1e-9.

use std::collections::VecDeque;

use crate::thousands;

pub use super::{Distribution, MeanDiff, Paired};

/// The points a rolling statistic spans.
pub const WINDOW: usize = 15;
/// A gap between two points longer than this breaks a trend and clears its window: 10 min.
pub const GAP_MS: u64 = 600_000;
/// The fewest values that get percentiles.
pub const PERCENTILE_MIN_N: usize = 100;
/// The row over every size.
pub const ALL_SIZES: &str = "All sizes";
/// The size bins ([`size_bin`]).
pub const SIZE_BINS: [&str; 3] = ["<20 kB", "20–300 kB", ">300 kB"];
/// The transactions bins ([`tx_bin`]), perf.zfnd.org's "Transactions" group.
pub const TX_BINS: [&str; 4] = ["coinbase only", "2–10", "11–100", "over 100"];

/// Python's `statistics.median`: the middle value, or the mean of the two middle values.
pub fn median(values: &[f64]) -> Option<f64> {
    median_of_sorted(&sorted(values))
}

/// Python's `statistics.fmean`: the sum over the count.
pub fn mean(values: &[f64]) -> Option<f64> {
    // Cast: a slice is far shorter than 2^53, so its length is exact as an f64.
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

/// `report.percentile`: linear interpolation between the closest ranks of sorted values
/// (Hyndman-Fan type 7), at `fraction` in [0, 1].
fn percentile(sorted: &[f64], fraction: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    // Cast: a slice is far shorter than 2^53, so `last` is exact as an f64.
    let index = last as f64 * fraction.clamp(0.0, 1.0);
    // Casts: `index` is in [0, last], so its floor and ceiling are indexes of `sorted`.
    let low = *sorted.get(index.floor() as usize)?;
    let high = *sorted.get(index.ceil() as usize)?;
    Some(low + (high - low) * (index - index.floor()))
}

/// The count, mean, median, half-sample mode and, from 100 values on, the 95th and 99th
/// percentiles (`dashboard.distribution`).
pub fn distribution(values: &[f64]) -> Distribution {
    let sorted = sorted(values);
    let tail = |fraction| {
        (sorted.len() >= PERCENTILE_MIN_N)
            .then(|| percentile(&sorted, fraction))
            .flatten()
    };
    Distribution {
        n: sorted.len(),
        mean: mean(values),
        median: median_of_sorted(&sorted),
        mode: hsm_of_sorted(&sorted),
        p95: tail(0.95),
        p99: tail(0.99),
    }
}

/// The trailing medians of [`WINDOW`] points of one node's `(at_ms, value)` series, ordered by
/// time. A gap over [`GAP_MS`] adds a break row (`None`) at the later point and clears the
/// window.
pub fn rolling_medians(points: &[(u64, f64)]) -> Vec<(u64, Option<f64>)> {
    rolling(points, median)
}

/// [`rolling_medians`] with the mean.
pub fn rolling_means(points: &[(u64, f64)]) -> Vec<(u64, Option<f64>)> {
    rolling(points, mean)
}

/// `dashboard.glance_comparisons` for one comparator, over the `(baseline, comparator)`
/// values of each block that both have.
pub fn paired(pairs: &[(f64, f64)]) -> Paired {
    let ratios: Vec<f64> = pairs
        .iter()
        .filter(|(base, _)| *base != 0.0)
        .map(|(base, comp)| comp / base)
        .collect();
    let savings: Vec<f64> = pairs.iter().map(|(base, comp)| comp - base).collect();
    Paired {
        ratio: median(&ratios),
        n: ratios.len(),
        saving: median(&savings),
        saving_n: savings.len(),
    }
}

/// A [`Paired::ratio`] as perf.zfnd.org words it: "N× faster" from 1.1, "N× slower" to 1/1.1,
/// and "Within 10%" between.
pub fn comparison_text(ratio: Option<f64>) -> String {
    match ratio {
        None => "—".into(),
        Some(r) if r >= 1.1 => format!("{}× faster", ratio_text(Some(r))),
        Some(0.0) => "Slower (zero comparator latency)".into(),
        Some(r) if r <= 1.0 / 1.1 => format!("{}× slower", ratio_text(Some(1.0 / r))),
        Some(_) => "Within 10%".into(),
    }
}

/// A ratio as Python's `.2f` from 1 to under 10, and as its `.3g` otherwise: 10 → "10",
/// 13.7 → "13.7", 1000 → "1e+03", 0.5 → "0.5".
pub fn ratio_text(value: Option<f64>) -> String {
    match value {
        None => "—".into(),
        Some(v) if (1.0..10.0).contains(&v) => format!("{v:.2}"),
        Some(v) => general3(v),
    }
}

/// A [`Paired::saving`] as perf.zfnd.org words it: the baseline "Saves" or "Adds" that many ms.
pub fn saving_text(value: Option<f64>) -> String {
    let Some(v) = value else {
        return "Median difference unavailable".into();
    };
    let magnitude = v.abs();
    if magnitude < 0.05 {
        return "Median difference < 0.05 ms per block".into();
    }
    let amount = match magnitude {
        m if m < 1.0 => format!("{m:.2}"),
        m if m < 10.0 => format!("{m:.1}"),
        m => format!("{m:.0}"),
    };
    let verb = if v > 0.0 { "Saves" } else { "Adds" };
    format!("{verb} {amount} ms per block")
}

/// A block's size bin, by its serialized size in bytes.
pub fn size_bin(size: u32) -> &'static str {
    match size {
        0..20_000 => SIZE_BINS[0],
        20_000..=300_000 => SIZE_BINS[1],
        _ => SIZE_BINS[2],
    }
}

/// A block's transactions bin, by its transaction count with the coinbase (`nTx`).
pub fn tx_bin(tx_count: u32) -> &'static str {
    match tx_count {
        1 => TX_BINS[0],
        // 0 too, as zebra-perf-stats' `workload.labels` has it, though a block has a coinbase.
        0 | 2..=10 => TX_BINS[1],
        11..=100 => TX_BINS[2],
        _ => TX_BINS[3],
    }
}

/// The mean of a pair's lag differences with its 95 % interval; `None` below 2 values.
pub fn mean_diff(diffs: &[f64]) -> Option<MeanDiff> {
    let mean = mean(diffs).filter(|_| diffs.len() >= 2)?;
    // Cast: a slice is far shorter than 2^53, so its length is exact as an f64.
    let n = diffs.len() as f64;
    let variance = diffs.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let half = 1.96 * (variance / n).sqrt();
    Some(MeanDiff {
        n: diffs.len(),
        mean,
        lo: mean - half,
        hi: mean + half,
    })
}

/// The shares of a node's lags at 0, 1, 2, and 3 or more ticks, over `(lag_ms, tick_ms)` of
/// its records; a record without a tick is skipped. `None` without a lag.
pub fn lag_shares(lags: impl IntoIterator<Item = (u32, u32)>) -> Option<[f64; 4]> {
    let mut counts = [0_u64; 4];
    for (lag, tick) in lags {
        if let Some(ticks) = lag.checked_div(tick) {
            // Cast: at most 3, so it fits any usize.
            counts[ticks.min(3) as usize] += 1;
        }
    }
    let total: u64 = counts.iter().sum();
    // Casts: the counts are at most a slice's length, far below 2^53, so exact as f64s.
    (total > 0).then(|| counts.map(|count| count as f64 / total as f64))
}

/// perf's arrival headline (docs/PERF.md, "Figures"): how much sooner on average the baseline
/// shows a block than a comparator (`diff` is the comparator's lag less the baseline's), with
/// its 95 % interval, once `min_n` blocks have both lags.
pub fn arrival_text(diff: Option<&MeanDiff>, min_n: usize) -> String {
    let count = |n: usize| thousands(u64::try_from(n).unwrap_or(u64::MAX));
    let n = diff.map_or(0, |d| d.n);
    let Some(d) = diff.filter(|_| n >= min_n) else {
        return format!("Needs {} blocks ({} so far)", count(min_n), count(n));
    };
    if d.lo <= 0.0 && d.hi >= 0.0 {
        let (lo, hi, n) = (d.lo, d.hi, count(n));
        return format!("No clear difference ({lo:.0} to {hi:.0} ms, {n} blocks)");
    }
    // Finite: `as` saturates, and the rounded magnitude is not negative.
    let ms = |v: f64| thousands(v.abs().round() as u64);
    let (word, near, far) = if d.mean > 0.0 {
        ("sooner", d.lo, d.hi)
    } else {
        ("later", d.hi, d.lo)
    };
    let (mean, near, far, n) = (ms(d.mean), ms(near), ms(far), count(n));
    format!("{mean} ms {word} on average (95 % interval {near}–{far} ms, {n} blocks)")
}

fn sorted(values: &[f64]) -> Vec<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted
}

fn median_of_sorted(sorted: &[f64]) -> Option<f64> {
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        return sorted.get(mid).copied();
    }
    Some((sorted.get(mid.checked_sub(1)?)? + sorted.get(mid)?) / 2.0)
}

/// The half-sample mode, a robust typical value: the sorted values' densest half (the first
/// on ties) is kept until 3 values or fewer remain. Of 3, it is the mean of the closer pair,
/// or the middle one on a tie; of fewer, their mean.
fn hsm_of_sorted(sorted: &[f64]) -> Option<f64> {
    let mut xs = sorted;
    while xs.len() > 3 {
        let half = xs.len().div_ceil(2);
        let width = |start: usize| xs[start + half - 1] - xs[start];
        let start =
            (1..=xs.len() - half).fold(0, |best, i| if width(i) < width(best) { i } else { best });
        xs = &xs[start..start + half];
    }
    match *xs {
        [a, b, c] if b - a < c - b => Some((a + b) / 2.0),
        [a, b, c] if c - b < b - a => Some((b + c) / 2.0),
        [_, b, _] => Some(b),
        _ => mean(xs),
    }
}

fn rolling(points: &[(u64, f64)], stat: fn(&[f64]) -> Option<f64>) -> Vec<(u64, Option<f64>)> {
    let mut window = VecDeque::with_capacity(WINDOW);
    let mut trend: Vec<(u64, Option<f64>)> = Vec::with_capacity(points.len());
    for &(at, value) in points {
        // The last row is the previous point's, since a break row comes before its point's.
        if trend
            .last()
            .is_some_and(|&(last, _)| at.saturating_sub(last) > GAP_MS)
        {
            trend.push((at, None));
            window.clear();
        }
        if window.len() == WINDOW {
            window.pop_front();
        }
        window.push_back(value);
        trend.push((at, stat(window.make_contiguous())));
    }
    trend
}

/// Python's `format(v, ".3g")`, which Rust has no format for: 3 significant digits, fixed for
/// exponents from −4 to 2 and scientific otherwise, without trailing zeros.
fn general3(v: f64) -> String {
    let scientific = format!("{v:.2e}");
    let Some((mantissa, exp)) = scientific.split_once('e') else {
        // inf, -inf and NaN, which Python writes in lower case.
        return scientific.to_ascii_lowercase();
    };
    let exp: i32 = exp.parse().expect("LowerExp writes an integer exponent");
    if (-4..3).contains(&exp) {
        // Cast: `exp` is in -4..3, so 2 − exp is in 0..=6.
        trim_zeros(&format!("{v:.*}", (2 - exp) as usize)).to_owned()
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim_zeros(mantissa), exp.unsigned_abs())
    }
}

/// Digits without the trailing zeros of their fraction, nor a bare decimal point.
fn trim_zeros(digits: &str) -> &str {
    if digits.contains('.') {
        digits.trim_end_matches('0').trim_end_matches('.')
    } else {
        digits
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    const GOLDEN: &str = include_str!("../../../launcher-core/tests/fixtures/perf-golden.json");

    /// Whether `got` is `want`, a JSON number or null, to 1e-9.
    fn near(got: Option<f64>, want: &Value) -> bool {
        match (got, want.as_f64()) {
            (None, None) => want.is_null(),
            (Some(got), Some(want)) => (got - want).abs() <= 1e-9,
            _ => false,
        }
    }

    fn check_distribution(got: Distribution, want: &Value, what: &str) {
        assert_eq!(u64::try_from(got.n).ok(), want["n"].as_u64(), "{what} n");
        for (got, key) in [
            (got.mean, "mean_ms"),
            (got.median, "median_ms"),
            (got.mode, "mode_ms"),
            (got.p95, "p95_ms"),
            (got.p99, "p99_ms"),
        ] {
            assert!(
                near(got, &want[key]),
                "{what} {key}: {got:?}, want {}",
                want[key]
            );
        }
    }

    fn check_paired(got: Paired, want: &Value, what: &str) {
        assert!(
            near(got.ratio, &want["ratio"]),
            "{what}: {got:?}, want {want}"
        );
        assert!(
            near(got.saving, &want["saving_ms"]),
            "{what}: {got:?}, want {want}"
        );
        assert_eq!(u64::try_from(got.n).ok(), want["n"].as_u64(), "{what}");
        assert_eq!(
            u64::try_from(got.saving_n).ok(),
            want["saving_n"].as_u64(),
            "{what}"
        );
        assert_eq!(
            comparison_text(got.ratio),
            want["comparison_text"],
            "{what}"
        );
        assert_eq!(saving_text(got.saving), want["saving_text"], "{what}");
    }

    #[test]
    fn golden_fixture_matches_zebra_perf_stats() {
        let golden: Value =
            serde_json::from_str(GOLDEN).expect("the fixture is the JSON perf-golden.py writes");
        let column = |key: &str| -> Vec<f64> {
            let values = golden["blocks"][key]
                .as_array()
                .expect("each block column is an array");
            values
                .iter()
                .map(|v| v.as_f64().expect("block values are numbers"))
                .collect()
        };
        let whole = |key: &str| -> Vec<u32> {
            let values = golden["blocks"][key]
                .as_array()
                .expect("each block column is an array");
            let whole = |v: &Value| v.as_u64().and_then(|v| u32::try_from(v).ok());
            values
                .iter()
                .map(|v| whole(v).expect("sizes and counts are u32s"))
                .collect()
        };
        let at = golden["blocks"]["at"]
            .as_array()
            .expect("each block column is an array");
        let at: Vec<u64> = at
            .iter()
            .map(|v| v.as_u64().expect("times are whole ms"))
            .collect();
        let (size, tx, base, comp) = (whole("size"), whole("tx"), column("base"), column("comp"));
        assert_eq!(at.len(), 3_000);

        let rows = |bin: &dyn Fn(usize) -> bool| -> Vec<(f64, f64)> {
            (0..at.len())
                .filter(|&i| bin(i))
                .map(|i| (base[i], comp[i]))
                .collect()
        };
        let by_size = golden["by_size"].as_object().expect("by_size is an object");
        assert_eq!(by_size.len(), 1 + SIZE_BINS.len());
        for (label, want) in by_size {
            let label = label.as_str();
            let pairs = rows(&|i| label == ALL_SIZES || size_bin(size[i]) == label);
            let (b, c): (Vec<f64>, Vec<f64>) = pairs.iter().copied().unzip();
            check_distribution(distribution(&b), &want["base"], label);
            check_distribution(distribution(&c), &want["comp"], label);
            check_paired(paired(&pairs), &want["paired"], label);
        }
        let by_tx = golden["by_tx"].as_object().expect("by_tx is an object");
        assert_eq!(by_tx.len(), TX_BINS.len());
        for (label, want) in by_tx {
            let label = label.as_str();
            check_paired(paired(&rows(&|i| tx_bin(tx[i]) == label)), want, label);
        }

        let series = |values: &[f64]| {
            at.iter()
                .copied()
                .zip(values.iter().copied())
                .collect::<Vec<_>>()
        };
        let (b, c) = (
            rolling_medians(&series(&base)),
            rolling_medians(&series(&comp)),
        );
        let trend = golden["trend"].as_array().expect("the trend is an array");
        assert_eq!((b.len(), c.len()), (trend.len(), trend.len()));
        assert!(
            trend.iter().filter(|row| row[1].is_null()).count() >= 3,
            "the fixture has breaks"
        );
        for ((b, c), want) in b.iter().zip(&c).zip(trend) {
            assert_eq!((Some(b.0), Some(c.0)), (want[0].as_u64(), want[0].as_u64()));
            assert!(
                near(b.1, &want[1]) && near(c.1, &want[2]),
                "{b:?} {c:?}, want {want}"
            );
        }

        type Text = fn(Option<f64>) -> String;
        let texts: [(&str, Text); 3] = [
            ("ratio_text", ratio_text),
            ("comparison_text", comparison_text),
            ("saving_text", saving_text),
        ];
        for (key, text) in texts {
            let rows = golden[key].as_array().expect("each text sweep is an array");
            // perf-golden.py's sweeps: 48 edges, 71 powers of ten and 100 ties, and the 217 of
            // them that are not zero negated.
            assert_eq!(rows.len(), 436, "{key}");
            for row in rows {
                let v: f64 = row[0]
                    .as_str()
                    .and_then(|v| v.parse().ok())
                    .expect("the sweeps hold Python's repr of a float, which Rust parses");
                assert_eq!(text(Some(v)), row[1], "{key}({v:e})");
            }
        }
    }

    #[test]
    fn perf_zfnd_org_vectors() {
        let mode = distribution(&[10.0, 12.0, 13.0, 50.0, 90.0, 95.0, 300.0]).mode;
        assert_eq!(mode, Some(12.5));
        let d = distribution(&[1.0, 2.0, 2.0, 2.0, 10.0]);
        assert_eq!(
            (d.n, d.median, d.mode, d.p95, d.p99),
            (5, Some(2.0), Some(2.0), None, None)
        );
        assert!((d.mean.expect("five values have a mean") - 3.4).abs() < 1e-12);
        assert_eq!(
            distribution(&[]),
            Distribution {
                n: 0,
                mean: None,
                median: None,
                mode: None,
                p95: None,
                p99: None
            }
        );

        let ranks = |n: u32| (1..=n).map(f64::from).collect::<Vec<_>>();
        assert_eq!(distribution(&ranks(99)).p95, None);
        let d = distribution(&ranks(100));
        assert!((d.p95.expect("100 values have a p95") - 95.05).abs() < 1e-9);
        assert!((d.p99.expect("100 values have a p99") - 99.01).abs() < 1e-9);

        for (ratio, want) in [
            (Some(13.7), "13.7× faster"),
            (Some(1.1), "1.10× faster"),
            (Some(1.099), "Within 10%"),
            (Some(1.05), "Within 10%"),
            (Some(1.0), "Within 10%"),
            (Some(0.92), "Within 10%"),
            (Some(1.0 / 1.1), "1.10× slower"),
            (Some(0.8), "1.25× slower"),
            (Some(0.0), "Slower (zero comparator latency)"),
            (None, "—"),
        ] {
            assert_eq!(comparison_text(ratio), want, "{ratio:?}");
        }
        for (v, want) in [
            (10.0, "10"),
            (13.7, "13.7"),
            (1000.0, "1e+03"),
            (0.5, "0.5"),
            (2.345, "2.35"),
        ] {
            assert_eq!(ratio_text(Some(v)), want);
        }
        assert_eq!(ratio_text(None), "—");
        assert_eq!(saving_text(None), "Median difference unavailable");
        for (v, want) in [
            (0.0, "Median difference < 0.05 ms per block"),
            (0.049, "Median difference < 0.05 ms per block"),
            (-0.049, "Median difference < 0.05 ms per block"),
            (0.05, "Saves 0.05 ms per block"),
            (-0.05, "Adds 0.05 ms per block"),
            (0.12, "Saves 0.12 ms per block"),
            (-0.12, "Adds 0.12 ms per block"),
            (1.4, "Saves 1.4 ms per block"),
            (-1.4, "Adds 1.4 ms per block"),
            (113.0, "Saves 113 ms per block"),
            (-113.0, "Adds 113 ms per block"),
        ] {
            assert_eq!(saving_text(Some(v)), want, "{v}");
        }

        let base = [1.0, 100.0, 101.0, 0.0];
        let pairs: Vec<_> = base.into_iter().zip([2.0, 200.0, 202.0, 999.0]).collect();
        let want = Paired {
            ratio: Some(2.0),
            n: 3,
            saving: Some(100.5),
            saving_n: 4,
        };
        assert_eq!(paired(&pairs), want);
        let zero: Vec<_> = pairs.iter().map(|&(_, comp)| (0.0, comp)).collect();
        assert_eq!(
            paired(&zero),
            Paired {
                ratio: None,
                n: 0,
                saving: Some(201.0),
                saving_n: 4
            }
        );

        for (size, want) in [
            (0, "<20 kB"),
            (19_999, "<20 kB"),
            (20_000, "20–300 kB"),
            (300_000, "20–300 kB"),
            (300_001, ">300 kB"),
        ] {
            assert_eq!(size_bin(size), want, "{size}");
        }
        for (tx, want) in [
            (1, "coinbase only"),
            (2, "2–10"),
            (10, "2–10"),
            (11, "11–100"),
            (100, "11–100"),
            (101, "over 100"),
        ] {
            assert_eq!(tx_bin(tx), want, "{tx}");
        }
    }

    /// `test_rolling_medians_limit_window_and_break_long_gaps`, one series at a time.
    #[test]
    fn rolling_medians_limit_the_window_and_break_long_gaps() {
        let mut a: Vec<(u64, f64)> = (0..17_u32)
            .map(|i| (u64::from(i) * 60_000, f64::from(i + 1)))
            .collect();
        let mut b: Vec<(u64, f64)> = a.iter().map(|&(at, v)| (at, 2.0 * v)).collect();
        let (ta, tb) = (rolling_medians(&a), rolling_medians(&b));
        assert_eq!((ta[0], tb[0]), ((0, Some(1.0)), (0, Some(2.0))));
        assert_eq!((ta[1], tb[1]), ((60_000, Some(1.5)), (60_000, Some(3.0))));
        assert_eq!((ta[14].1, tb[14].1), (Some(8.0), Some(16.0)));
        assert_eq!((ta[15].1, tb[15].1), (Some(9.0), Some(18.0)));
        for (gap, va) in [(600_000, 100.0), (600_001, 200.0)] {
            let at = a.last().expect("17 points").0 + gap;
            a.push((at, va));
            b.push((at, 2.0 * va));
        }
        let (ta, tb) = (rolling_medians(&a), rolling_medians(&b));
        let end = a.last().expect("19 points").0;
        assert_eq!((ta.len(), tb.len()), (a.len() + 1, b.len() + 1));
        assert_eq!(
            (ta[ta.len() - 3].1, tb[tb.len() - 3].1),
            (Some(11.0), Some(22.0))
        );
        assert_eq!(&ta[ta.len() - 2..], [(end, None), (end, Some(200.0))]);
        assert_eq!(&tb[tb.len() - 2..], [(end, None), (end, Some(400.0))]);
        assert!(rolling_medians(&[]).is_empty());

        let means = rolling_means(&[(0, 1.0), (1, 2.0), (2, 6.0), (600_003, 4.0)]);
        assert_eq!(
            means,
            [
                (0, Some(1.0)),
                (1, Some(1.5)),
                (2, Some(3.0)),
                (600_003, None),
                (600_003, Some(4.0))
            ]
        );
        let long: Vec<(u64, f64)> = (0..20_u32).map(|i| (u64::from(i), f64::from(i))).collect();
        // The last 15 of 0..20 are 5..=19, whose mean is 12.
        assert_eq!(rolling_means(&long).last(), Some(&(19, Some(12.0))));
    }

    #[test]
    fn mean_diff_and_lag_shares_match_hand_computed_vectors() {
        // Mean 5; the squared deviations sum to 32, so s² = 32/7 and s/√8 = √(4/7) =
        // 0.7559289…, and 1.96 times that is 1.4816207….
        let d = mean_diff(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0]).expect("8 values");
        assert_eq!((d.n, d.mean), (8, 5.0));
        assert!((d.lo - 3.518_379_265_803_829).abs() < 1e-9, "{d:?}");
        assert!((d.hi - 6.481_620_734_196_171).abs() < 1e-9, "{d:?}");
        assert_eq!(mean_diff(&[3.0]), None);
        assert_eq!(mean_diff(&[]), None);

        // 2 records at each of 0, 1, 2 and 3 or more ticks, one of them on a 250 ms grid,
        // and a record without a tick, which is skipped.
        let lags = [
            (0, 1000),
            (0, 1000),
            (1000, 1000),
            (250, 250),
            (2000, 1000),
            (500, 250),
            (3000, 1000),
            (9000, 1000),
            (0, 0),
        ];
        assert_eq!(lag_shares(lags), Some([0.25; 4]));
        assert_eq!(
            lag_shares([(1000, 1000), (0, 1000), (1000, 1000), (1000, 1000)]),
            Some([0.25, 0.75, 0.0, 0.0])
        );
        assert_eq!(lag_shares([]), None);
    }

    /// The arrival headline waits for its blocks, says when the interval spans 0, and reads
    /// "later" when the baseline shows blocks after the comparator.
    #[test]
    fn the_arrival_text_needs_its_blocks_and_a_clear_difference() {
        let diff = |n, mean, lo, hi| MeanDiff { n, mean, lo, hi };
        assert_eq!(arrival_text(None, 100), "Needs 100 blocks (0 so far)");
        let few = diff(99, 240.0, 200.0, 280.0);
        assert_eq!(
            arrival_text(Some(&few), 100),
            "Needs 100 blocks (99 so far)"
        );
        let unclear = diff(1_500, 4.0, -6.4, 14.4);
        assert_eq!(
            arrival_text(Some(&unclear), 100),
            "No clear difference (-6 to 14 ms, 1,500 blocks)"
        );
        let later = diff(20, -1_500.0, -1_750.0, -1_250.0);
        assert_eq!(
            arrival_text(Some(&later), 20),
            "1,500 ms later on average (95 % interval 1,250–1,750 ms, 20 blocks)"
        );
    }
}
