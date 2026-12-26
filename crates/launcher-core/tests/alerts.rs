//! The Alerts task over fake-zebrads on Mainnet, wired as `launcher_core::zeal::start` wires it
//! (the registry, the Recorder, PeerWatch and the herd), with short thresholds: a chain split
//! raised with its last common block and both hashes, then resolved once healed, also with one
//! side syncing 2,000 blocks behind; a stall of one node and of the whole chain; a first sync
//! with its times, forgotten with the node's data and at its removal; an end-of-support halt
//! and a give-up, and a halt that comes after the tip passed the end of support; NO OUTBOUND,
//! PEERS OK, UNREACHABLE and REACHABLE from PeerWatch's samples, and the peer set's handshakes
//! since a day before from a fake's metrics; DISK LOW and DISK OK from the
//! volumes; and a panic, after which the task starts again from `alerts.json`, raises
//! ZEAL ERROR and sends nothing again. Perf's tests over the same harness
//! (`support/alerts.rs`) are in `tests/alerts_perf.rs`.

use std::{sync::atomic::Ordering, time::Duration};

use launcher_core::alerts::actor::RULES_EVERY;
use launcher_types::{
    MachineResources, Network, NodeId, NodeUpdate, Phase, VolumeUsage,
    alerts::{Alert, AlertKind},
    status::StatusDoc,
    thousands,
};
use serde_json::{Value, json};
use tokio::sync::watch;

#[path = "support/helpers.rs"]
mod support;
use support::{within, within_limit};

#[path = "support/alerts.rs"]
mod harness;
use harness::{ALERT_WITHIN, Fake, H, Opts, fake, start, start_opts};

#[path = "../src/bin/fake/chain.rs"]
mod chain;

/// Two nodes on the main chain and one on a branch of its own 10 blocks below its tip, which
/// is `behind` the others: CHAIN SPLIT names the last common block and the first divergent
/// one with both hashes, the status shows the split since then, and once the branch node
/// reorganizes onto the main chain a block lower, SPLIT RESOLVED. (The herd holds a
/// catching-up node at one tip for 5 minutes while it climbs, and checks it again at once when
/// its tip falls.)
async fn split_then_heal(behind: u64) {
    let tip = H - behind;
    let fork = tip - 10;
    let branch = format!("start={tip},headers_ahead={behind},fork_at={fork},fork_seed=24");
    let branch: &'static str = branch.leak();
    let main = fake("start=3551204");
    let mut zeal = start(&[main, main, fake(branch)]).await;
    let split = zeal.next(AlertKind::ChainSplit).await;
    let ours = chain::Chain {
        fork_at: fork,
        fork_seed: 24,
        ..chain::Chain::default()
    };
    let (common, first) = (thousands(fork), thousands(fork + 1));
    let text = &split.text;
    assert!(text.starts_with("CHAIN SPLIT Mainnet: "), "{text}");
    let expected = format!("last common block {common} {}", chain::block_hash(fork));
    assert!(text.contains(&expected), "{text}");
    assert!(text.contains(&format!("first divergent block {first}: ")));
    assert!(
        text.contains(&format!("fake-2={}", ours.hash(fork + 1))),
        "{text}"
    );
    assert!(
        text.contains(&format!("={}", chain::block_hash(fork + 1))),
        "{text}"
    );
    assert_eq!(split.network, Some(Network::Mainnet));
    within(zeal.status.wait_for(|doc| {
        let splits = doc.networks.iter().flat_map(|n| &n.splits);
        splits.into_iter().any(|s| s.since == Some(split.at))
    }))
    .await
    .expect("the status shows the split");

    zeal.control(2, &format!("fork_seed=0,start={}", tip - 1));
    let resolved = zeal.next(AlertKind::SplitResolved).await;
    assert_eq!(resolved.network, Some(Network::Mainnet));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_is_raised_with_its_last_common_block_and_resolved_once_healed() {
    split_then_heal(0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_whose_one_side_syncs_2000_blocks_behind_is_raised_and_resolved() {
    split_then_heal(2_000).await;
}

/// A node stalls below the others' rising tip: STALLED, then RECOVERED once it moves on. Then
/// every node stops at one height: CHAIN STALLED, and CHAIN RESUMED at the next block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_node_recovers_and_a_stalled_chain_resumes() {
    let rising = fake("start=3551204,rate=2");
    let stalls = fake("start=3551104,rate=10,stall_at=3551124");
    let mut zeal = start(&[rising, rising, stalls]).await;
    let stalled = zeal.next(AlertKind::Stalled).await;
    assert_eq!(stalled.node.as_ref(), Some(&zeal.nodes[2].id));
    assert!(stalled.text.contains("block 3,551,124"), "{}", stalled.text);
    zeal.control(2, "stall_at=none");
    let recovered = zeal.next(AlertKind::Recovered).await;
    assert_eq!(recovered.node.as_ref(), Some(&zeal.nodes[2].id));

    for i in 0..3 {
        zeal.control(i, "start=3556204,rate=0,stall_at=none");
    }
    let stalled = zeal.next(AlertKind::ChainStalled).await;
    assert_eq!(stalled.network, Some(Network::Mainnet));
    for i in 0..3 {
        zeal.control(i, "start=3556214,rate=0,stall_at=none");
    }
    zeal.next(AlertKind::ChainResumed).await;
}

/// A node that syncs to its `/ready`: SYNCED with its wall time, its running time and costs
/// from the Recorder's rows, and its tip. Deleting its data forgets its record, so its next
/// sync raises SYNCED again. Moving it to another network forgets it too: that chain's sync is
/// timed from its own first start, never from the other's (bugs-sweep-2 T4), and a record of
/// a sync done would hold back its SYNCED and SYNC TIMEOUT. Removing it forgets it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_sync_is_raised_with_its_times_and_forgotten_with_the_node() {
    let syncs = fake("start=3551144,rate=10,headers_ahead=2000,ready_at=3551204");
    let mut zeal = start(&[fake("start=3551204"), syncs]).await;
    let id = zeal.nodes[1].id.clone();
    let synced = zeal.next(AlertKind::Synced).await;
    let text = &synced.text;
    assert!(text.starts_with(&format!("SYNCED {id} in ")), "{text}");
    assert!(
        text.contains("(running ") && text.contains(" CPU-s, "),
        "{text}"
    );
    assert!(text.contains("tip 3,551,2"), "{text}");

    let node = zeal.nodes[1].clone();
    within(node.supervisor.stop()).await.expect("stopped");
    within(zeal.registry.delete_data(&id))
        .await
        .expect("deleted");
    let unknown = |sync: &Value| sync.get(id.as_str()).is_none();
    zeal.sync_records(|sync| sync.is_object() && unknown(sync))
        .await;
    zeal.start_node(&node, true).await;
    let again = zeal.next(AlertKind::Synced).await;
    assert_eq!(again.node.as_ref(), Some(&id));
    // Its running time counts from this start, not from the counters of the data deleted.
    assert!(!again.text.contains("(running 0s, "), "{}", again.text);

    zeal.sync_records(|sync| sync.get(id.as_str()).is_some())
        .await;
    within(node.supervisor.stop()).await.expect("stopped");
    let testnet = NodeUpdate {
        network: Some(Network::Testnet),
        ..NodeUpdate::default()
    };
    within(zeal.registry.update(&id, testnet))
        .await
        .expect("moved to Testnet");
    zeal.sync_records(|sync| sync.is_object() && unknown(sync))
        .await;

    within(zeal.registry.remove(&id, false))
        .await
        .expect("removed");
    zeal.sync_records(|sync| sync.is_object() && unknown(sync))
        .await;
}

/// A node halts at its end of support: RETIRED; one crashes until Zeal gives up: GAVE UP. A
/// panic of the task then raises ZEAL ERROR from a new task that read `alerts.json`, and
/// nothing is sent or written to `events.jsonl` again, nor once both nodes' data is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retired_and_gave_up_are_not_sent_again_after_a_panic() {
    let halts = Fake {
        mode: "eos-halt",
        ..fake("start=3551204")
    };
    let crashes = Fake {
        mode: "crash",
        ..fake("start=3551204")
    };
    let mut zeal = start(&[fake("start=3551204"), halts, crashes]).await;
    let raised = zeal.each(&[AlertKind::Retired, AlertKind::GaveUp]).await;
    let nodes: Vec<_> = raised.iter().map(|a| a.node.clone()).collect();
    let ids = [&zeal.nodes[1].id, &zeal.nodes[2].id];
    assert_eq!(nodes, ids.map(|id| Some(id.clone())));
    // The whole alert: its detail says how the node failed, if not by crashing.
    assert!(raised[1].text.contains(": crash, "), "{:?}", raised[1]);

    zeal.panic.store(true, Ordering::SeqCst);
    let error = zeal.next(AlertKind::ZealError).await;
    assert!(error.text.contains("restart"), "{}", error.text);
    assert_eq!(zeal.restarts.load(Ordering::SeqCst), 1);
    // Two steps of the restarted task's rules.
    let steps = 2 * RULES_EVERY;
    let again = zeal.settled(steps).await;
    let resent = |a: &&Alert| matches!(a.kind, AlertKind::Retired | AlertKind::GaveUp);
    assert_eq!(again.iter().filter(resent).count(), 0, "{again:?}");
    // The usual step at an end of support, or after a give-up: their phases stay Failed.
    for node in &zeal.nodes[1..] {
        within(zeal.registry.delete_data(&node.id))
            .await
            .expect("deleted");
    }
    let again = zeal.settled(steps).await;
    assert_eq!(again.iter().filter(resent).count(), 0, "{again:?}");
    let doc = zeal.status.borrow().clone();
    let kinds: Vec<_> = doc.alerts.iter().map(|a| a.kind).collect();
    assert!(kinds.contains(&AlertKind::Retired) && kinds.contains(&AlertKind::ZealError));
    let events = std::fs::read_to_string(zeal.paths.events_file()).expect("events.jsonl");
    let events: Vec<Alert> = (events.lines())
        .map(|line| serde_json::from_str(line).expect("an alert a line"))
        .collect();
    for kind in [AlertKind::Retired, AlertKind::GaveUp, AlertKind::ZealError] {
        let written = events.iter().filter(|a| a.kind == kind);
        assert_eq!(written.count(), 1, "{kind:?} in {events:?}");
    }
}

/// A node whose tip passed its end of support runs on until zebrad's hourly check halts it:
/// RETIRED once, by the end-of-support height, and not again at the halt, which the Monitor
/// shows without the node's statistics.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retired_is_raised_once_for_a_node_that_halts_after_its_end_of_support() {
    // The fakes' end of support is block 3,706,000.
    let halts = Fake {
        mode: "eos-halt-later",
        ..fake("start=3706008")
    };
    let mut zeal = start(&[fake("start=3706010"), halts]).await;
    // Its end of support is read before the halt, so its RETIRED is by the height.
    let node = zeal.nodes[1].clone();
    let mut stats = node.stats.clone();
    let read = |s: &Option<launcher_types::NodeStats>| s.as_ref().is_some_and(|s| s.eos.is_some());
    within(stats.wait_for(read))
        .await
        .expect("its end of support is read");
    let halted = |s: &launcher_types::Status| matches!(s.phase, Phase::Failed { .. });
    within_limit(ALERT_WITHIN, "the halt", node.supervisor.wait_until(halted))
        .await
        .expect("halts");
    let raised = zeal.during(3).await;
    let retired = |id: &NodeId| {
        let ours = |a: &&Alert| a.kind == AlertKind::Retired && a.node.as_ref() == Some(id);
        raised.iter().filter(ours).count()
    };
    let ids = [&zeal.nodes[0].id, &node.id];
    assert_eq!(ids.map(retired), [1, 1], "{raised:?}");
}

/// The peer-set rules over PeerWatch's samples of the fakes' `getpeerinfo`: NO OUTBOUND, then
/// PEERS OK once the node has an outbound peer; UNREACHABLE once neither Running node has an
/// inbound peer, and REACHABLE at the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_peer_set_rules_read_peerwatch() {
    let opts = Opts {
        peers_every: Some(Duration::from_millis(300)),
        tune: Some(|t| (t.no_outbound, t.peers_ok, t.unreachable) = (2, 2, 2)),
        ..Opts::default()
    };
    let mut zeal = start_opts(&[fake("start=3551204"), fake("start=3551204")], opts).await;
    zeal.peers(0, &[(1, true)]);
    zeal.peers(1, &[(2, false), (3, true)]);
    let raised = zeal.next(AlertKind::NoOutbound).await;
    assert_eq!(raised.node.as_ref(), Some(&zeal.nodes[0].id));
    zeal.peers(0, &[(1, false)]);
    zeal.peers(1, &[(2, false)]);
    zeal.next(AlertKind::PeersOk).await;
    let unreachable = [
        zeal.next(AlertKind::Unreachable).await,
        zeal.next(AlertKind::Unreachable).await,
    ];
    let mut nodes: Vec<_> = unreachable.iter().filter_map(|a| a.node.clone()).collect();
    let mut ids: Vec<_> = zeal.nodes.iter().map(|n| n.id.clone()).collect();
    nodes.sort();
    ids.sort();
    assert_eq!(nodes, ids);
    zeal.peers(1, &[(2, false), (4, true)]);
    zeal.next(AlertKind::Reachable).await;
}

/// A fake's failed and successful handshakes, which rise on its metrics page, show in its peer
/// set as their rise since its row of a day before: each reason's, and the successful ones'
/// mean ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_peer_set_shows_the_handshakes_since_a_day_before() {
    let opts = Opts {
        peers_every: Some(Duration::from_millis(300)),
        day_old: true,
        ..Opts::default()
    };
    let mut zeal = start_opts(&[fake("start=3551204")], opts).await;
    let peer = json!({"addr": "192.0.2.1:8233", "inbound": false,
        "connection_state": "connected", "subver": "/Zebra:7.3.0/", "version": 170_140});
    for (failed, (ms, n), want) in [
        ([1, 2, 3, 0], (0.5, 2), ([1, 2, 3], 250)),
        ([3, 5, 4, 6], (2.0, 5), ([3, 5, 10], 400)),
    ] {
        let reasons = [
            "obsolete_version",
            "timeout",
            "io_error",
            "connection_closed",
        ];
        let mut page = "# TYPE zcash_net_peer_handshake_failures_total counter\n".to_owned();
        for (reason, n) in reasons.iter().zip(failed) {
            page +=
                &format!("zcash_net_peer_handshake_failures_total{{reason=\"{reason}\"}} {n}\n");
        }
        page += "# TYPE zcash_net_peer_handshake_duration_seconds histogram\n";
        page +=
            &format!("zcash_net_peer_handshake_duration_seconds_sum{{result=\"success\"}} {ms}\n");
        page +=
            &format!("zcash_net_peer_handshake_duration_seconds_count{{result=\"success\"}} {n}\n");
        let file = json!({"peers": [peer.clone()], "metrics": page});
        support::write_control(&zeal.peer_files[0], &file.to_string());
        let shown = |doc: &StatusDoc| {
            let set = doc.nodes[0].peer_set?;
            Some((set.turned_away_24h?, set.handshake_ms_24h?))
        };
        within_limit(ALERT_WITHIN, "the handshakes in the peer set", async {
            zeal.status
                .wait_for(|doc| shown(doc) == Some(want))
                .await
                .expect("the task runs");
        })
        .await;
    }
}

/// DISK LOW from the volumes the sampler publishes, at once while critical, then DISK OK.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disk_low_reads_the_volumes() {
    let (volumes, machine) = watch::channel(None);
    let opts = Opts {
        machine: Some(machine),
        tune: Some(|t| t.disk_for = 1),
        ..Opts::default()
    };
    let mut zeal = start_opts(&[fake("start=3551204")], opts).await;
    let id = zeal.nodes[0].id.clone();
    let reading = |free_gb: u64| {
        Some(MachineResources {
            at: std::time::SystemTime::now(),
            logical_cpus: 4,
            cpu_busy_cores: None,
            memory_total_bytes: 1 << 34,
            memory_available_bytes: None,
            swap_total_bytes: None,
            swap_used_bytes: None,
            commit_bytes: None,
            commit_limit_bytes: None,
            pressure: None,
            volumes: vec![VolumeUsage {
                label: "/mnt/zcash".into(),
                total_bytes: 2_000 << 30,
                free_bytes: free_gb << 30,
                nodes: vec![id.clone()],
                measured_at: std::time::SystemTime::now(),
            }],
        })
    };
    volumes.send_replace(reading(5));
    let low = zeal.next(AlertKind::DiskLow).await;
    assert!(low.text.ends_with(", critical"), "{}", low.text);
    // The reader reads again every minute; here, every half second.
    let ok = within_limit(ALERT_WITHIN, "DISK OK", async {
        loop {
            volumes.send_replace(reading(500));
            tokio::select! {
                alert = zeal.alerts.recv() => {
                    let alert = alert.expect("the task runs");
                    if alert.kind == AlertKind::DiskOk {
                        return alert;
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    })
    .await;
    assert!(
        ok.text.starts_with(&format!("DISK OK {id}: ")),
        "{}",
        ok.text
    );
}
