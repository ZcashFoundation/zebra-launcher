//! The perf prober (docs/PERF.md) on tokio's paused clock against a scripted node: one grid for
//! every prober, one probe in flight, `getblock` beside the probes, the "timed" rule, and a wake
//! at least every 10 s. Then the monitor's wiring against fake-zebrad: nothing changes while the
//! plan measures nothing, and a probed node's tip is asked once per block. And the probe set's
//! hysteresis, and a sighting that finds the Alerts task's queue full.

use std::{
    cell::Cell,
    collections::BTreeSet,
    ffi::OsStr,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    alerts::NodeObs,
    monitor::{self, Cadence, MonitorConfig},
    nodes::NodeSpec,
    perf::{
        self, Grid, PerfLink, PerfPlan, ProbeSet, ProbeTip, Prober, ProberConfig, RpcFail,
        SIGHTINGS, Sighting,
    },
    rpc::{BestBlock, BlockSummary, RpcError},
};
use launcher_types::{Network, NodeId, NodeStats, Phase, Status};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

#[path = "support/helpers.rs"]
mod support;

use support::{RunningFake, spawn_fake, within};

const TICK: Duration = Duration::from_secs(1);

/// What the scripted node answers to the probe sent at a tick.
#[derive(Clone, Copy)]
struct Step {
    height: u32,
    rtt: Duration,
    /// Fails with this JSON-RPC error code instead.
    error: Option<i64>,
}

/// A step that answers `height` in 2 ms.
fn quick(height: u64) -> Step {
    Step {
        height: u32::try_from(height).expect("a test height"),
        rtt: Duration::from_millis(2),
        error: None,
    }
}

/// A node on a script: each probe answers its tick's [`Step`], and each `getblock` takes
/// `getblock`. It notes when each probe is sent, and the most probes in flight at once.
#[derive(Clone)]
struct Script(Arc<Inner>);

struct Inner {
    epoch: Instant,
    step: fn(u64) -> Step,
    getblock: Duration,
    sent: mpsc::UnboundedSender<Duration>,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
}

/// The hash of the scripted block at `height`.
fn hash(height: u32) -> [u8; 32] {
    let mut hash = [0x5a; 32];
    hash[..4].copy_from_slice(&height.to_be_bytes());
    hash
}

impl Script {
    /// A script on the grid from `epoch`, and the receiver of the probes' send times, from
    /// `epoch`.
    fn new(
        epoch: Instant,
        step: fn(u64) -> Step,
        getblock: Duration,
    ) -> (Self, mpsc::UnboundedReceiver<Duration>) {
        let (sent, sends) = mpsc::unbounded_channel();
        let inner = Inner {
            epoch,
            step,
            getblock,
            sent,
            in_flight: AtomicUsize::new(0),
            most_in_flight: AtomicUsize::new(0),
        };
        (Script(Arc::new(inner)), sends)
    }
}

impl perf::Probe for Script {
    fn tip(&self, _: Duration) -> impl Future<Output = Result<BestBlock, RpcError>> + Send {
        let script = Arc::clone(&self.0);
        async move {
            let since = Instant::now() - script.epoch;
            let _ = script.sent.send(since);
            let k = u64::try_from(since.as_millis() / TICK.as_millis()).expect("a test tick");
            let step = (script.step)(k);
            let now = script.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            script.most_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(step.rtt).await;
            script.in_flight.fetch_sub(1, Ordering::SeqCst);
            match step.error {
                Some(code) => Err(RpcError::Rpc {
                    code,
                    message: "scripted".into(),
                }),
                None => Ok(BestBlock {
                    height: step.height,
                    hash: hash(step.height),
                }),
            }
        }
    }

    fn block(
        &self,
        of: [u8; 32],
        _: Duration,
    ) -> impl Future<Output = Result<BlockSummary, RpcError>> + Send {
        let wait = self.0.getblock;
        async move {
            tokio::time::sleep(wait).await;
            let height = u32::from_be_bytes(of[..4].try_into().expect("4 bytes"));
            Ok(BlockSummary {
                size: Some(1_717),
                tx: Some(3),
                prev: height.checked_sub(1).map(hash),
            })
        }
    }
}

thread_local! {
    /// How far a test moved its wall clock. A paused test runs on one thread, its probers too.
    static WALL_JUMP_MS: Cell<u64> = const { Cell::new(0) };
    static WALL_START: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// The wall clock of a paused test: tokio's clock from the first reading, plus its jumps.
fn test_wall() -> u64 {
    let start = WALL_START.with(|start| {
        let first = start.get().unwrap_or_else(Instant::now);
        start.set(Some(first));
        first
    });
    let elapsed = u64::try_from(start.elapsed().as_millis()).expect("a test's time");
    1_800_000_000_000 + elapsed + WALL_JUMP_MS.with(Cell::get)
}

/// Plans that measure nothing: a prober does not read them.
fn no_plans() -> [watch::Receiver<PerfPlan>; 2] {
    std::array::from_fn(|_| watch::channel(PerfPlan::off()).1)
}

/// A prober of `script` for `node` on the grid from `epoch`, sending to `sightings`, and its
/// node's [`ProbeTip`].
fn prober(
    script: &Script,
    node: &str,
    sightings: &mpsc::Sender<Sighting>,
) -> (Prober, watch::Receiver<ProbeTip>) {
    let (tip, probe) = watch::channel(ProbeTip::default());
    let prober = perf::spawn(ProberConfig {
        rpc: script.clone(),
        node: NodeId::new(node).expect("a valid id"),
        run: 1,
        link: PerfLink {
            grid: Grid {
                tick: TICK,
                epoch: script.0.epoch,
            },
            plans: no_plans(),
            sightings: sightings.clone(),
            dropped: Arc::default(),
            wall: test_wall,
        },
        tip: Arc::new(tip),
    });
    (prober, probe)
}

/// The sightings that come within `secs` of paused time.
async fn sightings_within(sightings: &mut mpsc::Receiver<Sighting>, secs: u64) -> Vec<Sighting> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut seen = Vec::new();
    while let Ok(Some(sighting)) = tokio::time::timeout_at(deadline, sightings.recv()).await {
        seen.push(sighting);
    }
    seen
}

/// Each sighting's tick, whether it was timed, in tick order.
fn timing(seen: &[Sighting]) -> Vec<(u64, bool)> {
    let mut timing: Vec<_> = seen.iter().map(|s| (s.tick, s.timed)).collect();
    timing.sort_unstable();
    timing
}

fn sends(sends: &mut mpsc::UnboundedReceiver<Duration>) -> Vec<Duration> {
    std::iter::from_fn(|| sends.try_recv().ok()).collect()
}

/// Probers started at different moments probe at the same instants: the grid's, every tick.
/// A block every tick is timed from each prober's second probe.
#[tokio::test(start_paused = true)]
async fn three_probers_stay_on_one_grid() {
    let epoch = Instant::now();
    let (script, mut sent) = Script::new(epoch, quick, Duration::from_millis(1));
    let (tx, mut rx) = mpsc::channel(SIGHTINGS);
    let mut probers = Vec::new();
    for (node, offset) in [("a", 100), ("b", 450), ("c", 999)] {
        tokio::time::sleep_until(epoch + Duration::from_millis(offset)).await;
        probers.push(prober(&script, node, &tx));
    }
    let seen = sightings_within(&mut rx, 10).await;
    let sent = sends(&mut sent);
    assert!(sent.len() >= 30, "{sent:?}");
    assert!(sent.iter().all(|at| at.subsec_nanos() == 0), "{sent:?}");
    for k in 1..=10 {
        let at = Duration::from_secs(k);
        assert_eq!(sent.iter().filter(|&&s| s == at).count(), 3, "tick {k}");
    }
    for node in ["a", "b", "c"] {
        let ours: Vec<_> = seen.iter().filter(|s| s.node.as_str() == node).collect();
        assert!(ours.len() >= 10, "{node}: {ours:?}");
        assert!(ours.iter().all(|s| s.tick == u64::from(s.height)));
        assert!(!ours[0].timed, "a first probe has no predecessor");
        assert!(ours[1..].iter().all(|s| s.timed), "{ours:?}");
    }
}

/// A probe that stalls 2.5 s makes the next tick fire late, at once, and untimed; the one after
/// is back on the grid but untimed too, as the late one before it was no clean predecessor;
/// then ticks are timed again. A failed probe makes the prober skip a tick ([`perf::backoff`]),
/// and leaves the next probe untimed likewise.
#[tokio::test(start_paused = true)]
async fn a_stall_gives_a_late_untimed_tick_then_the_grid_again() {
    fn step(k: u64) -> Step {
        match k {
            3 => Step {
                rtt: Duration::from_millis(2_500),
                ..quick(k)
            },
            9 => Step {
                error: Some(-32000),
                ..quick(k)
            },
            k => quick(k),
        }
    }
    let epoch = Instant::now();
    let (script, mut sent) = Script::new(epoch, step, Duration::from_millis(1));
    let (tx, mut rx) = mpsc::channel(SIGHTINGS);
    let (_prober, probe) = prober(&script, "a", &tx);
    let seen = sightings_within(&mut rx, 13).await;
    let ms = |ms| Duration::from_millis(ms);
    assert_eq!(
        sends(&mut sent)[..11],
        [
            0, 1_000, 2_000, 3_000, 5_500, 6_000, 7_000, 8_000, 9_000, 11_000, 12_000
        ]
        .map(ms)
    );
    assert_eq!(
        timing(&seen)[..10],
        [
            (0, false),
            (1, true),
            (2, true),
            (3, false),
            (5, false),
            (6, false),
            (7, true),
            (8, true),
            (11, false),
            (12, true),
        ]
    );
    let counts = probe.borrow().counts;
    assert_eq!((counts.errors, counts.timeouts), (1, 0));
    assert_eq!(probe.borrow().failing, None, "answering again");
}

/// However long a probe takes, the next waits for it: one probe is in flight at a time.
#[tokio::test(start_paused = true)]
async fn one_probe_is_in_flight_at_a_time() {
    fn slow(k: u64) -> Step {
        Step {
            rtt: Duration::from_millis(1_500),
            ..quick(k)
        }
    }
    let (script, mut sent) = Script::new(Instant::now(), slow, Duration::from_millis(1));
    let (tx, mut rx) = mpsc::channel(SIGHTINGS);
    let (_prober, _probe) = prober(&script, "a", &tx);
    let seen = sightings_within(&mut rx, 20).await;
    assert!(sends(&mut sent).len() >= 10);
    assert_eq!(script.0.most_in_flight.load(Ordering::SeqCst), 1);
    assert!(seen.iter().all(|s| !s.timed), "every probe is slow");
}

/// A `getblock` of 4 s never holds up the probes, which stay on the grid; with two in flight,
/// a third new block is skipped at once.
#[tokio::test(start_paused = true)]
async fn a_slow_getblock_never_delays_a_tick_and_a_third_is_skipped() {
    let epoch = Instant::now();
    let (script, mut sent) = Script::new(epoch, quick, Duration::from_secs(4));
    let (tx, mut rx) = mpsc::channel(SIGHTINGS);
    let (_prober, _probe) = prober(&script, "a", &tx);
    let seen = sightings_within(&mut rx, 6).await;
    let sent = sends(&mut sent);
    assert_eq!(sent[..5], [0, 1, 2, 3, 4].map(Duration::from_secs));
    let block = |k: u64| {
        seen.iter()
            .find(|s| s.tick == k)
            .unwrap_or_else(|| panic!("no sighting at {k}: {seen:?}"))
            .block
    };
    for k in [0, 1] {
        let facts = block(k).expect("fetched");
        assert_eq!(facts.getblock_us, 4_000_000);
        assert_eq!((facts.size, facts.tx), (Some(1_717), Some(3)));
        let k = u32::try_from(k).expect("a tick");
        assert_eq!(facts.prev, k.checked_sub(1).map(hash));
    }
    assert_eq!(block(2), Err(RpcFail::Skipped));
    assert_eq!(block(3), Err(RpcFail::Skipped));
    assert_eq!(seen[0].tick, 2, "the skipped one is sent at once");
}

/// A round trip over 100 ms, a send over 50 ms after its tick, or a wall-clock jump makes a
/// probe untimed; the probe after the first two is untimed too, as it has no clean predecessor.
#[tokio::test(start_paused = true)]
async fn a_slow_or_late_probe_or_a_clock_jump_is_untimed() {
    fn step(k: u64) -> Step {
        match k {
            3 => Step {
                rtt: Duration::from_millis(150),
                ..quick(k)
            },
            k => quick(k),
        }
    }
    let epoch = Instant::now();
    let (script, _sent) = Script::new(epoch, step, Duration::from_millis(1));
    let (tx, mut rx) = mpsc::channel(SIGHTINGS);
    let (_prober, _probe) = prober(&script, "a", &tx);
    let mut seen = Vec::new();
    while seen.len() < 7 {
        seen.push(rx.recv().await.expect("a sighting"));
    }
    // The prober waits for tick 7: it fires 60 ms late.
    tokio::time::advance(epoch + Duration::from_millis(7_060) - Instant::now()).await;
    while seen.len() < 10 {
        seen.push(rx.recv().await.expect("a sighting"));
    }
    WALL_JUMP_MS.with(|jump| jump.set(2_000));
    while seen.len() < 12 {
        seen.push(rx.recv().await.expect("a sighting"));
    }
    assert_eq!(
        timing(&seen),
        [
            (0, false),
            (1, true),
            (2, true),
            (3, false),
            (4, false),
            (5, true),
            (6, true),
            (7, false),
            (8, false),
            (9, true),
            (10, false),
            (11, true),
        ]
    );
}

/// A node without `getbestblockheightandhash` says so once, and is probed no more.
#[tokio::test(start_paused = true)]
async fn a_node_without_the_method_is_probed_no_more() {
    fn step(k: u64) -> Step {
        Step {
            error: (k >= 2).then_some(-32601),
            ..quick(k)
        }
    }
    let (script, mut sent) = Script::new(Instant::now(), step, Duration::from_millis(1));
    let (tx, mut rx) = mpsc::channel(SIGHTINGS);
    let (_prober, probe) = prober(&script, "a", &tx);
    let seen = sightings_within(&mut rx, 10).await;
    assert_eq!(seen.len(), 2);
    assert_eq!(sends(&mut sent).len(), 3);
    assert!(probe.borrow().unsupported);
}

/// Failing probes back off ([`perf::backoff`]): after the nth failure in a row the next probe
/// is 2^n ticks after it, at most 64, so a node whose answers Zeal cannot read gets 5 probes in
/// the first minute and then one about a minute, where M6's real nodes got 60 a minute. One
/// answer starts the count again, and the probes are back on every tick.
#[tokio::test(start_paused = true)]
async fn failing_probes_back_off_until_one_answers() {
    fn step(k: u64) -> Step {
        Step {
            error: (k < 100).then_some(-32000),
            ..quick(k)
        }
    }
    let (script, mut sent) = Script::new(Instant::now(), step, Duration::from_millis(1));
    let (tx, mut rx) = mpsc::channel(SIGHTINGS);
    let (_prober, probe) = prober(&script, "a", &tx);
    tokio::time::sleep(Duration::from_millis(129_500)).await;
    let at: Vec<u64> = sends(&mut sent).iter().map(Duration::as_secs).collect();
    assert_eq!(at, [0, 2, 6, 14, 30, 62, 126, 127, 128, 129]);
    let first_minute = at.iter().filter(|&&secs| secs < 60).count();
    assert_eq!(first_minute, 5);
    assert_eq!(probe.borrow().counts.errors, 6);
    assert_eq!(probe.borrow().failing, None, "answering again");
    let seen: Vec<u64> = std::iter::from_fn(|| rx.try_recv().ok())
        .map(|sighting| sighting.tick)
        .collect();
    assert_eq!(seen, [126, 127, 128, 129]);
    assert_eq!(
        (1..=8).map(perf::backoff).collect::<Vec<_>>(),
        [2, 4, 8, 16, 32, 64, 64, 64]
    );
    assert_eq!(perf::backoff(u32::MAX), perf::MAX_BACKOFF);
    // The monitor warns of probes that keep failing once they wait the most.
    assert_eq!(perf::backoff(perf::KEPT_FAILING), perf::MAX_BACKOFF);
    assert!(perf::backoff(perf::KEPT_FAILING - 1) < perf::MAX_BACKOFF);
}

/// The probes' [`perf::KEPT_FAILING`]th failure in a row wakes the [`ProbeTip`]'s receivers at
/// once, with the count, though the last wake was under 10 s before: the monitor warns of probes
/// that keep failing. The failures between, on a 100 ms grid, change the count silently.
#[tokio::test(start_paused = true)]
async fn probes_that_keep_failing_wake_the_monitor() {
    fn step(k: u64) -> Step {
        Step {
            error: Some(-32000),
            ..quick(k)
        }
    }
    let epoch = Instant::now();
    let (script, _sent) = Script::new(epoch, step, Duration::from_millis(1));
    let (tx, _rx) = mpsc::channel(SIGHTINGS);
    let (tip, mut probe) = watch::channel(ProbeTip::default());
    let _prober = perf::spawn(ProberConfig {
        rpc: script.clone(),
        node: NodeId::new("a").expect("a valid id"),
        run: 1,
        link: PerfLink {
            grid: Grid {
                tick: Duration::from_millis(100),
                epoch,
            },
            plans: no_plans(),
            sightings: tx,
            dropped: Arc::default(),
            wall: test_wall,
        },
        tip: Arc::new(tip),
    });
    let end = epoch + Duration::from_secs(12);
    let mut wakes = Vec::new();
    while let Ok(Ok(())) = tokio::time::timeout_at(end, probe.changed()).await {
        let in_a_row = probe
            .borrow_and_update()
            .failing
            .as_ref()
            .map(|f| f.in_a_row);
        wakes.push((Instant::now() - epoch, in_a_row));
    }
    // Probes at 0, 0.2, 0.6, 1.4, 3.0, 6.2 and 12.6 s, each failing in 2 ms.
    let ms = Duration::from_millis;
    assert_eq!(
        wakes,
        [(ms(2), Some(1)), (ms(6_202), Some(perf::KEPT_FAILING))]
    );
}

/// A probe that fails, other than for a missing method, leaves the usual polls alone: the tip
/// is polled on its own cadence and keeps the statistics fresh, `rpc_error` stays empty, and the
/// probes back off. In M6 the probes of zebrad 8.0.0, whose answers Zeal could not read,
/// replaced the tip's polls: the statistics went stale within each minute, every 1-minute row
/// lost `rd`, and `rpc_error` flapped on healthy nodes.
#[tokio::test]
async fn a_failing_probe_leaves_the_usual_polls_alone() {
    let fake = spawn_fake(
        &[
            ("FAKE_ZEBRAD_CHAIN", OsStr::new("start=100,rate=4/s")),
            (
                "FAKE_ZEBRAD_FAIL_METHOD",
                OsStr::new("getbestblockheightandhash"),
            ),
        ],
        false,
    )
    .await;
    let node = NodeSpec::first(Network::Mainnet).id;
    let probed = PerfPlan {
        measure: true,
        probe: Arc::new(BTreeSet::from([node])),
    };
    let (_plan, plan_rx) = watch::channel(probed);
    let (_status, output, _received) = probed_monitor(&fake, plan_rx);
    let mut stats = output.stats.clone();
    within(stats.wait_for(Option::is_some))
        .await
        .expect("the monitor runs");

    let before = call_counts(&fake).await;
    let mut probe = output.probe.clone();
    within(probe.wait_for(|tip| tip.failing.is_some()))
        .await
        .expect("the monitor runs");
    let mut ages = Vec::new();
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let updated_at = output
            .stats
            .borrow()
            .as_ref()
            .expect("published")
            .updated_at;
        ages.push(
            SystemTime::now()
                .duration_since(updated_at)
                .unwrap_or_default(),
        );
        assert_eq!(
            *output.rpc_error.borrow(),
            None,
            "{:?}",
            output.probe.borrow()
        );
    }
    let after = call_counts(&fake).await;
    let delta = |method| count(&after, method) - count(&before, method);
    assert!(
        ages.iter().all(|age| *age < Duration::from_secs(1)),
        "the statistics stay fresh: {ages:?}"
    );
    assert!(
        delta("getblockchaininfo") >= 10,
        "the tip's cadence: {after}"
    );
    // 3 s on a 100 ms grid: the probes at ticks 0, 2, 6, 14 and 30 at most.
    assert!(
        count(&after, "getbestblockheightandhash") <= 5,
        "the probes back off: {after}"
    );
    assert!(output.probe.borrow().failing.is_some());
    assert_eq!(count(&after, "getblock"), 0);
}

/// While a node shows one block, its `ProbeTip` still wakes the monitor at least every 10 s:
/// each wake refreshes the statistics, which would go stale between Mainnet's 75 s blocks.
#[tokio::test(start_paused = true)]
async fn one_block_for_25_s_still_wakes_the_monitor_every_10_s() {
    let epoch = Instant::now();
    let (script, _sent) = Script::new(epoch, |_| quick(7), Duration::from_millis(1));
    let (tx, _rx) = mpsc::channel(SIGHTINGS);
    let (_prober, mut probe) = prober(&script, "a", &tx);
    let end = epoch + Duration::from_secs(25);
    let mut wakes = Vec::new();
    while let Ok(Ok(())) = tokio::time::timeout_at(end, probe.changed()).await {
        wakes.push(Instant::now());
    }
    let gaps: Vec<_> = (wakes.windows(2).map(|pair| pair[1] - pair[0]))
        .chain(wakes.last().map(|&last| end - last))
        .collect();
    assert!(
        wakes.len() >= 4,
        "the block, its getblock, then 2 more: {gaps:?}"
    );
    assert!(gaps.iter().all(|&gap| gap <= perf::WAKE_EVERY), "{gaps:?}");
}

/// What `fake` counted so far.
async fn call_counts(fake: &RunningFake) -> Value {
    within(fake.client.call("fakegetcallcounts", json!([])))
        .await
        .expect("call counts")
}

fn count(counts: &Value, method: &str) -> u64 {
    counts[method].as_u64().expect("a count")
}

/// A monitor of `fake` on M3's tiers every 100 ms, linked to Mainnet's plan, which `plan` sets,
/// on a 100 ms grid, and the sightings its probers send.
fn probed_monitor(
    fake: &RunningFake,
    plan: watch::Receiver<PerfPlan>,
) -> (
    watch::Sender<Status>,
    monitor::MonitorOutput,
    mpsc::Receiver<Sighting>,
) {
    let (sightings, received) = mpsc::channel(SIGHTINGS);
    let link = PerfLink {
        grid: Grid::new(Duration::from_millis(100)),
        plans: [plan, watch::channel(PerfPlan::off()).1],
        sightings,
        dropped: Arc::default(),
        wall: perf::wall_ms,
    };
    let spec = watch::channel(NodeSpec::first(Network::Mainnet)).1;
    let cookie = fake.dir.path().join("rpc").join(".cookie");
    let (status, status_rx) = watch::channel(Status {
        phase: Phase::Running,
        rpc_addr: Some(fake.client.addr()),
        ..Status::default()
    });
    let output = monitor::spawn(
        status_rx,
        MonitorConfig {
            perf: Some((link, spec)),
            ..MonitorConfig::new(cookie, Cadence::uniform(Duration::from_millis(100)))
        },
    );
    (status, output, received)
}

/// While the plan measures nothing, the monitor asks what M3's tiers ask and no probe; once it
/// probes the node, the tip is asked once per block, after its `getblock`, and never alongside;
/// off again, M3's tiers come back.
#[tokio::test]
async fn the_monitor_probes_only_while_the_plan_says_so() {
    let fake = spawn_fake(
        &[("FAKE_ZEBRAD_CHAIN", OsStr::new("start=100,rate=4/s"))],
        false,
    )
    .await;
    let node = NodeSpec::first(Network::Mainnet).id;
    let off = PerfPlan {
        probe: Arc::new(BTreeSet::from([node])),
        ..PerfPlan::off()
    };
    let (plan, plan_rx) = watch::channel(off.clone());
    let (_status, output, mut received) = probed_monitor(&fake, plan_rx);

    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = call_counts(&fake).await;
    assert_eq!(count(&before, "getbestblockheightandhash"), 0);
    assert_eq!(count(&before, "getblock"), 0);
    assert!(count(&before, "getblockchaininfo") >= 5, "{before}");

    plan.send_replace(PerfPlan {
        measure: true,
        ..off.clone()
    });
    let mut seen = Vec::new();
    while seen.len() < 8 {
        seen.push(within(received.recv()).await.expect("a sighting"));
    }
    let probed = call_counts(&fake).await;
    let delta = |method| count(&probed, method) - count(&before, method);
    assert!(delta("getbestblockheightandhash") >= 16, "{probed}");
    assert!(delta("getblock") >= 8, "{probed}");
    assert!(
        delta("getblockchaininfo") <= delta("getblock") + 2,
        "once per block: {probed}"
    );
    assert!(seen.iter().all(|s| s.block.is_ok()));
    assert!(output.stats.borrow().is_some());
    assert_eq!(*output.rpc_error.borrow(), None);

    plan.send_replace(off);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stopped = call_counts(&fake).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = call_counts(&fake).await;
    let since = |method| count(&after, method) - count(&stopped, method);
    assert_eq!(since("getbestblockheightandhash"), 0, "{after}");
    assert!(since("getblockchaininfo") >= 5, "{after}");
}

/// A sighting that finds the Alerts task's queue full is dropped and counted.
#[tokio::test(start_paused = true)]
async fn a_sighting_that_finds_the_queue_full_is_counted() {
    let (script, _sent) = Script::new(Instant::now(), quick, Duration::from_millis(1));
    let (sightings, _never_read) = mpsc::channel(1);
    let dropped = Arc::new(AtomicU64::new(0));
    let (tip, _probe) = watch::channel(ProbeTip::default());
    let _prober = perf::spawn(ProberConfig {
        rpc: script.clone(),
        node: NodeId::new("a").expect("a valid id"),
        run: 1,
        link: PerfLink {
            grid: Grid {
                tick: TICK,
                epoch: script.0.epoch,
            },
            plans: no_plans(),
            sightings,
            dropped: dropped.clone(),
            wall: test_wall,
        },
        tip: Arc::new(tip),
    });
    // A new block at each of the ticks 0 to 5: the first sighting fills the queue.
    tokio::time::sleep(Duration::from_millis(5_500)).await;
    assert_eq!(dropped.load(Ordering::Relaxed), 5);
}

/// `name` on Mainnet in `phase`, its tip fresh at `height` of `estimated`, with `ready`.
fn node(name: &str, phase: Phase, (height, estimated): (u64, u64), ready: Option<bool>) -> NodeObs {
    let stats = NodeStats {
        height,
        estimated_height: estimated,
        best: None,
        verification_progress: 0.5,
        peers: 8,
        mempool_transactions: 0,
        chain: "main".into(),
        zebrad_version: String::new(),
        warning: None,
        ready,
        eos: None,
        updated_at: SystemTime::now(),
    };
    NodeObs {
        id: NodeId::new(name).expect("a valid id"),
        network: Network::Mainnet,
        phase,
        run: 1,
        restarts: 0,
        stats: Some(stats),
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

/// The probe set's members, with the tick each entered at.
fn members(set: &ProbeSet) -> Vec<(String, u64)> {
    set.members()
        .map(|(id, since)| (id.to_string(), since))
        .collect()
}

/// A node enters after 2 good ticks and leaves after 3 bad ones, or at once when it leaves
/// Running; a syncing node never enters; a node without a health port counts at the tip.
#[test]
fn the_probe_set_takes_2_good_ticks_to_enter_and_3_bad_ones_to_leave() {
    const H: u64 = 3_000_000;
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let mut set = ProbeSet::default();
    let a = node("a", Phase::Running, (H, H), Some(true));
    let b = node("b", Phase::Running, (H - 2, H - 2), None);
    let syncing = node("c", Phase::Running, (H - 1_000, H), Some(false));
    set.step(&[&a, &b, &syncing], wall, 10);
    assert!(members(&set).is_empty());
    set.step(&[&a, &b, &syncing], wall, 20);
    assert_eq!(members(&set), [("a".into(), 20), ("b".into(), 20)]);
    let behind = node("a", Phase::Running, (H - 9, H), Some(true));
    let ahead = node("b", Phase::Running, (H - 2, H - 2), None);
    for tick in [30, 40] {
        set.step(&[&behind, &ahead, &syncing], wall, tick);
        assert_eq!(members(&set).len(), 2, "{tick}");
    }
    set.step(&[&behind, &ahead, &syncing], wall, 50);
    assert_eq!(members(&set), [("b".into(), 20)]);
    let stopping = node("b", Phase::Stopping, (H - 2, H - 2), None);
    set.step(&[&a, &stopping, &syncing], wall, 60);
    assert!(members(&set).iter().all(|(id, _)| id != "b"));
    set.step(&[&a, &stopping, &syncing], wall, 70);
    assert_eq!(members(&set), [("a".into(), 70)]);
}
