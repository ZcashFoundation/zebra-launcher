//! The Alerts task's perf over fake-zebrads on Mainnet, on the harness of `tests/alerts.rs`
//! (`support/alerts.rs`): with perf on, its probe set probes the synced nodes and never a
//! syncing one, and each record finalized reaches the network's Performance page.

use std::{sync::Arc, time::Duration};

use launcher_core::{alerts::digest::arrival_text, perf::summary::page_since};
use launcher_types::{Network, NodeId, perf::Point, status::StatusDoc};
use serde_json::Value;

#[path = "support/helpers.rs"]
mod support;
use support::within_limit;

#[path = "support/alerts.rs"]
mod harness;
use harness::{
    ALERT_WITHIN, Fake, H, PERF, Perf, call_counts, count, fake, leak, served_status, start_with,
};

#[path = "../src/bin/fake/chain.rs"]
mod chain;

/// With perf on, the probe set takes the two synced nodes, whose plan then measures: they are
/// probed and asked `getblock`. The syncing node never enters it, and gets neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_probes_the_synced_nodes_and_never_a_syncing_one() {
    let synced = fake("start=3551204,rate=1");
    let syncing = fake("start=3549204,rate=1,headers_ahead=2000,ready_at=3600000");
    let zeal = start_with(&[synced, synced, syncing], Some(PERF)).await;
    let probed = |counts: &Value| {
        count(counts, "getbestblockheightandhash") > 0 && count(counts, "getblock") > 0
    };
    within_limit(ALERT_WITHIN, "the synced nodes are probed", async {
        while !(probed(&call_counts(&zeal.nodes[0]).await)
            && probed(&call_counts(&zeal.nodes[1]).await))
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let counts = call_counts(&zeal.nodes[2]).await;
    assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
    assert_eq!(count(&counts, "getblock"), 0, "{counts}");
    assert!(count(&counts, "getblockchaininfo") > 10, "{counts}");
}

/// DESIGN-PERF §9's integration: three synced fakes on one schedule, a block every 3 s, and a
/// syncing one, on a 250 ms grid with no warm-up, for 2 minutes. B shows each block 1,500 ms
/// late, C answers `getblock` 20 ms slowly and stalls after a minute. The first node, the
/// baseline, reads about 1,500 ms sooner than B and some times faster than C, C misses blocks,
/// A's `getblock` times go on past C's stall, the syncing node is never probed, and `/status`
/// has `perf` and `day`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_figures_compare_the_synced_nodes_with_the_baseline() {
    let epoch = chain::schedule_clock().as_millis();
    let schedule = format!("start={H},rate=0.33333333,epoch_ms={epoch}");
    let a = fake(leak(schedule.clone()));
    let b = fake(leak(format!("{schedule},lag_ms=1500")));
    let c = Fake {
        getblock_ms: 20,
        ..a
    };
    let d = fake("start=3549204,rate=1,headers_ahead=2000,ready_at=3600000");
    let perf = Perf {
        tick: Duration::from_millis(250),
        warmup: 0,
        close: 20,
        min_n: 20,
        m3_cadence: true,
        ..PERF
    };
    let zeal = start_with(&[a, b, c, d], Some(perf)).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    // At the next block, so its tip never steps back to a stall below it.
    let tip = zeal.nodes[2].stats.borrow().as_ref().map(|s| s.height + 1);
    zeal.control(2, &format!("stall_at={}", tip.expect("C answers")));
    tokio::time::sleep(Duration::from_secs(60)).await;

    let doc = zeal.status.borrow().clone();
    let net = &doc.networks[0];
    let perf = net.perf.as_ref().expect("Mainnet is measured");
    let [a, b, c, d] = [0, 1, 2, 3].map(|i| zeal.nodes[i].id.clone());
    assert!(perf.measuring, "{perf:?}");
    assert_eq!(perf.baseline.as_ref(), Some(&a), "the first zebrad node");
    let lag = perf.comparisons[&b].lag_diff_ms.expect("lags of both");
    assert!(lag.n >= 20, "{lag:?}");
    assert!((1_250.0..=1_750.0).contains(&lag.mean), "{lag:?}");
    let ratio = perf.comparisons[&c].getblock.ratio;
    assert!(
        ratio.is_some_and(|r| r >= 1.1),
        "{:?}",
        perf.comparisons[&c]
    );
    assert!(perf.nodes[&c].missing > 0, "{:?}", perf.nodes[&c]);
    // C left the probe set: the common block set no longer waits for its times.
    let (a_n, c_seen) = (perf.nodes[&a].getblock_ms.n, perf.nodes[&c].seen);
    assert!(a_n > c_seen, "A has {a_n} times, C saw {c_seen}");
    assert!(!perf.nodes.contains_key(&d));
    let digest =
        launcher_core::alerts::digest::build(&doc, &Default::default(), &Default::default());
    let line = (digest.detail.as_deref().unwrap_or_default().lines())
        .find(|line| line.starts_with("Mainnet perf: "))
        .map(str::to_owned)
        .expect("a perf line");
    assert!(
        line.contains(&format!("{a} vs {b}: 1,")) && line.contains(" ms sooner on average"),
        "{line}"
    );
    assert!(
        line.contains(&format!("{a} vs {c}: ")) && line.contains("× faster"),
        "{line}"
    );
    println!(
        "{line}\nA vs B {lag:?}; C {:?}; C missed {}",
        perf.comparisons[&c], perf.nodes[&c].missing
    );
    let counts = call_counts(&zeal.nodes[3]).await;
    assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
    assert_eq!(count(&counts, "getblock"), 0, "{counts}");

    let served = served_status(&zeal).await;
    assert!(served["networks"][0]["perf"].is_object(), "{served}");
    let nodes = served["nodes"].as_array().expect("nodes");
    assert!(nodes.iter().all(|n| n.get("day").is_some()), "{served}");
    // The page has the records finalized (maybe one more since the document was read), with
    // A's and B's lags, ordered by time.
    let pages = zeal.pages.borrow().clone();
    let page = page_since(&pages, Network::Mainnet, None).expect("Mainnet's page");
    let summary = &page.summary;
    assert!(
        summary.seq >= perf.seq && summary.baseline == perf.baseline,
        "{summary:?}"
    );
    let points = &page.points;
    assert!(points.len() >= 20, "{} points", points.len());
    assert!(points.is_sorted_by_key(|p| p.at_ms), "{points:?}");
    let lags = |id: &NodeId| {
        let at = page.ids.iter().position(|n| n == id).expect("a node");
        let lag = |p: &&Point| p.nodes[at].and_then(|n| n[0]).is_some();
        points.iter().filter(lag).count()
    };
    assert!(lags(&a) >= 20 && lags(&b) >= 20, "{points:?}");
    let diff = summary.comparisons[&b].lag_diff_ms;
    let arrival = arrival_text(diff.as_ref(), summary.min_n);
    assert_eq!(page.headline[&b].arrival, arrival);
    let newest = points.iter().map(|p| p.seq).max();
    let since = page_since(&pages, Network::Mainnet, newest).expect("Mainnet's page");
    assert!(since.points.is_empty(), "{:?}", since.points);
    assert!(page_since(&pages, Network::Testnet, None).is_none());
    within_limit(ALERT_WITHIN, "A's ready window", async {
        let mut status = zeal.status.clone();
        let ready = |doc: &Arc<StatusDoc>| doc.nodes[0].day.is_some_and(|d| d.window.secs > 0);
        status.wait_for(ready).await.expect("the task runs");
    })
    .await;
}

/// R2 review: a node whose probes kept failing stayed measured, so no record had a `getblock`
/// time of every node measured, and the other nodes' figures stayed empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_whose_probes_keep_failing_is_not_measured() {
    let epoch = chain::schedule_clock().as_millis();
    let a = fake(leak(format!("start={H},rate=0.5,epoch_ms={epoch}")));
    let failing = Fake {
        mode: "probe-failing",
        ..a
    };
    let perf = Perf {
        tick: Duration::from_millis(250),
        warmup: 0,
        close: 5,
        min_n: 1,
        ..PERF
    };
    let zeal = start_with(&[a, a, failing], Some(perf)).await;
    let id = zeal.nodes[0].id.clone();
    let mut status = zeal.status.clone();
    let times = move |doc: &StatusDoc| {
        let perf = doc.networks[0].perf.as_ref();
        perf.and_then(|p| Some(p.nodes.get(&id)?.getblock_ms.n))
            .unwrap_or(0)
    };
    within_limit(Duration::from_secs(60), "A's first getblock times", async {
        let some = |doc: &Arc<StatusDoc>| times(doc) > 0;
        status.wait_for(some).await.expect("the task runs");
    })
    .await;
    // C's 60 good probes take 15 s, and its next 6 failures, backing off, about 16 s.
    tokio::time::sleep(Duration::from_secs(40)).await;
    let before = times(&zeal.status.borrow());
    within_limit(
        Duration::from_secs(30),
        "A's getblock times after C failed",
        async {
            let more = |doc: &Arc<StatusDoc>| times(doc) > before;
            status.wait_for(more).await.expect("the task runs");
        },
    )
    .await;
}

/// R2 review: a node without `getbestblockheightandhash` counted as the second node of the
/// probe set, so the network was measured, and probed, with nothing to compare.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_without_the_probe_method_is_not_a_second_node() {
    let epoch = chain::schedule_clock().as_millis();
    let a = fake(leak(format!("start={H},rate=0.5,epoch_ms={epoch}")));
    let absent = Fake {
        mode: "probe-absent",
        ..a
    };
    let perf = Perf {
        tick: Duration::from_millis(250),
        warmup: 0,
        close: 5,
        min_n: 1,
        ..PERF
    };
    let zeal = start_with(&[a, absent], Some(perf)).await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    let doc = zeal.status.borrow().clone();
    let measuring = doc.networks[0].perf.as_ref().is_some_and(|p| p.measuring);
    assert!(!measuring, "{:?}", doc.networks[0].perf);
    let calls = count(
        &call_counts(&zeal.nodes[0]).await,
        "getbestblockheightandhash",
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    let later = count(
        &call_counts(&zeal.nodes[0]).await,
        "getbestblockheightandhash",
    );
    assert_eq!(calls, later, "A is not probed");
}

/// With perf off in the settings no node is probed or asked `getblock`, and a synced node gets
/// M3's requests (`tests/footprint.rs`): 12 a minute, and one more of each of the 7 kinds on
/// the window's edges.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_off_probes_nothing_and_keeps_m3s_requests() {
    let synced = fake("start=3551204");
    let perf = Perf {
        enabled: false,
        m3_cadence: true,
        ..PERF
    };
    let zeal = start_with(&[synced, synced, synced], Some(perf)).await;
    let total = |counts: &Value| -> u64 {
        let calls = counts.as_object().expect("counts by method").iter();
        calls
            .filter(|(m, _)| *m != "fakegetcallcounts")
            .filter_map(|(_, n)| n.as_u64())
            .sum()
    };
    let before = total(&call_counts(&zeal.nodes[0]).await);
    tokio::time::sleep(Duration::from_secs(60)).await;
    for node in &zeal.nodes {
        let counts = call_counts(node).await;
        assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
        assert_eq!(count(&counts, "getblock"), 0, "{counts}");
    }
    let minute = total(&call_counts(&zeal.nodes[0]).await) - before;
    assert!(minute <= 12 + 7, "{minute} requests in a minute");
    assert!(zeal.status.borrow().networks[0].perf.is_none());
}

/// DESIGN-PERF §8's request counts on the real 1 s grid for 3 minutes: 60 ± 2 probes a minute
/// to each synced node and exactly one `getblock` per block it showed, and none to a syncing
/// one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs for minutes: see docs/PERF.md, Testing"]
async fn the_real_grid_probes_60_times_a_minute_and_getblock_once_a_block() {
    let synced = fake("start=3551204,rate=0.33333333");
    let syncing = fake("start=3549204,rate=1,headers_ahead=2000,ready_at=3600000");
    let perf = Perf {
        warmup: 0,
        m3_cadence: true,
        ..PERF
    };
    let zeal = start_with(&[synced, synced, syncing], Some(perf)).await;
    let probed = |counts: &Value| count(counts, "getblock") > 0;
    within_limit(ALERT_WITHIN, "the synced nodes are probed", async {
        while !(probed(&call_counts(&zeal.nodes[0]).await)
            && probed(&call_counts(&zeal.nodes[1]).await))
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    let tip = |i: usize| {
        zeal.nodes[i]
            .stats
            .borrow()
            .as_ref()
            .map_or(0, |s| s.height)
    };
    let before: Vec<(Value, u64)> = vec![
        (call_counts(&zeal.nodes[0]).await, tip(0)),
        (call_counts(&zeal.nodes[1]).await, tip(1)),
    ];
    tokio::time::sleep(Duration::from_secs(180)).await;
    for (i, (counts, height)) in before.iter().enumerate() {
        let now = call_counts(&zeal.nodes[i]).await;
        let probes =
            count(&now, "getbestblockheightandhash") - count(counts, "getbestblockheightandhash");
        assert!(
            (174..=186).contains(&probes),
            "node {i}: {probes} probes in 3 minutes"
        );
        let blocks = tip(i) - height;
        let getblocks = count(&now, "getblock") - count(counts, "getblock");
        assert!(
            blocks.abs_diff(getblocks) <= 1,
            "node {i}: {getblocks} getblock for {blocks} blocks"
        );
        println!(
            "node {i}: {probes} probes, {getblocks} getblock for {blocks} blocks in 3 minutes"
        );
    }
    let counts = call_counts(&zeal.nodes[2]).await;
    assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
    assert_eq!(count(&counts, "getblock"), 0, "{counts}");
}
