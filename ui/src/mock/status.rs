//! The mock status document's figures for the Overview's table: each node's rates now, its
//! lifetime, its sync and its day at the tip, and Zeal's own row.
//!
//! A node's figures now (its phase, CPU, memory, I/O, open files and data) are those its
//! Dashboard shows: its newest resource sample and statistics ([`Live`]), so the rows differ as
//! the nodes do. Zakura runs pruned and keeps less data than an archive zebrad; a node that is
//! not running has no figures now. The figures over its life, its sync, its efficiency and its
//! day are the same round figures for every node, as the mock's comparison has, so the mock (and
//! a screenshot of it) ranks no node, nor any implementation, above another: no figure is bold.
//! zebrad has raised its limit of open files (`resources::Root::fd_limit`).

use launcher_types::{
    Network, NodeKind, NodeResources, NodeStats, Phase, Status,
    history::ReadyWindow,
    map::P2pCost,
    status::{
        DayStatus, Efficiency, LifetimeStatus, NodeStatus, NowStatus, PerBlock, StatusDoc,
        SyncStatus,
    },
};

const GIB: u64 = 1 << 30;

/// What a node's Dashboard shows of it now, for its row of the status document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Live {
    pub phase: Phase,
    /// Its newest resource sample, while it has a pid.
    pub usage: Option<Usage>,
    /// Its statistics' height, peers and readiness.
    pub height: Option<u64>,
    pub peers: Option<u32>,
    pub ready: Option<bool>,
    /// Its data folder's size; `None` to estimate it from its height ([`data_bytes`]).
    pub data_bytes: Option<u64>,
}

/// What the status document reads of a resource sample, its rates over the run.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub cores: Option<f64>,
    pub memory: u64,
    pub peak_memory: u64,
    pub read_bps: Option<u64>,
    pub write_bps: Option<u64>,
    pub fds: Option<u32>,
    pub fd_limit: Option<u32>,
}

impl From<&NodeResources> for Usage {
    fn from(sample: &NodeResources) -> Self {
        // A mock run's figures are finite and not negative: `as` rounds them down.
        let per_sec = |total: Option<u64>| {
            total.map(|bytes| (bytes as f64 / sample.run_secs.max(1.0)) as u64)
        };
        Usage {
            cores: sample.cpu_cores,
            memory: sample.memory_bytes,
            peak_memory: sample.peak_memory_bytes,
            read_bps: per_sec(sample.read_bytes),
            write_bps: per_sec(sample.written_bytes),
            fds: sample.descriptors,
            fd_limit: sample.fd_limit,
        }
    }
}

impl Live {
    /// What a node's Dashboard shows: its phase, its newest sample and its statistics.
    pub fn of(status: &Status, sample: Option<&NodeResources>, stats: Option<&NodeStats>) -> Self {
        Live {
            phase: status.phase.clone(),
            usage: sample.map(Usage::from),
            height: stats.map(|stats| stats.height),
            peers: stats.map(|stats| stats.peers),
            // A tip estimate within 2 blocks is the tip, for a node whose RPC does not say.
            ready: stats
                .map(|stats| (stats.ready).unwrap_or(stats.height + 2 >= stats.estimated_height)),
            data_bytes: None,
        }
    }

    /// A running node of `kind` on `network` at the tip, with figures that follow from those
    /// alone, near the herd's at the tip (`resources::herd_load`) without jitter: for the
    /// native tests, which have no mock running.
    #[cfg(test)]
    pub fn typical(kind: NodeKind, network: Network) -> Self {
        let (cores, memory, read, written, fds) = match (kind, network) {
            (NodeKind::Zakura, Network::Testnet) => (0.1, 1.2, 50_000, 200_000, 260),
            (NodeKind::Zakura, Network::Mainnet) => (0.12, 2.6, 80_000, 300_000, 310),
            (NodeKind::Zebrad, Network::Testnet) => (0.15, 1.9, 50_000, 200_000, 380),
            (NodeKind::Zebrad, Network::Mainnet) => (0.25, 3.2, 100_000, 400_000, 412),
        };
        // Cast: the figures above are small, positive and finite.
        let gib = |value: f64| (value * GIB as f64) as u64;
        Live {
            phase: Phase::Running,
            usage: Some(Usage {
                cores: Some(cores),
                memory: gib(memory),
                peak_memory: gib(memory * 1.4),
                read_bps: Some(read),
                write_bps: Some(written),
                fds: Some(fds),
                fd_limit: Some(super::resources::root_of(kind).fd_limit),
            }),
            height: Some(3_160_000),
            peers: Some(8),
            ready: Some(true),
            data_bytes: None,
        }
    }
}

/// The size of a node's data at `height`: an archive keeps every block (Mainnet's are larger),
/// a pruned node a window of recent blocks and the state, about 12 GB on Mainnet and 4 GB on
/// Testnet, a little more as it grows.
fn data_bytes(pruned: bool, network: Network, height: u64) -> u64 {
    match (pruned, network) {
        (false, Network::Mainnet) => height * 84_000,
        (false, Network::Testnet) => height * 9_300,
        (true, Network::Mainnet) => 12_400_000_000 + (height % 10_000) * 120_000,
        (true, Network::Testnet) => 3_900_000_000 + (height % 10_000) * 40_000,
    }
}

/// `phase`'s wire name, as the backend's status document writes it, without a failure's class.
fn state(phase: &Phase) -> &'static str {
    match phase {
        Phase::Stopped => "stopped",
        Phase::Starting => "starting",
        Phase::Running => "running",
        Phase::Stopping => "stopping",
        Phase::Backoff { .. } => "backoff",
        Phase::Failed { .. } => "failed",
    }
}

/// `node`'s phase, statistics, data and figures now from `live`: figures now only while it has
/// a process (starting, running or stopping), and a height, peers and readiness while it runs.
fn now_from(node: &mut NodeStatus, live: &Live) {
    node.pruned = node.kind != NodeKind::Zebrad;
    node.state = state(&live.phase).into();
    let running = live.phase == Phase::Running;
    let spawned = matches!(
        live.phase,
        Phase::Starting | Phase::Running | Phase::Stopping
    );
    node.ready = running.then(|| live.ready.unwrap_or(true));
    node.height = live.height.filter(|_| running);
    node.peers = live.peers.filter(|_| running);
    let height = live.height.unwrap_or(3_160_000);
    node.data_bytes = Some(
        live.data_bytes
            .unwrap_or_else(|| data_bytes(node.pruned, node.network, height)),
    );
    node.now = live.usage.filter(|_| spawned).map(|usage| {
        // The network follows the peers, and the rate at the tip is a block a minute or so; a
        // node catching up or starting has no rate measured yet, as its Dashboard says.
        let peers = live.peers.map(u64::from);
        NowStatus {
            cpu_cores: usage.cores,
            rss: Some(usage.memory),
            read_bps: usage.read_bps,
            write_bps: usage.write_bps,
            net_in_bps: peers.map(|peers| peers * 62_500),
            net_out_bps: peers.map(|peers| peers * 25_000),
            blocks_per_min: (node.ready == Some(true)).then_some(1.0),
            fds: usage.fds,
            fd_limit: usage.fd_limit,
        }
    });
}

/// Fills `doc`'s nodes and Zeal's row with the mock's figures, at the document's time, each
/// node's figures now from `live` of it.
pub(super) fn fill(doc: &mut StatusDoc, live: &dyn Fn(&NodeStatus) -> Live) {
    let now = doc.updated_at;
    let (synced, started) = (now.saturating_sub(86_400), now.saturating_sub(3 * 86_400));
    for node in &mut doc.nodes {
        let live = live(node);
        now_from(node, &live);
        let peak = live.usage.map_or(6 * GIB, |usage| usage.peak_memory);
        node.lifetime = Some(LifetimeStatus {
            cpu_secs: 200_000.0,
            read: 500 * GIB,
            written: 900 * GIB,
            net_in: Some(300 * GIB),
            net_out: Some(100 * GIB),
            up_secs: 3 * 86_400,
            peak_rss: Some(peak),
        });
        node.sync = Some(SyncStatus {
            first_started_at: started,
            start_height: Some(0),
            synced_at: Some(synced),
            wall_secs: Some(synced - started),
            run_secs: Some(synced - started),
            cpu_secs: Some(158_000.0),
            written: Some(790_000_000_000),
            sibling_cores: Some(1.0),
            elsewhere_cores: Some(0.5),
        });
        node.efficiency = Some(Efficiency {
            sync: Some(PerBlock {
                cpu_secs_per_kblock: 50.0,
                written_per_block: 250_000,
                net_in_per_block: Some(100_000),
            }),
            tip_24h: Some(PerBlock {
                cpu_secs_per_kblock: 10.0,
                written_per_block: 2_000_000,
                net_in_per_block: None,
            }),
            data_per_block: Some(100_000),
        });
        node.day = Some(DayStatus {
            cpu_pct: Some(50.0),
            hours: 24.0,
            window: ReadyWindow {
                cpu_secs: Some(43_200.0),
                secs: 86_400,
                rss_peak: 6 * GIB,
                written: Some(6_912_000_000),
                blocks: 3_456,
                peer_secs: 8 * 86_400,
                net_bytes: 6_000_000_000,
            },
        });
    }
    let zeal = &mut doc.zeal;
    (zeal.cpu_cores, zeal.rss, zeal.written_bps) = (Some(0.05), Some(90 << 20), Some(10_000));
    zeal.requests_per_min = Some(12 * u64::try_from(doc.nodes.len()).unwrap_or(0));
    zeal.p2p = Some(P2pCost {
        since: now.saturating_sub(3_600),
        cpu_ms: 36_000,
        bytes_in: 20_000_000,
        bytes_out: 5_000_000,
        dials: 400,
        open: 8,
        asked: 120,
        paused: false,
    });
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use launcher_types::{ExitClass, NodeId, NodeInfo};

    use super::*;

    fn info(id: &str, kind: NodeKind, network: Network) -> NodeInfo {
        NodeInfo {
            id: NodeId::new(id).expect("a valid slug"),
            kind,
            network,
            ..crate::node_state::placeholder()
        }
    }

    /// The rows differ as the nodes do: a pruned Zakura keeps less data than an archive zebrad
    /// and uses other CPU and memory, and a node that is not running has no figures now.
    #[test]
    fn each_node_reports_its_own_figures_and_none_while_not_running() {
        let nodes = [
            info("zebrad-mainnet", NodeKind::Zebrad, Network::Mainnet),
            info("zakura-mainnet", NodeKind::Zakura, Network::Mainnet),
            info("zebrad-testnet", NodeKind::Zebrad, Network::Testnet),
            info("zakura-testnet", NodeKind::Zakura, Network::Testnet),
        ];
        let at = UNIX_EPOCH + Duration::from_secs(1_765_000_000);
        let doc = super::super::nodes::status_doc(&nodes, at);
        let [zebrad, zakura, ..] = &doc.nodes[..] else {
            panic!("four nodes");
        };
        assert!(zakura.pruned && !zebrad.pruned);
        assert!(zakura.data_bytes < zebrad.data_bytes, "{doc:?}");
        let (zebrad_now, zakura_now) = (zebrad.now.expect("runs"), zakura.now.expect("runs"));
        assert_ne!(zebrad_now.cpu_cores, zakura_now.cpu_cores);
        assert_ne!(zebrad_now.rss, zakura_now.rss);
        let data: Vec<_> = doc.nodes.iter().map(|n| n.data_bytes).collect();
        assert!(
            (1..data.len()).all(|k| !data[..k].contains(&data[k])),
            "{data:?}"
        );

        for phase in [
            Phase::Stopped,
            Phase::Failed {
                class: ExitClass::Crash,
            },
            Phase::Backoff {
                until: at,
                crashes: 1,
            },
        ] {
            let mut node = doc.nodes[0].clone();
            let live = Live {
                phase: phase.clone(),
                ..Live::typical(NodeKind::Zebrad, Network::Mainnet)
            };
            now_from(&mut node, &live);
            assert_eq!(
                (node.now, node.height, node.ready),
                (None, None, None),
                "{phase:?}"
            );
            assert!(node.data_bytes.is_some(), "its data stays on disk");
        }
    }
}
