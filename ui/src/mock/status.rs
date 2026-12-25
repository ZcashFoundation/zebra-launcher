//! The mock status document's figures for the Overview's table: each node's rates now, its
//! lifetime, its sync and its day at the tip, and Zeal's own row. Every node has the same round
//! figures, as the mock's comparison has, so the mock (and a screenshot of it) compares no node,
//! nor any implementation, with another: no figure is bold. Zakura runs pruned, and zebrad has
//! raised its limit of open files (`resources::Root::fd_limit`).

use launcher_types::{
    NodeKind,
    history::ReadyWindow,
    map::P2pCost,
    status::{DayStatus, Efficiency, LifetimeStatus, NowStatus, PerBlock, StatusDoc, SyncStatus},
};

const GIB: u64 = 1 << 30;

/// Fills `doc`'s nodes and Zeal's row with the mock's figures, at the document's time.
pub(super) fn fill(doc: &mut StatusDoc) {
    let now = doc.updated_at;
    let (synced, started) = (now.saturating_sub(86_400), now.saturating_sub(3 * 86_400));
    for node in &mut doc.nodes {
        let zebrad = node.kind == NodeKind::Zebrad;
        node.pruned = !zebrad;
        node.ready = Some(true);
        node.height = Some(3_160_000);
        node.peers = Some(8);
        node.now = Some(NowStatus {
            cpu_cores: Some(0.5),
            rss: Some(4 * GIB),
            read_bps: Some(1_000_000),
            write_bps: Some(2_000_000),
            net_in_bps: Some(500_000),
            net_out_bps: Some(200_000),
            blocks_per_min: Some(1.0),
            fds: Some(400),
            fd_limit: Some(if zebrad { 16_384 } else { 1_024 }),
        });
        node.lifetime = Some(LifetimeStatus {
            cpu_secs: 200_000.0,
            read: 500 * GIB,
            written: 900 * GIB,
            net_in: Some(300 * GIB),
            net_out: Some(100 * GIB),
            up_secs: 3 * 86_400,
            peak_rss: Some(6 * GIB),
        });
        node.data_bytes = Some(316_000_000_000);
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
