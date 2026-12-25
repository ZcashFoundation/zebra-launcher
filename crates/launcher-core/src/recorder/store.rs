//! The Recorder's files: each series' rows in three tiers, its `node.json` and its
//! `runs.jsonl`.
//!
//! A series is one node's history, Zeal's or the computer's ([`SeriesFiles`]). Its rows go
//! to JSON-lines files in its history folder, named by the UTC date of the rows they hold:
//!
//! | Tier | File | Rows | Kept |
//! | --- | --- | --- | --- |
//! | [`Tier::TenSeconds`] | `10s-YYYY-MM-DD.jsonl` | every row | 2 days |
//! | [`Tier::Minute`] | `1m-YYYY-MM.jsonl` | the last row of each minute | 31 days |
//! | [`Tier::TenMinutes`] | `10m-YYYY.jsonl` | the last row of each 10 minutes | 2 years |
//!
//! A coarse row's `mx` is the most memory of the rows it stands for. Writes, bounds,
//! `node.json`, `runs.jsonl` and the recovery after a crash are described in
//! docs/RESOURCES.md, "History on disk".
//!
//! The perf records (docs/PERF.md) are in `<data>/zeal/perf/<network>-YYYY-MM-DD.jsonl`, by the
//! UTC day of their `at`, kept as long as the statistics read them
//! ([`KEEP_MS`](crate::perf::summary::KEEP_MS)) and counted against [`CAP_BYTES`].

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use launcher_types::{ExitClass, Network, history::Row, perf::PerfBlock};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    clock::civil_from_days,
    fsutil::{remove_if_exists, write_atomic},
    paths::{NodePaths, Paths},
};

/// What the tier files of every series may take together before [`prune`] deletes the
/// oldest. Eight nodes, Zeal and the computer keep about 270 MB of rows at the 161 B a row
/// measured in the largest series, and up to about 440 MB just before their oldest files go.
pub const CAP_BYTES: u64 = 1 << 30;

/// The version `node.json` is written with.
pub const NODE_JSON_VERSION: u32 = 1;

/// How long `runs.jsonl` keeps a run after its end: 2 years, like the coarsest tier.
pub const RUNS_KEPT_SECS: u64 = 730 * DAY_SECS;

const DAY_SECS: u64 = 86_400;

/// The coarse tiers, in the order of `SeriesStore::open_rows`.
const COARSE: [Tier; 2] = [Tier::Minute, Tier::TenMinutes];

/// A resolution of the stored history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    /// Every row, a file per UTC day.
    TenSeconds,
    /// The last row of each minute, a file per UTC month.
    Minute,
    /// The last row of each 10 minutes, a file per UTC year.
    TenMinutes,
}

impl Tier {
    /// Every tier, finest first.
    pub const ALL: [Self; 3] = [Self::TenSeconds, Self::Minute, Self::TenMinutes];

    /// The seconds between the tier's rows.
    pub fn step_secs(self) -> u64 {
        match self {
            Self::TenSeconds => 10,
            Self::Minute => 60,
            Self::TenMinutes => 600,
        }
    }

    /// How long the tier keeps a row.
    pub fn kept_secs(self) -> u64 {
        match self {
            Self::TenSeconds => 2 * DAY_SECS,
            Self::Minute => 31 * DAY_SECS,
            Self::TenMinutes => 730 * DAY_SECS,
        }
    }

    /// The name of the tier's file that holds a row taken at `t`.
    pub fn file_name(self, t: u64) -> String {
        format!("{}-{}.jsonl", self.prefix(), self.period(t))
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::TenSeconds => "10s",
            Self::Minute => "1m",
            Self::TenMinutes => "10m",
        }
    }

    /// The UTC day, month or year of `t` that names the tier's file: `YYYY-MM-DD`, `YYYY-MM`
    /// or `YYYY`. Periods of one tier sort as text in time order.
    fn period(self, t: u64) -> String {
        // Unix seconds over 86,400 is below 2^48, so it fits an i64.
        let (year, month, day) = civil_from_days((t / DAY_SECS) as i64);
        match self {
            Self::TenSeconds => format!("{year:04}-{month:02}-{day:02}"),
            Self::Minute => format!("{year:04}-{month:02}"),
            Self::TenMinutes => format!("{year:04}"),
        }
    }

    /// The tier and period of a tier file's name; `None` for any other file.
    fn parse(name: &str) -> Option<(Self, &str)> {
        let (prefix, period) = name.strip_suffix(".jsonl")?.split_once('-')?;
        let tier = Self::ALL.into_iter().find(|tier| tier.prefix() == prefix)?;
        // As long as a period of the tier, of digits and dashes.
        let fits = period.len() == tier.period(0).len()
            && period.bytes().all(|b| b.is_ascii_digit() || b == b'-');
        fits.then_some((tier, period))
    }

    /// The day a period starts, as `YYYY-MM-DD`, so the periods of every tier sort together.
    fn start(self, period: &str) -> String {
        match self {
            Self::TenSeconds => period.to_owned(),
            Self::Minute => format!("{period}-01"),
            Self::TenMinutes => format!("{period}-01-01"),
        }
    }

    /// The tier's row that a row taken at `t` falls in.
    fn bucket(self, t: u64) -> u64 {
        t / self.step_secs()
    }
}

/// The lifetime counters of a series, as a [`Row`] holds them. `node.json` keeps them under
/// the row's keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counters {
    /// CPU-seconds.
    #[serde(rename = "c")]
    pub cpu_secs: f64,
    /// Bytes read from disk.
    #[serde(rename = "r")]
    pub read: u64,
    /// Bytes written to disk.
    #[serde(rename = "w")]
    pub written: u64,
    /// Bytes received from peers.
    #[serde(rename = "ni")]
    pub net_in: u64,
    /// Bytes sent to peers.
    #[serde(rename = "no")]
    pub net_out: u64,
    /// Seconds a run was live.
    #[serde(rename = "us")]
    pub up_secs: u64,
    /// Requests Zeal sent.
    #[serde(rename = "rq")]
    pub zeal_requests: u64,
    /// Peers that joined and left, `[joined in, joined out, left in, left out]`.
    #[serde(rename = "pc")]
    pub churn: [u32; 4],
    /// Failed TCP handshakes, `[obsolete version, timeout, other]`.
    #[serde(rename = "ht")]
    pub turned_away: [u32; 3],
    /// Successful TCP handshakes, `[ms, count]`.
    #[serde(rename = "hs")]
    pub handshakes: [u64; 2],
}

impl Counters {
    /// The counters `row` holds; a network counter it lacks is 0.
    pub fn of_row(row: &Row) -> Self {
        Self {
            cpu_secs: row.cpu_secs,
            read: row.read,
            written: row.written,
            net_in: row.net_in.unwrap_or(0),
            net_out: row.net_out.unwrap_or(0),
            up_secs: row.up_secs,
            zeal_requests: row.zeal_requests,
            churn: row.churn.unwrap_or_default(),
            turned_away: row.turned_away.unwrap_or_default(),
            handshakes: row.handshakes.unwrap_or_default(),
        }
        .sane()
    }

    /// The larger value of each counter.
    pub fn max(self, other: Self) -> Self {
        let (a, b) = (self.sane(), other.sane());
        Self {
            cpu_secs: a.cpu_secs.max(b.cpu_secs),
            read: a.read.max(b.read),
            written: a.written.max(b.written),
            net_in: a.net_in.max(b.net_in),
            net_out: a.net_out.max(b.net_out),
            up_secs: a.up_secs.max(b.up_secs),
            zeal_requests: a.zeal_requests.max(b.zeal_requests),
            churn: each(a.churn, b.churn, u32::max),
            turned_away: each(a.turned_away, b.turned_away, u32::max),
            handshakes: each(a.handshakes, b.handshakes, u64::max),
        }
    }

    /// The sum of each counter, saturating.
    pub fn plus(self, other: Self) -> Self {
        let (a, b) = (self.sane(), other.sane());
        Self {
            cpu_secs: a.cpu_secs + b.cpu_secs,
            read: a.read.saturating_add(b.read),
            written: a.written.saturating_add(b.written),
            net_in: a.net_in.saturating_add(b.net_in),
            net_out: a.net_out.saturating_add(b.net_out),
            up_secs: a.up_secs.saturating_add(b.up_secs),
            zeal_requests: a.zeal_requests.saturating_add(b.zeal_requests),
            churn: each(a.churn, b.churn, u32::saturating_add),
            turned_away: each(a.turned_away, b.turned_away, u32::saturating_add),
            handshakes: each(a.handshakes, b.handshakes, u64::saturating_add),
        }
        .sane()
    }

    /// What each counter grew by since `before`; 0 where it did not grow.
    pub fn since(self, before: Self) -> Self {
        let (a, b) = (self.sane(), before.sane());
        Self {
            cpu_secs: (a.cpu_secs - b.cpu_secs).max(0.0),
            read: a.read.saturating_sub(b.read),
            written: a.written.saturating_sub(b.written),
            net_in: a.net_in.saturating_sub(b.net_in),
            net_out: a.net_out.saturating_sub(b.net_out),
            up_secs: a.up_secs.saturating_sub(b.up_secs),
            zeal_requests: a.zeal_requests.saturating_sub(b.zeal_requests),
            churn: each(a.churn, b.churn, u32::saturating_sub),
            turned_away: each(a.turned_away, b.turned_away, u32::saturating_sub),
            handshakes: each(a.handshakes, b.handshakes, u64::saturating_sub),
        }
    }

    /// CPU time that is not a finite, non-negative number, which only a damaged file or an
    /// overflow gives, counts as 0.
    fn sane(mut self) -> Self {
        if !(self.cpu_secs.is_finite() && self.cpu_secs >= 0.0) {
            self.cpu_secs = 0.0;
        }
        self
    }
}

/// `f` of each pair of counters.
pub(crate) fn each<T: Copy, const N: usize>(a: [T; N], b: [T; N], f: fn(T, T) -> T) -> [T; N] {
    std::array::from_fn(|i| f(a[i], b[i]))
}

/// `node.json`: what a series' rows count from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeJson {
    /// [`NODE_JSON_VERSION`].
    pub v: u32,
    /// The lifetime counters before the open run, or all of them when no run is open.
    #[serde(default)]
    pub base: Counters,
    /// The run that was live when the file was written.
    #[serde(default)]
    pub open_run: Option<OpenRun>,
    /// A node's network, and since when its rows are of it; `None` before the series noted
    /// one ([`SeriesStore::note_network`]), as in Zeal's and the computer's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<OnNetwork>,
}

impl Default for NodeJson {
    fn default() -> Self {
        Self {
            v: NODE_JSON_VERSION,
            base: Counters::default(),
            open_run: None,
            network: None,
        }
    }
}

/// The network a node's rows are of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnNetwork {
    /// The node's network.
    pub network: Network,
    /// When the first row of it with a height was taken after the node's network changed, in
    /// Unix seconds; 0 when no change was seen. The heights of the rows before are another
    /// chain's.
    pub since: u64,
}

/// A run that started and has not ended.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRun {
    /// When it started, in Unix seconds.
    pub started_at: u64,
    /// The node's height when it started, when known.
    #[serde(default)]
    pub h0: Option<u32>,
}

/// What a run ran, for its `runs.jsonl` line; each part when known.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunBuild {
    /// The sha256 of the binary it executed ([`launcher_types::BuildId`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The version it reported: `getinfo`'s `build`, without its `v`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// How Zeal came by the binary: `bundled`, `picked` or `release:<commit>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
}

/// How the open run ended, for [`SeriesStore::end_run`].
#[derive(Clone, Debug, PartialEq)]
pub struct ClosedRun {
    /// When it ended, in Unix seconds.
    pub ended: u64,
    /// How it ended, when known.
    pub class: Option<ExitClass>,
    /// Its exit code, when it had one.
    pub code: Option<i32>,
    /// The node's height when it ended, when known.
    pub h1: Option<u32>,
    /// What the run added to each lifetime counter.
    pub totals: Counters,
    /// Whether the totals come from a reading of the exited run, rather than the last
    /// reading before its end.
    pub exact: bool,
    /// What it ran.
    pub build: RunBuild,
}

/// One line of `runs.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// When the run started, in Unix seconds.
    pub started: u64,
    /// When it ended, or when it was last seen live if Zeal stopped first.
    pub ended: u64,
    /// How it ended, when known.
    #[serde(default)]
    pub class: Option<ExitClass>,
    /// Its exit code, when it had one.
    #[serde(default)]
    pub code: Option<i32>,
    /// Its CPU-seconds.
    pub cpu: f64,
    /// Its bytes read from disk.
    pub read: u64,
    /// Its bytes written to disk.
    pub written: u64,
    /// The node's height at the start, when known.
    #[serde(default)]
    pub h0: Option<u32>,
    /// The node's height at the end, when known.
    #[serde(default)]
    pub h1: Option<u32>,
    /// Whether the figures were read after the run ended, rather than taken from the last
    /// reading before (a run Zeal did not see end, or whose final reading failed).
    pub exact: bool,
    /// What it ran; none for a run Zeal did not see end.
    #[serde(flatten)]
    pub build: RunBuild,
}

impl RunRecord {
    /// The counters the line keeps.
    fn counters(&self) -> Counters {
        Counters {
            cpu_secs: self.cpu,
            read: self.read,
            written: self.written,
            ..Counters::default()
        }
        .sane()
    }
}

/// Where a series keeps its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeriesFiles {
    /// The folder of its tier files.
    pub dir: PathBuf,
    /// Its `node.json`.
    pub node_json: PathBuf,
    /// Its `runs.jsonl`.
    pub runs_jsonl: PathBuf,
}

impl SeriesFiles {
    /// A node's: in its data folder ([`NodePaths::history_dir`]), deleted ([`forget`]) when
    /// the node's chain state is deleted or the node removed with its data.
    pub fn node(paths: &NodePaths) -> Self {
        Self {
            dir: paths.history_dir(),
            node_json: paths.node_json(),
            runs_jsonl: paths.runs_jsonl(),
        }
    }

    /// Zeal's own, all in [`Paths::zeal_history_dir`].
    pub fn zeal(paths: &Paths) -> Self {
        Self::in_dir(paths.zeal_history_dir())
    }

    /// The computer's, all in [`Paths::machine_history_dir`].
    pub fn machine(paths: &Paths) -> Self {
        Self::in_dir(paths.machine_history_dir())
    }

    fn in_dir(dir: PathBuf) -> Self {
        Self {
            node_json: dir.join("node.json"),
            runs_jsonl: dir.join("runs.jsonl"),
            dir,
        }
    }
}

/// One series' files, kept by one writer.
#[derive(Debug)]
pub struct SeriesStore {
    files: SeriesFiles,
    /// The base and the open run, as the series counts them: ahead of `node.json` while a
    /// write of it fails.
    state: NodeJson,
    /// `node.json` is behind `state`: its last write failed. The next write tries again.
    node_json_behind: bool,
    /// The `runs.jsonl` lines of runs that ended while it could not be appended to, oldest
    /// first: appended before anything else at the next write. One short line per run.
    unwritten_runs: Vec<u8>,
    /// Rows not appended yet, as JSON lines, by file.
    buffered: BTreeMap<PathBuf, Vec<u8>>,
    /// The tier files the newest flush appended to, which it did not sync: the close syncs
    /// them with its own. They hold the current file of each tier that the close may not
    /// append to (the 10 s file, when the last flush took every row), and the file a tier
    /// left in that flush for a new one. Rows appended before that flush had a flush interval
    /// (5 minutes) or more for the system to write them, and syncing every file of the session at each exit would
    /// cost a flush of the disk's cache for each.
    unsynced: BTreeSet<PathBuf>,
    /// The newest row of the current minute and of the current 10 minutes, carrying the
    /// most memory of their rows so far; written when a row of the next one comes.
    open_rows: [Option<Row>; 2],
}

impl SeriesStore {
    /// Opens a series, creating its folder, and recovers from a crash of Zeal: the base is
    /// each counter's larger value in `node.json` and in the newest stored rows, and a run
    /// left open is closed with an inexact `runs.jsonl` line, which is returned. Runs that
    /// ended more than [`RUNS_KEPT_SECS`] before `now` leave `runs.jsonl`.
    pub fn open(files: SeriesFiles, now: u64) -> io::Result<(Self, Option<RunRecord>)> {
        fs::create_dir_all(&files.dir)?;
        let stored = read_node_json(&files.node_json)?;
        let mut newest = Vec::new();
        for tier in Tier::ALL {
            newest.extend(newest_row(&files.dir, tier, now)?);
        }
        // The newest row of the finest tier that has one is the newest the series has.
        let latest = newest.first().copied();
        let mut base = newest
            .iter()
            .fold(stored.base, |base, row| base.max(Counters::of_row(row)));

        let mut runs: Vec<RunRecord> = read_jsonl(&files.runs_jsonl)?;
        let mut closed = None;
        if let Some(open) = stored.open_run {
            match runs.last() {
                // Zeal stopped after the run's line and before `node.json`: the line counts.
                Some(line) if line.started == open.started_at => {
                    base = base.max(stored.base.plus(line.counters()));
                }
                _ => {
                    let record = close_inexact(open, stored.base, latest);
                    append_lines(&files.runs_jsonl, &json_line(&record), true)?;
                    runs.push(record.clone());
                    closed = Some(record);
                }
            }
        }

        let state = NodeJson {
            base,
            network: stored.network,
            ..NodeJson::default()
        };
        if state != stored {
            write_node_json(&files.node_json, &state)?;
        }
        prune_runs(&files.runs_jsonl, &runs, now)?;
        let store = Self {
            files,
            state,
            node_json_behind: false,
            unwritten_runs: Vec::new(),
            buffered: BTreeMap::new(),
            unsynced: BTreeSet::new(),
            open_rows: [None, None],
        };
        Ok((store, closed))
    }

    /// The lifetime counters before the open run, or all of them when no run is open.
    pub fn base(&self) -> Counters {
        self.state.base
    }

    /// The open run, if any.
    pub fn open_run(&self) -> Option<OpenRun> {
        self.state.open_run
    }

    /// The node's network, and since when its rows are of it.
    pub fn network(&self) -> Option<OnNetwork> {
        self.state.network
    }

    /// Notes that the rows from `now` on are of `network`, at a row with a height: one without
    /// is of no chain. The first network noted stands for the rows before too, which no
    /// change was seen in; another starts its rows at `now`.
    /// Writes `node.json` when the note changed, and says how that went; `None` when it did
    /// not change. A failed write is tried again at the next, as [`Self::start_run`]'s.
    pub fn note_network(&mut self, network: Network, now: u64) -> Option<io::Result<()>> {
        let since = match self.state.network {
            Some(noted) if noted.network == network => return None,
            Some(_) => now,
            None => 0,
        };
        self.state.network = Some(OnNetwork { network, since });
        Some(self.save_node_json())
    }

    /// The rows of `tier` not in its files yet, in the order they were taken: those buffered
    /// for the next write, then, for a coarse tier, the newest row of its minute or 10 minutes
    /// still open.
    pub fn unwritten(&self, tier: Tier) -> Vec<Row> {
        let of_tier = |path: &PathBuf| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(Tier::parse)
                .is_some_and(|(found, _)| found == tier)
        };
        let mut rows: Vec<Row> = self
            .buffered
            .iter()
            .filter(|(path, _)| of_tier(path))
            .flat_map(|(_, lines)| lines.split(|byte| *byte == b'\n'))
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect();
        if let Some(index) = COARSE.iter().position(|coarse| *coarse == tier) {
            rows.extend(self.open_rows[index]);
        }
        rows
    }

    /// Buffers `row` for each tier it belongs to, the 10 s tier without its peer counts, which
    /// peer history reads from the coarse tiers, nor `rd`, which a coarse row has when every row
    /// of its period has it; only the 10-minute tier with `ht` and `hs`, which are read a day
    /// apart. Nothing reaches the disk before [`flush`](Self::flush) or
    /// [`close`](Self::close).
    pub fn append(&mut self, row: &Row) {
        let minute = Row {
            turned_away: None,
            handshakes: None,
            ..*row
        };
        let fine = Row {
            churn: None,
            book: None,
            rd: false,
            ..minute
        };
        self.buffer(Tier::TenSeconds, &fine);
        for (index, tier) in COARSE.into_iter().enumerate() {
            let row = if tier == Tier::Minute { &minute } else { row };
            let slot = &mut self.open_rows[index];
            match slot {
                Some(open) if tier.bucket(open.t) == tier.bucket(row.t) => {
                    *open = Row {
                        rss_max: open.rss_max.max(row.rss_max),
                        rd: open.rd && row.rd,
                        ..*row
                    };
                }
                _ => {
                    if let Some(done) = slot.replace(*row) {
                        self.buffer(tier, &done);
                    }
                }
            }
        }
    }

    /// Appends the buffered rows to their files, after the `runs.jsonl` lines and the
    /// `node.json` that earlier writes could not write. A tier file that fails keeps none of
    /// its buffered rows, while those two are kept to try again; the first error is returned
    /// after every file was tried.
    pub fn flush(&mut self) -> io::Result<()> {
        self.write_out(false)
    }

    /// Like [`flush`](Self::flush), also syncing the files written so far without closing the
    /// open coarse rows (used before a self-update installer runs).
    pub fn flush_and_sync(&mut self) -> io::Result<()> {
        self.write_out(true)
    }

    /// Writes the coarse rows still open, appends every buffered row, as
    /// [`flush`](Self::flush) does, and syncs the files it appends to and those the last flush
    /// appended to, for a clean shutdown. A file deleted since (pruned, or its history
    /// forgotten) needs no sync.
    pub fn close(mut self) -> io::Result<()> {
        self.write_and_sync()
    }

    /// [`close`](Self::close)'s work, leaving the store to look at.
    fn write_and_sync(&mut self) -> io::Result<()> {
        for (index, tier) in COARSE.into_iter().enumerate() {
            if let Some(open) = self.open_rows[index].take() {
                self.buffer(tier, &open);
            }
        }
        self.write_out(true)
    }

    /// Notes that a run started. `node.json` keeps it open until [`end_run`](Self::end_run),
    /// so after a crash of Zeal the next [`open`](Self::open) closes it.
    ///
    /// The run is open here even when `node.json` cannot be written, so its line keeps its
    /// start and `h0`: the error is returned, and the next write of the store tries
    /// `node.json` again.
    pub fn start_run(&mut self, run: OpenRun) -> io::Result<()> {
        self.state.open_run = Some(run);
        self.save_node_json()
    }

    /// Notes that the open run ended: its totals join the base and it is no longer open, then
    /// its `runs.jsonl` line is appended and `node.json` written. Returns the line.
    ///
    /// The first two happen whatever the files do, since the rows count from the base: a run
    /// that stayed out of it would lower them. A line that cannot be appended is kept and
    /// appended first at the next write, `node.json` is written again then, and the first
    /// error is returned. After a crash in between, [`open`](Self::open) copes with either
    /// file being behind.
    pub fn end_run(&mut self, closed: ClosedRun) -> io::Result<RunRecord> {
        let open = self.state.open_run.take();
        let totals = closed.totals.sane();
        let record = RunRecord {
            started: open.map_or(closed.ended, |open| open.started_at),
            ended: closed.ended,
            class: closed.class,
            code: closed.code,
            cpu: totals.cpu_secs,
            read: totals.read,
            written: totals.written,
            h0: open.and_then(|open| open.h0),
            h1: closed.h1,
            exact: closed.exact,
            build: closed.build,
        };
        self.state.base = self.state.base.plus(totals);
        self.unwritten_runs.extend_from_slice(&json_line(&record));
        // The line first: once it is on disk, the next `open` counts it even while `node.json`
        // still holds the run open.
        let appended = self.append_runs();
        let saved = self.save_node_json();
        appended.and(saved).map(|()| record)
    }

    /// Appends the `runs.jsonl` lines not written yet, synced: once `node.json` dropped its
    /// run, a line is the run's only record.
    fn append_runs(&mut self) -> io::Result<()> {
        if self.unwritten_runs.is_empty() {
            return Ok(());
        }
        append_lines(&self.files.runs_jsonl, &self.unwritten_runs, true)?;
        self.unwritten_runs.clear();
        Ok(())
    }

    /// Writes `node.json` from the state; until that works, every write tries again.
    fn save_node_json(&mut self) -> io::Result<()> {
        let result = write_node_json(&self.files.node_json, &self.state);
        self.node_json_behind = result.is_err();
        result
    }

    fn buffer(&mut self, tier: Tier, row: &Row) {
        let path = self.files.dir.join(tier.file_name(row.t));
        self.buffered
            .entry(path)
            .or_default()
            .extend_from_slice(&json_line(row));
    }

    /// Appends the buffered rows, syncing them when `sync` is set, and then also every file a
    /// flush left unsynced ([`Self::unsynced`]). Without `sync`, the files appended to now
    /// replace those.
    fn write_out(&mut self, sync: bool) -> io::Result<()> {
        let mut result = self.append_runs();
        if self.node_json_behind {
            result = result.and(self.save_node_json());
        }
        let buffered = std::mem::take(&mut self.buffered);
        if !sync && !buffered.is_empty() {
            self.unsynced.clear();
        }
        for (path, lines) in buffered {
            match append_lines(&path, &lines, sync) {
                Ok(()) if sync => {
                    self.unsynced.remove(&path);
                }
                Ok(()) => {
                    self.unsynced.insert(path);
                }
                Err(err) => {
                    if result.is_ok() {
                        result = Err(err);
                    }
                }
            }
        }
        if sync {
            for path in std::mem::take(&mut self.unsynced) {
                if let Err(err) = sync_file(&path)
                    && result.is_ok()
                {
                    result = Err(err);
                }
            }
        }
        result
    }
}

/// The line that closes `open` when Zeal did not see it end: up to `latest`, the newest
/// stored row, counted from `base`, the counters before the run.
fn close_inexact(open: OpenRun, base: Counters, latest: Option<Row>) -> RunRecord {
    // A row from before the run counts nothing of it: its counters are at most the base.
    let totals = latest.map_or_else(Counters::default, |row| Counters::of_row(&row).since(base));
    let during = latest.filter(|row| row.up && row.t >= open.started_at);
    RunRecord {
        started: open.started_at,
        ended: during.map_or(open.started_at, |row| row.t),
        class: None,
        code: None,
        cpu: totals.cpu_secs,
        read: totals.read,
        written: totals.written,
        h0: open.h0,
        h1: during.and_then(|row| row.height),
        exact: false,
        build: RunBuild::default(),
    }
}

/// Rewrites `runs.jsonl` without the runs that ended more than [`RUNS_KEPT_SECS`] before
/// `now`, when its oldest is one of them.
fn prune_runs(path: &Path, runs: &[RunRecord], now: u64) -> io::Result<()> {
    let cutoff = now.saturating_sub(RUNS_KEPT_SECS);
    if !runs.first().is_some_and(|run| run.ended < cutoff) {
        return Ok(());
    }
    let kept: Vec<u8> = runs
        .iter()
        .filter(|run| run.ended >= cutoff)
        .flat_map(json_line)
        .collect();
    write_atomic(path, &kept)
}

/// `value` as one JSON line.
fn json_line(value: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(value).expect(
        "the store's records are structs and maps with string keys, which serialize without error",
    );
    line.push(b'\n');
    line
}

fn read_node_json(path: &Path) -> io::Result<NodeJson> {
    let bytes = match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(NodeJson::default()),
        other => other?,
    };
    Ok(serde_json::from_slice(&bytes).unwrap_or_else(|err| {
        tracing::warn!(
            %err,
            path = %path.display(),
            "could not read a history's node.json; its counters start from the stored rows"
        );
        NodeJson::default()
    }))
}

/// Replaces `node.json` through a temporary file and a rename, so a crash leaves the old
/// file or the new one, never a torn one.
fn write_node_json(path: &Path, state: &NodeJson) -> io::Result<()> {
    write_atomic(path, &json_line(state))
}

/// Syncs the data appended to `path`; nothing when it is gone.
fn sync_file(path: &Path) -> io::Result<()> {
    // Opened for writing, without a truncation, since Windows syncs a file only through a
    // handle that may write it. Nothing is written.
    match OpenOptions::new().write(true).open(path) {
        Ok(file) => file.sync_data(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Appends `lines`, whole JSON lines, to `path`, creating it. After a torn last line it
/// starts a new line first, so the torn piece stays a line of its own that reading skips.
fn append_lines(path: &Path, lines: &[u8], sync: bool) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)?;
    if let Some(last) = file.metadata()?.len().checked_sub(1) {
        let mut byte = [0];
        file.seek(SeekFrom::Start(last))?;
        file.read_exact(&mut byte)?;
        if byte != *b"\n" {
            file.write_all(b"\n")?;
        }
    }
    file.write_all(lines)?;
    if sync {
        file.sync_data()?;
    }
    Ok(())
}

/// Every line of `path` that parses as a `T`, in order; a missing file has none. A line that
/// does not parse, such as the torn last line a crash leaves, is skipped.
pub fn read_jsonl<T: DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
    let bytes = match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    Ok(bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect())
}

/// The rows of a tier file, in the order they were stored; see [`read_jsonl`].
pub fn read_rows(path: &Path) -> io::Result<Vec<Row>> {
    read_jsonl(path)
}

/// The rows of a tier in `dir` that a chart from `from` on reads, in the order they were
/// stored: counting back from the newest, every row until the first taken before `from`,
/// which is left out. Rows from before that one are older, or were taken before a backward
/// step of the clock that the rows after them reach again, which a chart does not show
/// either ([`launcher_types::history::series_from_rows`]).
///
/// Each file is read from its end, a chunk at a time ([`FIRST_CHUNK`], doubling up to
/// [`MAX_CHUNK`]), so a chart that refreshes with a recent `from` reads a few lines, not the
/// month's or the year's file. A file of a period after `until`'s holds only rows taken after
/// it, before a backward step of the clock, and is not read; nor is one of a period before
/// `from`'s, whose rows are all older.
pub fn rows_back_to(dir: &Path, tier: Tier, from: u64, until: u64) -> io::Result<Vec<Row>> {
    read_back_to(dir, tier, from, until).map(|(rows, _)| rows)
}

/// The bytes the backward read of a tier file starts with ([`rows_back_to`]): a few dozen
/// rows, more than a chart that refreshes needs. Each read after it takes twice as many.
const FIRST_CHUNK: u64 = 8 * 1024;

/// The most bytes one backward read of a tier file takes.
const MAX_CHUNK: u64 = 1 << 20;

/// [`rows_back_to`], with how many bytes of the files it read.
fn read_back_to(dir: &Path, tier: Tier, from: u64, until: u64) -> io::Result<(Vec<Row>, u64)> {
    let (first, last) = (tier.file_name(from), tier.file_name(until));
    let mut newest_first = Vec::new();
    let mut read: u64 = 0;
    for path in tier_files(dir, tier)?.into_iter().rev() {
        // Names of one tier sort as text in time order.
        let name = path.file_name().and_then(|name| name.to_str());
        if name.is_some_and(|name| name > last.as_str()) {
            continue;
        }
        if name.is_some_and(|name| name < first.as_str()) {
            break;
        }
        match read_file_back(&path, from, &mut newest_first, usize::MAX) {
            Ok((reached, bytes)) => {
                read = read.saturating_add(bytes);
                if reached {
                    break;
                }
            }
            // Pruned since the listing.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    newest_first.reverse();
    Ok((newest_first, read))
}

/// Reads `path` back from its end, a chunk at a time, and pushes onto `rows` (newest first)
/// each row until one taken before `from`, or until `rows` holds `max`. Whether it stopped so,
/// and the bytes it read. A line that does not parse, such as a torn last line, is skipped.
fn read_file_back(
    path: &Path,
    from: u64,
    rows: &mut Vec<Row>,
    max: usize,
) -> io::Result<(bool, u64)> {
    let mut file = File::open(path)?;
    let mut end = file.metadata()?.len();
    let mut chunk = FIRST_CHUNK;
    let mut read: u64 = 0;
    // The start of the line the newer chunk began inside: the end of the next one read.
    let mut partial: Vec<u8> = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(chunk);
        let len = usize::try_from(end - start)
            .expect("a chunk is at most MAX_CHUNK bytes, 1 MiB, which fits a usize");
        let mut bytes = vec![0; len];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut bytes)?;
        read = read.saturating_add(end - start);
        bytes.extend_from_slice(&partial);
        // Unless the file starts here, the chunk starts inside a line, which the next has.
        let (head, lines) = match bytes.iter().position(|byte| *byte == b'\n') {
            _ if start == 0 => (0, 0),
            Some(newline) => (newline, newline + 1),
            None => (bytes.len(), bytes.len()),
        };
        for line in bytes[lines..].rsplit(|byte| *byte == b'\n') {
            match serde_json::from_slice::<Row>(line) {
                Ok(row) if row.t < from => return Ok((true, read)),
                Ok(row) => {
                    rows.push(row);
                    if rows.len() >= max {
                        return Ok((true, read));
                    }
                }
                Err(_) => {}
            }
        }
        partial = bytes[..head].to_vec();
        end = start;
        chunk = chunk.saturating_mul(2).min(MAX_CHUNK);
    }
    Ok((false, read))
}

/// A tier's files in `dir`, oldest first; a missing folder has none.
pub fn tier_files(dir: &Path, tier: Tier) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .and_then(Tier::parse)
            .is_some_and(|(found, _)| found == tier)
        {
            files.push(entry.path());
        }
    }
    // Names of one tier differ only in their period, which sorts as text in time order.
    files.sort();
    Ok(files)
}

/// The newest row of a tier in `dir`: the last whole row of its newest file that has one,
/// among those not dated after `now`. A file dated after it was written while the clock was
/// ahead, and its rows are not the newest.
pub fn newest_row(dir: &Path, tier: Tier, now: u64) -> io::Result<Option<Row>> {
    let mut rows = Vec::new();
    let now = tier.period(now);
    let files = tier_files(dir, tier)?.into_iter().rev();
    for path in files.filter(|path| !dated_after(path, &now)) {
        read_file_back(&path, 0, &mut rows, 1)?;
        if let Some(row) = rows.pop() {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// Whether the tier file at `path` is of a period after `now`, a period of its tier.
fn dated_after(path: &Path, now: &str) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.and_then(Tier::parse)
        .is_some_and(|(_, period)| period > now)
}

/// The oldest row of a tier in `dir`: the first whole row of its oldest file that has one
/// within the file's first [`FIRST_CHUNK`] bytes, so a chart over all of it learns its span
/// without reading it.
pub fn oldest_row(dir: &Path, tier: Tier) -> io::Result<Option<Row>> {
    for path in tier_files(dir, tier)? {
        let mut head = Vec::new();
        match File::open(&path) {
            Ok(file) => file.take(FIRST_CHUNK).read_to_end(&mut head)?,
            // Pruned since the listing.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let mut lines = head.split(|byte| *byte == b'\n');
        if let Some(row) = lines.find_map(|line| serde_json::from_slice(line).ok()) {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// The name a perf file of `network` starts with.
fn perf_prefix(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "mainnet-",
        Network::Testnet => "testnet-",
    }
}

/// The perf file in `dir` of `network`'s records of the UTC day of `at_ms`.
pub fn perf_file(dir: &Path, network: Network, at_ms: u64) -> PathBuf {
    let day = Tier::TenSeconds.period(at_ms / 1_000);
    dir.join(format!("{}{day}.jsonl", perf_prefix(network)))
}

/// Appends `blocks` to the files of their days in `dir`, which it creates.
pub fn append_perf(dir: &Path, blocks: &[(Network, PerfBlock)]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut files: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for (network, block) in blocks {
        let lines = files
            .entry(perf_file(dir, *network, block.at_ms))
            .or_default();
        lines.extend(json_line(block));
    }
    for (path, lines) in files {
        append_lines(&path, &lines, false)?;
    }
    Ok(())
}

/// `network`'s records in `dir` from `since_ms` on, in the order they were stored, day by day.
/// A line that does not parse, such as a torn last line, is skipped.
pub fn read_perf(dir: &Path, network: Network, since_ms: u64) -> io::Result<Vec<PerfBlock>> {
    let first = perf_file(dir, network, since_ms);
    let mut paths: Vec<PathBuf> = (perf_files(dir)?.into_iter())
        .filter(|(path, of, ..)| *of == network && *path >= first)
        .map(|(path, ..)| path)
        .collect();
    // Names of one network differ only in their day, which sorts as text in time order.
    paths.sort();
    let mut blocks = Vec::new();
    for path in paths {
        let read: Vec<PerfBlock> = read_jsonl(&path)?;
        blocks.extend(read.into_iter().filter(|block| block.at_ms >= since_ms));
    }
    Ok(blocks)
}

/// The perf files in `dir`, with each one's network, day and length; a missing folder has
/// none, and other files are left out.
fn perf_files(dir: &Path) -> io::Result<Vec<(PathBuf, Network, String, u64)>> {
    let entries = match fs::read_dir(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".jsonl")) else {
            continue;
        };
        for network in [Network::Mainnet, Network::Testnet] {
            if let Some(day) = name.strip_prefix(perf_prefix(network))
                && Tier::parse(&format!("10s-{day}.jsonl")).is_some()
                && let Ok(meta) = entry.metadata()
            {
                files.push((entry.path(), network, day.to_owned(), meta.len()));
            }
        }
    }
    Ok(files)
}

/// Deletes the perf files in `dir` older than [`KEEP_MS`](crate::perf::summary::KEEP_MS) at
/// `now`, into `pruned`; returns the bytes of those kept, which count against the cap.
pub fn prune_perf(dir: &Path, now: u64, pruned: &mut Pruned) -> u64 {
    // KEEP_MS is a whole number of days, so the division is exact.
    let kept_secs = crate::perf::summary::KEEP_MS / 1000;
    let cutoff = Tier::TenSeconds.period(now.saturating_sub(kept_secs));
    let files = perf_files(dir).unwrap_or_else(|err| {
        pruned.failed.push((dir.to_path_buf(), err));
        Vec::new()
    });
    let mut kept = 0u64;
    for (path, _, day, len) in files {
        if day >= cutoff || !remove(&path, pruned) {
            kept = kept.saturating_add(len);
        }
    }
    kept
}

/// Deletes a series' files: its `node.json`, which holds the base its rows count from, its
/// `runs.jsonl`, then its folder of tier files. Missing ones are not an error. Returns the
/// first path that could not be deleted, with why; the files after it stay.
pub fn forget(files: &SeriesFiles) -> Result<(), (PathBuf, io::Error)> {
    for file in [&files.node_json, &files.runs_jsonl] {
        remove_if_exists(file).map_err(|err| (file.clone(), err))?;
    }
    match fs::remove_dir_all(&files.dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err((files.dir.clone(), err)),
        _ => Ok(()),
    }
}

/// What [`prune`] did.
#[derive(Debug, Default)]
pub struct Pruned {
    /// The files it deleted, in the order it deleted them.
    pub removed: Vec<PathBuf>,
    /// The folders it could not list and the files it could not delete.
    pub failed: Vec<(PathBuf, io::Error)>,
}

/// Deletes the tier files in `dirs`, one folder per series, that hold only rows older than
/// their tier keeps at `now`. Then, while the tier files of all of them take more than `cap`
/// bytes, it deletes the oldest: by the day their period starts, the coarser tier first on
/// the same day. The newest file of each tier of each series not dated after `now` stays,
/// since rows go to it. A file dated after `now` by more than its tier keeps goes too.
/// Other files are left alone.
pub fn prune(dirs: &[PathBuf], now: u64, cap: u64) -> Pruned {
    struct Found {
        series: usize,
        tier: Tier,
        period: String,
        path: PathBuf,
        len: u64,
    }

    let mut pruned = Pruned::default();
    let mut files = Vec::new();
    for (series, dir) in dirs.iter().enumerate() {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                pruned.failed.push((dir.clone(), err));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    pruned.failed.push((dir.clone(), err));
                    continue;
                }
            };
            let name = entry.file_name();
            let Some((tier, period)) = name.to_str().and_then(Tier::parse) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                // Gone since the listing.
                continue;
            };
            if meta.is_file() {
                files.push(Found {
                    series,
                    tier,
                    period: period.to_owned(),
                    path: entry.path(),
                    len: meta.len(),
                });
            }
        }
    }

    // A file dated further ahead than its tier keeps was written while the clock was ahead:
    // it would never expire.
    files.retain(|file| {
        let cutoff = file.tier.period(now.saturating_sub(file.tier.kept_secs()));
        let ahead = file.tier.period(now.saturating_add(file.tier.kept_secs()));
        let expired = file.period < cutoff || file.period > ahead;
        !(expired && remove(&file.path, &mut pruned))
    });

    let mut total = files
        .iter()
        .fold(0u64, |total, file| total.saturating_add(file.len));
    if total <= cap {
        return pruned;
    }
    // A file dated after now is no tier's newest: rows go to the file of now.
    let mut newest: HashMap<(usize, Tier), &str> = HashMap::new();
    for file in files
        .iter()
        .filter(|file| file.period <= file.tier.period(now))
    {
        let period = newest.entry((file.series, file.tier)).or_default();
        *period = (*period).max(file.period.as_str());
    }
    let mut oldest_first: Vec<&Found> = files
        .iter()
        .filter(|file| newest.get(&(file.series, file.tier)) != Some(&file.period.as_str()))
        .collect();
    oldest_first.sort_by_cached_key(|file| {
        (
            file.tier.start(&file.period),
            Reverse(file.tier.step_secs()),
            file.series,
        )
    });
    for file in oldest_first {
        if total <= cap {
            break;
        }
        if remove(&file.path, &mut pruned) {
            total = total.saturating_sub(file.len);
        }
    }
    pruned
}

/// Deletes `path` for [`prune`]; whether it is gone.
fn remove(path: &Path, pruned: &mut Pruned) -> bool {
    match fs::remove_file(path) {
        Ok(()) => {
            pruned.removed.push(path.to_path_buf());
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(err) => {
            pruned.failed.push((path.to_path_buf(), err));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-31 23:58:00 UTC.
    const NEW_YEARS_EVE: u64 = 1_798_761_480;
    /// 2026-12-09 12:00:00 UTC.
    const DEC_9: u64 = 1_796_817_600;

    /// A live row at `t` with counters that grow with it.
    fn row(t: u64) -> Row {
        let since = t.saturating_sub(NEW_YEARS_EVE - DAY_SECS);
        Row {
            t,
            up: true,
            height: Some(1_000),
            headers: Some(1_000),
            peers: Some(8),
            cpu_secs: 100.0 + since as f64 / 2.0, // `since` is below 2^53: exact
            cpu_unknown: false,
            rss: 500,
            rss_max: 500,
            memory_unknown: false,
            read: 1_000 + since,
            written: 2_000 + 3 * since,
            io_unknown: false,
            net_in: Some(10 * since),
            net_out: Some(20 * since),
            up_secs: since,
            data: Some(1 << 30),
            fds: Some(64),
            threads: Some(12),
            zeal_requests: since / 5,
            estimated_height: Some(1_000),
            churn: None,
            book: None,
            rd: false,
            turned_away: None,
            handshakes: None,
        }
    }

    fn open(files: &SeriesFiles, now: u64) -> (SeriesStore, Option<RunRecord>) {
        SeriesStore::open(files.clone(), now).expect("the series opens in a temporary folder")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("the folder lists")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .into_string()
                    .expect("ASCII names")
            })
            .collect();
        names.sort();
        names
    }

    /// Review wave R26: tier files written while the clock was a year ahead were never
    /// pruned once it was set right, kept as each tier's newest under the cap, and their rows
    /// read as the series' newest at open, so a run left open by a crash closed with a future
    /// end and no totals. A file dated after now is not read for the newest row, is not kept as
    /// a tier's newest, and goes once it is further ahead than its tier keeps.
    #[test]
    fn tier_files_dated_after_now_are_not_the_newest_and_are_pruned() {
        const YEAR: u64 = 365 * DAY_SECS;
        let root = tempfile::tempdir().expect("tempdir");
        let files = SeriesFiles::in_dir(root.path().join("history"));
        let (mut store, _) = open(&files, DEC_9 + YEAR);
        store
            .start_run(OpenRun {
                started_at: DEC_9 - 100,
                h0: None,
            })
            .expect("the run opens");
        // Rows taken a year ahead, then the clock set right.
        store.append(&row(DEC_9 + YEAR));
        store.flush().expect("the rows are appended");
        let now = row(DEC_9 - 50);
        store.append(&now);
        store.close().expect("the rows are written");

        for tier in Tier::ALL {
            let newest = newest_row(&files.dir, tier, DEC_9).expect("the folder reads");
            assert_eq!(newest.map(|row| row.t), Some(now.t), "{tier:?}");
        }
        let (_, closed) = open(&files, DEC_9);
        let closed = closed.expect("the open run closes");
        assert_eq!(closed.ended, now.t, "{closed:?}");

        // The 10 s and 1 minute files a year ahead are further than those tiers keep; the
        // 10 minute file of next year is within 2 years. Under no room at all, the files of
        // now stay as each tier's newest, and the one of next year goes.
        let dirs = [files.dir.clone()];
        let mut expired = prune(&dirs, DEC_9, CAP_BYTES).removed;
        expired.sort();
        assert_eq!(
            expired,
            [
                files.dir.join(Tier::TenSeconds.file_name(DEC_9 + YEAR)),
                files.dir.join(Tier::Minute.file_name(DEC_9 + YEAR)),
            ]
        );
        assert_eq!(
            prune(&dirs, DEC_9, 0).removed,
            [files.dir.join(Tier::TenMinutes.file_name(DEC_9 + YEAR))]
        );
    }

    #[test]
    fn a_torn_last_line_is_skipped() {
        let root = tempfile::tempdir().expect("tempdir");
        let files = SeriesFiles::in_dir(root.path().join("history"));
        let (mut store, _) = open(&files, NEW_YEARS_EVE);
        let rows: Vec<Row> = (0..4).map(|i| row(NEW_YEARS_EVE + 10 * i)).collect();
        for row in &rows {
            store.append(row);
        }
        store.flush().expect("the rows are appended");
        let path = files.dir.join(Tier::TenSeconds.file_name(NEW_YEARS_EVE));
        // Zeal crashed in the middle of the next row.
        let mut file = OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("the tier file exists");
        file.write_all(br#"{"t":1798761520,"up":tr"#)
            .expect("a torn row");
        drop(file);
        drop(store);

        assert_eq!(read_rows(&path).expect("the file reads"), rows);
        assert_eq!(
            newest_row(&files.dir, Tier::TenSeconds, NEW_YEARS_EVE).expect("the folder reads"),
            Some(rows[3])
        );

        // After the restart, the next row starts on a line of its own.
        let (mut store, closed) = open(&files, NEW_YEARS_EVE);
        assert_eq!(closed, None);
        assert_eq!(store.base(), Counters::of_row(&rows[3]));
        let next = row(NEW_YEARS_EVE + 50);
        store.append(&next);
        store.flush().expect("the row is appended");
        let mut want = rows.clone();
        want.push(next);
        assert_eq!(read_rows(&path).expect("the file reads"), want);
        let text = fs::read_to_string(&path).expect("the file reads");
        assert_eq!(text.lines().count(), 6, "{text}");

        // A torn `runs.jsonl` line is skipped too.
        fs::write(&files.runs_jsonl, b"{\"started\":1,\"ended\":2,\"cp").expect("a torn line");
        assert_eq!(
            read_jsonl::<RunRecord>(&files.runs_jsonl).expect("the file reads"),
            []
        );
    }

    /// `rows_back_to` counts back from the newest row of the files of periods up to `until`'s,
    /// and stops at the first row taken before `from`; a torn line is skipped.
    #[test]
    fn rows_back_to_stops_at_the_first_row_before_from() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path();
        // Last year's file; this year's, with a torn row; and next year's.
        let old = row(NEW_YEARS_EVE - 400 * DAY_SECS);
        let (before, after) = (row(NEW_YEARS_EVE - 600), row(NEW_YEARS_EVE));
        let new_year = row(NEW_YEARS_EVE + 600);
        let mut this_year = json_line(&before);
        this_year.extend(json_line(&after));
        this_year.extend(b"{\"t\":1798761600,\"up\":tr\n");
        for (t, lines) in [
            (old.t, json_line(&old)),
            (before.t, this_year),
            (new_year.t, json_line(&new_year)),
        ] {
            fs::write(dir.join(Tier::TenMinutes.file_name(t)), lines).expect("a tier file");
        }
        let back = |from: u64, until: u64| {
            rows_back_to(dir, Tier::TenMinutes, from, until).expect("the files read")
        };
        assert_eq!(back(NEW_YEARS_EVE - 300, new_year.t), [after, new_year]);
        assert_eq!(back(0, new_year.t), [old, before, after, new_year]);
        // Next year's file is of a period after `until`'s: it is not read.
        assert_eq!(back(NEW_YEARS_EVE - 300, NEW_YEARS_EVE), [after]);
        assert_eq!(back(0, NEW_YEARS_EVE), [old, before, after]);

        // After the clock stepped back, the rows come in the order they were stored, back to
        // the first before `from`: one from before the step, later than the rows after it,
        // comes too; the one before it ends the count.
        let stepped = root.path().join("stepped");
        fs::create_dir(&stepped).expect("a folder");
        let rows = [
            row(DEC_9 - 2_000),
            row(DEC_9 - 100),
            row(DEC_9 - 1_000),
            row(DEC_9 - 990),
        ];
        let lines: Vec<u8> = rows.iter().flat_map(json_line).collect();
        fs::write(stepped.join(Tier::Minute.file_name(DEC_9)), lines).expect("a tier file");
        let back = |from: u64| rows_back_to(&stepped, Tier::Minute, from, DEC_9).expect("reads");
        assert_eq!(back(DEC_9 - 1_500), rows[1..]);
        // The newest row is before `from`: none.
        assert_eq!(back(DEC_9 - 500), []);
    }

    /// `oldest_row` is the first whole row of the oldest file, read from its first chunk only:
    /// a file whose first chunk holds none gives way to the next.
    #[test]
    fn oldest_row_reads_the_head_of_the_oldest_file() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path();
        let oldest = || oldest_row(dir, Tier::TenMinutes).expect("the folder reads");
        assert_eq!(oldest(), None, "no folder, no row");
        let (first, second) = (row(NEW_YEARS_EVE - 600), row(NEW_YEARS_EVE));
        let mut this_year = b"{\"t\":17987\n".to_vec();
        this_year.extend(json_line(&first));
        this_year.extend(json_line(&second));
        let next_year = row(NEW_YEARS_EVE + 600);
        for (t, lines) in [(first.t, this_year), (next_year.t, json_line(&next_year))] {
            fs::write(dir.join(Tier::TenMinutes.file_name(t)), lines).expect("a tier file");
        }
        assert_eq!(oldest(), Some(first), "past the torn line");

        // Last year's file has a row only past its first chunk.
        let last_year = row(NEW_YEARS_EVE - 400 * DAY_SECS);
        let mut lines = vec![b'x'; usize::try_from(FIRST_CHUNK).expect("8 KiB fits a usize")];
        lines.extend(json_line(&last_year));
        fs::write(dir.join(Tier::TenMinutes.file_name(last_year.t)), lines).expect("a file");
        assert_eq!(oldest(), Some(first));
    }

    /// A chart that refreshes reads the end of the month's file of minute rows, not all of it;
    /// one from a day back reads a few times that, and one from before the file all of it.
    #[test]
    fn a_refresh_reads_only_the_end_of_a_tier_file() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path();
        // A row a minute from 2026-12-01 00:00 UTC to Dec 9 12:00: about 2 MB.
        let rows: Vec<Row> = (DEC_9 - 734_400..=DEC_9).step_by(60).map(row).collect();
        let lines: Vec<u8> = rows.iter().flat_map(json_line).collect();
        fs::write(dir.join(Tier::Minute.file_name(DEC_9)), &lines).expect("a tier file");
        let size = u64::try_from(lines.len()).expect("a test file's length fits a u64");
        let back = |from: u64| read_back_to(dir, Tier::Minute, from, DEC_9).expect("reads");

        // A refresh from 4 minutes back: its first chunk holds those rows and the one before.
        let (newest, read) = back(DEC_9 - 240);
        assert_eq!(newest, rows[rows.len() - 5..]);
        assert_eq!(read, FIRST_CHUNK);

        // A day back: the chunks double until they reach it, lines split between them whole.
        let (day, read) = back(DEC_9 - DAY_SECS);
        assert_eq!(day, rows[rows.len() - 1_441..]);
        assert!(read < size / 4, "{read} of {size} bytes");

        // From before the file: all of it, read once.
        let (all, read) = back(0);
        assert_eq!(all, rows);
        assert_eq!(read, size);
    }

    #[test]
    fn recovery_never_lowers_a_counter() {
        let root = tempfile::tempdir().expect("tempdir");
        let files = SeriesFiles::in_dir(root.path().join("history"));
        let (mut store, _) = open(&files, NEW_YEARS_EVE);
        let newest = row(NEW_YEARS_EVE + 600);
        store.append(&row(NEW_YEARS_EVE));
        store.append(&newest);
        store.flush().expect("the rows are appended");
        drop(store);

        // `node.json` is ahead in some counters (a run's final reading counted more than the
        // last row that reached the disk), and behind in others.
        let rows = Counters::of_row(&newest);
        let ahead = Counters {
            cpu_secs: rows.cpu_secs + 7.5,
            read: rows.read - 1,
            written: rows.written + 4_096,
            net_in: 0,
            net_out: rows.net_out + 1,
            up_secs: rows.up_secs - 60,
            zeal_requests: rows.zeal_requests,
            churn: rows.churn,
            turned_away: [5, 0, 0],
            handshakes: [1_000, 2],
        };
        write_node_json(
            &files.node_json,
            &NodeJson {
                base: ahead,
                ..NodeJson::default()
            },
        )
        .expect("node.json is written");

        let (store, closed) = open(&files, NEW_YEARS_EVE + 700);
        assert_eq!(closed, None);
        let want = Counters {
            cpu_secs: ahead.cpu_secs,
            read: rows.read,
            written: ahead.written,
            net_in: rows.net_in,
            net_out: ahead.net_out,
            up_secs: rows.up_secs,
            zeal_requests: rows.zeal_requests,
            churn: rows.churn,
            turned_away: ahead.turned_away,
            handshakes: ahead.handshakes,
        };
        assert_eq!(store.base(), want);
        let stored: NodeJson = serde_json::from_slice(&fs::read(&files.node_json).expect("read"))
            .expect("node.json parses");
        assert_eq!(stored.base, want, "the recovered base is kept");
        drop(store);

        // With the 10 s files gone (Zeal was closed for days), the coarse tiers still hold
        // what the series counted.
        let (mut store, _) = open(&files, NEW_YEARS_EVE + 700);
        let later = row(NEW_YEARS_EVE + 2 * DAY_SECS);
        store.append(&later);
        store.close().expect("the rows are written");
        fs::write(&files.node_json, b"not json").expect("a damaged node.json");
        for path in tier_files(&files.dir, Tier::TenSeconds).expect("the folder lists") {
            fs::remove_file(path).expect("the 10 s file goes");
        }
        let (store, _) = open(&files, NEW_YEARS_EVE + 3 * DAY_SECS);
        assert_eq!(store.base(), Counters::of_row(&later));
    }

    #[test]
    fn an_open_run_is_closed_inexact_at_start() {
        let root = tempfile::tempdir().expect("tempdir");
        let files = SeriesFiles::node(
            &Paths::under(root.path())
                .node_folder(&launcher_types::NodeId::new("zebrad-mainnet").expect("an id")),
        );
        let (mut store, _) = open(&files, NEW_YEARS_EVE);

        // A first run that Zeal saw end.
        let first_totals = Counters {
            cpu_secs: 10.0,
            read: 1_000,
            written: 2_000,
            up_secs: 60,
            ..Counters::default()
        };
        store
            .start_run(OpenRun {
                started_at: NEW_YEARS_EVE - 120,
                h0: Some(10),
            })
            .expect("the run opens");
        let first = store
            .end_run(ClosedRun {
                ended: NEW_YEARS_EVE - 60,
                class: Some(ExitClass::Clean),
                code: Some(0),
                h1: Some(20),
                totals: first_totals,
                exact: true,
                build: RunBuild::default(),
            })
            .expect("the run closes");
        assert_eq!(store.base(), first_totals);

        // A second run, live when Zeal crashed.
        let started_at = NEW_YEARS_EVE;
        store
            .start_run(OpenRun {
                started_at,
                h0: Some(20),
            })
            .expect("the run opens");
        let mut last = row(started_at);
        for i in 1..=6 {
            last = Row {
                t: started_at + 10 * i,
                height: Some(20 + 5 * u32::try_from(i).expect("i is at most 6")),
                cpu_secs: first_totals.cpu_secs + 2.0 * i as f64, // i ≤ 6: exact
                read: first_totals.read + 100 * i,
                written: first_totals.written + 300 * i,
                ..last
            };
            store.append(&last);
        }
        store.flush().expect("the rows are appended");
        drop(store);

        let (store, closed) = open(&files, started_at + 600);
        let want = RunRecord {
            started: started_at,
            ended: last.t,
            class: None,
            code: None,
            cpu: 12.0,
            read: 600,
            written: 1_800,
            h0: Some(20),
            h1: Some(50),
            exact: false,
            build: RunBuild::default(),
        };
        assert_eq!(closed.as_ref(), Some(&want));
        assert_eq!(store.open_run(), None);
        assert_eq!(store.base(), first_totals.max(Counters::of_row(&last)));
        assert_eq!(
            read_jsonl::<RunRecord>(&files.runs_jsonl).expect("runs.jsonl reads"),
            [first.clone(), want.clone()]
        );
        drop(store);

        // A second start finds nothing open.
        let (_, closed) = open(&files, started_at + 700);
        assert_eq!(closed, None);
        assert_eq!(
            read_jsonl::<RunRecord>(&files.runs_jsonl)
                .expect("runs.jsonl reads")
                .len(),
            2
        );

        // Zeal stopped after a run's line and before node.json: the line is not doubled, and
        // its totals count.
        let base = Counters::of_row(&last);
        let third = RunRecord {
            started: started_at + 800,
            ended: started_at + 900,
            exact: true,
            cpu: 50.0,
            ..want.clone()
        };
        append_lines(&files.runs_jsonl, &json_line(&third), false).expect("the line");
        write_node_json(
            &files.node_json,
            &NodeJson {
                base,
                open_run: Some(OpenRun {
                    started_at: third.started,
                    h0: None,
                }),
                ..NodeJson::default()
            },
        )
        .expect("node.json is written");
        let (store, closed) = open(&files, started_at + 1_000);
        assert_eq!(closed, None);
        assert_eq!(store.base().cpu_secs, base.cpu_secs + 50.0);
        assert_eq!(
            read_jsonl::<RunRecord>(&files.runs_jsonl)
                .expect("runs.jsonl reads")
                .len(),
            3
        );

        // Two years after its end, a run leaves runs.jsonl.
        drop(store);
        let (_, _) = open(&files, first.ended + RUNS_KEPT_SECS + 1);
        assert_eq!(
            read_jsonl::<RunRecord>(&files.runs_jsonl).expect("runs.jsonl reads"),
            [want, third,]
        );
    }

    /// A run counts in the store whatever its files do, so the rows, the base plus the open
    /// run, never fall: a full disk, or a file another program holds for a moment on Windows.
    #[test]
    fn a_run_counts_when_its_files_cannot_be_written() {
        let root = tempfile::tempdir().expect("tempdir");
        let files = SeriesFiles::in_dir(root.path().join("history"));
        let (mut store, _) = open(&files, NEW_YEARS_EVE);
        let totals = Counters {
            cpu_secs: 1_000.0,
            read: 10,
            written: 20,
            up_secs: 7_200,
            ..Counters::default()
        };
        let closed = |ended| ClosedRun {
            ended,
            class: Some(ExitClass::Clean),
            code: Some(0),
            h1: Some(200),
            totals,
            exact: true,
            build: RunBuild::default(),
        };
        let stored = || -> NodeJson {
            serde_json::from_slice(&fs::read(&files.node_json).expect("node.json reads"))
                .expect("node.json parses")
        };
        let lines = || read_jsonl::<RunRecord>(&files.runs_jsonl).expect("runs.jsonl reads");

        // `runs.jsonl` cannot be appended to: a folder took its name.
        let first = OpenRun {
            started_at: NEW_YEARS_EVE - 7_200,
            h0: Some(100),
        };
        store.start_run(first).expect("the run opens");
        fs::create_dir(&files.runs_jsonl).expect("a folder in its place");
        store
            .end_run(closed(NEW_YEARS_EVE))
            .expect_err("the line cannot be appended");
        assert_eq!(store.base(), totals, "the run's totals count");
        assert_eq!(store.open_run(), None);
        assert_eq!(stored().base, totals, "and node.json has them");
        assert_eq!(stored().open_run, None);
        store.flush().expect_err("still a folder");

        // Once it can be, the next flush appends the line, once.
        fs::remove_dir(&files.runs_jsonl).expect("the folder goes");
        store.flush().expect("the line is appended");
        store.flush().expect("nothing is left to append");
        let first_line = RunRecord {
            started: first.started_at,
            ended: NEW_YEARS_EVE,
            class: Some(ExitClass::Clean),
            code: Some(0),
            cpu: 1_000.0,
            read: 10,
            written: 20,
            h0: Some(100),
            h1: Some(200),
            exact: true,
            build: RunBuild::default(),
        };
        assert_eq!(lines(), std::slice::from_ref(&first_line));

        // `node.json` cannot be replaced: a folder that holds a file took its name.
        fs::remove_file(&files.node_json).expect("node.json goes");
        fs::create_dir(&files.node_json).expect("a folder in its place");
        fs::write(files.node_json.join("file"), b"").expect("a file in it");
        let second = OpenRun {
            started_at: NEW_YEARS_EVE + 60,
            h0: Some(200),
        };
        store
            .start_run(second)
            .expect_err("node.json cannot be written");
        assert_eq!(store.open_run(), Some(second), "the run is open");
        store
            .end_run(closed(NEW_YEARS_EVE + 120))
            .expect_err("node.json cannot be written");
        assert_eq!(store.base(), totals.plus(totals));
        let second_line = RunRecord {
            started: second.started_at,
            ended: NEW_YEARS_EVE + 120,
            h0: Some(200),
            ..first_line.clone()
        };
        assert_eq!(lines(), [first_line, second_line], "its start and h0 kept");

        // Once it can be, the next flush writes node.json, and a restart counts from it.
        fs::remove_dir_all(&files.node_json).expect("the folder goes");
        store.flush().expect("node.json is written");
        assert_eq!(stored().base, totals.plus(totals));
        assert_eq!(stored().open_run, None);
        drop(store);
        let (store, closed) = open(&files, NEW_YEARS_EVE + 180);
        assert_eq!(closed, None);
        assert_eq!(store.base(), totals.plus(totals));
    }

    #[test]
    fn tiers_roll_by_day_month_and_year() {
        let root = tempfile::tempdir().expect("tempdir");
        let files = SeriesFiles::in_dir(root.path().join("history"));
        let (mut store, _) = open(&files, NEW_YEARS_EVE);
        // 23:58:00 to 00:01:00, every 10 s, with a memory peak at 23:58:20.
        let rows: Vec<Row> = (0..=18)
            .map(|i| {
                let mut row = row(NEW_YEARS_EVE + 10 * i);
                if i == 2 {
                    row.rss_max = 9_999;
                }
                row
            })
            .collect();
        for row in &rows {
            store.append(row);
        }
        store.flush().expect("the rows are appended");
        let read = |name: &str| read_rows(&files.dir.join(name)).expect("the file reads");
        let peaked = |row: Row| Row {
            rss_max: 9_999,
            ..row
        };

        assert_eq!(read("10s-2026-12-31.jsonl"), rows[..12]);
        assert_eq!(read("10s-2027-01-01.jsonl"), rows[12..]);
        // A coarse row is the last row of its minute, with the most memory of the minute.
        assert_eq!(read("1m-2026-12.jsonl"), [peaked(rows[5]), rows[11]]);
        // The minute from 00:01:00 is still open, and so are the 10 minutes from 00:00.
        assert_eq!(read("1m-2027-01.jsonl"), [rows[17]]);
        assert_eq!(read("10m-2026.jsonl"), [peaked(rows[11])]);
        assert!(!files.dir.join("10m-2027.jsonl").exists());

        // Closing writes the rows still open.
        store.close().expect("the store closes");
        assert_eq!(read("1m-2027-01.jsonl"), [rows[17], rows[18]]);
        assert_eq!(read("10m-2027.jsonl"), [rows[18]]);
        assert_eq!(
            names(&files.dir),
            [
                "10m-2026.jsonl",
                "10m-2027.jsonl",
                "10s-2026-12-31.jsonl",
                "10s-2027-01-01.jsonl",
                "1m-2026-12.jsonl",
                "1m-2027-01.jsonl",
            ]
        );
        assert_eq!(
            tier_files(&files.dir, Tier::Minute).expect("the folder lists"),
            [
                files.dir.join("1m-2026-12.jsonl"),
                files.dir.join("1m-2027-01.jsonl")
            ]
        );
    }

    /// A clean shutdown syncs the files the last flush appended to, as well as its own. The
    /// Recorder's last tick can land on a flush, which appends the 10 s rows without a sync
    /// and leaves the close none to append: the close still syncs their file. Each flush
    /// replaces the files to sync with its own, and a file deleted since needs no sync.
    #[test]
    fn closing_syncs_the_files_the_last_flush_appended_to() {
        let root = tempfile::tempdir().expect("tempdir");
        let files = SeriesFiles::in_dir(root.path().join("history"));
        let path = |name: &str| files.dir.join(name);
        let unsynced = |store: &SeriesStore| store.unsynced.iter().cloned().collect::<Vec<_>>();
        let (mut store, _) = open(&files, NEW_YEARS_EVE);
        let append = |store: &mut SeriesStore, rows: std::ops::RangeInclusive<u64>| {
            for i in rows {
                store.append(&row(NEW_YEARS_EVE + 10 * i));
            }
        };

        // 23:58:00 to 23:59:00: the 10 s rows, and the minute from 23:58 once 23:59 comes.
        append(&mut store, 0..=6);
        store.flush().expect("the rows are appended");
        assert_eq!(
            unsynced(&store),
            [path("10s-2026-12-31.jsonl"), path("1m-2026-12.jsonl")]
        );
        // To 00:00:00: the day, the minute and the 10 minutes end.
        append(&mut store, 7..=12);
        store.flush().expect("the rows are appended");
        assert_eq!(
            unsynced(&store),
            [
                path("10m-2026.jsonl"),
                path("10s-2026-12-31.jsonl"),
                path("10s-2027-01-01.jsonl"),
                path("1m-2026-12.jsonl"),
            ]
        );
        // To 00:00:50: only the new day's 10 s file; last year's had their minute to reach
        // the disk.
        append(&mut store, 13..=17);
        store.flush().expect("the rows are appended");
        assert_eq!(unsynced(&store), [path("10s-2027-01-01.jsonl")]);

        // The close has no 10 s row to append, and syncs that file with the coarse ones.
        store.write_and_sync().expect("the store closes");
        assert_eq!(unsynced(&store), Vec::<PathBuf>::new());
        let read = |name: &str| read_rows(&path(name)).expect("the file reads");
        assert_eq!(read("10s-2027-01-01.jsonl").len(), 6);
        assert_eq!(read("1m-2027-01.jsonl"), [row(NEW_YEARS_EVE + 10 * 17)]);

        // A file deleted after the flush that appended to it (pruned, or its history
        // forgotten) needs no sync.
        let (mut store, _) = open(&files, NEW_YEARS_EVE + 180);
        append(&mut store, 18..=18);
        store.flush().expect("the row is appended");
        fs::remove_file(path("10s-2027-01-01.jsonl")).expect("the file goes");
        store.close().expect("the store closes");
    }

    #[test]
    fn retention_and_the_cap_delete_the_oldest_coarse_files_first() {
        let root = tempfile::tempdir().expect("tempdir");
        let a = root.path().join("a");
        let b = root.path().join("b");
        let make = |dir: &Path, name: &str| {
            fs::create_dir_all(dir).expect("the folder");
            fs::write(dir.join(name), [b'x'; 100]).expect("a 100 B file");
        };
        for name in [
            "10s-2026-12-05.jsonl",
            "10s-2026-12-07.jsonl",
            "10s-2026-12-08.jsonl",
            "10s-2026-12-09.jsonl",
            "1m-2026-10.jsonl",
            "1m-2026-11.jsonl",
            "1m-2026-12.jsonl",
            "10m-2023.jsonl",
            "10m-2024.jsonl",
            "10m-2025.jsonl",
            "10m-2026.jsonl",
            // Not tier files.
            "10s-2026-12.jsonl",
            "notes.txt",
            "runs.jsonl",
        ] {
            make(&a, name);
        }
        for name in [
            "10m-2025.jsonl",
            "10m-2026.jsonl",
            "1m-2026-12.jsonl",
            "10s-2026-12-09.jsonl",
        ] {
            make(&b, name);
        }
        let dirs = [a.clone(), b.clone(), root.path().join("missing")];
        let removed = |pruned: Pruned| {
            assert!(pruned.failed.is_empty(), "{:?}", pruned.failed);
            pruned.removed
        };

        // Each tier keeps what is younger than its time at noon on 9 December 2026: 2 days,
        // 31 days and 2 years.
        let mut expired = removed(prune(&dirs, DEC_9, CAP_BYTES));
        expired.sort();
        assert_eq!(
            expired,
            [
                a.join("10m-2023.jsonl"),
                a.join("10s-2026-12-05.jsonl"),
                a.join("1m-2026-10.jsonl"),
            ]
        );

        // 12 tier files of 100 B are left. Under a cap of 900 B, the 3 oldest go: the
        // coarse files of past years, in either series.
        assert_eq!(
            removed(prune(&dirs, DEC_9, 900)),
            [
                a.join("10m-2024.jsonl"),
                a.join("10m-2025.jsonl"),
                b.join("10m-2025.jsonl"),
            ]
        );
        assert!(removed(prune(&dirs, DEC_9, 900)).is_empty());

        // Under no room at all, the rest go oldest first, but never the newest file of a
        // tier, which rows go to, nor a file that is not a tier's.
        assert_eq!(
            removed(prune(&dirs, DEC_9, 0)),
            [
                a.join("1m-2026-11.jsonl"),
                a.join("10s-2026-12-07.jsonl"),
                a.join("10s-2026-12-08.jsonl"),
            ]
        );
        assert_eq!(
            names(&a),
            [
                "10m-2026.jsonl",
                "10s-2026-12-09.jsonl",
                "10s-2026-12.jsonl",
                "1m-2026-12.jsonl",
                "notes.txt",
                "runs.jsonl",
            ]
        );
        assert_eq!(
            names(&b),
            ["10m-2026.jsonl", "10s-2026-12-09.jsonl", "1m-2026-12.jsonl"]
        );
    }
}
