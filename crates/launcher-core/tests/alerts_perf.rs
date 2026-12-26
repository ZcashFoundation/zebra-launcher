//! The Alerts task's perf over fake-zebrads on Mainnet, on the harness of `tests/alerts.rs`
//! (`support/alerts.rs`): with perf on, its probe set probes the synced nodes and never a
//! syncing one, and each record finalized reaches the network's Performance page.

use std::{sync::Arc, time::Duration};

use launcher_core::{
    alerts::digest::arrival_text,
    perf::{ProbeTip, summary::page_since},
    registry::NodeHandle,
};
use launcher_types::{
    Network, NodeId,
    perf::Point,
    status::{PerfNode, StatusDoc},
};
use serde_json::Value;

#[path = "support/helpers.rs"]
mod support;
use support::{within, within_limit};

#[path = "support/alerts.rs"]
mod harness;
use harness::{
    ALERT_WITHIN, Fake, H, Opts, PERF, Perf, Zeal, call_counts, count, fake, leak, served_status,
    start_opts, start_with,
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
/// syncing one, on a 250 ms grid with no warm-up. B shows each block 1,500 ms late, C answers
/// `getblock` 20 ms slowly and stalls once its first times are compared with A's. The first
/// node, the baseline, reads about 1,500 ms sooner than B and some times faster than C, C misses
/// blocks, A's `getblock` times go on past C's stall, the syncing node is never probed, and
/// `/status` has `perf` and `day`. Each phase lasts until the status document shows what it
/// checks, about 75 s in all, rather than a fixed minute each.
///
/// The blocks stay 3 s apart, not 1 s: a sighting is handled 15 s after it ([`Timing::settle`]),
/// which is when its record opens with the members of that moment, and C leaves the set 6
/// blocks behind the top. At a block a second C would leave before the record of the first
/// block it missed opens, and miss nothing.
///
/// [`Timing::settle`]: launcher_core::perf::tracker::Timing::settle
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_figures_compare_the_synced_nodes_with_the_baseline() {
    let started = chain::schedule_clock();
    let epoch = started.as_millis();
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
    let opts = Opts {
        perf: Some(perf),
        ready_minutes: true,
        ..Opts::default()
    };
    let zeal = start_opts(&[a, b, c, d], opts).await;
    let [a, b, c, d] = [0, 1, 2, 3].map(|i| zeal.nodes[i].id.clone());
    let figures = |doc: &StatusDoc| doc.networks[0].perf.clone();
    let mut status = zeal.status.clone();
    within_limit(Duration::from_secs(60), "C's getblock times", async {
        let compared = |doc: &Arc<StatusDoc>| {
            let perf = figures(doc);
            let slow = perf.as_ref().and_then(|p| p.comparisons.get(&c));
            slow.is_some_and(|slow| slow.getblock.n >= 3)
        };
        status.wait_for(compared).await.expect("the task runs");
    })
    .await;
    // At the block after C's tip on the schedule, so its tip never steps back to a stall below
    // it, whatever the Monitor last read at M3's cadence.
    let scheduled = chain::Chain {
        start: H,
        rate: 0.333_333_33,
        ..chain::Chain::default()
    };
    let tip = scheduled.tip(chain::schedule_clock().saturating_sub(started));
    zeal.control(2, &format!("stall_at={}", tip + 1));
    // Until A and B have 20 lags in common, C missed a block, and A's times went on past C's.
    let doc = within_limit(
        Duration::from_secs(120),
        "the figures after C's stall",
        async {
            loop {
                let doc = status.borrow_and_update().clone();
                let done = figures(&doc).is_some_and(|perf| {
                    let pairs = (perf.comparisons.get(&b)).and_then(|b| b.lag_diff_ms);
                    let (base, slow) = (perf.nodes.get(&a), perf.nodes.get(&c));
                    let past =
                        |(base, slow): (&PerfNode, &PerfNode)| base.getblock_ms.n > slow.seen;
                    pairs.is_some_and(|lag| lag.n >= 20)
                        && slow.is_some_and(|slow| slow.missing > 0)
                        && base.zip(slow).is_some_and(past)
                });
                if done {
                    return doc;
                }
                status.changed().await.expect("the task runs");
            }
        },
    )
    .await;
    let net = &doc.networks[0];
    let perf = net.perf.as_ref().expect("Mainnet is measured");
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
    // The status day's ready window, from A's ready 1-minute rows before its start
    // (`Opts::ready_minutes`): stored rows reach `/status`.
    within_limit(ALERT_WITHIN, "A's ready window", async {
        let mut status = zeal.status.clone();
        let ready = |doc: &Arc<StatusDoc>| doc.nodes[0].day.is_some_and(|d| d.window.secs > 0);
        status.wait_for(ready).await.expect("the task runs");
    })
    .await;
    // And the live end: the Recorder's rows of the running synced fake are ready (`rd`), which
    // its minute rows keep and the window sums (store's and recorder's unit tests), while the
    // syncing one's are not. A minute row of its own would take up to two minutes' edges.
    let latest = within_limit(ALERT_WITHIN, "A's live ready row", async {
        let mut latest = zeal.recorder.latest();
        let ready = |latest: &Arc<launcher_core::recorder::Latest>| {
            latest.get(a.as_str()).is_some_and(|recent| recent.now.rd)
        };
        latest
            .wait_for(ready)
            .await
            .expect("the Recorder runs")
            .clone()
    })
    .await;
    let syncing = latest.get(d.as_str()).expect("the syncing node's rows");
    assert!(!syncing.now.rd, "{:?}", syncing.now);
}

/// The status document published by the `n`th tick of the Alerts task from now: from the
/// second on, a tick that began after this call, and so saw what the test saw before it.
async fn after_ticks(zeal: &Zeal, n: usize) -> Arc<StatusDoc> {
    let mut status = zeal.status.clone();
    status.borrow_and_update();
    within(async {
        for _ in 0..n {
            status.changed().await.expect("the task runs");
        }
    })
    .await;
    status.borrow().clone()
}

/// Waits for `node`'s monitor to publish its statistics `n` times more: each tip it reads,
/// every 200 ms here, dates them anew.
async fn polls(node: &NodeHandle, n: usize) {
    let mut stats = node.stats.clone();
    stats.borrow_and_update();
    within(async {
        for _ in 0..n {
            stats.changed().await.expect("the monitor runs");
        }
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
    // C's 60 good probes take 15 s, and its next 6 failures, backing off, about 16 s: then its
    // probes tell nothing, and every tick from the next one leaves it out of the records.
    let mut tip = zeal.nodes[2].probe.clone();
    within_limit(
        Duration::from_secs(90),
        "C's probes to tell nothing",
        async {
            tip.wait_for(ProbeTip::tells_nothing)
                .await
                .expect("C's monitor runs");
        },
    )
    .await;
    let before = times(&*after_ticks(&zeal, 2).await);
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
    // The set of both is measured, and probed, until B answers its first probe with -32601.
    let mut tip = zeal.nodes[1].probe.clone();
    within_limit(
        Duration::from_secs(60),
        "B's answer that it has no probe",
        async {
            tip.wait_for(|tip| tip.unsupported)
                .await
                .expect("B's monitor runs");
        },
    )
    .await;
    // The tick after that one no longer measures the network, and its plan probes no node.
    let doc = after_ticks(&zeal, 2).await;
    let measuring = doc.networks[0].perf.as_ref().is_some_and(|p| p.measuring);
    assert!(!measuring, "{:?}", doc.networks[0].perf);
    // A's monitor applies the plan at the top of each turn of its loop: by its second answer
    // since, it has dropped A's prober, which then sends nothing; five answers more span four
    // ticks of the grid.
    polls(&zeal.nodes[0], 2).await;
    let calls = count(
        &call_counts(&zeal.nodes[0]).await,
        "getbestblockheightandhash",
    );
    polls(&zeal.nodes[0], 5).await;
    let later = count(
        &call_counts(&zeal.nodes[0]).await,
        "getbestblockheightandhash",
    );
    assert_eq!(calls, later, "A is not probed");
}

/// With perf off in the settings no node is probed or asked `getblock`, and a synced node gets
/// M3's requests (`tests/footprint.rs`): 12 a minute, 4 in the 20 s measured, and one more of
/// each of the 7 kinds on the window's edges.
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
    tokio::time::sleep(Duration::from_secs(20)).await;
    for node in &zeal.nodes {
        let counts = call_counts(node).await;
        assert_eq!(count(&counts, "getbestblockheightandhash"), 0, "{counts}");
        assert_eq!(count(&counts, "getblock"), 0, "{counts}");
    }
    let measured = total(&call_counts(&zeal.nodes[0]).await) - before;
    assert!(measured <= 4 + 7, "{measured} requests in 20 s");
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
