//! The daily digest (docs/ALERTS.md, "Digest"): one DIGEST alert built from the status document,
//! with the Recorder's rows for the last 24 h. Its text is a headline; its detail, which only
//! the webhook carries, has a line per network, split and node, and one for Zeal.

use std::collections::BTreeMap;

use launcher_types::{
    NodeId,
    alerts::{Alert, AlertKind},
    status::{NodeStatus, StatusDoc},
};

use super::rules::{dur, thousands, wire};
use crate::recorder::{Latest, Recent};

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
    for n in &doc.nodes {
        let restarts = n
            .restarts
            .saturating_sub(*restarts_before.get(&n.id).unwrap_or(&0));
        lines.push(node(n, latest.get(n.id.as_str()), restarts));
    }
    let z = &doc.zeal;
    let mut zeal = vec![format!("{} requests/min", thousands(z.requests_per_min))];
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
    // The last 24 h: the newest row less the one a day before it.
    let day = recent.and_then(|r| Some((r.now, r.day?)));
    parts.extend(day.and_then(|(now, day)| {
        let secs = now.t.checked_sub(day.t).filter(|&s| s > 0)?;
        // A day's seconds are far below 2^52: the cast is exact.
        let cores = (now.cpu_secs - day.cpu_secs) / secs as f64;
        (cores >= 0.0).then(|| format!("CPU {cores:.2} cores over 24 h"))
    }));
    let peak = n
        .lifetime
        .and_then(|l| l.peak_rss)
        .map(|p| format!(", peak {}", size(p)));
    let peak = peak.unwrap_or_default();
    parts.extend(n.now.map(|now| format!("RSS {}{peak}", size(now.rss))));
    parts.extend(n.data_bytes.map(|d| format!("data {}", size(d))));
    let written = day.and_then(|(now, day)| now.written.checked_sub(day.written));
    parts.extend(written.map(|w| format!("{} written in 24 h", size(w))));
    let restarts = count(restarts.try_into().unwrap_or(usize::MAX), "restart");
    parts.push(format!("{restarts} in 24 h"));
    format!("{}: {}", n.id, parts.join(" · "))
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
            "peer_set": {"in": 12, "out": 25, "out_top_group": 3, "reachable": false},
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
                                      "since": T - 7_200}]}],
            "nodes": [zebrad, zakura], "alerts": []
        }))
        .expect("a status document")
    }

    #[test]
    fn the_digest_has_a_line_per_network_split_and_node_and_one_for_zeal() {
        let row = |t: u64, cpu: f64, written: u64| Row {
            t,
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
             zebrad-a: running · tip 3,651,198 · 12 in / 25 out · book 4,839 · no inbound for 6 h · \
             synced in 4h31m · CPU 0.41 cores over 24 h · RSS 3.1 GB, peak 3.4 GB · data 268.0 GB · \
             12.0 GB written in 24 h · 2 restarts in 24 h\n\
             zakura-b: starting · tip ? · syncing · 3 restarts in 24 h\n\
             Zeal: 58 requests/min · CPU 0.004 cores · RSS 41 MB · webhook 1 pending, 2 dropped, \
             last sent 5m ago"
        );
    }
}
