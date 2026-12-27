//! Perf records (docs/PERF.md): one per block a network's probed nodes showed, as Zeal stores
//! them, a JSON line each. Short keys keep a line near 500 B with 4 nodes.

pub mod stats;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{NodeId, herd::BuildTag, status::PerfStatus};

/// The chart points of a [`PerfView`] (about 5 h at 25 s blocks), and its latest blocks.
pub const POINTS: usize = 720;
pub const LATEST: usize = 10;

/// One block, as the probed nodes of its network showed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfBlock {
    #[serde(rename = "h")]
    pub height: u32,
    /// Its hash, hex as zebrad writes it.
    #[serde(rename = "id")]
    pub hash: String,
    /// The wall clock of `t0`'s probe (the first timed sighting), or of the record's first
    /// sighting when none was timed, in Unix ms.
    #[serde(rename = "at")]
    pub at_ms: u64,
    /// Its size in bytes and its transactions, from the first `getblock` answer.
    #[serde(rename = "sz", default)]
    pub size: Option<u32>,
    #[serde(rename = "tx", default)]
    pub tx_count: Option<u32>,
    /// The probes' tick, which a lag counts in.
    #[serde(rename = "t")]
    pub tick_ms: u32,
    /// The computer's busy cores over the minute before the record opened.
    #[serde(rename = "bc", default)]
    pub busy_cores: Option<f32>,
    #[serde(rename = "f", default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<Flag>,
    /// The nodes that were eligible for it, by id.
    #[serde(rename = "n")]
    pub nodes: BTreeMap<String, Obs>,
}

/// Why a record is left out of the statistics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flag {
    /// Another block at its height won.
    Stale,
    /// The herd reported a chain split on its network while it was open.
    Split,
}

/// One node's part of a record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Obs {
    #[serde(rename = "o")]
    pub outcome: Outcome,
    /// How much later than `t0` it showed the block: set only when both are timed.
    #[serde(rename = "l", default, skip_serializing_if = "Option::is_none")]
    pub lag_ms: Option<u32>,
    /// Its `getblock` of the block; `None` when it never asked, having shown a later block.
    #[serde(rename = "g", default, skip_serializing_if = "Option::is_none")]
    pub getblock: Option<Rtt>,
    /// Its peer count at the sighting, and the median ping time of its peers, in ms.
    #[serde(rename = "pc", default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<u16>,
    #[serde(rename = "rt", default, skip_serializing_if = "Option::is_none")]
    pub rtt_p50: Option<u16>,
    /// The build it ran, which the statistics restart at.
    #[serde(rename = "b", default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildTag>,
}

/// Whether a node showed a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// At a timed probe.
    Seen,
    /// At an untimed probe, through a reorg, or found on its chain at the 10 min check.
    Untimed,
    /// Not on its chain 10 minutes after `t0`.
    Missing,
}

/// How a `getblock` went.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rtt {
    /// Answered in this many ms.
    Ms(f64),
    Error,
    Timeout,
    /// Two were in flight already.
    Skipped,
}

/// A node's values over a set of blocks ([`stats::distribution`]).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Distribution {
    pub n: usize,
    pub mean: Option<f64>,
    pub median: Option<f64>,
    /// The half-sample mode (docs/PERF.md, "Statistics").
    pub mode: Option<f64>,
    /// The 95th and 99th percentiles, given from 100 values on.
    pub p95: Option<f64>,
    pub p99: Option<f64>,
}

/// A comparator against the baseline, over the blocks that both have a value for.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Paired {
    /// The median of comparator / baseline over the `n` blocks whose baseline value is not 0:
    /// not a ratio of medians.
    pub ratio: Option<f64>,
    pub n: usize,
    /// The median of comparator − baseline over all `saving_n` blocks.
    #[serde(rename = "saving_ms")]
    pub saving: Option<f64>,
    pub saving_n: usize,
}

/// The mean of a pair's lag differences, with its 95 % interval.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeanDiff {
    pub n: usize,
    pub mean: f64,
    /// mean ∓ 1.96 · s / √n, where s is the sample standard deviation.
    pub lo: f64,
    pub hi: f64,
}

/// A network's Performance page (docs/PERF.md, "The Performance page"), for `get_perf_view`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfView {
    /// New at each start of the Alerts task, and whenever the page changes other than by a new
    /// record. A client memoizes the page on `rev` and `summary.seq`, and when `rev` changes
    /// drops its points and asks again with no `since`. It starts at a clock in ms since 1970
    /// and counts up by one per change, so it stays below 2^53, the largest integer the page's
    /// JavaScript holds exactly.
    pub rev: u64,
    /// The status document's figures of the network.
    pub summary: PerfStatus,
    pub headline: BTreeMap<NodeId, Headline>,
    /// The network's nodes, in the order of each point's `nodes`.
    pub ids: Vec<NodeId>,
    /// The newest [`POINTS`] records not flagged, by `at`.
    pub points: Vec<Point>,
    /// Over the 7 days kept, "All sizes" and each size bin, and each transactions bin, with a
    /// block.
    pub by_size: Vec<BinRow>,
    pub by_tx: Vec<BinRow>,
    /// The newest [`LATEST`] records, newest first, flagged ones too.
    pub latest: Vec<LatestBlock>,
}

/// A comparator against the baseline in the digest's words: arrival, `getblock`'s ratio, and its
/// median saving with the blocks it spans.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Headline {
    pub arrival: String,
    pub getblock: String,
    pub saving: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    /// Its place among the records kept since Zeal started.
    pub seq: u64,
    pub at_ms: u64,
    pub height: u32,
    /// Each node of [`PerfView::ids`], `None` where it has neither a lag nor a `getblock` time:
    /// its lag and their rolling mean, then its `getblock` time and their rolling median, in ms
    /// to 0.01. A trend spans the node's last 15 points, and a gap over 10 minutes starts it
    /// again.
    pub nodes: Vec<Option<[Option<f32>; 4]>>,
}

/// A row of the tables by size and by transactions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BinRow {
    pub bin: String,
    /// Its blocks every node measured now has a `getblock` time for, as the distribution's.
    pub n: usize,
    /// Each node's median `getblock` time over those blocks (a node not measured now, over its
    /// own), and its mean lag over its own.
    pub nodes: BTreeMap<NodeId, [Option<f64>; 2]>,
    /// Each comparator: `getblock`'s ratio as the headline words it, and its lag less the
    /// baseline's.
    pub comparisons: BTreeMap<NodeId, (String, Option<MeanDiff>)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LatestBlock {
    pub height: u32,
    pub size: Option<u32>,
    pub flag: Option<Flag>,
    /// Each node's outcome, lag and `getblock`.
    pub nodes: BTreeMap<NodeId, (Outcome, Option<u32>, Option<Rtt>)>,
}
