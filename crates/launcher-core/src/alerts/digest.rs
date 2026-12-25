//! The daily digest (docs/ALERTS.md, "Digest"): one DIGEST alert built from the status document,
//! with the Recorder's rows for the last 24 h.

use std::collections::BTreeMap;

use launcher_types::{
    NodeId,
    alerts::{Alert, AlertKind},
    history::{self, Row},
    perf::MeanDiff,
    status::{NetworkStatus, NodeStatus, PerfComparison, PerfStatus, StatusDoc},
    thousands,
};

use super::rules::{dur, wire};
use crate::{
    perf::stats::comparison_text,
    recorder::{Latest, Recent},
};

/// The digest of `doc`, with each node's last 24 h from `latest` and its restarts since the
/// digest before (`restarts_before`, by node).
pub fn build(doc: &StatusDoc, latest: &Latest, restarts_before: &BTreeMap<NodeId, u32>) -> Alert {
    let (now, mut lines) = (doc.updated_at, Vec::new());
    let ago = |t: u64| dur(now.saturating_sub(t));
    for net in &doc.networks {
        let top = net
            .top
            .as_ref()
            .map_or("?".into(), |top| thousands(top.height));
        let stalled = [", chain stalled", ""][usize::from(!net.chain_stalled)];
        let herd = wire(&net.herd);
        lines.push(format!("{}: top {top}, herd {herd}{stalled}", net.network));
        for s in &net.splits {
            let (a, b, at) = (ids(&s.a), ids(&s.b), thousands(s.first_divergent.height));
            let since = s
                .since
                .map(|t| format!(" for {}", ago(t)))
                .unwrap_or_default();
            lines.push(format!(
                "{}: split {a} vs {b} from {at}{since}",
                net.network
            ));
        }
    }
    lines.extend(doc.networks.iter().filter_map(perf));
    for n in &doc.nodes {
        let restarts = n
            .restarts
            .saturating_sub(*restarts_before.get(&n.id).unwrap_or(&0));
        lines.push(node(n, latest.get(n.id.as_str()), restarts));
    }
    let z = &doc.zeal;
    let requests = z
        .requests_per_min
        .map(|n| format!("{} requests/min", thousands(n)));
    let mut zeal: Vec<_> = requests.into_iter().collect();
    zeal.extend(z.cpu_cores.map(|c| format!("CPU {c:.3} cores")));
    zeal.extend(z.rss.map(|rss| format!("RSS {}", size(rss))));
    zeal.push(z.webhook.as_ref().map_or("no webhook".into(), |w| {
        let last = w.last_ok_at.map(|t| format!(", last sent {} ago", ago(t)));
        let (pending, dropped) = (w.pending, w.dropped);
        format!(
            "webhook {pending} pending, {dropped} dropped{}",
            last.unwrap_or_default()
        )
    }));
    lines.push(format!("Zeal: {}", zeal.join(" · ")));
    let splits = doc.networks.iter().map(|n| n.splits.len()).sum();
    let (nodes, splits) = (
        count(doc.nodes.len(), "node"),
        count(splits, "active split"),
    );
    Alert {
        at: now,
        kind: AlertKind::Digest,
        network: None,
        node: None,
        text: format!("DIGEST: {nodes}, {splits}"),
        detail: Some(lines.join("\n")),
    }
}

/// A node's line; what is not known is left out.
fn node(n: &NodeStatus, recent: Option<&Recent>, restarts: u32) -> String {
    let tip = n.height.map_or("?".into(), thousands);
    let mut parts = vec![n.state.clone(), format!("tip {tip}")];
    parts.extend(match (n.peer_set, n.peers) {
        (Some(p), _) => Some(format!("{} in / {} out", p.inbound, p.outbound)),
        (None, peers) => peers.map(|p| format!("{p} peers")),
    });
    if let Some(b) = n.book {
        let book: u64 = [b.live, b.stale, b.pending, b.new, b.failed]
            .map(u64::from)
            .iter()
            .sum();
        parts.push(format!("book {}", thousands(book)));
    }
    if n.peer_set.and_then(|p| p.reachable) == Some(false) {
        parts.push("no inbound for 6 h".into());
    }
    parts.extend(
        n.sync
            .map(|s| match s.wall_secs.filter(|_| s.synced_at.is_some()) {
                Some(wall) => format!("synced in {}", dur(wall)),
                None => "syncing".into(),
            }),
    );
    // The last 24 h: the newest row less the one a day before it, when both measured it.
    let cores = recent.and_then(|r| r.cpu_cores(r.day));
    parts.extend(cores.map(|cores| format!("CPU {cores:.2} cores over 24 h")));
    let peak = n
        .lifetime
        .and_then(|l| l.peak_rss)
        .map(|p| format!(", peak {}", size(p)));
    let peak = peak.unwrap_or_default();
    parts.extend(n.now.map(|now| format!("RSS {}{peak}", size(now.rss))));
    parts.extend(n.data_bytes.map(|d| format!("data {}", size(d))));
    let measured = |row: &Row| history::io(row).is_some();
    let written = (recent.and_then(|r| Some((r.now, r.day?))))
        .filter(|(now, day)| measured(now) && measured(day))
        .and_then(|(now, day)| now.written.checked_sub(day.written));
    parts.extend(written.map(|w| format!("{} written in 24 h", size(w))));
    let restarts = count(restarts.try_into().unwrap_or(usize::MAX), "restart");
    parts.push(format!("{restarts} in 24 h"));
    format!("{}: {}", n.id, parts.join(" · "))
}

/// A network's perf line: each comparator against the baseline, by how much sooner the baseline
/// shows a block and by its `getblock` ratio; `None` without a comparison.
fn perf(net: &NetworkStatus) -> Option<String> {
    let perf = net.perf.as_ref()?;
    let base = perf.baseline.as_ref()?;
    let each = perf.comparisons.iter().map(|(id, c)| {
        let arrival = arrival_of(perf, id, c);
        let getblock = comparison_text(c.getblock.ratio);
        format!("{base} vs {id}: {arrival}, getblock {getblock}")
    });
    let each: Vec<String> = each.collect();
    (!each.is_empty()).then(|| format!("{} perf: {}", net.network, each.join("; ")))
}

/// What a comparison's arrival reads when it or its baseline mines: a Testnet miner shows its
/// own blocks at once, so it gets no lag (docs/PERF.md, "Records").
pub const MINES: &str = "mines: arrival not compared";

/// A comparator's arrival words against the baseline: [`MINES`] when either mines, else
/// [`arrival_text`].
pub fn arrival_of(perf: &PerfStatus, id: &NodeId, c: &PerfComparison) -> String {
    let mines = |id: &NodeId| perf.nodes.get(id).is_some_and(|node| node.mines);
    if mines(id) || perf.baseline.as_ref().is_some_and(mines) {
        return MINES.to_owned();
    }
    arrival_text(c.lag_diff_ms.as_ref(), perf.min_n)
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

/// Node ids, joined with commas.
fn ids(ids: &[NodeId]) -> String {
    ids.iter().map(NodeId::as_str).collect::<Vec<_>>().join(",")
}

/// Bytes to a tenth of a GB, or in whole MB below 1 GB: "3.1 GB", "41 MB".
fn size(bytes: u64) -> String {
    match bytes {
        // Shown to a tenth of a GB: the cast's rounding of a u64 never reaches it.
        1_000_000_000.. => format!("{:.1} GB", bytes as f64 / 1e9),
        _ => format!("{} MB", bytes / 1_000_000),
    }
}

/// "1 node", "3 nodes".
fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use launcher_types::history::Row;
    use serde_json::json;

    use super::*;

    const T: u64 = 1_765_195_210;

    fn id(name: &str) -> NodeId {
        NodeId::new(name).expect("a valid id")
    }

    /// A synced zebrad with peers and a day of rows, a syncing Zakura, and a split between them.
    fn doc() -> StatusDoc {
        let node = |id: &str, kind: &str, state: &str| {
            json!({"id": id, "name": id, "kind": kind, "program": {"from": "release", "tag": "v1"},
                   "network": "mainnet", "state": state, "pruned": false, "restarts": 3,
                   "stalled": false, "logs": {"warn": 0, "error": 0}})
        };
        let mut zebrad = node("zebrad-a", "zebrad", "running");
        let more = json!({"height": 3_651_198, "peers": 37, "data_bytes": 268_000_000_000_u64,
            "now": {"rss": 3_100_000_000_u64}, "lifetime": {"cpu_secs": 1.0, "read": 0, "written": 0,
            "up_secs": 1, "peak_rss": 3_400_000_000_u64},
            "sync": {"first_started_at": T - 90_000, "synced_at": T - 73_740, "wall_secs": 16_260},
            "peer_set": {"in": 12, "out": 25, "out_top_group": 3, "reachable": false,
                         "ping_stalled": 0},
            "book": {"live": 37, "stale": 300, "pending": 2, "new": 2_900, "failed": 1_600}});
        zebrad
            .as_object_mut()
            .expect("an object")
            .extend(more.as_object().expect("an object").clone());
        let mut zakura = node("zakura-b", "zakura", "starting");
        zakura["sync"] = json!({"first_started_at": T - 600});
        serde_json::from_value(json!({
            "zeal": {"version": "0.1.0", "mode": "headless", "name": "bench", "started_at": T - 600,
                     "cpu_cores": 0.004, "rss": 41_000_000, "requests_per_min": 58,
                     "webhook": {"pending": 1, "oldest_pending_at": T - 30, "last_ok_at": T - 300,
                                 "dropped": 2, "url_hash": "3f2a9c1b"}},
            "updated_at": T, "volumes": [],
            "networks": [{"network": "mainnet", "top": {"height": 3_651_200, "hash": "00ab"},
                          "herd": "split", "chain_stalled": false, "unreachable": false,
                          "splits": [{"a": ["zebrad-a"], "b": ["zakura-b"], "past_rollback": false,
                                      "last_common": {"height": 3_651_100, "hash": "00cd"},
                                      "first_divergent": {"height": 3_651_101, "a": "aa", "b": "bb"},
                                      "since": T - 7_200}],
                          "perf": perf()}],
            "nodes": [zebrad, zakura], "alerts": []
        }))
        .expect("a status document")
    }

    /// A day of perf records on Mainnet: zebrad-a, the baseline, against zakura-b.
    fn perf() -> serde_json::Value {
        let distribution = json!({"n": 0, "mean": null, "median": null, "mode": null,
                                  "p95": null, "p99": null});
        let node = json!({"seen": 1150, "untimed": 0, "missing": 0, "peers_median": 8.0,
            "lag": {"n": 1104, "mean_ms": 70.0, "shares": null}, "getblock_ms": distribution,
            "getblock_fail": {"errors": 0, "timeouts": 0, "skipped": 0},
            "probes": {"ok": 1, "errors": 0, "timeouts": 0, "mean_rtt_ms": null}});
        json!({"measuring": true, "tick_ms": 1000, "baseline": "zebrad-a", "seq": 1,
            "blocks": 1152, "common_n": 1098, "window": [T - 86_400, T],
            "busy_cores_median": null, "stale": 0, "split": 0, "dropped": 0, "min_n": 100,
            "nodes": {"zebrad-a": node.clone(), "zakura-b": node},
            "comparisons": {"zakura-b": {
                "lag_diff_ms": {"n": 1104, "mean": 240.4, "lo": 211.2, "hi": 269.6},
                "getblock": {"ratio": 1.31, "n": 1150, "saving_ms": 0.5, "saving_n": 1150}}}})
    }

    #[test]
    fn the_digest_has_a_line_per_network_split_and_node_and_one_for_zeal() {
        let row = |t: u64, cpu: f64, written: u64| Row {
            t,
            up: true,
            cpu_secs: cpu,
            written,
            ..Row::default()
        };
        let mut latest = Latest::default();
        let recent = Recent {
            now: row(T, 50_000.0, 900_000_000_000),
            min1: None,
            min10: None,
            day: Some(row(T - 86_400, 14_576.0, 888_000_000_000)),
            chain_since: 0,
        };
        latest.series.insert("zebrad-a".into(), recent);
        let before = BTreeMap::from([(id("zebrad-a"), 1)]);
        let digest = build(&doc(), &latest, &before);
        assert_eq!((digest.kind, digest.at), (AlertKind::Digest, T));
        assert_eq!(digest.text, "DIGEST: 2 nodes, 1 active split");
        assert_eq!(
            digest.detail.expect("the lines"),
            "Mainnet: top 3,651,200, herd split\n\
             Mainnet: split zebrad-a vs zakura-b from 3,651,101 for 2h00m\n\
             Mainnet perf: zebrad-a vs zakura-b: 240 ms sooner on average (95 % interval \
             211–270 ms, 1,104 blocks), getblock 1.31× faster\n\
             zebrad-a: running · tip 3,651,198 · 12 in / 25 out · book 4,839 · no inbound for 6 h · \
             synced in 4h31m · CPU 0.41 cores over 24 h · RSS 3.1 GB, peak 3.4 GB · data 268.0 GB · \
             12.0 GB written in 24 h · 2 restarts in 24 h\n\
             zakura-b: starting · tip ? · syncing · 3 restarts in 24 h\n\
             Zeal: 58 requests/min · CPU 0.004 cores · RSS 41 MB · webhook 1 pending, 2 dropped, \
             last sent 5m ago"
        );
    }

    /// A node under Rosetta, whose CPU-seconds never move, read "CPU 0.00 cores over 24 h", and
    /// one whose I/O counters the OS refused "0 MB written in 24 h" (sweep V15, 48a6af2f): its
    /// line now leaves out what its rows did not measure.
    #[test]
    fn a_nodes_line_leaves_out_what_its_rows_did_not_measure() {
        let row = |t: u64, cpu_unknown: bool, io_unknown: bool| Row {
            t,
            up: true,
            cpu_secs: 7.0,
            cpu_unknown,
            written: 888_000_000_000,
            io_unknown,
            ..Row::default()
        };
        let line = |cpu_unknown, io_unknown| {
            let recent = Recent {
                now: row(T, cpu_unknown, io_unknown),
                min1: None,
                min10: None,
                day: Some(row(T - 86_400, cpu_unknown, io_unknown)),
                chain_since: 0,
            };
            let latest = Latest {
                series: [("zebrad-a".into(), recent)].into(),
                ..Latest::default()
            };
            let digest = build(&doc(), &latest, &BTreeMap::new()).detail;
            let lines = digest.expect("the lines");
            let node = lines.lines().find(|l| l.starts_with("zebrad-a: "));
            node.expect("the node's line").to_owned()
        };
        let measured = line(false, false);
        assert!(
            measured.contains(" · CPU 0.00 cores over 24 h · "),
            "{measured}"
        );
        assert!(
            measured.contains(" · 0 MB written in 24 h · "),
            "{measured}"
        );
        let rosetta = line(true, false);
        assert!(!rosetta.contains("CPU"), "{rosetta}");
        assert!(rosetta.contains(" · 0 MB written in 24 h · "), "{rosetta}");
        let refused = line(false, true);
        assert!(
            refused.contains(" · CPU 0.00 cores over 24 h · "),
            "{refused}"
        );
        assert!(!refused.contains("written"), "{refused}");
    }

    /// Zeal's requests are left out of its line while no node's rate is known.
    #[test]
    fn zeals_line_leaves_out_requests_not_yet_known() {
        let mut doc = serde_json::to_value(doc()).expect("JSON");
        doc["zeal"]["requests_per_min"] = serde_json::Value::Null;
        let doc: StatusDoc = serde_json::from_value(doc).expect("a status document");
        let digest = build(&doc, &Latest::default(), &BTreeMap::new());
        let lines = digest.detail.expect("the lines");
        let zeal = lines.lines().last().expect("Zeal's line");
        assert!(zeal.starts_with("Zeal: CPU 0.004 cores · "), "{zeal}");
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
