//! The mock's metrics page: a snapshot every [`METRICS_INTERVAL`], as the backend reads it,
//! with plausible, moving values for every series the dashboard reads, derived from the node
//! statistics so the two agree. Names are the wire names (underscores); zebrad labels the
//! `zcash_*` gauges with the network.

use std::time::SystemTime;

use launcher_types::{
    MetricFamily, MetricKind, MetricSample, MetricsSnapshot, NodeStats, metrics::METRICS_INTERVAL,
};
use leptos::prelude::*;

use super::{Scenario, mock};

/// The final checkpoint of zebrad 7.0.0 on Mainnet: full validation runs above it.
const FINAL_CHECKPOINT: f64 = 2_900_000.0;

/// The protocol version of an old zcashd (NU5), below zebrad 7.0.0's minimum on Mainnet.
const REFUSED_PEER_VERSION: f64 = 170_100.0;

/// What the snapshot is built from.
pub(super) struct MetricsInput<'a> {
    pub stats: &'a NodeStats,
    /// Metrics ticks since the launcher opened (one per [`METRICS_INTERVAL`]), for the moving
    /// values.
    pub tick: u64,
    /// The height the current run started at: zebrad's counters begin at zero with each run.
    pub run_height_base: u64,
    /// The size of the chain state on disk.
    pub state_bytes: u64,
    pub scenario: Scenario,
    pub at: SystemTime,
}

fn family(name: &str, kind: MetricKind, labels: &[(&str, &str)], value: f64) -> MetricFamily {
    MetricFamily {
        name: name.to_owned(),
        kind,
        help: None,
        samples: vec![MetricSample {
            name: name.to_owned(),
            labels: labels
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            value,
        }],
    }
}

fn gauge(name: &str, value: f64) -> MetricFamily {
    family(name, MetricKind::Gauge, &[], value)
}

fn counter(name: &str, value: f64) -> MetricFamily {
    family(name, MetricKind::Counter, &[], value)
}

/// A `zcash_*` gauge, labelled with the network as zebrad's are.
fn net_gauge(name: &str, value: f64) -> MetricFamily {
    family(name, MetricKind::Gauge, &[("network", "main")], value)
}

/// A counter with one sample per label set, as zebrad counts handshake failures by reason.
fn labelled_counter(name: &str, samples: &[(&[(&str, &str)], f64)]) -> MetricFamily {
    MetricFamily {
        samples: samples
            .iter()
            .flat_map(|(labels, value)| family(name, MetricKind::Counter, labels, *value).samples)
            .collect(),
        ..family(name, MetricKind::Counter, &[], 0.0)
    }
}

/// A snapshot derived from the mock's node statistics.
pub(super) fn snapshot(input: &MetricsInput<'_>) -> MetricsSnapshot {
    let stats = input.stats;
    // A tick count stays far below 2^53, so the cast is exact.
    let tick = input.tick as f64;
    // Seconds since the launcher opened: the counters grow by the second, whatever the
    // interval.
    let secs = tick * METRICS_INTERVAL.as_secs_f64();
    let height = stats.height as f64;
    let behind = stats.estimated_height.saturating_sub(stats.height) as f64;
    let verified_this_run = stats.height.saturating_sub(input.run_height_base) as f64;
    let peers = f64::from(stats.peers);
    let syncing = behind > 1.0 && input.scenario == Scenario::Normal;
    // Block downloads only while catching up; a few in flight at the tip.
    let in_flight = match input.scenario {
        Scenario::Normal if syncing => 40.0 + (tick % 7.0) * 3.0,
        Scenario::Normal => (tick % 3.0).floor(),
        Scenario::Stalled => 2.0,
        Scenario::NoPeers => 0.0,
    };
    // Peers refused for an obsolete protocol version this run.
    let obsolete = if input.scenario == Scenario::NoPeers {
        0.0
    } else {
        1.0
    };
    let mut snapshot = MetricsSnapshot {
        at: input.at,
        families: vec![
            net_gauge("zcash_net_peers", peers),
            net_gauge("zcash_net_peers_version_connected", peers),
            gauge("pool_num_ready", (peers - 1.0).max(0.0)),
            gauge("pool_num_unready", peers.min(1.0)),
            gauge("sync_downloads_in_flight", in_flight),
            gauge("sync_estimated_distance_to_tip", behind),
            gauge(
                "sync_estimated_network_tip_height",
                stats.estimated_height as f64,
            ),
            gauge("sync_prospective_tips_len", if syncing { 1.0 } else { 0.0 }),
            gauge("checkpoint_verified_height", FINAL_CHECKPOINT),
            gauge("checkpoint_verified_count", FINAL_CHECKPOINT / 400.0),
            net_gauge("zcash_chain_verified_block_height", height),
            gauge("state_finalized_block_height", height - 100.0),
            gauge("state_memory_best_chain_length", 100.0),
            gauge("state_memory_chain_count", 1.0),
            gauge(
                "zebra_state_rocksdb_total_disk_size_bytes",
                input.state_bytes as f64 + secs * 2_500_000.0,
            ),
            gauge(
                "zebra_state_rocksdb_live_data_size_bytes",
                input.state_bytes as f64 + secs * 2_450_000.0,
            ),
            gauge(
                "zebra_state_rocksdb_total_memory_size_bytes",
                1_200_000_000.0 + (tick % 12.0) * 8_000_000.0,
            ),
            gauge(
                "zebra_state_rocksdb_block_cache_usage_bytes",
                420_000_000.0 + (tick % 9.0) * 3_000_000.0,
            ),
            net_gauge(
                "zcash_mempool_size_transactions",
                stats.mempool_transactions as f64,
            ),
            net_gauge(
                "zcash_mempool_size_bytes",
                stats.mempool_transactions as f64 * 1_850.0,
            ),
            net_gauge(
                "zcash_mempool_cost_bytes",
                stats.mempool_transactions as f64 * 2_100.0,
            ),
            counter("zcash_chain_verified_block_total", verified_this_run),
            counter("sync_downloaded_block_count", verified_this_run + 60.0),
            counter("sync_verified_block_count", verified_this_run),
            counter(
                "state_finalized_block_count",
                (verified_this_run - 100.0).max(0.0),
            ),
            // About 1.2 MB/s in and 0.3 MB/s out while syncing, with some unevenness.
            counter(
                "zcash_net_in_bytes_total",
                secs * 1_200_000.0 + (tick % 4.0) * 900_000.0,
            ),
            counter(
                "zcash_net_out_bytes_total",
                secs * 300_000.0 + (tick % 3.0) * 200_000.0,
            ),
            counter("zcash_net_in_messages", secs * 240.0),
            counter("zcash_net_out_messages", secs * 190.0),
            labelled_counter(
                "zcash_net_peer_handshake_failures_total",
                &[
                    (&[("reason", "timeout")], 2.0 + (secs / 500.0).floor()),
                    (&[("reason", "connection_closed")], 1.0),
                ],
            ),
            counter("rpc_requests_total", secs * 0.4 + 4.0),
            counter("rpc_errors_total", 0.0),
        ],
    };
    // zebrad counts the refusals by version and keeps the newest refused peer's protocol
    // version, from its first refusal on.
    if obsolete > 0.0 {
        snapshot.families.push(labelled_counter(
            "zcash_net_peers_obsolete",
            &[(
                &[("remote_version", "170100"), ("min_version", "170120")],
                obsolete,
            )],
        ));
        snapshot.families.push(gauge(
            "zcash_net_peers_version_obsolete",
            REFUSED_PEER_VERSION,
        ));
    }
    snapshot
}

pub async fn get_metrics() -> Option<MetricsSnapshot> {
    super::sleep(50).await;
    mock().metrics.get_untracked()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn stats(height: u64, peers: u32) -> NodeStats {
        NodeStats {
            best: None,
            height,
            estimated_height: 3_120_000,
            verification_progress: height as f64 / 3_120_000.0,
            peers,
            mempool_transactions: 24,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: UNIX_EPOCH,
        }
    }

    fn input(stats: &NodeStats, tick: u64, scenario: Scenario) -> MetricsInput<'_> {
        MetricsInput {
            stats,
            tick,
            run_height_base: 2_950_000,
            state_bytes: 248_300_000_000,
            scenario,
            at: UNIX_EPOCH + METRICS_INTERVAL * u32::try_from(tick).expect("a test's tick fits"),
        }
    }

    #[test]
    fn series_the_dashboard_reads_are_present_and_move() {
        let early = stats(2_950_400, 10);
        let first = snapshot(&input(&early, 0, Scenario::Normal));
        let later = snapshot(&input(&stats(2_951_000, 10), 6, Scenario::Normal));
        for name in [
            "zcash_net_peers",
            "pool_num_ready",
            "pool_num_unready",
            "sync_downloads_in_flight",
            "sync_estimated_distance_to_tip",
            "checkpoint_verified_height",
            "state_memory_chain_count",
            "zebra_state_rocksdb_total_disk_size_bytes",
            "zebra_state_rocksdb_total_memory_size_bytes",
            "zebra_state_rocksdb_block_cache_usage_bytes",
            "zcash_mempool_size_bytes",
        ] {
            assert!(first.gauge(name).is_some(), "{name}");
        }
        for name in [
            "zcash_chain_verified_block_total",
            "zcash_net_in_bytes_total",
            "zcash_net_out_bytes_total",
        ] {
            assert!(first.counter(name).is_some(), "{name}");
            assert!(
                later.counter(name).unwrap() > first.counter(name).unwrap(),
                "{name} grows"
            );
        }
        // A handshake fails now and then, not every ten seconds, for more than one reason.
        assert_eq!(
            first.total("zcash_net_peer_handshake_failures_total"),
            Some(3.0)
        );
        assert_eq!(
            first.counter("zcash_net_peer_handshake_failures_total"),
            None,
            "labelled by reason, as zebrad's"
        );
        assert_eq!(
            snapshot(&input(&early, 40, Scenario::Normal))
                .total("zcash_net_peer_handshake_failures_total"),
            Some(5.0),
            "one more every 500 s: two more after 20 min"
        );
        assert_eq!(first.total("zcash_net_peers_obsolete"), Some(1.0));
        assert_eq!(first.gauge("zcash_net_peers"), Some(10.0));
        assert_eq!(
            first.gauge("zcash_net_peers_version_obsolete"),
            Some(170_100.0),
            "a protocol version, not a count"
        );
        assert_eq!(first.gauge("pool_num_ready"), Some(9.0));
        assert_eq!(first.gauge("pool_num_unready"), Some(1.0));
        assert_eq!(
            first.counter("zcash_chain_verified_block_total"),
            Some(400.0)
        );
        assert_eq!(
            later.counter("zcash_chain_verified_block_total"),
            Some(1_000.0)
        );
        assert_eq!(
            first.gauge("sync_estimated_distance_to_tip"),
            Some(169_600.0)
        );
        assert!(
            later
                .gauge("zebra_state_rocksdb_total_disk_size_bytes")
                .unwrap()
                > first
                    .gauge("zebra_state_rocksdb_total_disk_size_bytes")
                    .unwrap()
        );
        // The network-labelled gauges still read as single values.
        assert_eq!(
            first.family("zcash_net_peers").unwrap().samples[0].labels,
            vec![("network".to_string(), "main".to_string())]
        );
        assert_eq!(first.at, UNIX_EPOCH);
        assert_eq!(later.at, UNIX_EPOCH + Duration::from_secs(180));
        // The counters grow by the second, as they did at 10 s reads.
        let in_rate = (later.counter("zcash_net_in_bytes_total").unwrap()
            - first.counter("zcash_net_in_bytes_total").unwrap())
            / 180.0;
        assert!((1_150_000.0..1_250_000.0).contains(&in_rate), "{in_rate}");
    }

    #[test]
    fn scenarios_shape_the_peer_and_sync_gauges() {
        let none = snapshot(&input(&stats(2_950_400, 0), 2, Scenario::NoPeers));
        assert_eq!(none.gauge("zcash_net_peers"), Some(0.0));
        assert_eq!(none.gauge("pool_num_ready"), Some(0.0));
        assert_eq!(none.gauge("pool_num_unready"), Some(0.0));
        assert_eq!(none.gauge("sync_downloads_in_flight"), Some(0.0));
        assert_eq!(
            none.gauge("zcash_net_peers_version_obsolete"),
            None,
            "nothing refused yet"
        );
        assert_eq!(none.total("zcash_net_peers_obsolete"), None);
        let stalled = snapshot(&input(&stats(2_950_400, 10), 2, Scenario::Stalled));
        assert_eq!(stalled.gauge("sync_downloads_in_flight"), Some(2.0));
        let tip = snapshot(&input(&stats(3_120_000, 10), 2, Scenario::Normal));
        assert_eq!(tip.gauge("sync_estimated_distance_to_tip"), Some(0.0));
        assert!(tip.gauge("sync_downloads_in_flight").unwrap() < 3.0);
    }
}
