//! What the Recorder keeps for each series between its ticks, and how it turns the borrowed
//! watches into one [`Row`] per tick: a node's ([`NodeSeries`]), Zeal's ([`ZealSeries`]) and
//! the computer's ([`MachineSeries`]).
//!
//! A row's counters are the series' base, the lifetime totals before its open run, plus that
//! run's own ([`Live`]). A node's run opens with the first sample the hub publishes of it, and
//! closes when the hub's [`RunClosed`](super::RecMsg::RunClosed) for it has come and its probe
//! has moved on: its totals then join the base in `node.json`, and its line goes to
//! `runs.jsonl`. From the close on, the run's counters stay as they were, so the row does
//! not move when they join the base.

use std::{
    collections::{BTreeSet, VecDeque},
    io,
    sync::Arc,
    time::{Duration, SystemTime},
};

use launcher_types::{
    ExitClass, MachineResources, NodeProgram, NodeResources, STALE_AFTER, at_tip,
    history::{ReadyWindow, Row, Span},
    metrics::names,
    unix_secs,
};

use super::{
    NodeFeed, RecMsg, Recent,
    store::{self, ClosedRun, Counters, OpenRun, RunBuild, SeriesFiles, SeriesStore, Tier},
};
use crate::{logfile::FailureStreak, peers::PeerSample};

/// The rows the in-memory ring keeps per series: 6 h of 10 s rows.
pub const RING_ROWS: usize = 2_160;

/// How many ticks a node's run whose probe moved on waits for the hub's `RunClosed` before
/// the Recorder closes it with the last counters it saw, `exact: false`. The hub's final
/// reading waits at most 2 s, so the message is late only when no hub tells the Recorder.
pub const CLOSE_AFTER: u32 = 3;

/// The 10-minute rows the day ring keeps: a day of them and the one before.
const DAY_ROWS: usize = 146;

const DAY_SECS: u64 = 86_400;

/// The seconds the ring spans.
const RING_SECS: u64 = 6 * 3_600;

/// A height or a count from a node, which fits a `u32` on every real chain.
fn small(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// A counter from a metrics page as bytes: `None` unless finite and not negative.
fn bytes(value: f64) -> Option<u64> {
    // Used only when finite and not negative: `as` rounds toward zero and saturates at
    // u64::MAX.
    (value.is_finite() && value >= 0.0).then_some(value as u64)
}

/// The newest row of `rows`, oldest first, taken at `t` or before, counting back from a row
/// taken at `now` after them. The rows are in the order they were taken, so after the clock
/// stepped back the rows from before the step have later times than those after it: their
/// times no longer tell how long ago they were taken, and a rate over one would divide by the
/// wrong seconds. The count stops at the first row whose time is past that of the row after
/// it, and finds none.
fn at_or_before(rows: &VecDeque<Row>, now: u64, t: u64) -> Option<Row> {
    let mut after = now;
    for row in rows.iter().rev() {
        if row.t > after {
            return None;
        }
        if row.t <= t {
            return Some(*row);
        }
        after = row.t;
    }
    None
}

/// One series' files, rings and write failures.
#[derive(Debug)]
pub struct Series {
    /// The name `Latest` files it under: a node's id, `zeal` or `machine`.
    pub name: String,
    pub files: SeriesFiles,
    /// `None` until the files open; tried again every tick.
    pub store: Option<SeriesStore>,
    /// The last 6 h of rows, oldest first.
    ring: VecDeque<Row>,
    /// The last row of each 10 minutes over the last day, oldest first.
    day: VecDeque<Row>,
    /// The most memory of the hub's samples since the last row.
    memory: u64,
    streak: FailureStreak,
    /// When the current streak of failed writes began, in Unix seconds.
    pub failing_since: Option<u64>,
}

impl Series {
    pub fn new(name: String, files: SeriesFiles, what: String) -> Self {
        Self {
            name,
            files,
            store: None,
            ring: VecDeque::new(),
            day: VecDeque::new(),
            memory: 0,
            streak: FailureStreak::new(what),
            failing_since: None,
        }
    }

    /// Opens the files when they are not open yet, recovering from a crash of Zeal, and fills
    /// the rings from them. Whether they are open.
    fn open(&mut self, now: u64) -> bool {
        if self.store.is_some() {
            return true;
        }
        match SeriesStore::open(self.files.clone(), now) {
            Ok((store, closed)) => {
                if let Some(closed) = closed {
                    tracing::info!(
                        series = %self.name,
                        started = closed.started,
                        ended = closed.ended,
                        "a run Zeal did not see end is closed from the newest stored row"
                    );
                }
                self.store = Some(store);
                self.fill(now);
                self.wrote(Ok(()), now);
                true
            }
            Err(err) => {
                self.failed(err, now);
                false
            }
        }
    }

    /// Fills the rings from the stored rows of the last 6 h and the last day.
    fn fill(&mut self, now: u64) {
        let read = |tier, since| {
            store::rows_back_to(&self.files.dir, tier, since, now).unwrap_or_else(|err| {
                tracing::debug!(%err, series = %self.name, "could not read the stored rows");
                Vec::new()
            })
        };
        let ring = read(Tier::TenSeconds, now.saturating_sub(RING_SECS));
        let day = read(
            Tier::TenMinutes,
            now.saturating_sub(DAY_SECS + Tier::TenMinutes.step_secs()),
        );
        for row in ring {
            push_ring(&mut self.ring, row);
        }
        for row in day {
            push_day(&mut self.day, row);
        }
    }

    /// Notes how an append of the tier files (or their opening) went: a failure starts a
    /// streak, logged once; a success ends it.
    ///
    /// A file or folder not found means the history was deleted behind the store (by hand, or
    /// by a forget the Recorder never got): the store and the rings are dropped, so the next
    /// tick opens the series again from what is left on disk instead of failing every write.
    pub fn wrote(&mut self, result: io::Result<()>, now: u64) {
        match result {
            Ok(()) => {
                self.streak.flushed(Ok(()));
                self.failing_since = None;
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::NotFound {
                    self.store = None;
                    self.ring.clear();
                    self.day.clear();
                }
                self.failed(err, now);
            }
        }
    }

    /// Notes how a write of `node.json` or `runs.jsonl` went: a failure starts a streak, or
    /// joins it, as [`Self::wrote`]'s; a success does not end it, since the tier appends,
    /// which hold the rows, may still fail.
    pub fn noted(&mut self, result: io::Result<()>, now: u64) {
        if let Err(err) = result {
            self.wrote(Err(err), now);
        }
    }

    fn failed(&mut self, err: io::Error, now: u64) {
        self.streak.write_failed(err);
        self.failing_since.get_or_insert(now);
    }

    /// Takes a memory reading of the hub's.
    pub fn memory(&mut self, bytes: u64) {
        self.memory = self.memory.max(bytes);
    }

    /// The most memory since the last row, `rss` included, and starts again.
    fn take_memory(&mut self, rss: u64) -> u64 {
        std::mem::take(&mut self.memory).max(rss)
    }

    /// Keeps `row`: in the rings, and buffered for the files. Returns it with the rows from
    /// 1 minute, 10 minutes and a day before, none from before a backward step of the clock,
    /// and when the node's chain starts.
    pub fn push(&mut self, row: Row) -> Recent {
        let recent = Recent {
            now: row,
            min1: at_or_before(&self.ring, row.t, row.t.saturating_sub(60)),
            min10: at_or_before(&self.ring, row.t, row.t.saturating_sub(600)),
            day: at_or_before(&self.day, row.t, row.t.saturating_sub(DAY_SECS)),
            chain_since: self.chain_since(),
        };
        push_ring(&mut self.ring, row);
        push_day(&mut self.day, row);
        if let Some(store) = &mut self.store {
            store.append(&row);
        }
        recent
    }

    /// When the rows of the node's chain start: those taken since its network last changed
    /// ([`store::OnNetwork::since`]), as the heights of the rows before are another chain's.
    /// 0 for Zeal's and the computer's series, and for a node whose network has not changed.
    pub fn chain_since(&self) -> u64 {
        let network = self.store.as_ref().and_then(SeriesStore::network);
        network.map_or(0, |network| network.since)
    }

    /// The rows a chart over `span` from `from` on reads, in the order they were stored:
    /// counting back from the newest, every row until the first taken before `from`. They
    /// come from the 6 h ring for 1 and 6 hours, and for 1 and 7 days from the 1-minute tier,
    /// for 30 days and all from the 10-minute tier: its rows not written yet, then its files
    /// read from their ends ([`store::rows_back_to`]), none of a period after `until`'s. Files
    /// that cannot be read give only the rows not written yet.
    pub fn rows(&self, span: Span, from: u64, until: u64) -> Vec<Row> {
        let tier = match span {
            Span::H1 | Span::H6 => return back_to(self.ring.iter().copied(), from).0,
            Span::D1 | Span::D7 => Tier::Minute,
            Span::D30 | Span::All => Tier::TenMinutes,
        };
        let unwritten = self
            .store
            .as_ref()
            .map_or_else(Vec::new, |store| store.unwritten(tier));
        let (newer, reached) = back_to(unwritten.into_iter(), from);
        if reached {
            return newer;
        }
        let mut rows =
            store::rows_back_to(&self.files.dir, tier, from, until).unwrap_or_else(|err| {
                tracing::debug!(%err, series = %self.name, "could not read the stored rows");
                Vec::new()
            });
        rows.extend(newer);
        rows
    }

    /// Every row from `from` on, each from the finest tier that holds its time: the 10-minute
    /// rows before the first minute row, the minute rows before the ring's first, then the
    /// ring's, as [`Self::rows`] reads them. A ring row is ready (`rd`) when its minute's row
    /// is: the ring's files do not keep it, and a minute row has it only when every row of
    /// its minute was.
    pub fn finest_rows(&self, from: u64, until: u64) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        for span in [Span::All, Span::D7, Span::H6] {
            let mut finer = self.rows(span, from, until);
            if let Some(start) = finer.first().map(|row| row.t) {
                let minute = |row: &Row| row.t / Tier::Minute.step_secs();
                if span == Span::H6 {
                    let ready: BTreeSet<u64> = (rows.iter())
                        .filter(|row| row.rd && row.t >= start)
                        .map(minute)
                        .collect();
                    for row in &mut finer {
                        row.rd = ready.contains(&minute(row));
                    }
                }
                rows.retain(|row| row.t < start);
            }
            rows.extend(finer);
        }
        rows
    }

    /// When the oldest row of `tier` was taken: the first of its oldest file
    /// ([`store::oldest_row`]), or of its rows not written yet when no file has one.
    pub fn oldest(&self, tier: Tier) -> Option<u64> {
        let stored = store::oldest_row(&self.files.dir, tier).unwrap_or_else(|err| {
            tracing::debug!(%err, series = %self.name, "could not read the oldest stored row");
            None
        });
        let unwritten = || self.store.as_ref()?.unwritten(tier).first().copied();
        stored.or_else(unwritten).map(|row| row.t)
    }

    /// Appends the buffered rows to the files.
    pub fn flush(&mut self, now: u64) {
        if let Some(store) = &mut self.store {
            let result = store.flush();
            self.wrote(result, now);
        }
    }

    /// Appends the buffered rows and syncs the files without closing the store.
    pub fn flush_and_sync(&mut self, now: u64) {
        if let Some(store) = &mut self.store {
            let result = store.flush_and_sync();
            self.wrote(result, now);
        }
    }

    /// Writes the rows still open and syncs the files of the last flush interval, for a clean
    /// exit.
    pub fn close(&mut self, now: u64) {
        if let Some(store) = self.store.take() {
            let result = store.close();
            self.wrote(result, now);
        }
    }
}

/// Of `rows`, oldest first, those after the newest taken before `from`, oldest first, and
/// whether there is one.
fn back_to(rows: impl DoubleEndedIterator<Item = Row>, from: u64) -> (Vec<Row>, bool) {
    let mut reached = false;
    let mut newer: Vec<Row> = rows
        .rev()
        .take_while(|row| {
            reached = row.t < from;
            !reached
        })
        .collect();
    newer.reverse();
    (newer, reached)
}

fn push_ring(ring: &mut VecDeque<Row>, row: Row) {
    ring.push_back(row);
    while ring.len() > RING_ROWS {
        ring.pop_front();
    }
}

/// Keeps the last row of each 10 minutes, preserving the peak RSS across the bucket.
fn push_day(day: &mut VecDeque<Row>, row: Row) {
    let bucket = |row: &Row| row.t / Tier::TenMinutes.step_secs();
    match day.back_mut() {
        Some(last) if bucket(last) == bucket(&row) => {
            *last = Row {
                rss_max: last.rss_max.max(row.rss_max),
                ..row
            };
        }
        _ => day.push_back(row),
    }
    while day.len() > DAY_ROWS {
        day.pop_front();
    }
}

/// A run a series counts: a node's, or Zeal's own process.
#[derive(Clone, Copy, Debug)]
pub struct Live {
    pub run: u64,
    pub spawned_at: SystemTime,
    /// What the run added to each counter so far. Zeal's requests are counted apart.
    pub counters: Counters,
    /// A network counter came from the node's metrics.
    net_seen: bool,
    /// Its failed and its successful handshakes came from the node's metrics.
    handshakes_seen: [bool; 2],
    /// The node's newest height in the run.
    h1: Option<u32>,
    /// The newest time the run was seen live.
    last_seen: SystemTime,
    /// The hub's `RunClosed` came, with `exact`: the counters stay as they are.
    pub closing: Option<bool>,
    /// Ticks since its probe moved on.
    over: u32,
}

impl Live {
    pub fn new(run: u64, spawned_at: SystemTime) -> Self {
        Self {
            run,
            spawned_at,
            counters: Counters::default(),
            net_seen: false,
            handshakes_seen: [false; 2],
            h1: None,
            last_seen: spawned_at,
            closing: None,
            over: 0,
        }
    }

    /// Takes a sample of the run: no counter falls.
    pub fn absorb(&mut self, sample: &NodeResources) {
        let counters = &mut self.counters;
        if sample.cpu_secs.is_finite() {
            counters.cpu_secs = counters.cpu_secs.max(sample.cpu_secs);
        }
        counters.read = counters.read.max(sample.read_bytes.unwrap_or(0));
        counters.written = counters.written.max(sample.written_bytes.unwrap_or(0));
        self.saw(sample.at);
    }

    /// The run was live at `at`: it has lasted at least until then, on the wall clock.
    fn saw(&mut self, at: SystemTime) {
        let secs = at
            .duration_since(self.spawned_at)
            .map_or(0, |lasted| lasted.as_secs());
        self.counters.up_secs = self.counters.up_secs.max(secs);
        self.last_seen = self.last_seen.max(at);
    }
}

/// A node's run's end as the hub reported it.
#[derive(Clone, Debug)]
pub struct Closed {
    pub run: u64,
    pub spawned_at: SystemTime,
    pub totals: Option<Box<NodeResources>>,
    pub exact: bool,
}

/// What a node's metrics page says of its network bytes and its handshakes.
#[derive(Clone, Copy, Debug)]
struct Net {
    at: SystemTime,
    net_in: Option<u64>,
    net_out: Option<u64>,
    turned_away: Option<[u32; 3]>,
    /// `[ms, count]`.
    handshakes: Option<[u64; 2]>,
}

/// What the Recorder borrowed of a node at a tick.
#[derive(Clone, Debug, Default)]
pub struct NodeView {
    /// The run the supervisor's probe names, and its spawn.
    probe: Option<(u64, SystemTime)>,
    /// How the newest run that ended ended: its number, its class and its code. A start
    /// refused before anything ran ended no run, and leaves none.
    exit: Option<(u64, ExitClass, Option<i32>)>,
    /// The run the status names, the sha256 of the binary it executed once hashed, and how
    /// Zeal came by its program.
    build: (u64, Option<String>, Option<String>),
    /// The version the node reports, when short enough to be one ([`MAX_VERSION`]).
    version: Option<String>,
    height: Option<u32>,
    estimated: Option<u32>,
    peers: Option<u16>,
    headers: Option<u32>,
    resources: Option<NodeResources>,
    ended: Option<NodeResources>,
    net: Option<Net>,
    requests: u64,
    /// The run PeerWatch's counts are of, and `[joined in, joined out, left in, left out]`.
    churn: Option<(u64, [u32; 4])>,
    /// The address book's gauges on its metrics page.
    book: Option<[u16; 5]>,
    /// When its statistics, which say it is ready, answered: `/ready` answers 200, or without
    /// a health port its tip is at its estimate.
    ready: Option<SystemTime>,
}

impl NodeView {
    /// What `feed` holds, with PeerWatch's `sample` of a node of its id. Each watch is
    /// borrowed once, in a statement of its own that copies out what the view keeps: a writer
    /// waiting for a watch blocks every new reader of it, so a view that borrowed a watch while
    /// it held one could wait for a writer that waits for it, for good.
    pub fn of(feed: &NodeFeed, sample: Option<&PeerSample>) -> Self {
        let (stats, version, ready) = match feed.stats.borrow().as_ref() {
            Some(stats) => (
                Some((
                    small(stats.height),
                    small(stats.estimated_height),
                    u16::try_from(stats.peers).unwrap_or(u16::MAX),
                )),
                Some(&stats.zebrad_version)
                    .filter(|version| !version.is_empty() && version.len() <= MAX_VERSION)
                    .cloned(),
                (stats.ready)
                    .unwrap_or_else(|| {
                        at_tip(
                            stats.height,
                            stats.estimated_height,
                            stats.verification_progress,
                        )
                    })
                    .then_some(stats.updated_at),
            ),
            None => (None, None, None),
        };
        let (net, book) = match feed.metrics.borrow().as_ref() {
            Some(metrics) => (
                Some(Net {
                    at: metrics.at,
                    net_in: metrics.total(names::NET_IN_BYTES).and_then(bytes),
                    net_out: metrics.total(names::NET_OUT_BYTES).and_then(bytes),
                    turned_away: metrics.turned_away,
                    // In whole ms, saturating.
                    handshakes: (metrics.handshake)
                        .and_then(|(secs, n)| Some([bytes((secs * 1_000.0).round())?, n])),
                }),
                metrics.peers.map(|peers| peers.book),
            ),
            None => (None, None),
        };
        let headers = (feed.details.borrow().as_ref())
            .and_then(|details| details.headers)
            .map(small);
        // The samples are borrowed before the probe, and the probe before the status: the hub
        // samples a run only once its probe names it, and the supervisor publishes a run's
        // exit before it withdraws the run's probe. So a view that holds a newer run's sample,
        // or whose probe moved on from a run, holds that run's exit too. And the hub publishes
        // a run's last sample on `ended` before it replaces it on `resources`.
        let resources = feed.resources.borrow().clone();
        let ended = feed.ended.borrow().clone();
        let probe = (feed.probe.borrow().as_ref()).map(|probe| (probe.run, probe.spawned_at));
        let (exit, build) = {
            let status = feed.status.borrow();
            // The status holds one exit, with no run number. The supervisor numbers its runs
            // 1, 2, … in spawn order and runs one at a time: it publishes a run's exit as it
            // clears `started_at`, and the next run's number as it sets it. So while no run
            // lives the exit is that of the run the status names, and while one lives it is
            // the previous run's.
            let exit = (status.last_exit.as_ref())
                .filter(|exit| exit.spawned)
                .map(|exit| {
                    let run = if status.started_at.is_some() {
                        status.run.saturating_sub(1)
                    } else {
                        status.run
                    };
                    (run, exit.class, exit.code)
                });
            let build = (
                status.run,
                status.build.as_ref().map(|build| build.sha256.clone()),
                (status.program.as_ref())
                    .map(|program| verification(program, status.commit.as_deref())),
            );
            (exit, build)
        };
        // Another node of the same id, removed and added again, has another serial.
        let sample = sample.filter(|sample| sample.serial == feed.serial);
        Self {
            probe,
            exit,
            build,
            version,
            height: stats.map(|stats| stats.0),
            estimated: stats.map(|stats| stats.1),
            peers: stats.map(|stats| stats.2),
            headers,
            resources,
            ended,
            net,
            requests: feed.requests.load(std::sync::atomic::Ordering::Relaxed),
            churn: sample.map(|sample| (sample.run, sample.churn)),
            book,
            ready,
        }
    }

    fn live(&self, run: u64) -> bool {
        self.probe.is_some_and(|(live, _)| live == run)
    }
}

/// The longest version a `runs.jsonl` line keeps, in bytes. It is the node's `getinfo`
/// answer, which nothing bounds: a longer one is no version, and is left out.
const MAX_VERSION: usize = 64;

/// How Zeal came by `program`, for `runs.jsonl`: a release's names the `commit` its
/// verification recorded, as the run's spawn checked it (Zebra's; Zakura's name none).
fn verification(program: &NodeProgram, commit: Option<&str>) -> String {
    match (program, commit) {
        (NodeProgram::Bundled | NodeProgram::BundledBeta | NodeProgram::BundledNightly, _) => {
            "bundled".into()
        }
        (NodeProgram::File { .. }, _) => "picked".into(),
        (NodeProgram::Release { .. }, Some(commit)) => format!("release:{commit}"),
        (NodeProgram::Release { .. }, None) => "release".into(),
    }
}

/// Why a sizing of a node's chain state gave no size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoSize {
    /// The walk stopped at its entry limit: a lower bound.
    Partial,
    /// The state folder could not be read.
    Unreadable,
}

/// A node's series.
#[derive(Debug)]
pub struct NodeSeries {
    pub series: Series,
    pub feed: NodeFeed,
    pub live: Option<Live>,
    /// The newest run closed: a later message about it, or about an older run, is late.
    last_closed: Option<u64>,
    /// When the newest run closed was spawned, on the wall clock.
    last_closed_spawn: Option<SystemTime>,
    /// When the newest run the node's earlier runtimes ran that this series closed was
    /// spawned ([`Self::follow`]): a close of a run spawned then or before is theirs, and late.
    /// A runtime's run numbers start again from 1, so only the spawn tells its runs apart.
    earlier_runtimes: Option<SystemTime>,
    /// The node's request counter up to which its requests are in the base.
    rq_mark: u64,
    /// The node's newest height, the next run's start.
    last_height: Option<u32>,
    /// The newest size of its chain state, which every row repeats until the next.
    data: Option<u64>,
    /// Why the newest sizing gave no size, which was logged: the sizings after it that give
    /// none for the same reason are not.
    no_size: Option<NoSize>,
    /// How many times the history was forgotten: a size measured before is stale.
    pub generation: u64,
    /// Forgotten within the tick that runs, after its borrow: it takes no row of it.
    pub forgotten: bool,
    /// What the last tick borrowed.
    pub view: NodeView,
    /// What the open run ran, as far as the ticks saw it.
    run_build: RunBuild,
    /// Its ready window over the last 24 h, taken every 10 minutes.
    pub window: Option<ReadyWindow>,
}

impl NodeSeries {
    pub fn new(feed: NodeFeed) -> Self {
        let what = format!("node {}'s history", feed.id);
        Self {
            series: Series::new(feed.id.to_string(), feed.files.clone(), what),
            feed,
            live: None,
            last_closed: None,
            last_closed_spawn: None,
            earlier_runtimes: None,
            rq_mark: 0,
            last_height: None,
            data: None,
            no_size: None,
            generation: 0,
            forgotten: false,
            view: NodeView::default(),
            run_build: RunBuild::default(),
            window: None,
        }
    }

    /// When the rows of the node's chain start, as of `now` (Unix seconds): as
    /// [`Series::chain_since`], or after `now`, so none, while the network its rows were
    /// taken on is not its spec's network. Its first row with a height on the new network
    /// notes the change ([`SeriesStore::note_network`]); a change saved back before then reads
    /// the rows as before.
    pub fn chain_since(&self, now: u64) -> u64 {
        let noted = self.series.store.as_ref().and_then(SeriesStore::network);
        match noted {
            Some(noted) if noted.network != self.feed.network => now.saturating_add(1),
            _ => self.series.chain_since(),
        }
    }

    /// Forgets the node's history with no write: its rows, rings, base, failures and size, as
    /// a new series has them. The run open now is not counted again, nor are the requests Zeal
    /// sent so far: the next row counts from 0, and the next tick opens new files.
    pub fn forget(&mut self) {
        let what = format!("node {}'s history", self.feed.id);
        self.series = Series::new(self.series.name.clone(), self.series.files.clone(), what);
        if let Some(live) = self.live.take() {
            self.last_closed = Some(self.last_closed.map_or(live.run, |last| last.max(live.run)));
        }
        self.rq_mark = self
            .feed
            .requests
            .load(std::sync::atomic::Ordering::Relaxed);
        self.last_height = None;
        self.data = None;
        self.no_size = None;
        self.window = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Takes the node's feed as the list has it now. Another runtime in the same folder (a
    /// node removed with its data kept and added again) counts its runs and requests from
    /// the start. The open run of the old one is closed at once: with the totals of the hub's
    /// close of that run among the messages `pending`, which the old one sent as it stopped,
    /// else with what was seen of it; its other closes there, of runs no tick saw, are counted
    /// under it too. Every close of a run of the old one is then late
    /// ([`Self::on_closed`]), however its run is numbered, so none counts twice.
    pub fn follow(&mut self, feed: NodeFeed, now: u64, pending: &[RecMsg]) {
        if !Arc::ptr_eq(&feed.requests, &self.feed.requests) {
            if let Some(live) = &mut self.live {
                // The same run: its number and its spawn.
                let close = pending.iter().find_map(|message| match message {
                    RecMsg::RunClosed {
                        node,
                        run,
                        spawned_at,
                        totals,
                        exact,
                    } if *node == self.feed.id
                        && *run == live.run
                        && *spawned_at == live.spawned_at =>
                    {
                        Some((totals, *exact))
                    }
                    _ => None,
                });
                if let Some((totals, exact)) = close
                    && live.closing.is_none()
                {
                    if let Some(totals) = totals {
                        live.absorb(totals);
                    }
                    live.closing = Some(exact);
                }
                live.closing.get_or_insert(false);
                // How the old one's run ended and what it was asked, as its watches last had
                // them: it stopped after the last tick borrowed them.
                self.view = NodeView::of(&self.feed, None);
                self.finish(now);
            }
            // Its other closes, of runs no tick saw: counted under it now, so none marks a
            // number of the new one's closed.
            for message in pending {
                if let RecMsg::RunClosed {
                    node,
                    run,
                    spawned_at,
                    totals,
                    exact,
                } = message
                    && *node == self.feed.id
                {
                    let close = Closed {
                        run: *run,
                        spawned_at: *spawned_at,
                        totals: totals.clone(),
                        exact: *exact,
                    };
                    self.on_closed(close, now);
                }
            }
            self.live = None;
            self.last_closed = None;
            self.earlier_runtimes = self.earlier_runtimes.max(self.last_closed_spawn);
            self.rq_mark = 0;
        }
        if feed.state != self.feed.state {
            // The size was another folder's.
            self.data = None;
        }
        self.series.name = feed.id.to_string();
        self.feed = feed;
    }

    /// Takes a size of the node's chain state, which the rows repeat until the next. A
    /// partial one, from a walk that stopped at its entry limit, is a lower bound, and a
    /// state folder that cannot be read has none: the rows then have none either.
    pub fn sized(&mut self, size: io::Result<(u64, bool)>) {
        let (data, no_size) = match &size {
            Ok((bytes, false)) => (Some(*bytes), None),
            Ok((_, true)) => (None, Some(NoSize::Partial)),
            Err(_) => (None, Some(NoSize::Unreadable)),
        };
        if no_size.is_some() && no_size != self.no_size {
            let series = &self.series.name;
            let state = self.feed.state.display();
            match &size {
                Err(err) => tracing::warn!(
                    %err,
                    %series,
                    %state,
                    "could not read the chain state's folder, so its size is not recorded"
                ),
                Ok(_) => tracing::info!(
                    %series,
                    %state,
                    "the chain state holds more files than a sizing counts, so its size is not recorded"
                ),
            }
        }
        self.no_size = no_size;
        self.data = data;
    }

    /// The row of this tick, from `view` and the hub's `closed` messages; `None` while the
    /// files cannot be opened.
    pub fn tick(&mut self, view: NodeView, closed: Vec<Closed>, now: SystemTime) -> Option<Row> {
        let t = unix_secs(now);
        self.view = view;
        if !self.series.open(t) {
            self.series.memory = 0;
            return None;
        }
        // A row with a height is of the network the node's spec has now. One without is of
        // no chain: a network saved and saved back while the node is stopped starts none.
        if self.view.height.is_some()
            && let Some(store) = &mut self.series.store
            && let Some(noted) = store.note_network(self.feed.network, t)
        {
            self.series.noted(noted, t);
        }
        for message in closed {
            self.on_closed(message, t);
        }
        let view = &self.view;

        // The open run's samples, until its close came.
        if let Some(live) = self.live.as_mut().filter(|live| live.closing.is_none()) {
            for sample in [&view.resources, &view.ended].into_iter().flatten() {
                if sample.run == live.run {
                    live.absorb(sample);
                }
            }
            if view.live(live.run) {
                live.saw(now);
                // While the status names the run, its hash only comes and its program stays.
                let (run, sha256, verification) = &view.build;
                if *run == live.run {
                    self.run_build.sha256.clone_from(sha256);
                    self.run_build.verification.clone_from(verification);
                }
                if view.version.is_some() {
                    self.run_build.version.clone_from(&view.version);
                }
            }
            if let Some(net) = view.net.filter(|net| net.at >= live.spawned_at) {
                for (counter, value) in [
                    (&mut live.counters.net_in, net.net_in),
                    (&mut live.counters.net_out, net.net_out),
                ] {
                    if let Some(value) = value {
                        *counter = (*counter).max(value);
                        live.net_seen = true;
                    }
                }
                let counters = &mut live.counters;
                if let Some(page) = net.turned_away {
                    counters.turned_away = store::each(counters.turned_away, page, u32::max);
                    live.handshakes_seen[0] = true;
                }
                if let Some(page) = net.handshakes {
                    counters.handshakes = store::each(counters.handshakes, page, u64::max);
                    live.handshakes_seen[1] = true;
                }
            }
            if view.height.is_some() {
                live.h1 = view.height;
            }
        }
        if view.height.is_some() {
            self.last_height = view.height;
        }

        // The open run ends once its probe moved on: at once when a newer run's sample shows,
        // or when its close came and the status tells how it ended, else after CLOSE_AFTER
        // ticks. The supervisor publishes the exit before it withdraws the probe, and the view
        // borrows the samples, then the probe, then the status ([`NodeView::of`]), so the exit
        // shows by then; a run closed without it would keep no class or code in `runs.jsonl`.
        if let Some(live) = &mut self.live {
            let newer = view
                .resources
                .as_ref()
                .is_some_and(|sample| sample.run > live.run);
            let exited = view.exit.is_some_and(|exit| exit.0 == live.run);
            if newer || !view.live(live.run) {
                live.over = live.over.saturating_add(1);
                if newer || (live.closing.is_some() && exited) || live.over >= CLOSE_AFTER {
                    live.closing.get_or_insert(false);
                    self.finish(t);
                }
            } else if live.closing.is_some() {
                // Its process exited and its probe still names it: the supervisor finalizes
                // it soon, with its exit.
                live.over = live.over.saturating_add(1);
                if live.over >= CLOSE_AFTER {
                    self.finish(t);
                }
            }
        }

        // A run the series does not count yet opens with its first sample.
        if self.live.is_none()
            && let Some(sample) = self.view.resources.clone().filter(|sample| {
                self.last_closed
                    .is_none_or(|last_closed| sample.run > last_closed)
            })
        {
            let mut live = Live::new(sample.run, sample.spawned_at);
            live.absorb(&sample);
            self.start(&live, t);
            self.live = Some(live);
        }

        // PeerWatch's counts of the open run, until its close came. A PeerWatch that started
        // again counts from 0, and the counter falls: a gap.
        if let Some(live) = self.live.as_mut().filter(|live| live.closing.is_none())
            && let Some((run, churn)) = self.view.churn
            && run == live.run
        {
            live.counters.churn = churn;
        }

        Some(self.row(t))
    }

    /// Takes the hub's word that a run closed.
    fn on_closed(&mut self, message: Closed, now: u64) {
        if self
            .last_closed
            .is_some_and(|last_closed| message.run <= last_closed)
        {
            return;
        }
        if self
            .earlier_runtimes
            .is_some_and(|spawned| message.spawned_at <= spawned)
        {
            tracing::debug!(
                series = %self.series.name,
                run = message.run,
                "the hub closed a run of the node's earlier runtime, counted already"
            );
            return;
        }
        match &mut self.live {
            Some(live) if live.run == message.run => {
                if live.closing.is_none() {
                    if let Some(totals) = &message.totals {
                        live.absorb(totals);
                    }
                    live.closing = Some(message.exact);
                }
                return;
            }
            Some(live) if live.run > message.run => {
                tracing::debug!(
                    series = %self.series.name,
                    run = message.run,
                    counting = live.run,
                    "the hub closed a run older than the one counted; it is not counted"
                );
                return;
            }
            Some(live) => {
                // An older run whose close never came.
                live.closing.get_or_insert(false);
                self.finish(now);
                if self.live.is_some() {
                    return;
                }
            }
            None => {}
        }
        // A run no sample of reached the Recorder: counted and closed at once.
        let mut live = Live::new(message.run, message.spawned_at);
        if let Some(totals) = &message.totals {
            live.absorb(totals);
        }
        live.closing = Some(message.exact);
        self.start(&live, now);
        self.live = Some(live);
        self.finish(now);
    }

    /// Notes in `node.json` that `live` started.
    fn start(&mut self, live: &Live, now: u64) {
        let (run, _, verification) = &self.view.build;
        self.run_build = RunBuild {
            verification: verification.clone().filter(|_| *run == live.run),
            ..RunBuild::default()
        };
        if let Some(store) = &mut self.series.store {
            let result = store.start_run(OpenRun {
                started_at: unix_secs(live.spawned_at),
                h0: self.last_height,
            });
            self.series.noted(result, now);
        }
    }

    /// Ends the open run: its totals into the base, its line in `runs.jsonl`. The store counts
    /// the run even when a file cannot be written, and writes it again later, so the run
    /// closes here once.
    pub fn finish(&mut self, now: u64) {
        let (Some(live), Some(store)) = (self.live, self.series.store.as_mut()) else {
            return;
        };
        let exit = self.view.exit.filter(|exit| exit.0 == live.run);
        let requests = self.view.requests.saturating_sub(self.rq_mark);
        let ended = store.end_run(ClosedRun {
            ended: unix_secs(live.last_seen),
            class: exit.map(|exit| exit.1),
            code: exit.and_then(|exit| exit.2),
            h1: live.h1,
            totals: Counters {
                zeal_requests: requests,
                ..live.counters
            },
            exact: live.closing.unwrap_or(false),
            build: std::mem::take(&mut self.run_build),
        });
        self.series.noted(ended.map(|_| ()), now);
        self.last_closed = Some(live.run);
        self.last_closed_spawn = self.last_closed_spawn.max(Some(live.spawned_at));
        self.rq_mark = self.view.requests;
        self.live = None;
    }

    /// Ends the open run at a clean exit or a checkpoint before an install, if its probe moved
    /// on: the hub's close may not have come yet. A run still live stays open in `node.json`, and the next start closes it.
    pub fn finish_at_exit(&mut self, now: u64) {
        if let Some(live) = &mut self.live
            && !self.view.live(live.run)
        {
            live.closing.get_or_insert(false);
            self.finish(now);
        }
    }

    fn row(&mut self, t: u64) -> Row {
        let view = &self.view;
        let base = self
            .series
            .store
            .as_ref()
            .map_or_else(Counters::default, SeriesStore::base);
        let run = self
            .live
            .map_or_else(Counters::default, |live| live.counters);
        let total = base.plus(run);
        let sample = view
            .resources
            .as_ref()
            .filter(|sample| view.live(sample.run));
        let unsampled = sample.is_none() && view.probe.is_some();
        let rss = sample.map_or(0, |sample| sample.memory_bytes);
        let net_seen =
            self.live.is_some_and(|live| live.net_seen) || base.net_in > 0 || base.net_out > 0;
        // Since the page of a run gave them, or once the base counts any.
        let seen = |i: usize, counted: bool| {
            self.live.is_some_and(|live| live.handshakes_seen[i]) || counted
        };
        Row {
            t,
            up: view.probe.is_some(),
            height: view.height,
            headers: view.headers,
            peers: view.peers,
            cpu_secs: total.cpu_secs,
            // A sample without a CPU figure (Rosetta) or I/O counters (the OS refused them) left
            // those counters where they stood: the rates to and from the row are unknown, not 0.
            // So did a live run without a sample, as after the resource reader panicked.
            cpu_unknown: sample.map_or(unsampled, |sample| sample.cpu_cores.is_none()),
            rss,
            rss_max: self.series.take_memory(rss),
            memory_unknown: unsampled,
            read: total.read,
            written: total.written,
            io_unknown: sample.map_or(unsampled, |sample| {
                sample.read_bytes.is_none() || sample.written_bytes.is_none()
            }),
            net_in: net_seen.then_some(total.net_in),
            net_out: net_seen.then_some(total.net_out),
            up_secs: total.up_secs,
            data: self.data,
            fds: sample.and_then(|sample| sample.descriptors),
            threads: sample.and_then(|sample| sample.threads),
            zeal_requests: total
                .zeal_requests
                .saturating_add(view.requests.saturating_sub(self.rq_mark)),
            estimated_height: view.estimated,
            churn: Some(total.churn),
            book: view.book,
            turned_away: seen(0, base.turned_away != [0; 3]).then_some(total.turned_away),
            handshakes: seen(1, base.handshakes != [0; 2]).then_some(total.handshakes),
            // Ready while its statistics are fresh: a hung node keeps its last ones.
            rd: (view.ready)
                .is_some_and(|at| unix_secs(at).saturating_add(STALE_AFTER.as_secs()) >= t)
                && view.probe.is_some(),
        }
    }
}

/// Zeal's own series: one run per session of Zeal, from the hub's row.
#[derive(Debug)]
pub struct ZealSeries {
    pub series: Series,
    /// This session, once its start is noted.
    live: Option<Live>,
}

impl ZealSeries {
    pub fn new(files: SeriesFiles) -> Self {
        Self {
            series: Series::new(super::ZEAL.into(), files, "Zeal's own history".into()),
            live: None,
        }
    }

    /// The row at `now`, with the hub's `sample` of Zeal and Zeal's P2P bytes in and out since
    /// it started (`p2p`), which the row has from its first byte on.
    pub fn tick(
        &mut self,
        sample: Option<NodeResources>,
        p2p: [u64; 2],
        now: SystemTime,
    ) -> Option<Row> {
        let t = unix_secs(now);
        if !self.series.open(t) {
            self.series.memory = 0;
            return None;
        }
        let mut live = match self.live {
            Some(live) => live,
            None => {
                // This session's run starts with the hub's row of Zeal.
                let started = sample.as_ref().map_or(now, |sample| sample.spawned_at);
                if let Some(store) = &mut self.series.store {
                    let result = store.start_run(OpenRun {
                        started_at: unix_secs(started),
                        h0: None,
                    });
                    self.series.noted(result, t);
                }
                Live::new(0, started)
            }
        };
        if let Some(sample) = &sample {
            live.absorb(sample);
        }
        let counters = &mut live.counters;
        counters.net_in = counters.net_in.max(p2p[0]);
        counters.net_out = counters.net_out.max(p2p[1]);
        self.live = Some(live);
        let total = self
            .series
            .store
            .as_ref()
            .map_or_else(Counters::default, SeriesStore::base)
            .plus(live.counters);
        let rss = sample.as_ref().map_or(0, |sample| sample.memory_bytes);
        let net = total.net_in > 0 || total.net_out > 0;
        Some(Row {
            t,
            up: true,
            cpu_secs: total.cpu_secs,
            rss,
            rss_max: self.series.take_memory(rss),
            read: total.read,
            written: total.written,
            net_in: net.then_some(total.net_in),
            net_out: net.then_some(total.net_out),
            up_secs: total.up_secs,
            fds: sample.as_ref().and_then(|sample| sample.descriptors),
            threads: sample.as_ref().and_then(|sample| sample.threads),
            zeal_requests: total.zeal_requests,
            ..Row::default()
        })
    }

    /// Ends this session's run at a clean exit, `exact: true`.
    pub fn finish(&mut self, now: u64) {
        let (Some(live), Some(store)) = (self.live, self.series.store.as_mut()) else {
            return;
        };
        let result = store.end_run(ClosedRun {
            ended: now,
            class: None,
            code: None,
            h1: None,
            totals: live.counters,
            exact: true,
            build: RunBuild::default(),
        });
        self.series.noted(result.map(|_| ()), now);
        self.live = None;
    }
}

/// The computer's series: its busy CPU-seconds add up the busy cores over the time between
/// its samples, as the Recorder sees them.
#[derive(Debug)]
pub struct MachineSeries {
    pub series: Series,
    /// Busy CPU-seconds and recorded seconds this session.
    cpu_secs: f64,
    up_secs: f64,
    /// The sample the last tick took.
    last_at: Option<SystemTime>,
    /// A row was taken this session.
    took_row: bool,
    /// The longest time between two samples that is counted: a longer one is a gap (a sleep
    /// of the computer), not busy time.
    gap: Duration,
}

impl MachineSeries {
    pub fn new(files: SeriesFiles, every: Duration) -> Self {
        Self {
            series: Series::new(
                super::MACHINE.into(),
                files,
                "the computer's history".into(),
            ),
            cpu_secs: 0.0,
            up_secs: 0.0,
            last_at: None,
            took_row: false,
            gap: every.saturating_mul(3),
        }
    }

    pub fn tick(&mut self, sample: Option<MachineResources>, now: SystemTime) -> Option<Row> {
        let t = unix_secs(now);
        if !self.series.open(t) {
            return None;
        }
        let first = !std::mem::replace(&mut self.took_row, true);
        let busy = sample
            .as_ref()
            .and_then(|sample| sample.cpu_busy_cores)
            .filter(|busy| busy.is_finite() && *busy >= 0.0);
        if let Some(sample) = &sample {
            if let Some(last) = self.last_at
                && let Ok(between) = sample.at.duration_since(last)
                && between <= self.gap
            {
                let secs = between.as_secs_f64();
                self.cpu_secs += busy.unwrap_or(0.0) * secs;
                self.up_secs += secs;
            }
            self.last_at = Some(sample.at);
        }
        let base = self
            .series
            .store
            .as_ref()
            .map_or_else(Counters::default, SeriesStore::base);
        let rss = sample.as_ref().map_or(0, |sample| {
            sample.memory_available_bytes.map_or(0, |available| {
                sample.memory_total_bytes.saturating_sub(available)
            })
        });
        Some(Row {
            t,
            // A tick before the sampler's first sample, or after its reader panicked, measured
            // nothing: not the 0 B of `rss`, nor a rate of 0 cores up to the next row. The
            // session's first row counted no CPU-seconds yet: after a relaunch within 3 ticks,
            // the previous session's last row is in reach, and the rate to it would be 0 cores.
            up: sample.is_some() && !first,
            cpu_secs: base.cpu_secs + self.cpu_secs,
            // A sample without busy cores (Windows with more than one processor group) added
            // none: the rates to and from the row are unknown, not 0 cores.
            cpu_unknown: sample.is_some() && busy.is_none(),
            rss,
            rss_max: self.series.take_memory(rss),
            read: base.read,
            written: base.written,
            // Finite and not negative: `as` rounds the seconds down.
            up_secs: base.up_secs.saturating_add(self.up_secs as u64),
            zeal_requests: base.zeal_requests,
            ..Row::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, atomic::AtomicU64, mpsc},
        thread,
        time::{Duration, Instant, SystemTime},
    };

    use launcher_types::{
        ExitClass, ExitInfo, MetricFamily, MetricKind, MetricSample, MetricsSnapshot, Network,
        NodeId, NodeResources, NodeStats, Platform, Status, metrics::names,
    };
    use tokio::sync::watch;

    use super::NodeView;
    use crate::{
        paths::Paths,
        process::TreeProbe,
        recorder::{NodeFeed, store::SeriesFiles},
    };

    /// How long the views may take: a fraction of a second when no view waits.
    const LIMIT: Duration = Duration::from_secs(30);

    /// A writer that waits for a watch blocks every new reader of it (tokio's watch keeps its
    /// value under std's `RwLock`, which prefers writers), so a reader that borrows a watch it
    /// already holds waits for the writer, which waits for that reader. The Recorder's view of a
    /// node never waits so while the node's monitor publishes its statistics: the Recorder's
    /// thread, the monitor, and every task that then reads or writes a watch the view held
    /// would stop for good (Tokio's workers with them, and every timer they drive).
    #[test]
    fn a_view_never_waits_for_a_watch_it_holds() {
        let id = NodeId::new("zebrad-mainnet").expect("a valid id");
        let folder = Paths::under(std::env::temp_dir()).node_folder(&id);
        // A long page of the counter the view sums: a view takes a while to read it.
        let sample = |i: u32| MetricSample {
            name: names::NET_IN_BYTES.into(),
            labels: vec![("peer".into(), i.to_string())],
            value: 1.0,
        };
        let metrics = MetricsSnapshot {
            at: SystemTime::now(),
            families: vec![MetricFamily {
                name: names::NET_IN_BYTES.into(),
                kind: MetricKind::Counter,
                help: None,
                samples: (0..50_000).map(sample).collect(),
            }],
            peers: None,
            turned_away: None,
            handshake: None,
        };
        let stats = NodeStats {
            height: 3_551_204,
            estimated_height: 3_551_204,
            best: None,
            verification_progress: 1.0,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "8.0.0".into(),
            warning: None,
            ready: Some(true),
            eos: None,
            updated_at: SystemTime::now(),
        };
        let stats_tx = watch::Sender::new(Some(stats.clone()));
        let feed = NodeFeed {
            id,
            serial: 1,
            name: "Zebra · Mainnet".into(),
            network: Network::Mainnet,
            files: SeriesFiles::node(&folder),
            state: folder.default_state_dir(),
            probe: watch::channel(None).1,
            status: watch::channel(Status::default()).1,
            stats: stats_tx.subscribe(),
            details: watch::channel(None).1,
            resources: watch::channel(None).1,
            ended: watch::channel(None).1,
            metrics: watch::channel(Some(metrics)).1,
            requests: Arc::new(AtomicU64::new(0)),
        };
        // The monitor publishes until the view's feed, the only receiver, is dropped.
        let writer = thread::spawn(move || while stats_tx.send(Some(stats.clone())).is_ok() {});
        let (done_tx, done) = mpsc::channel();
        thread::spawn(move || {
            for _ in 0..200 {
                NodeView::of(&feed, None);
            }
            drop(feed);
            let _ = done_tx.send(());
        });
        done.recv_timeout(LIMIT).unwrap_or_else(|_| {
            panic!("200 views did not finish within {LIMIT:?}: a view waits for a watch it holds")
        });
        writer.join().expect("the writer does not panic");
    }

    /// The supervisor publishes a run's exit before it withdraws the run's probe, and the hub
    /// samples a run only once its probe names it. So a view that borrows the samples, then
    /// the probe, then the status, one watch at a time, shows the exit of every run it shows
    /// ended. The Recorder closes such a run at once (at a newer run's sample, or in
    /// [`super::NodeSeries::finish_at_exit`]), and a run closed without its exit keeps no class
    /// or code in `runs.jsonl`, for good.
    #[test]
    fn a_view_that_shows_a_run_ended_shows_its_exit() {
        const VIEWS: u32 = 100_000;
        let id = NodeId::new("zebrad-mainnet").expect("a valid id");
        let folder = Paths::under(std::env::temp_dir()).node_folder(&id);
        let probe_tx = watch::Sender::new(None);
        let status_tx = watch::Sender::new(Status::default());
        let resources_tx = watch::Sender::new(None);
        let feed = NodeFeed {
            id,
            serial: 1,
            name: "Zebra · Mainnet".into(),
            network: Network::Mainnet,
            files: SeriesFiles::node(&folder),
            state: folder.default_state_dir(),
            probe: probe_tx.subscribe(),
            status: status_tx.subscribe(),
            stats: watch::channel(None).1,
            details: watch::channel(None).1,
            resources: resources_tx.subscribe(),
            ended: watch::channel(None).1,
            metrics: watch::channel(None).1,
            requests: Arc::new(AtomicU64::new(0)),
        };
        // The supervisor spawns runs 1, 2, … and finalizes each, publishing as `install_run`
        // and `finalize` do, and the hub samples each while its probe names it, until the
        // view's feed, the only receiver, is dropped.
        let (first_tx, first) = mpsc::channel();
        let writer = thread::spawn(move || {
            for run in 1.. {
                let spawned_at = SystemTime::now();
                let probe = TreeProbe {
                    run,
                    pid: 1,
                    spawned_at,
                    spawned: Instant::now(),
                    #[cfg(windows)]
                    job: std::sync::Weak::new(),
                };
                if probe_tx.send(Some(probe)).is_err() {
                    break;
                }
                status_tx.send_modify(|status| {
                    status.run = run;
                    status.started_at = Some(spawned_at);
                });
                resources_tx.send_replace(Some(NodeResources {
                    run,
                    at: spawned_at,
                    spawned_at,
                    run_secs: 0.0,
                    platform: Platform::Linux,
                    cpu_secs: 0.0,
                    cpu_cores: None,
                    memory_bytes: 0,
                    peak_memory_bytes: 0,
                    committed_bytes: None,
                    read_bytes: None,
                    written_bytes: None,
                    processes: 1,
                    threads: None,
                    descriptors: None,
                    fd_limit: None,
                    members: Vec::new(),
                }));
                status_tx.send_modify(|status| {
                    status.started_at = None;
                    status.last_exit = Some(ExitInfo {
                        code: Some(0),
                        class: ExitClass::Clean,
                        detail: None,
                        at: SystemTime::now(),
                        requested: false,
                        spawned: true,
                    });
                });
                probe_tx.send_replace(None);
                if run == 1 {
                    let _ = first_tx.send(());
                }
            }
        });
        // Every view then shows a run that ended.
        first
            .recv_timeout(LIMIT)
            .expect("the supervisor finalizes its first run in time");
        // The newest run a view showed, as the Recorder follows it from tick to tick.
        let mut shown = 0;
        let mut without_exit = 0;
        for _ in 0..VIEWS {
            let view = NodeView::of(&feed, None);
            let probed = view.probe.map(|(run, _)| run);
            let sampled = view.resources.as_ref().map(|sample| sample.run);
            shown = shown.max(probed.unwrap_or(0)).max(sampled.unwrap_or(0));
            // Every run before it ended, and it too unless its probe still names it.
            let ended = if probed == Some(shown) {
                shown - 1
            } else {
                shown
            };
            if view.exit.map_or(0, |(run, ..)| run) < ended {
                without_exit += 1;
            }
        }
        drop(feed);
        writer.join().expect("the writer does not panic");
        assert_eq!(
            without_exit, 0,
            "{without_exit} of {VIEWS} views showed a run ended without its exit"
        );
    }
}
