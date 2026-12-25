//! A node's stored history and the chart series built from it.
//!
//! Every 10 s the backend's Recorder stores a [`Row`] for each node, for Zeal and for the
//! computer. A row's counters are lifetime totals, monotonic across runs and Zeal restarts, so
//! what was used over any window is one row minus another. [`series_from_rows`] turns stored
//! rows into one chart's points: rates of a counter, values as they stood, or a lifetime counter
//! against the height. It is pure, so the backend and the UI's mock build the same series.

use serde::{Deserialize, Serialize};

/// The most points a [`Series`] carries. [`series_from_rows`] merges neighbouring points
/// beyond it, and keeps the gaps.
pub const MAX_POINTS: usize = 720;

/// Two rows more than this many steps apart are not joined: nothing was recorded between them
/// (Zeal was closed, or the computer slept), so the line has a gap there.
pub const GAP_STEPS: u64 = 3;

/// One point of a node's history, of Zeal's or of the computer's, stored as one JSON line.
///
/// The counters (`c`, `r`, `w`, `ni`, `no`, `us`, `rq`, `pc`, `ht`, `hs`) are lifetime totals.
/// The other fields are values as they stood when the row was taken. A field with no value is
/// left out of the line, not written as `null`, and reads as `None`: Zeal's and the computer's
/// rows have no height or peers, the computer's no network, and every row of a stored series
/// is written, so each byte counts (docs/RESOURCES.md, "History on disk").
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// When the row was taken, in seconds since the Unix epoch on the backend's clock. Rows
    /// are stored in the order they were taken, so after the clock steps back a row can be
    /// older than the one before it.
    #[serde(rename = "t")]
    pub t: u64,
    /// A run of the node was live. Zeal's rows are always up; the computer's are up when its
    /// sampler held a sample (not before the first, nor after its reader panicked), except
    /// the first of a session of Zeal, which counted no CPU-seconds yet.
    #[serde(rename = "up")]
    pub up: bool,
    /// The node's best verified block; `None` while it does not answer.
    #[serde(rename = "h", default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// The node's best header.
    #[serde(rename = "hd", default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<u32>,
    /// The node's connected peers.
    #[serde(rename = "p", default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<u16>,
    /// CPU-seconds of the node's processes. The computer's row: its busy CPU-seconds. Stored
    /// to the hundredth of a second ([`hundredths`]).
    #[serde(rename = "c", serialize_with = "hundredths")]
    pub cpu_secs: f64,
    /// The row's sample had no CPU figure: the computer's on Windows with more than one
    /// processor group, a node's under Rosetta; or a live node's row had no sample. `c` did
    /// not move, and a CPU rate to or from the row is a gap, not 0 cores. Left out of the line
    /// when false.
    #[serde(rename = "cu", default, skip_serializing_if = "std::ops::Not::not")]
    pub cpu_unknown: bool,
    /// Memory in use. The computer's row: the computer's memory in use.
    #[serde(rename = "m")]
    pub rss: u64,
    /// The most memory in use since this tier's previous row.
    #[serde(rename = "mx")]
    pub rss_max: u64,
    /// A live node's row had no sample: `m` is 0 and not measured, and `mx` counts nothing
    /// from it. Left out of the line when false.
    #[serde(rename = "mu", default, skip_serializing_if = "std::ops::Not::not")]
    pub memory_unknown: bool,
    /// Bytes read from disk.
    #[serde(rename = "r")]
    pub read: u64,
    /// Bytes written to disk; a node's net of its cancelled writes.
    #[serde(rename = "w")]
    pub written: u64,
    /// The row's sample had no I/O counters, which the OS refused, or a live node's row had no
    /// sample: `r` and `w` did not move,
    /// and a read or write rate to or from the row is a gap, not 0 B/s. Left out of the line
    /// when false.
    #[serde(rename = "iu", default, skip_serializing_if = "std::ops::Not::not")]
    pub io_unknown: bool,
    /// Bytes the node received from peers (P2P over TCP, and Zakura's QUIC), from its metrics.
    /// Zeal's row: its own P2P bytes while Network crawling was on, once there are any.
    #[serde(rename = "ni", default, skip_serializing_if = "Option::is_none")]
    pub net_in: Option<u64>,
    /// Bytes the node sent to peers, like `net_in`.
    #[serde(rename = "no", default, skip_serializing_if = "Option::is_none")]
    pub net_out: Option<u64>,
    /// Seconds a run of the node was live.
    #[serde(rename = "us")]
    pub up_secs: u64,
    /// Bytes the node's state folder takes on disk. It is measured every 10 minutes, and
    /// each row repeats the newest measurement.
    #[serde(rename = "d", default, skip_serializing_if = "Option::is_none")]
    pub data: Option<u64>,
    /// Open files (handles on Windows).
    #[serde(rename = "f", default, skip_serializing_if = "Option::is_none")]
    pub fds: Option<u32>,
    /// Threads.
    #[serde(rename = "th", default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    /// Requests Zeal sent to the node.
    #[serde(rename = "rq")]
    pub zeal_requests: u64,
    /// zebrad's estimate of the network's tip height, which "blocks behind" counts from.
    /// `None` from a node that does not report it, and in rows stored without it.
    #[serde(rename = "eh", default, skip_serializing_if = "Option::is_none")]
    pub estimated_height: Option<u32>,
    /// Peers that joined and left the node, `[joined inbound, joined outbound, left inbound,
    /// left outbound]`, from PeerWatch's samples. The 10 s tier does not store it.
    #[serde(rename = "pc", default, skip_serializing_if = "Option::is_none")]
    pub churn: Option<[u32; 4]>,
    /// The node's address book by state ([`crate::peers::PeerGauges::book`]), from its metrics
    /// page. The 10 s tier does not store it.
    #[serde(rename = "ab", default, skip_serializing_if = "Option::is_none")]
    pub book: Option<[u16; 5]>,
    /// The node was ready at every 10 s row since its tier's row before. Only the 1-minute and
    /// 10-minute tiers store it, and rows stored without it read as not ready.
    #[serde(rename = "rd", default, skip_serializing_if = "std::ops::Not::not")]
    pub rd: bool,
    /// The node's failed TCP handshakes, `[obsolete version, timeout, other]`
    /// ([`crate::MetricsSnapshot::turned_away`]). Only the 10-minute tier stores it.
    #[serde(rename = "ht", default, skip_serializing_if = "Option::is_none")]
    pub turned_away: Option<[u32; 3]>,
    /// The node's successful TCP handshakes, `[ms, count]`, as `ht`.
    #[serde(rename = "hs", default, skip_serializing_if = "Option::is_none")]
    pub handshakes: Option<[u64; 2]>,
}

/// What a node used in its ready time ([`ready_window`]), summed over pairs of rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReadyWindow {
    /// `None` when a row of a pair summed had no CPU figure ([`Row::cpu_unknown`]): its
    /// CPU-seconds stood still there, which is not 0 cores. `None` without ready time.
    pub cpu_secs: Option<f64>,
    pub secs: u64,
    /// The most memory of the rows (`mx`).
    pub rss_peak: u64,
    /// `None` when a row of a pair summed had no I/O counters ([`Row::io_unknown`]), and
    /// without ready time.
    pub written: Option<u64>,
    /// The heights it rose, never falling.
    pub blocks: u64,
    /// Peers times seconds, the peers of each pair's later row.
    pub peer_secs: u64,
    /// Bytes received and sent to peers.
    pub net_bytes: u64,
}

/// The ready time of a node's 1-minute `rows`, in the order stored, over the `span` seconds up to
/// the newest: the sums over each pair of rows at most 2 minutes apart that both have `rd`. A
/// counter that fell adds nothing. A pair with a row whose sample had no CPU figure makes the
/// CPU-seconds unknown, and one with a row that had no I/O counters the bytes written, as
/// for a chart ([`cpu`], [`io`]): the counter stood still there.
pub fn ready_window(rows: &[Row], span: u64) -> ReadyWindow {
    let from = rows.last().map_or(0, |row| row.t.saturating_sub(span));
    let net = |r: &Row| r.net_in.unwrap_or(0).saturating_add(r.net_out.unwrap_or(0));
    let mut w = ReadyWindow::default();
    let (mut cpu_secs, mut written) = (Some(0.0), Some(0_u64));
    for pair in rows.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let secs = b.t.checked_sub(a.t).filter(|secs| (1..=120).contains(secs));
        let Some(secs) = secs.filter(|_| a.rd && b.rd && a.t >= from) else {
            continue;
        };
        w.secs = w.secs.saturating_add(secs);
        cpu_secs = (cpu_secs.filter(|_| !a.cpu_unknown && !b.cpu_unknown))
            .map(|sum| sum + (b.cpu_secs - a.cpu_secs).max(0.0));
        w.rss_peak = w.rss_peak.max(a.rss_max).max(b.rss_max);
        written = (written.filter(|_| !a.io_unknown && !b.io_unknown))
            .map(|sum| sum.saturating_add(b.written.saturating_sub(a.written)));
        let rose = b
            .height
            .zip(a.height)
            .map_or(0, |(b, a)| b.saturating_sub(a));
        w.blocks = w.blocks.saturating_add(rose.into());
        let peers = u64::from(b.peers.unwrap_or(0)).saturating_mul(secs);
        w.peer_secs = w.peer_secs.saturating_add(peers);
        w.net_bytes = w.net_bytes.saturating_add(net(b).saturating_sub(net(a)));
    }
    if w.secs > 0 {
        (w.cpu_secs, w.written) = (cpu_secs, written);
    }
    w
}

/// Writes CPU-seconds to the hundredth of a second, which is finer than any rate a chart draws
/// from them (a row every 10 s) and keeps a line free of a float's noise digits
/// (`3.7900000000000005`). Rounding to the nearest keeps a growing counter from falling.
/// A value that is not finite stays as it is.
fn hundredths<S: serde::Serializer>(secs: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64((secs * 100.0).round() / 100.0)
}

/// What a series shows. On the wire it is the snake_case name (`cpu_cores`, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeriesKind {
    /// CPU in use: 1.0 is one logical CPU.
    CpuCores,
    /// Memory in use, in bytes.
    Memory,
    /// The best verified block.
    Height,
    /// Bytes read from disk per second.
    ReadRate,
    /// Bytes written to disk per second.
    WriteRate,
    /// Bytes received from peers per second.
    NetInRate,
    /// Bytes sent to peers per second.
    NetOutRate,
    /// Bytes the node's state folder takes on disk.
    DataSize,
    /// Connected peers.
    Peers,
    /// Blocks behind zebrad's estimate of the network's tip.
    Behind,
    /// Lifetime CPU-seconds against the height.
    CpuByHeight,
    /// Lifetime bytes written against the height.
    WrittenByHeight,
}

/// The name of Zeal's own series in the Recorder's rows and in `get_series`.
pub const ZEAL: &str = "zeal";

/// The name of the computer's series in the Recorder's rows and in `get_series`.
pub const MACHINE: &str = "machine";

impl SeriesKind {
    /// Whether the series' x is the height; otherwise it is the time, in Unix seconds.
    pub fn x_is_height(self) -> bool {
        matches!(self, Self::CpuByHeight | Self::WrittenByHeight)
    }

    /// Whether the kind is a rate, whose points sit at their rows' times; a value's gap can
    /// sit halfway between two rows.
    pub fn is_rate(self) -> bool {
        matches!(self.read(), Read::Rate(_))
    }
}

/// How far back a series reaches. On the wire it is the lowercase name (`h1`, `d30`, `all`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Span {
    /// The last hour.
    H1,
    /// The last 6 hours.
    H6,
    /// The last day.
    D1,
    /// The last 7 days.
    D7,
    /// The last 30 days.
    D30,
    /// All of the stored history.
    All,
}

impl Span {
    /// The span's length in seconds; `None` for all of the stored history.
    pub fn secs(self) -> Option<u64> {
        match self {
            Self::H1 => Some(3_600),
            Self::H6 => Some(6 * 3_600),
            Self::D1 => Some(86_400),
            Self::D7 => Some(7 * 86_400),
            Self::D30 => Some(30 * 86_400),
            Self::All => None,
        }
    }

    /// The seconds between the rows the span is read from: the 10 s rows for 1 h and 6 h,
    /// one row a minute for 1 and 7 days, and one every 10 minutes for 30 days and all.
    pub fn step_secs(self) -> u64 {
        match self {
            Self::H1 | Self::H6 => 10,
            Self::D1 | Self::D7 => 60,
            Self::D30 | Self::All => 600,
        }
    }
}

/// One line of a chart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Series {
    /// The node's id, `zeal` or `machine`.
    pub node: String,
    /// The line's name in the legend.
    pub name: String,
    /// Whether x is the height ([`SeriesKind::x_is_height`]); otherwise the time in Unix
    /// seconds.
    pub x_is_height: bool,
    /// `(x, y)` in the order the rows were taken. A `None` y is a gap: the line stops before
    /// it and starts again after it. (JSON has no NaN, so a gap is `null` on the wire.)
    pub points: Vec<(f64, Option<f64>)>,
}

/// The answer to a request for chart series: the series, and how far they reach, so a chart
/// that refreshes asks only for the points it lacks.
///
/// A chart keeps `at` and passes it back as the next request's `since`. It then adds the
/// points after its own when `since` is set in the answer, and replaces its points with
/// them when it is not.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SeriesReply {
    /// When the newest row the answer reads was taken, in Unix seconds: the last tick's, 0
    /// before the first. An answer given while a tick is being taken has none of that tick's
    /// rows, whose time is later, so the answer to `since = at` has them all. A point's x
    /// cannot stand in for it: by height x is no time, and a clock on the caller's side can
    /// be past a row that is not stored yet.
    pub at: u64,
    /// The `since` the points follow: `Some` when they are only those of rows taken after it,
    /// which go after the chart's own; `None` when they are the whole span, which replace the
    /// chart's. A `since` later than `at` gets the whole span: the clock stepped back after
    /// the answer that gave it, and the chart's points from before the step lie after the
    /// new ones. A node's height, blocks behind and by-height series hold only the rows taken
    /// since its network last changed (`node.json`'s `network`), and a `since` from before
    /// that change also gets the whole span: the chart's points are of another chain.
    pub since: Option<u64>,
    /// The series of each name asked for that has one, in the order asked.
    pub series: Vec<Series>,
}

impl SeriesReply {
    /// The `since` an answer that reaches to `at` follows when `since` is asked for: that one,
    /// unless it is later than `at`.
    pub fn follows(since: Option<u64>, at: u64) -> Option<u64> {
        since.filter(|since| *since <= at)
    }
}

/// The fewest blocks a comparison of nodes gives figures over ([`CompareReply`]).
pub const MIN_COMPARED_BLOCKS: u32 = 10_000;

/// Nodes of one network compared over the block range they all synced on their chain now
/// (`compare_nodes`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompareReply {
    /// `(lo, hi)`: the highest of the nodes' first heights, and the lowest of their heights
    /// now and of those at which each first turned ready; `hi` is below `lo` when they have
    /// no block in common. `None` when no node asked for is known, or one has no height.
    pub range: Option<(u32, u32)>,
    /// Each node's figures, in the order asked; none over fewer than
    /// [`MIN_COMPARED_BLOCKS`] blocks.
    pub nodes: Vec<NodeRange>,
}

/// What a node used over a compared range: between its first rows at or above each end, each
/// row from the finest tier that holds it, with nothing interpolated. Every figure is `None`
/// when the two rows are fewer than [`MIN_COMPARED_BLOCKS`] apart: the node passed both ends,
/// or most of the range, within one stored row (a fast sync in the 10-minute tier). Each is
/// `None` when it did not rise, as a counter that stood still measured nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeRange {
    /// The node's id.
    pub node: String,
    /// The heights of its two rows.
    pub heights: (u32, u32),
    /// `None` also when either row did not measure it ([`cpu`]); so are `written` ([`io`])
    /// and `net_in`.
    pub cpu_secs: Option<f64>,
    pub written: Option<u64>,
    pub net_in: Option<u64>,
    /// Seconds between the rows on the wall clock.
    pub wall_secs: Option<u64>,
    /// Seconds a run of the node was live between them.
    pub up_secs: Option<u64>,
    /// The load the node ran beside, as for a sync (StatusDoc `sync`): the cores Zeal and the
    /// other nodes used, then the rest of the computer, over the seconds the computer recorded
    /// between its first rows at or after the node's two. `None` also when `cpu_secs` is, as
    /// the node's own CPU-seconds, not measured, would count as elsewhere.
    pub sibling_cores: Option<f64>,
    pub elsewhere_cores: Option<f64>,
}

impl NodeRange {
    /// `node`'s figures from its row `from` to its row `to`, with the `[sibling, elsewhere]`
    /// cores of the load beside it; `None` when either row has no height.
    pub fn between(node: String, from: &Row, to: &Row, load: [Option<f64>; 2]) -> Option<Self> {
        let heights = (from.height?, to.height?);
        let apart = heights.1.checked_sub(heights.0) >= Some(MIN_COMPARED_BLOCKS);
        let cpu_rose = |a: &Row, b: &Row| {
            let rose = cpu(b)?.cpu_secs - cpu(a)?.cpu_secs;
            (rose.is_finite() && rose > 0.0 && apart).then_some(rose)
        };
        let rose = |count: fn(&Row) -> Option<u64>| {
            let rose = count(to)?.checked_sub(count(from)?);
            rose.filter(|rose| *rose > 0 && apart)
        };
        let cpu_secs = cpu_rose(from, to);
        let [sibling_cores, elsewhere_cores] =
            load.map(|cores| cores.filter(|_| cpu_secs.is_some()));
        Some(Self {
            node,
            heights,
            cpu_secs,
            written: rose(|row| Some(io(row)?.written)),
            net_in: rose(|row| live(row)?.net_in),
            wall_secs: rose(|row| Some(row.t)),
            up_secs: rose(|row| Some(row.up_secs)),
            sibling_cores,
            elsewhere_cores,
        })
    }
}

/// The points of one series from stored `rows` (in the order they were taken) of a tier whose
/// rows are `step_secs` apart. Only rows newer than `since` give points; a row at or before it
/// can still start the first point's interval.
///
/// - Only a row taken at or before the time of every row after it gives a point. After the
///   clock stepped back, the rows from before the step whose times the rows taken since have
///   reached again give none: they would sit after the newest row, or between the new ones.
///   The older rows stay, so one step does not hide the history before it, and the first row
///   after the step starts with a gap.
/// - A rate is the counter's change over the seconds between a row and the row before it. A
///   window's first point takes the row before it when that row is in reach, and is a gap
///   otherwise: never a lifetime average.
/// - Two rows are not joined, so a rate is a gap and a value's line breaks, when the clock
///   stood still or stepped back between them, when they are more than [`GAP_STEPS`] steps
///   apart, or when a counter fell. A node's row taken while it was not running has no value
///   (its data size excepted), so a start or a stop breaks the line too, and neither has the
///   computer's row taken with no sample of it, or the first of a session of Zeal. A row
///   whose sample had no CPU figure, or no I/O counters, has no CPU or I/O value: its
///   counter stood still there, which is not 0 cores or 0 B/s.
/// - The by-height kinds put the lifetime counter on y and the height on x.
/// - At most [`MAX_POINTS`] points: neighbours are merged, a rate into the rate over their
///   whole interval and a value into its newest, and every gap is kept.
pub fn series_from_rows(
    rows: &[Row],
    kind: SeriesKind,
    step_secs: u64,
    since: Option<u64>,
) -> Vec<(f64, Option<f64>)> {
    let reach = step_secs.saturating_mul(GAP_STEPS);
    // The seconds from `before` to `row` when they are joined in time.
    let apart = |before: &Row, row: &Row| {
        row.t
            .checked_sub(before.t)
            .filter(|secs| (1..=reach).contains(secs))
    };
    let shown = not_stepped_over(rows);
    let read = kind.read();
    let mut items = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if !shown[index] || since.is_some_and(|since| row.t <= since) {
            continue;
        }
        // The row taken just before, shown or not: one the clock stepped back over was taken
        // later than `row`, so the two are not joined.
        let before = index.checked_sub(1).and_then(|index| rows.get(index));
        let x = float(row.t);
        match read {
            Read::Rate(counter) => {
                let rate = before.and_then(|before| {
                    let secs = apart(before, row)?;
                    let delta = value(counter, row)? - value(counter, before)?;
                    (delta.is_finite() && delta >= 0.0).then_some(Item::Rate {
                        x,
                        delta,
                        secs: float(secs),
                    })
                });
                push(&mut items, rate.unwrap_or(Item::Gap(x)));
            }
            Read::Level(level) => match value(level, row) {
                Some(y) => {
                    if let Some(before) = before
                        && (apart(before, row).is_none() || value(level, before).is_none())
                    {
                        // Halfway from the row before, or at `x` when that row is not older.
                        let from = float(before.t.min(row.t));
                        push(&mut items, Item::Gap(midpoint(from, x)));
                    }
                    push(&mut items, Item::Level { x, y });
                }
                None => push(&mut items, Item::Gap(x)),
            },
            Read::ByHeight(counter) => {
                let point = |row: &Row| {
                    let height = live(row)?.height?;
                    Some((f64::from(height), value(counter, row)?))
                };
                // A row with no height has no x to put a gap at: the next point breaks the line.
                let Some((x, y)) = point(row) else {
                    continue;
                };
                if let Some(before) = before {
                    let then = point(before);
                    let joined = apart(before, row).is_some()
                        && then.is_some_and(|(_, counted)| counted <= y);
                    if !joined {
                        let from = then
                            .map(|(from, _)| from)
                            .or_else(|| items.last().and_then(Item::drawn_x))
                            .unwrap_or(x);
                        push(&mut items, Item::Gap(midpoint(from, x)));
                    }
                }
                push(&mut items, Item::Level { x, y });
            }
        }
    }
    let mut points: Vec<_> = downsample(items).into_iter().map(Item::point).collect();
    // A merged rate too large for f64 is a gap too, which may now follow another.
    points.dedup_by(|newer, older| newer.1.is_none() && older.1.is_none());
    points
}

/// For each of `rows`, in the order they were taken, whether it was taken at or before the
/// time of every row after it: false for a row from before a backward step of the clock whose
/// time the rows taken since have reached again.
fn not_stepped_over(rows: &[Row]) -> Vec<bool> {
    let mut earliest_after = u64::MAX;
    let mut shown: Vec<bool> = rows
        .iter()
        .rev()
        .map(|row| {
            let shown = row.t <= earliest_after;
            earliest_after = earliest_after.min(row.t);
            shown
        })
        .collect();
    shown.reverse();
    shown
}

/// How a kind reads a row.
#[derive(Clone, Copy)]
enum Read {
    /// The rate of a lifetime counter, against the time.
    Rate(fn(&Row) -> Option<f64>),
    /// A value as it stood, against the time.
    Level(fn(&Row) -> Option<f64>),
    /// A lifetime counter against the height.
    ByHeight(fn(&Row) -> Option<f64>),
}

impl SeriesKind {
    fn read(self) -> Read {
        match self {
            Self::CpuCores => Read::Rate(|row| cpu(row).map(|row| row.cpu_secs)),
            Self::ReadRate => Read::Rate(|row| io(row).map(|row| float(row.read))),
            Self::WriteRate => Read::Rate(|row| io(row).map(|row| float(row.written))),
            Self::NetInRate => Read::Rate(|row| live(row)?.net_in.map(float)),
            Self::NetOutRate => Read::Rate(|row| live(row)?.net_out.map(float)),
            Self::Memory => Read::Level(|row| memory(row).map(|row| float(row.rss))),
            Self::Height => Read::Level(|row| live(row)?.height.map(f64::from)),
            Self::Peers => Read::Level(|row| live(row)?.peers.map(f64::from)),
            Self::Behind => Read::Level(|row| {
                let row = live(row)?;
                let behind = row.estimated_height?.saturating_sub(row.height?);
                Some(f64::from(behind))
            }),
            // The state folder is on disk whether or not the node runs.
            Self::DataSize => Read::Level(|row| row.data.map(float)),
            Self::CpuByHeight => Read::ByHeight(|row| Some(row.cpu_secs)),
            Self::WrittenByHeight => Read::ByHeight(|row| Some(float(row.written))),
        }
    }
}

/// A row that measured something: a node's taken while the node was not running, or the
/// computer's taken with no sample of it, measured nothing, and the computer's first of a
/// session of Zeal counted no CPU-seconds. A rate to or from a row that did not is a gap, in
/// a chart as in the backend's figures.
pub fn live(row: &Row) -> Option<&Row> {
    row.up.then_some(row)
}

/// A row that measured its CPU: live, and its sample had a CPU figure ([`Row::cpu_unknown`]).
pub fn cpu(row: &Row) -> Option<&Row> {
    live(row).filter(|row| !row.cpu_unknown)
}

/// A row that measured its I/O counters: live, and its sample had them ([`Row::io_unknown`]).
pub fn io(row: &Row) -> Option<&Row> {
    live(row).filter(|row| !row.io_unknown)
}

/// A row that measured its memory: live, and it had a sample ([`Row::memory_unknown`]).
pub fn memory(row: &Row) -> Option<&Row> {
    live(row).filter(|row| !row.memory_unknown)
}

/// What `read` reads from `row`, if it is a number a chart can draw.
fn value(read: fn(&Row) -> Option<f64>, row: &Row) -> Option<f64> {
    read(row).filter(|value| value.is_finite())
}

fn midpoint(a: f64, b: f64) -> f64 {
    a + (b - a) / 2.0
}

/// A point before downsampling.
#[derive(Clone, Copy, Debug)]
enum Item {
    /// The line stops here.
    Gap(f64),
    /// A counter grew by `delta` over the `secs` up to `x`.
    Rate { x: f64, delta: f64, secs: f64 },
    /// `y` as it stood at `x`.
    Level { x: f64, y: f64 },
}

impl Item {
    fn is_gap(&self) -> bool {
        matches!(self, Self::Gap(_))
    }

    /// The x of a point that is drawn: `None` for a gap.
    fn drawn_x(&self) -> Option<f64> {
        match *self {
            Self::Gap(_) => None,
            Self::Rate { x, .. } | Self::Level { x, .. } => Some(x),
        }
    }

    /// `self` and the next point, with no gap between them, as one point: a rate over both
    /// intervals, or the newer value.
    fn merge(self, newer: Self) -> Self {
        match (self, newer) {
            (
                Self::Rate { delta, secs, .. },
                Self::Rate {
                    x,
                    delta: more,
                    secs: longer,
                },
            ) => Self::Rate {
                x,
                delta: delta + more,
                secs: secs + longer,
            },
            (_, newer) => newer,
        }
    }

    fn point(self) -> (f64, Option<f64>) {
        match self {
            Self::Gap(x) => (x, None),
            Self::Rate { x, delta, secs } => {
                let rate = delta / secs;
                (x, (rate.is_finite() && rate >= 0.0).then_some(rate))
            }
            Self::Level { x, y } => (x, Some(y)),
        }
    }
}

/// Pushes `item`, unless it is a gap right after a gap: one gap stops the line.
fn push(items: &mut Vec<Item>, item: Item) {
    if !(item.is_gap() && items.last().is_some_and(Item::is_gap)) {
        items.push(item);
    }
}

/// At most [`MAX_POINTS`] items: the fewest items per chunk ([`merge_chunks`]) that fit.
fn downsample(items: Vec<Item>) -> Vec<Item> {
    if items.len() <= MAX_POINTS {
        return items;
    }
    let mut per = items.len().div_ceil(MAX_POINTS);
    loop {
        let merged = merge_chunks(&items, per);
        // A single chunk of everything is at most 3 items.
        if merged.len() <= MAX_POINTS || per >= items.len() {
            return merged;
        }
        per = per.saturating_add((per / 8).max(1));
    }
}

/// Each `per` items as at most 3: the points before the chunk's first gap merged into one, that
/// gap, and the points after its last gap merged into one. Points between two gaps of one chunk
/// are dropped: only a node that starts and stops every few rows has them.
fn merge_chunks(items: &[Item], per: usize) -> Vec<Item> {
    let merged = |run: &[Item]| run.iter().copied().reduce(Item::merge);
    let mut out = Vec::with_capacity(MAX_POINTS);
    for chunk in items.chunks(per) {
        let gaps = chunk
            .iter()
            .position(Item::is_gap)
            .zip(chunk.iter().rposition(Item::is_gap));
        match gaps {
            Some((first, last)) => {
                out.extend(merged(&chunk[..first]));
                push(&mut out, chunk[first]);
                out.extend(merged(&chunk[last + 1..]));
            }
            None => out.extend(merged(chunk)),
        }
    }
    out
}

/// A count as a chart's coordinate.
fn float(count: u64) -> f64 {
    // f64 is exact up to 2^53, beyond any second, byte or request count a row holds; past it
    // the rounding does not show on a chart.
    count as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000;

    /// A node's row of a live run, with only its CPU and written bytes.
    fn row(t: u64, cpu_secs: f64, written: u64) -> Row {
        Row {
            t,
            up: true,
            cpu_secs,
            written,
            ..Row::default()
        }
    }

    /// M3 review: a stored row was 181-195 B where the design sized it at 170 B, because every
    /// empty field was written as `"x":null` (seven of them in Zeal's and the computer's rows)
    /// and the CPU-seconds with a float's noise digits. Empty fields are now left out and read
    /// back as `None`, and the CPU-seconds go to the hundredth.
    #[test]
    fn a_stored_row_leaves_out_its_empty_fields_and_the_cpus_noise() {
        // Zeal's row after a day: no height, peers, network or data size.
        let zeal = Row {
            t: T0,
            rss: 13_600_000,
            rss_max: 14_200_000,
            read: 1_250_000,
            written: 210_000_000,
            up_secs: 86_400,
            fds: Some(48),
            threads: Some(47),
            ..row(T0, 3.0 * 0.1 + 3.49, 0)
        };
        let line = serde_json::to_string(&zeal).expect("a row serializes");
        assert!(!line.contains("null"), "{line}");
        assert!(
            !line.contains(r#""pc""#) && !line.contains(r#""ab""#),
            "{line}"
        );
        assert!(line.contains(r#""c":3.79,"#), "{line}");
        assert!(line.len() <= 130, "{} B: {line}", line.len());
        let back: Row = serde_json::from_str(&line).expect("a row reads back");
        assert_eq!(
            back,
            Row {
                cpu_secs: 3.79,
                ..zeal
            }
        );

        // A node's row has every field, and reads back as it was written.
        let node = Row {
            height: Some(3_150_000),
            headers: Some(3_150_002),
            peers: Some(12),
            net_in: Some(9_876_543_210),
            net_out: Some(1_234_567_890),
            data: Some(271_000_000_000),
            estimated_height: Some(3_150_010),
            churn: Some([410, 395, 405, 380]),
            book: Some([37, 300, 2, 2_900, 1_600]),
            ..zeal
        };
        let line = serde_json::to_string(&node).expect("a row serializes");
        let peers = r#","pc":[410,395,405,380],"ab":[37,300,2,2900,1600]"#;
        assert!(line.contains(peers), "{line}");
        let back: Row = serde_json::from_str(&line).expect("a row reads back");
        assert_eq!(
            back,
            Row {
                cpu_secs: 3.79,
                ..node
            }
        );
        // A row stored with nulls, before this change, still reads.
        let old = line.replace(r#""h":3150000"#, r#""h":null"#);
        let back: Row = serde_json::from_str(&old).expect("an old row reads");
        assert_eq!(back.height, None);
        // So does one stored before the peer counts.
        let back: Row = serde_json::from_str(&line.replace(peers, "")).expect("an old row reads");
        assert_eq!((back.churn, back.book), (None, None));

        // Rounding never makes a growing counter fall.
        let mut last = 0.0;
        for i in 0..10_000u32 {
            let secs = f64::from(i) * 0.003_7;
            let line = serde_json::to_string(&row(T0, secs, 0)).expect("a row serializes");
            let back: Row = serde_json::from_str(&line).expect("a row reads back");
            assert!(
                back.cpu_secs >= last,
                "{secs} read back as {}",
                back.cpu_secs
            );
            assert!((back.cpu_secs - secs).abs() <= 0.005 + 1e-9);
            last = back.cpu_secs;
        }
    }

    /// SplitMix64 (Steele, Lea and Flood 2014): seeded, so a failure replays.
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u32) -> u32 {
            u32::try_from(self.next() % u64::from(n)).expect("a remainder of a u32 fits one")
        }

        fn index(&mut self, n: usize) -> usize {
            // usize is at most 64 bits on every target, and the remainder is below n.
            (self.next() % n as u64) as usize
        }
    }

    fn gaps(points: &[(f64, Option<f64>)]) -> Vec<f64> {
        points
            .iter()
            .filter(|(_, y)| y.is_none())
            .map(|&(x, _)| x)
            .collect()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
    }

    /// Σ rate × seconds over a series with no gap, its first interval starting at `from`.
    fn integral(points: &[(f64, Option<f64>)], from: f64) -> f64 {
        let mut last = from;
        let mut sum = 0.0;
        for &(x, y) in points {
            sum += y.expect("a run with no gap gives no gap") * (x - last);
            last = x;
        }
        sum
    }

    #[test]
    fn a_backward_clock_step_is_a_gap_never_a_negative_rate() {
        // 1 core and 100 B/s; after 400 rows the clock steps back an hour and 5 s while the
        // counters keep rising, and the last row is taken on the same second as the one before.
        let mut rows: Vec<Row> = (0..500u32)
            .map(|i| {
                let t = T0 + 10 * u64::from(i);
                let t = if i < 400 { t } else { t - 3_605 };
                Row {
                    rss: 1_000,
                    ..row(t, 10.0 * f64::from(i), 1_000 * u64::from(i))
                }
            })
            .collect();
        let last = rows[499];
        rows.push(Row {
            cpu_secs: last.cpu_secs + 10.0,
            written: last.written + 1_000,
            ..last
        });
        // Rows 40 to 399 were taken at times the rows after the step reach again: they give
        // no point, and the step is a gap. The 40 rows before them keep theirs.
        let shown: Vec<usize> = (0..40).chain(400..=500).collect();
        let x = |i: usize| float(rows[i].t);
        for (kind, rate) in [(SeriesKind::CpuCores, 1.0), (SeriesKind::WriteRate, 100.0)] {
            let points = series_from_rows(&rows, kind, 10, None);
            assert_eq!(
                points.iter().map(|&(x, _)| x).collect::<Vec<_>>(),
                shown.iter().map(|&i| x(i)).collect::<Vec<_>>(),
                "{kind:?}"
            );
            assert_eq!(gaps(&points), [x(0), x(400), x(500)], "{kind:?}");
            assert!(
                points.iter().filter_map(|&(_, y)| y).all(|y| y == rate),
                "{kind:?}: {points:?}"
            );
        }
        // A value's line breaks at the step, where its first row after the step is.
        let memory = series_from_rows(&rows, SeriesKind::Memory, 10, None);
        assert_eq!(gaps(&memory), [x(400), x(500)]);
        assert_eq!(memory.len(), shown.len() + 2);
        assert!(
            memory.windows(2).all(|pair| pair[0].0 <= pair[1].0),
            "{memory:?}"
        );

        // A step back of less than a row's interval is no step: every row keeps its point.
        let small: Vec<Row> = (0..20u32)
            .map(|i| {
                let t = T0 + 10 * u64::from(i) - if i < 10 { 0 } else { 7 };
                row(t, 10.0 * f64::from(i), 0)
            })
            .collect();
        let points = series_from_rows(&small, SeriesKind::CpuCores, 10, None);
        assert_eq!(points.len(), 20);
        assert_eq!(gaps(&points), [float(small[0].t)]);
    }

    #[test]
    fn a_long_hole_a_restart_or_a_falling_counter_is_a_gap() {
        // 1 core, rows 10 s apart, except 40 s (4 steps) before row 6 and 30 s (3 steps, still
        // joined) before row 18. The node is stopped at rows 9 and 10, and row 14's counter
        // falls.
        let mut rows = Vec::new();
        let (mut t, mut cpu) = (T0, 0.0);
        for i in 0..20u32 {
            let step: u32 = match i {
                0 => 0,
                6 => 40,
                18 => 30,
                _ => 10,
            };
            let up = !(9..=10).contains(&i);
            t += u64::from(step);
            if up {
                cpu += f64::from(step);
            }
            if i == 14 {
                cpu -= 100.0;
            }
            rows.push(Row {
                up,
                rss: 1_000,
                ..row(t, cpu, 0)
            });
        }
        let x = |i: usize| float(rows[i].t);

        let cpu = series_from_rows(&rows, SeriesKind::CpuCores, 10, None);
        assert_eq!(gaps(&cpu), [x(0), x(6), x(9), x(14)]);
        assert_eq!(cpu.len(), 18, "the stopped rows' gaps are one: {cpu:?}");
        assert!(cpu.iter().filter_map(|&(_, y)| y).all(|y| y == 1.0));

        // A value's line breaks halfway across the hole, and has no value while stopped.
        let memory = series_from_rows(&rows, SeriesKind::Memory, 10, None);
        assert_eq!(gaps(&memory), [(x(5) + x(6)) / 2.0, x(9)]);
        assert_eq!(memory.len(), 20);
        assert!(memory.iter().filter_map(|&(_, y)| y).all(|y| y == 1_000.0));
    }

    #[test]
    fn by_height_kinds_put_the_lifetime_counter_on_y_and_the_height_on_x() {
        // 5 blocks and 3 CPU-seconds a row, the node stopped at rows 4 and 5.
        let rows: Vec<Row> = (0..10u32)
            .map(|i| {
                let up = !(4..=5).contains(&i);
                Row {
                    up,
                    height: up.then_some(100 + 5 * i),
                    ..row(T0 + 10 * u64::from(i), 3.0 * f64::from(i), 0)
                }
            })
            .collect();
        assert!(SeriesKind::CpuByHeight.x_is_height());
        assert!(!SeriesKind::CpuCores.x_is_height());
        assert_eq!(
            series_from_rows(&rows, SeriesKind::CpuByHeight, 10, None),
            [
                (100.0, Some(0.0)),
                (105.0, Some(3.0)),
                (110.0, Some(6.0)),
                (115.0, Some(9.0)),
                (122.5, None),
                (130.0, Some(18.0)),
                (135.0, Some(21.0)),
                (140.0, Some(24.0)),
                (145.0, Some(27.0)),
            ]
        );
    }

    #[test]
    fn blocks_behind_come_from_the_estimated_height() {
        let at = |i: u64, height: Option<u32>, estimated_height: Option<u32>, up: bool| Row {
            up,
            height,
            estimated_height,
            ..row(T0 + 10 * i, 0.0, 0)
        };
        let rows = [
            at(0, Some(100), Some(150), true),
            // A node that does not report an estimate.
            at(1, Some(200), None, true),
            // An estimate behind the tip is 0 blocks behind.
            at(2, Some(300), Some(299), true),
            at(3, None, None, false),
        ];
        let x = |i: usize| float(rows[i].t);
        assert_eq!(
            series_from_rows(&rows, SeriesKind::Behind, 10, None),
            [
                (x(0), Some(50.0)),
                (x(1), None),
                (x(2), Some(0.0)),
                (x(3), None)
            ]
        );
    }

    #[test]
    fn deltas_over_any_window_equal_the_sum_of_the_ten_second_deltas() {
        let mut rng = SplitMix64(0x5EED_0001);
        for _ in 0..40 {
            // One run of 10 s rows whose counters rise by random amounts. CPU rises in eighths
            // of a second, so its sums are exact.
            let n = 2 + rng.index(4_000);
            let (mut t, mut cpu, mut written) = (T0, 36_000.0, 7_000_000_000);
            let (mut cpu_deltas, mut written_deltas) = (Vec::new(), Vec::new());
            let mut rows = vec![row(t, cpu, written)];
            for _ in 1..n {
                let (more_cpu, more_written) = (
                    f64::from(rng.below(160)) / 8.0,
                    u64::from(rng.below(500_000_000)),
                );
                t += 10;
                cpu += more_cpu;
                written += more_written;
                cpu_deltas.push(more_cpu);
                written_deltas.push(more_written);
                rows.push(row(t, cpu, written));
            }
            // The 1 min tier keeps every 6th row.
            let minutes: Vec<Row> = rows.iter().step_by(6).copied().collect();
            for _ in 0..10 {
                for (tier, step, per) in [(&rows, 10, 1), (&minutes, 60, 6)] {
                    if tier.len() < 2 {
                        continue;
                    }
                    let a = rng.index(tier.len() - 1);
                    let b = a + 1 + rng.index(tier.len() - 1 - a);
                    let window = &tier[a..=b];
                    let since = Some(tier[a].t);
                    let cpu = series_from_rows(window, SeriesKind::CpuCores, step, since);
                    let written = series_from_rows(window, SeriesKind::WriteRate, step, since);
                    assert!(cpu.len() <= MAX_POINTS && written.len() <= MAX_POINTS);
                    let sum_cpu: f64 = cpu_deltas[a * per..b * per].iter().sum();
                    let sum_written: u64 = written_deltas[a * per..b * per].iter().sum();
                    assert_eq!(sum_cpu, tier[b].cpu_secs - tier[a].cpu_secs);
                    assert_eq!(sum_written, tier[b].written - tier[a].written);
                    let from = float(tier[a].t);
                    assert!(close(integral(&cpu, from), sum_cpu), "{step} s {a}..{b}");
                    assert!(
                        close(integral(&written, from), float(sum_written)),
                        "{step} s {a}..{b}"
                    );
                }
            }
        }
    }

    #[test]
    fn rates_are_finite_or_gaps_and_never_negative() {
        const KINDS: [SeriesKind; 12] = [
            SeriesKind::CpuCores,
            SeriesKind::Memory,
            SeriesKind::Height,
            SeriesKind::ReadRate,
            SeriesKind::WriteRate,
            SeriesKind::NetInRate,
            SeriesKind::NetOutRate,
            SeriesKind::DataSize,
            SeriesKind::Peers,
            SeriesKind::Behind,
            SeriesKind::CpuByHeight,
            SeriesKind::WrittenByHeight,
        ];
        let mut rng = SplitMix64(0x5EED_0002);
        for _ in 0..30 {
            // Rows a stored file could hold: clock steps both ways, holes, restarts, counters
            // that fall, fields left out, and extreme numbers.
            let n = 1 + rng.index(3_000);
            let (mut t, mut cpu, mut count) = (T0, 0.0_f64, 0_u64);
            let mut rows = Vec::with_capacity(n);
            for _ in 0..n {
                t = match rng.below(100) {
                    0..=2 => t.saturating_sub(u64::from(rng.below(7_200))),
                    3..=4 => t,
                    5..=7 => t.saturating_add(31 + u64::from(rng.below(100_000))),
                    _ => t + 10,
                };
                cpu = match rng.below(100) {
                    0 => f64::MAX,
                    1 => -f64::MAX,
                    2 => -cpu,
                    3..=5 => cpu / 2.0,
                    _ => cpu + f64::from(rng.below(400)) / 8.0,
                };
                count = match rng.below(100) {
                    0 => u64::MAX,
                    1..=3 => count / 2,
                    _ => count.saturating_add(u64::from(rng.below(1_000_000_000))),
                };
                let some = |rng: &mut SplitMix64, value: u32| (rng.below(10) != 0).then_some(value);
                let height = rng.below(u32::MAX);
                let estimated_height = rng.below(u32::MAX);
                let peers = rng.below(200);
                rows.push(Row {
                    up: rng.below(10) != 0,
                    height: some(&mut rng, height),
                    peers: some(&mut rng, peers).map(|p| u16::try_from(p).expect("below 200")),
                    rss: count,
                    read: count,
                    net_in: (rng.below(10) != 0).then_some(count),
                    net_out: (rng.below(10) != 0).then_some(u64::MAX - count),
                    data: (rng.below(10) != 0).then_some(count),
                    estimated_height: some(&mut rng, estimated_height),
                    ..row(t, cpu, count)
                });
            }
            for kind in KINDS {
                for step in [10, 60, 600] {
                    let since = match rng.below(3) {
                        0 => None,
                        1 => Some(rows[rng.index(n)].t),
                        _ => Some(T0 - u64::from(rng.below(1_000))),
                    };
                    let points = series_from_rows(&rows, kind, step, since);
                    assert!(points.len() <= MAX_POINTS, "{kind:?}: {}", points.len());
                    for pair in points.windows(2) {
                        assert!(
                            pair[0].1.is_some() || pair[1].1.is_some(),
                            "{kind:?}: two gaps in a row"
                        );
                        // Against the time, whatever the clock did, the points go forward.
                        assert!(
                            kind.x_is_height() || pair[0].0 <= pair[1].0,
                            "{kind:?}: {pair:?} go back"
                        );
                    }
                    // And none is after the newest row.
                    let newest = float(rows[n - 1].t);
                    assert!(
                        kind.x_is_height() || points.iter().all(|&(x, _)| x <= newest),
                        "{kind:?}: a point after {newest}"
                    );
                    for &(x, y) in &points {
                        assert!(x.is_finite(), "{kind:?}: x {x}");
                        if let Some(y) = y {
                            assert!(y.is_finite(), "{kind:?}: y {y}");
                            if kind.is_rate() {
                                assert!(y >= 0.0, "{kind:?}: y {y}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn downsampling_keeps_at_most_720_points_and_the_gaps() {
        // 6 h of 10 s rows at 1 core, with a hole before row 300, the node stopped at rows
        // 900-902, the clock stepped back an hour at row 1500 and the counter falling at 1800.
        let mut rows = Vec::new();
        let (mut t, mut cpu) = (T0, 0.0);
        for i in 0..2160u32 {
            let up = !(900..=902).contains(&i);
            let step: u32 = match i {
                0 => 0,
                300 => 60,
                _ => 10,
            };
            t += u64::from(step);
            if i == 1500 {
                t -= 3_600;
            }
            if up {
                cpu += f64::from(step);
            }
            if i == 1800 {
                cpu -= 100.0;
            }
            rows.push(Row {
                up,
                ..row(t, cpu, 0)
            });
        }
        let x = |i: usize| float(rows[i].t);
        let points = series_from_rows(&rows, SeriesKind::CpuCores, 10, None);
        assert!(points.len() <= MAX_POINTS, "{}", points.len());
        assert!(points.len() > MAX_POINTS / 2, "{}", points.len());
        assert_eq!(gaps(&points), [x(0), x(300), x(900), x(1500), x(1800)]);
        for &(at, y) in &points {
            if let Some(y) = y {
                assert!(close(y, 1.0), "at {at}: {y}");
            }
        }

        // A node that starts and stops every 20 s still gets at most 720 points, with gaps.
        let flapping: Vec<Row> = (0..2160u32)
            .map(|i| Row {
                up: (i / 2) % 2 == 0,
                ..row(T0 + 10 * u64::from(i), f64::from(i), 0)
            })
            .collect();
        for kind in [SeriesKind::CpuCores, SeriesKind::Memory] {
            let points = series_from_rows(&flapping, kind, 10, None);
            assert!(points.len() <= MAX_POINTS, "{kind:?}: {}", points.len());
            assert!(gaps(&points).len() > 100, "{kind:?}");
            assert!(points.iter().any(|(_, y)| y.is_some()), "{kind:?}");
        }
    }

    #[test]
    fn series_round_trip_through_json() {
        let rows = [
            row(T0, 0.0, 0),
            row(T0 + 10, 5.0, 0),
            row(T0 + 100, 50.0, 0),
            row(T0 + 110, 60.0, 0),
        ];
        let series = Series {
            node: "zebrad-mainnet".into(),
            name: "zebrad-mainnet".into(),
            x_is_height: false,
            points: series_from_rows(&rows, SeriesKind::CpuCores, 10, None),
        };
        assert_eq!(
            series.points,
            [
                (float(T0), None),
                (float(T0 + 10), Some(0.5)),
                (float(T0 + 100), None),
                (float(T0 + 110), Some(1.0)),
            ]
        );
        let json = serde_json::to_string(&series).expect("a series serializes");
        assert!(json.contains("null") && !json.contains("NaN"), "{json}");
        let back: Series = serde_json::from_str(&json).expect("a series reads back");
        assert_eq!(back, series);

        // Kinds and spans go by their names, as a query string has them.
        for (kind, name) in [
            (SeriesKind::CpuCores, "\"cpu_cores\""),
            (SeriesKind::Behind, "\"behind\""),
            (SeriesKind::WrittenByHeight, "\"written_by_height\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).expect("a kind"), name);
        }
        for (span, name) in [
            (Span::H1, "\"h1\""),
            (Span::D30, "\"d30\""),
            (Span::All, "\"all\""),
        ] {
            assert_eq!(serde_json::to_string(&span).expect("a span"), name);
        }
    }
}
