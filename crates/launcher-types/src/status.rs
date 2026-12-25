//! The status document (docs/ALERTS.md, "Status document"): one snapshot of Zeal, its nodes,
//! their chains and the newest alerts, for `GET /status`, the desktop's overview and the digest.
//! `launcher_core::alerts::status::build` makes it. Times are Unix seconds, and a value not known
//! is `null`. It holds counts only: never a peer's address or user agent, an address book, or the
//! webhook's URL.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    Network, NodeId, NodeKind, NodeProgram, RpcProblemKind,
    alerts::Alert,
    herd::{BlockRef, HerdState},
    history::ReadyWindow,
    map::P2pCost,
    perf::{Distribution, MeanDiff, Paired},
};

/// The most alerts the document carries: the newest.
pub const MAX_ALERTS: usize = 50;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusDoc {
    pub zeal: ZealStatus,
    pub updated_at: u64,
    pub volumes: Vec<VolumeStatus>,
    /// Each network that has a node.
    pub networks: Vec<NetworkStatus>,
    pub nodes: Vec<NodeStatus>,
    /// The newest [`MAX_ALERTS`], oldest first, without their `detail`.
    pub alerts: Vec<Alert>,
}

/// How Zeal runs: the desktop app, or `zeal-headless`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Desktop,
    Headless,
}

/// Zeal itself: its own row's CPU, memory and write rate, and its requests to all its nodes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZealStatus {
    pub version: String,
    pub mode: Mode,
    pub name: String,
    pub started_at: u64,
    pub cpu_cores: Option<f64>,
    pub rss: Option<u64>,
    pub written_bps: Option<u64>,
    /// The sum of the nodes' `zeal_requests_per_min` that are known; `None` while none is.
    pub requests_per_min: Option<u64>,
    pub webhook: Option<WebhookStatus>,
    /// What Network crawling has cost, counts only; `None` while it is off.
    pub p2p: Option<P2pCost>,
}

/// The webhook's queue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookStatus {
    pub pending: u32,
    pub oldest_pending_at: Option<u64>,
    pub last_ok_at: Option<u64>,
    pub dropped: u64,
    /// The first 8 hex digits of the URL's sha256, which tell URLs apart and give none away.
    pub url_hash: String,
}

/// A volume with a node's data folder, in bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeStatus {
    pub mount: String,
    pub free: u64,
    pub total: u64,
}

/// A network, and the alerts about it that are open.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub network: Network,
    /// The herd's top, or without a herd the highest fresh tip.
    pub top: Option<BlockRef>,
    pub herd: HerdState,
    pub chain_stalled: bool,
    pub splits: Vec<SplitStatus>,
    /// UNREACHABLE is open.
    pub unreachable: bool,
    /// Its perf figures; `None` while it has no perf record.
    pub perf: Option<PerfStatus>,
}

/// A network's perf figures (docs/PERF.md, "Figures") over the 24 h up to its newest record,
/// each node's from the records of its current build only. Stale and split records are counted
/// and left out of the rest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfStatus {
    /// It is measured now.
    pub measuring: bool,
    pub tick_ms: u32,
    /// The node the others are compared with.
    pub baseline: Option<NodeId>,
    /// The records kept since Zeal started: a new one changes it.
    pub seq: u64,
    /// Records in the window, and those every node measured now has a `getblock` time for.
    pub blocks: usize,
    pub common_n: usize,
    pub window: [u64; 2],
    pub busy_cores_median: Option<f64>,
    pub stale: usize,
    pub split: usize,
    /// Sightings lost to a full queue since Zeal started, on every network.
    pub dropped: u64,
    /// The blocks a lag difference needs to be shown.
    pub min_n: usize,
    pub nodes: BTreeMap<NodeId, PerfNode>,
    /// Each other node against the baseline.
    pub comparisons: BTreeMap<NodeId, PerfComparison>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfNode {
    /// A Testnet node whose run mines: it shows its own blocks at once, so it gets no lag and
    /// its arrival is never compared.
    #[serde(default)]
    pub mines: bool,
    pub seen: usize,
    pub untimed: usize,
    pub missing: usize,
    pub peers_median: Option<f64>,
    pub lag: LagStatus,
    /// Over the blocks every node measured now has a time for; for a node not measured now,
    /// over its own.
    pub getblock_ms: Distribution,
    pub getblock_fail: Fails,
    /// Its probes over the last 24 h, or since Zeal started.
    pub probes: Probes,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LagStatus {
    pub n: usize,
    pub mean_ms: Option<f64>,
    /// The shares at 0, 1, 2, and 3 or more ticks.
    pub shares: Option<[f64; 4]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fails {
    pub errors: usize,
    pub timeouts: usize,
    pub skipped: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Probes {
    pub ok: u64,
    pub errors: u64,
    pub timeouts: u64,
    pub mean_rtt_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfComparison {
    /// The comparator's lag less the baseline's, over the blocks both have one for.
    pub lag_diff_ms: Option<MeanDiff>,
    pub getblock: Paired,
}

/// A chain split ([`crate::herd::Split`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitStatus {
    pub a: Vec<NodeId>,
    pub b: Vec<NodeId>,
    pub last_common: Option<BlockRef>,
    pub first_divergent: Divergent,
    pub past_rollback: bool,
    /// When CHAIN SPLIT was raised for it; `None` until it is.
    pub since: Option<u64>,
}

/// The first height where a split's sides differ, with each side's hash there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Divergent {
    pub height: u32,
    pub a: String,
    pub b: String,
}

/// A node. Rates are over the last minute, blocks and requests over the last 10.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeStatus {
    pub id: NodeId,
    pub name: String,
    pub kind: NodeKind,
    pub program: ProgramStatus,
    pub version: Option<String>,
    pub network: Network,
    /// Its phase, with the class of a failure: `running`, `backoff`, `failed:port_in_use`.
    pub state: String,
    pub pruned: bool,
    /// Automatic restarts since Zeal started.
    pub restarts: u32,
    pub uptime_secs: Option<u64>,
    pub height: Option<u64>,
    pub headers: Option<u64>,
    /// Blocks below its own estimate of the tip.
    pub behind: Option<u64>,
    pub peers: Option<u32>,
    pub ready: Option<bool>,
    /// The kind of Zeal's failing calls to its RPC.
    pub rpc_error: Option<RpcProblemKind>,
    /// STALLED is open.
    pub stalled: bool,
    /// Its current run's WARN and ERROR lines.
    pub logs: LogStatus,
    pub now: Option<NowStatus>,
    pub lifetime: Option<LifetimeStatus>,
    pub data_bytes: Option<u64>,
    /// Its sync record; `None` for a node that synced before Zeal saw it.
    pub sync: Option<SyncStatus>,
    pub efficiency: Option<Efficiency>,
    pub eos: Option<EosStatus>,
    pub zeal_requests_per_min: Option<u64>,
    /// From a PeerWatch sample the alerts may read.
    pub peer_set: Option<PeerSetStatus>,
    /// Its address book's gauges.
    pub book: Option<BookStatus>,
    /// Its ready time in the last 24 h; `None` without one.
    pub day: Option<DayStatus>,
}

/// A node's ready window over the last 24 h, with its CPU as % of a core and its hours.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DayStatus {
    /// `None` while its CPU-seconds are not known ([`ReadyWindow::cpu_secs`]).
    pub cpu_pct: Option<f64>,
    pub hours: f64,
    #[serde(flatten)]
    pub window: ReadyWindow,
}

/// A node's program, as [`NodeProgram`] writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramStatus {
    #[serde(flatten)]
    pub program: NodeProgram,
    /// A release's verification: `sigstore` (Zebra) or `minisign` (Zakura).
    pub verified: Option<String>,
    pub commit: Option<String>,
    /// The binary's.
    pub sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogStatus {
    pub warn: u64,
    pub error: u64,
}

/// Bytes are per second.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NowStatus {
    pub cpu_cores: Option<f64>,
    pub rss: Option<u64>,
    pub read_bps: Option<u64>,
    pub write_bps: Option<u64>,
    pub net_in_bps: Option<u64>,
    pub net_out_bps: Option<u64>,
    pub blocks_per_min: Option<f64>,
    /// Open files (handles on Windows), from its newest row.
    pub fds: Option<u32>,
    /// Linux only: its main process's soft limit of open files, read with them every 30 s.
    pub fd_limit: Option<u32>,
}

/// Its lifetime counters.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LifetimeStatus {
    pub cpu_secs: f64,
    pub read: u64,
    pub written: u64,
    pub net_in: Option<u64>,
    pub net_out: Option<u64>,
    pub up_secs: u64,
    /// The most memory its current run used.
    pub peak_rss: Option<u64>,
}

/// Its sync record (docs/ALERTS.md), with the costs up to its sync.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub first_started_at: u64,
    pub start_height: Option<u64>,
    pub synced_at: Option<u64>,
    pub wall_secs: Option<u64>,
    pub run_secs: Option<u64>,
    pub cpu_secs: Option<f64>,
    pub written: Option<u64>,
    /// The cores Zeal and the other nodes, then the rest of the computer, used from its first
    /// start to SYNCED, over the seconds Zeal recorded then; `None` without the load at both.
    pub sibling_cores: Option<f64>,
    pub elsewhere_cores: Option<f64>,
}

/// Costs per block: over the sync, from the first start to the sync or, while it syncs, to now,
/// once it spans 1,000 blocks; and at the tip over the node's ready time in the last 24 h (the
/// ready window, [`NodeStatus::day`]), once it spans 100.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Efficiency {
    pub sync: Option<PerBlock>,
    pub tip_24h: Option<PerBlock>,
    pub data_per_block: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerBlock {
    pub cpu_secs_per_kblock: f64,
    pub written_per_block: u64,
    pub net_in_per_block: Option<u64>,
}

/// When its release halts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EosStatus {
    pub block_height: u64,
    pub estimated_time: u64,
}

/// Its connected peers, and how many joined and left in the last 24 h, with its failed TCP
/// handshakes and its successful ones' mean ms: each of these `None` while a row from a day
/// before is missing, or its counter fell, and the mean also without a handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSetStatus {
    #[serde(rename = "in")]
    pub inbound: u16,
    #[serde(rename = "out")]
    pub outbound: u16,
    pub joined_24h: Option<u32>,
    pub left_24h: Option<u32>,
    /// Outbound peers in their largest IPv4 /16 or IPv6 /32.
    pub out_top_group: u16,
    /// From its first inbound peer; not after 6 h of Running without one; `None` before either.
    pub reachable: Option<bool>,
    /// `[obsolete version, timeout, other]`.
    pub turned_away_24h: Option<[u32; 3]>,
    pub handshake_ms_24h: Option<u64>,
    /// The sample's ping times' p50 and p90, and its peers whose ping has waited over 10 s.
    pub rtt_ms: Option<[u16; 2]>,
    pub ping_stalled: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookStatus {
    pub live: u16,
    pub stale: u16,
    pub pending: u16,
    pub new: u16,
    pub failed: u16,
}
