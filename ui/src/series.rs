//! The Dashboard's charts and sparklines from the backend's stored history (`get_series`,
//! DESIGN-M3-M6 §2.7). While the page is on screen in a shown window it asks for the shown
//! node's series and the computer's at once and every [`SERIES_INTERVAL`], each time only for
//! the points after those it has ([`DashSeries::asks`]), and draws the range's part of them.
//! Pure, tested natively; the asking is the page's.
//!
//! A range reads a span of the history ([`span_of`]): 15 min and 1 h the last hour, 4 h the
//! last 6 hours, each cut to the range back from the newest row, and All all of it. The points'
//! times are the backend's, so a chart does not move with the page's clock: it is built again
//! only when an answer brings new points ([`DashSeries::version`]) or the range changes
//! ([`memo`]).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use launcher_types::history::{MACHINE, SeriesKind, SeriesReply, Span};
use leptos::prelude::*;

use crate::charts::{ChartData, MAX_POINTS, Range, Series, XKind, downsample};

/// How often the Dashboard asks for its series again while it is on screen.
pub const SERIES_INTERVAL: Duration = Duration::from_secs(30);

/// The seconds between the rows the backend takes. A span read at this step reads rows that
/// never change once taken; a coarser tier's newest row stands for its step until the step ends.
const TICK_SECS: u64 = 10;

/// What the Dashboard draws: the Resources card's charts and sparklines, the Height tile's
/// sparkline and its change over All, and the Blocks behind and Peers charts.
pub const KINDS: [SeriesKind; 7] = [
    SeriesKind::CpuCores,
    SeriesKind::Memory,
    SeriesKind::ReadRate,
    SeriesKind::WriteRate,
    SeriesKind::Height,
    SeriesKind::Behind,
    SeriesKind::Peers,
];

/// The span of the stored history a range reads: the last hour for 15 min and 1 h, the last
/// 6 hours for 4 h, each cut to the range ([`Range::span`]); all of it for All.
pub fn span_of(range: Range) -> Span {
    match range {
        Range::Min15 | Range::Hour1 => Span::H1,
        Range::Hour4 => Span::H6,
        Range::All => Span::All,
    }
}

/// Whose series a line draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Of {
    /// The node the Dashboard shows.
    Node,
    /// The whole computer.
    Machine,
}

/// One line of a chart: the series of `kind` of the node or of the computer, named `label` in
/// the legend and drawn in `class`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    pub kind: SeriesKind,
    pub of: Of,
    pub label: &'static str,
    pub class: &'static str,
}

/// How a value changed over a range: from its oldest drawn point to its newest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    /// When the oldest point was taken, in Unix seconds.
    pub from: f64,
    /// When the newest point was taken, in Unix seconds.
    pub to: f64,
    /// The newest value less the oldest.
    pub by: f64,
}

impl Change {
    /// [`Change::from`] as a time.
    pub fn since(&self) -> SystemTime {
        time_of(self.from).unwrap_or(UNIX_EPOCH)
    }

    /// [`Change::to`] as a time: where the range it was taken over ends.
    pub fn until(&self) -> SystemTime {
        time_of(self.to).unwrap_or(UNIX_EPOCH)
    }

    /// [`Change::by`] as a whole count, for a count's delta.
    pub fn count(&self) -> i64 {
        // Heights and peer counts are whole numbers below 2^32, exact in an f64; `as` saturates
        // whatever else comes.
        self.by.round() as i64
    }
}

/// `secs` since the Unix epoch as a time; `None` when it is not one (negative or not finite).
pub(crate) fn time_of(secs: f64) -> Option<SystemTime> {
    Some(UNIX_EPOCH + Duration::try_from_secs_f64(secs).ok()?)
}

/// A point of a series: `(x, y)` with `x` in Unix seconds, a `None` y a gap.
pub type Point = (f64, Option<f64>);

/// One kind's series, as the answers so far gave them: the Dashboard's, or the Overview's overlay.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kind {
    /// When the newest rows the answers read were taken ([`SeriesReply::at`]); `None` before
    /// the first answer.
    pub at: Option<u64>,
    /// Each name's points, oldest first.
    pub lines: Vec<(String, Vec<Point>)>,
}

impl Kind {
    fn points(&self, name: &str) -> &[Point] {
        self.lines
            .iter()
            .find(|(line, _)| line == name)
            .map_or(&[], |(_, points)| points)
    }

    /// The `since` that asks for only the points these lack, of a span read at `step`
    /// ([`DashSeries::asks`]).
    pub fn since(&self, step: u64) -> Option<u64> {
        self.at.map(|at| {
            if step <= TICK_SECS {
                at
            } else {
                (at - at % step).saturating_sub(1)
            }
        })
    }

    /// Takes `reply`, an answer of `kind` over a span `reach` seconds long ([`DashSeries::apply`]),
    /// and says whether a point changed. By height x is no time, so nothing is cut by `reach`:
    /// the backend's answer already holds only the span's rows.
    pub fn take(&mut self, kind: SeriesKind, reply: SeriesReply, reach: Option<u64>) -> bool {
        let before = self.clone();
        match reply.since {
            Some(since) => {
                // Unix seconds are below 2^53, exact in an f64.
                let since = since as f64;
                for series in reply.series {
                    if series.points.is_empty() {
                        continue;
                    }
                    let points = match self.lines.iter_mut().find(|(n, _)| *n == series.node) {
                        Some((_, points)) => points,
                        None => {
                            self.lines.push((series.node, Vec::new()));
                            let last = self.lines.len() - 1;
                            &mut self.lines[last].1
                        }
                    };
                    points.retain(|(x, _)| *x <= since);
                    // A value's gap halfway to a row read again here is the answer's to
                    // give: it comes first in it when that row is still not joined.
                    if !kind.is_rate() && points.last().is_some_and(|(_, y)| y.is_none()) {
                        points.pop();
                    }
                    points.extend(series.points);
                }
            }
            None => {
                self.lines = reply
                    .series
                    .into_iter()
                    .map(|series| (series.node, series.points))
                    .collect();
            }
        }
        self.at = Some(reply.at);
        if let Some(reach) = reach.filter(|_| !kind.x_is_height()) {
            // As the backend's span: the rows newer than its length before the newest.
            // Unix seconds are below 2^53, exact in an f64.
            let cutoff = reply.at.saturating_sub(reach) as f64;
            for (_, points) in &mut self.lines {
                let old = points.iter().take_while(|(x, _)| *x <= cutoff).count();
                points.drain(..old);
            }
        }
        *self != before
    }
}

/// The series the Dashboard shows of one node over one span, as the answers gave them, and a
/// version that every change of their points bumps.
#[derive(Clone, Debug, PartialEq)]
pub struct DashSeries {
    node: String,
    span: Span,
    /// How many times the node's data had been deleted when these began
    /// ([`NodeState::chain_forgotten`](crate::node_state::NodeState::chain_forgotten)).
    chain: u64,
    /// One per [`KINDS`], in its order.
    kinds: [Kind; KINDS.len()],
    version: u64,
}

impl DashSeries {
    /// No points yet of `node`'s series over `span`.
    pub fn new(node: impl Into<String>, span: Span) -> Self {
        DashSeries {
            node: node.into(),
            span,
            chain: 0,
            kinds: Default::default(),
            version: 0,
        }
    }

    /// The node's id, as `get_series` names its series.
    pub fn node(&self) -> &str {
        &self.node
    }

    pub fn span(&self) -> Span {
        self.span
    }

    /// Bumped by every change of the points, starting over ([`DashSeries::follow`]) included:
    /// a chart is built again only when it moves.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Starts over for `node` over `span` once its data was deleted `chain` times, unless these
    /// are its series already: another node's or span's points are not these, nor a deleted
    /// chain's, which the backend forgot, and answers asked for them do not fit. Says whether
    /// it started over.
    pub fn follow(&mut self, node: &str, span: Span, chain: u64) -> bool {
        if self.node == node && self.span == span && self.chain == chain {
            return false;
        }
        let version = self.version.wrapping_add(1);
        *self = DashSeries::new(node, span);
        self.chain = chain;
        self.version = version;
        true
    }

    fn kind(&self, kind: SeriesKind) -> Option<&Kind> {
        let index = KINDS.iter().position(|known| *known == kind)?;
        self.kinds.get(index)
    }

    /// `get_series`' name of the series a line draws.
    fn name(&self, of: Of) -> &str {
        match of {
            Of::Node => &self.node,
            Of::Machine => MACHINE,
        }
    }

    /// What to ask `get_series` for, per kind: the names, the node's and, for CPU and memory,
    /// the computer's, and the `since` that brings only the points these lack. Before a kind's
    /// first answer, the whole span. After one, the rows taken since its newest: for a span
    /// read from a coarser tier than the backend's ticks, since that tier's step that held
    /// them began, as its row stood for the step while it was open and is read again.
    pub fn asks(&self) -> Vec<(SeriesKind, Vec<String>, Option<u64>)> {
        let step = self.span.step_secs();
        KINDS
            .iter()
            .zip(&self.kinds)
            .map(|(&kind, known)| {
                let mut names = vec![self.node.clone()];
                if matches!(kind, SeriesKind::CpuCores | SeriesKind::Memory) {
                    names.push(MACHINE.to_owned());
                }
                (kind, names, known.since(step))
            })
            .collect()
    }

    /// Takes the answers to [`DashSeries::asks`]. An answer that follows a `since` replaces the
    /// points after it and adds its own; one for the whole span replaces them all. A span of a
    /// set length keeps that length back from the newest rows. Bumps the version, once, when
    /// a point changed, and says whether one did.
    pub fn apply(&mut self, answers: impl IntoIterator<Item = (SeriesKind, SeriesReply)>) -> bool {
        let reach = self.span.secs();
        let mut changed = false;
        for (kind, reply) in answers {
            let Some(index) = KINDS.iter().position(|known| *known == kind) else {
                continue;
            };
            changed |= self.kinds[index].take(kind, reply, reach);
        }
        if changed {
            self.version = self.version.wrapping_add(1);
        }
        changed
    }

    /// The points of `name`'s series of `kind` in `range`: those after the range's length
    /// before the newest rows, as the backend cuts a span, or all of them for All.
    pub fn window(&self, kind: SeriesKind, name: &str, range: Range) -> &[Point] {
        let Some(known) = self.kind(kind) else {
            return &[];
        };
        let points = known.points(name);
        let cutoff = range
            .span()
            .zip(known.at)
            // Unix seconds are below 2^53, exact in an f64.
            .map(|(span, at)| at.saturating_sub(span.as_secs()) as f64);
        let start = cutoff.map_or(0, |cutoff| {
            points
                .iter()
                .position(|(x, _)| *x > cutoff)
                .unwrap_or(points.len())
        });
        &points[start..]
    }

    /// Whether the node's series of `kind` has a point in the span, drawn or a gap.
    fn has_points(&self, kind: SeriesKind) -> bool {
        self.kind(kind)
            .is_some_and(|known| !known.points(&self.node).is_empty())
    }

    /// Whether the node's series of `kind` has a drawn point in `range`.
    fn drawn_in(&self, kind: SeriesKind, range: Range) -> bool {
        self.window(kind, &self.node, range)
            .iter()
            .any(|(_, y)| y.is_some())
    }

    /// What a chart of the node's series of `kinds` says while it has fewer than two points to
    /// draw: that there are none in `range`, once an answer brought some and none is drawn
    /// there while the node has no `live` run; otherwise that they are still `coming` (a live
    /// run's rows are on their way: its first rate is a gap, and the Dashboard asks again
    /// every 30 s).
    pub fn empty_text(
        &self,
        kinds: &[SeriesKind],
        live: bool,
        range: Range,
        coming: &str,
    ) -> String {
        let has_history = !live && kinds.iter().any(|&kind| self.has_points(kind));
        if has_history && !kinds.iter().any(|&kind| self.drawn_in(kind, range)) {
            format!("No samples {}", range.phrase(None))
        } else {
            format!("{coming}… updates every 30 s")
        }
    }

    /// A chart of `lines` over `range`: one time axis, the times of every line's points from
    /// its first drawn one, each line's value at each time its own point's, or where its line
    /// passes between two drawn points, or a gap. A line with fewer than two drawn points in
    /// the range draws nothing and is left out; with none left, the chart is empty.
    pub fn chart(&self, range: Range, lines: &[Line]) -> ChartData {
        let windows: Vec<(&Line, &[Point])> = lines
            .iter()
            .map(|line| {
                let window = self.window(line.kind, self.name(line.of), range);
                // A gap before the first drawn point stops no line: the axis starts there.
                let first = window.iter().position(|(_, y)| y.is_some());
                (line, &window[first.unwrap_or(window.len())..])
            })
            .filter(|(_, points)| points.iter().filter(|(_, y)| y.is_some()).nth(1).is_some())
            .collect();
        let mut xs: Vec<f64> = windows
            .iter()
            .flat_map(|(_, points)| points.iter().map(|(x, _)| *x))
            .filter(|x| time_of(*x).is_some())
            .collect();
        xs.sort_by(f64::total_cmp);
        xs.dedup();
        if windows.is_empty() {
            return ChartData::default();
        }
        let series = windows
            .into_iter()
            .map(|(line, points)| Series {
                name: line.label.to_owned(),
                class: line.class,
                values: xs.iter().map(|x| value_at(points, *x)).collect(),
            })
            .collect();
        ChartData {
            x_kind: XKind::Time,
            xs,
            series,
        }
    }

    /// A sparkline of the node's series of `kind` over `range`: its drawn values, at most
    /// [`MAX_POINTS`]. A sparkline draws no gap, and a rate after a gap is never counted over
    /// it, so each value is its own interval's.
    pub fn spark(&self, kind: SeriesKind, range: Range) -> Vec<f64> {
        let values: Vec<f64> = self
            .window(kind, &self.node, range)
            .iter()
            .filter_map(|(_, y)| *y)
            .collect();
        downsample(&values, MAX_POINTS)
    }

    /// How the node's value of `kind` changed over `range`; `None` with fewer than two drawn
    /// points.
    pub fn change(&self, kind: SeriesKind, range: Range) -> Option<Change> {
        let window = self.window(kind, &self.node, range);
        let mut drawn = window.iter().filter_map(|&(x, y)| Some((x, y?)));
        let (from, first) = drawn.next()?;
        let (to, last) = drawn.next_back()?;
        Some(Change {
            from,
            to,
            by: last - first,
        })
    }
}

/// The value of a line through `points` (oldest first) at `x`: its point's there, else where
/// the line passes between the drawn points on either side; NaN at or beside a gap, and
/// outside the points.
pub fn value_at(points: &[Point], x: f64) -> f64 {
    let after = points.partition_point(|(px, _)| *px < x);
    match (after.checked_sub(1).map(|i| points[i]), points.get(after)) {
        (_, Some(&(px, y))) if px == x => y.unwrap_or(f64::NAN),
        (Some((x0, Some(y0))), Some(&(x1, Some(y1)))) if x1 > x0 => {
            y0 + (y1 - y0) * (x - x0) / (x1 - x0)
        }
        _ => f64::NAN,
    }
}

/// The most blocks a by-height line may fall between two drawn points and still be one sync;
/// the Recorder's `compare_nodes` reads a node's rows from its last larger fall too.
const MAX_FALL: f64 = 1_000.0;

/// A by-height line's `points` from its last fall of more than [`MAX_FALL`] blocks between two
/// drawn points (its state deleted, or a new state version, synced again from there): before
/// it, its heights are of another sync, and the line would not rise.
pub fn since_last_fall(points: &[Point]) -> &[Point] {
    let mut highest = None;
    let mut start = 0;
    for (index, &(x, y)) in points.iter().enumerate() {
        if y.is_none() {
            continue;
        }
        if highest.is_some_and(|h: f64| x + MAX_FALL < h) {
            start = index;
        }
        highest = Some(x);
    }
    &points[start..]
}

/// The most x values [`one_grid`] reads the lines of several nodes at.
pub const GRID_POINTS: usize = 720;

/// Lines of several nodes, each `(name, class, points)`, on one axis of at most `max` evenly
/// spaced x values, each line read there with [`value_at`]. Their x values differ, so a union of
/// them would hold every line's own. The axis ends at the newest drawn point of any line, and
/// starts by time at the oldest, by height at the highest of the lines' first drawn heights,
/// where all of them have begun; by height its x values are whole, at most one per block. With
/// `rebase`, each line's value at the start is taken from its values, so all start at 0 (by
/// height, each node's cost over the same blocks). Without two x values, there are no lines.
pub fn one_grid(
    lines: &[(&str, &'static str, &[Point])],
    x_kind: XKind,
    max: usize,
    rebase: bool,
) -> ChartData {
    let drawn = |points: &[Point]| -> Option<(f64, f64)> {
        let first = points.iter().find(|(_, y)| y.is_some())?.0;
        Some((first, points.iter().rfind(|(_, y)| y.is_some())?.0))
    };
    let spans: Vec<(f64, f64)> = lines.iter().filter_map(|line| drawn(line.2)).collect();
    let starts = spans.iter().map(|span| span.0);
    let start = match x_kind {
        XKind::Time => starts.fold(f64::INFINITY, f64::min),
        XKind::Height => starts.fold(f64::NEG_INFINITY, f64::max),
    };
    let span = spans.iter().fold(f64::NEG_INFINITY, |end, s| end.max(s.1)) - start;
    let count = match x_kind {
        // Heights are whole numbers below 2^32; `as` saturates whatever else comes, and a NaN
        // span is 0.
        XKind::Height => max.min((span.max(0.0) as usize).saturating_add(1)),
        XKind::Time => max,
    };
    if !span.is_finite() || span <= 0.0 || count < 2 {
        return ChartData {
            x_kind,
            ..ChartData::default()
        };
    }
    let whole = x_kind == XKind::Height;
    // `i` and `count` are at most `max`, exact in an f64.
    let xs: Vec<f64> = (0..count)
        .map(|i| start + span * i as f64 / (count - 1) as f64)
        .map(|x| if whole { x.round() } else { x })
        .collect();
    let series = lines
        .iter()
        .map(|&(name, class, points)| {
            let base = if rebase { value_at(points, start) } else { 0.0 };
            Series {
                name: name.to_owned(),
                class,
                values: xs.iter().map(|x| value_at(points, *x) - base).collect(),
            }
        })
        .collect();
    ChartData { x_kind, xs, series }
}

/// A memo of what `build` makes of the series in the range: it runs again only when the
/// series' version or the range changes, never on the page's clock or another signal `build`
/// reads, which it reads untracked. A chart holds NaN at its gaps, and NaN equals nothing, so a
/// memo compared by its value would tell its readers it changed each time it ran (seed 14):
/// this one runs only when there is something new.
pub fn memo<T>(
    series: RwSignal<DashSeries>,
    range: RwSignal<Range>,
    build: impl Fn(&DashSeries, Range) -> T + Send + Sync + 'static,
) -> Memo<T>
where
    T: PartialEq + Send + Sync + 'static,
{
    let version = Memo::new(move |_| series.with(DashSeries::version));
    Memo::new(move |_| {
        // Read, not only tracked: a memo that is only tracked never runs, so it would never
        // hear of the series changing.
        version.get();
        let range = range.get();
        untrack(|| series.with(|series| build(series, range)))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use launcher_types::history::{Row, Series as Line_, series_from_rows};

    use super::*;
    use crate::{charts::node_class, format::datetime_short, pages::dashboard::tiles::delta_text};

    // The tests' times and counts are far below 2^53, so each `as f64` here is exact.

    const NODE: &str = "zebrad-mainnet";
    /// 9 Dec 2026, 12:00 UTC.
    const T0: u64 = 1_796_817_600;

    /// A row at `t` of a run that is live, with `cpu_secs`, `written` bytes and a height.
    fn row(t: u64, cpu_secs: f64, written: u64, height: u32) -> Row {
        Row {
            t,
            up: true,
            height: Some(height),
            headers: Some(height),
            peers: Some(8),
            cpu_secs,
            rss: 1 << 30,
            rss_max: 1 << 30,
            read: written / 2,
            written,
            estimated_height: Some(3_000_000),
            ..Row::default()
        }
    }

    /// 10 h of a run's rows, 10 s apart from `T0`, at a steady 2 cores and 1 MB/s written
    /// after a burst of 36,000 CPU-seconds and 36 GB before the first: lifetime counters far
    /// above what the rows in any window add.
    fn long_run() -> Vec<Row> {
        (0..=3_600)
            .map(|i| {
                let secs = 10 * i;
                row(
                    T0 + secs,
                    36_000.0 + 2.0 * secs as f64,
                    36_000_000_000 + 1_000_000 * secs,
                    1_000_000 + u32::try_from(i).unwrap(),
                )
            })
            .collect()
    }

    /// The rows a span reads of `rows`, as the backend's Recorder keeps them: the 6 h ring for
    /// 1 and 6 hours, else the last row of each of the span's steps.
    fn tier(rows: &[Row], span: Span) -> Vec<Row> {
        let step = span.step_secs();
        rows.iter()
            .enumerate()
            .filter(|&(index, row)| {
                step == 10
                    || rows
                        .get(index + 1)
                        .is_none_or(|next| next.t / step != row.t / step)
            })
            .map(|(_, row)| *row)
            .collect()
    }

    /// The backend's answer for `kind` over `span` from `rows` (the node's) and `machine`,
    /// the newest of `rows` the last tick, for `since`.
    fn answer(
        rows: &[Row],
        machine: &[Row],
        kind: SeriesKind,
        span: Span,
        since: Option<u64>,
    ) -> SeriesReply {
        let at = rows.last().map_or(0, |row| row.t);
        let since = SeriesReply::follows(since, at);
        let after = since.max(span.secs().map(|secs| at.saturating_sub(secs)));
        let mut series = Vec::new();
        for (name, rows) in [(NODE, rows), (MACHINE, machine)] {
            if rows.is_empty() {
                continue;
            }
            let rows = tier(rows, span);
            series.push(Line_ {
                node: name.to_owned(),
                name: name.to_owned(),
                x_is_height: false,
                points: series_from_rows(&rows, kind, span.step_secs(), after),
            });
        }
        SeriesReply { at, since, series }
    }

    /// The series of `rows` over `span` for every kind the Dashboard asks for, as it asks.
    fn fetched(rows: &[Row], span: Span) -> DashSeries {
        let mut series = DashSeries::new(NODE, span);
        let asks = series.asks();
        series.apply(
            asks.into_iter()
                .map(|(kind, _, since)| (kind, answer(rows, &[], kind, span, since))),
        );
        series
    }

    const CPU: [Line; 1] = [Line {
        kind: SeriesKind::CpuCores,
        of: Of::Node,
        label: "This node",
        class: "chart-series-1",
    }];

    fn drawn(data: &ChartData, series: usize) -> Vec<f64> {
        data.series[series]
            .values
            .iter()
            .copied()
            .filter(|value| value.is_finite())
            .collect()
    }

    #[test]
    fn ranges_map_to_spans() {
        assert_eq!(span_of(Range::Min15), Span::H1);
        assert_eq!(span_of(Range::Hour1), Span::H1);
        assert_eq!(span_of(Range::Hour4), Span::H6);
        assert_eq!(span_of(Range::All), Span::All);
        // Each range fits in its span, which it is cut to.
        for range in Range::ALL {
            let span = span_of(range).secs();
            match range.span() {
                Some(length) => assert!(span.is_some_and(|span| length.as_secs() <= span)),
                None => assert_eq!(span, None, "All is all of the stored history"),
            }
        }
        // 15 min of the hour's rows, from the newest.
        let rows = long_run();
        let series = fetched(&rows, Span::H1);
        let newest = rows.last().unwrap().t as f64;
        let quarter = series.window(SeriesKind::Height, NODE, Range::Min15);
        assert_eq!(quarter.first().unwrap().0, newest - 890.0);
        assert_eq!(quarter.len(), 90);
        assert_eq!(
            series.window(SeriesKind::Height, NODE, Range::Hour1).len(),
            360
        );
        // The 4 h range cuts the 6 h span, whose 2,160 rows come as 720 points, each the
        // newest of three.
        let series = fetched(&rows, Span::H6);
        let four = series.window(SeriesKind::Height, NODE, Range::Hour4);
        assert_eq!(four.first().unwrap().0, newest - 14_370.0);
        assert_eq!(four.len(), 480);
        assert_eq!(
            series.window(SeriesKind::Height, NODE, Range::All).len(),
            720,
            "the span's whole 6 h"
        );
    }

    /// Bugs-deferred row 7: once the 4 h history had dropped a long run's first samples, the
    /// CPU chart's leftmost point was the run's lifetime average (36,000 CPU-seconds of a burst
    /// over the run). The stored history's rates are over each row's own interval.
    #[test]
    fn the_cpu_chart_of_a_long_run_has_no_lifetime_average_point() {
        let rows = long_run();
        for range in [Range::Min15, Range::Hour1, Range::Hour4, Range::All] {
            let series = fetched(&rows, span_of(range));
            let chart = series.chart(range, &CPU);
            let cores = drawn(&chart, 0);
            assert!(cores.len() >= 2, "{range:?}");
            assert!(
                cores.iter().all(|cores| (cores - 2.0).abs() < 1e-9),
                "{range:?}: {cores:?}"
            );
        }
        // All reaches the first stored rows: 10 h, not the 4 h the page kept. The first row
        // has no row before it in reach, so its rate is a gap: the second is the first drawn.
        let all = fetched(&rows, Span::All).chart(Range::All, &CPU);
        assert_eq!(all.xs[0], (T0 + 1_190) as f64);
    }

    /// Bugs-deferred row 14: the CPU and Written sparklines of a run older than the history
    /// started with the run's lifetime average.
    #[test]
    fn a_long_runs_sparklines_start_at_the_interval_rate() {
        let rows = long_run();
        for range in Range::ALL {
            let series = fetched(&rows, span_of(range));
            let cpu = series.spark(SeriesKind::CpuCores, range);
            assert!(cpu.len() >= 2, "{range:?}");
            assert!(
                cpu.iter().all(|cores| (cores - 2.0).abs() < 1e-9),
                "{range:?}: {cpu:?}"
            );
            let written = series.spark(SeriesKind::WriteRate, range);
            assert!(
                written.iter().all(|rate| (rate - 1_000_000.0).abs() < 1e-3),
                "{range:?}: {written:?}"
            );
            let memory = series.spark(SeriesKind::Memory, range);
            assert!(memory.iter().all(|bytes| *bytes == f64::from(1u32 << 30)));
            assert!(memory.len() <= MAX_POINTS && cpu.len() <= MAX_POINTS);
        }
    }

    /// Seed 26 and bugs-deferred row 10: All said "since the launcher opened" over a history
    /// of 4 h. It now spans the stored history, three days here, and says since when.
    #[test]
    fn all_spans_the_stored_history_and_says_since_when() {
        let rows: Vec<Row> = (0..=3 * 8_640)
            .map(|i| row(T0 + 10 * i, 0.0, 0, 2_000_000 + u32::try_from(i).unwrap()))
            .collect();
        let series = fetched(&rows, Span::All);
        let change = series.change(SeriesKind::Height, Range::All).unwrap();
        assert!(change.from <= (T0 + 600) as f64, "{change:?}");
        assert_eq!(change.to, (T0 + 3 * 86_400) as f64);
        assert!(change.count() > 25_000, "three days of blocks: {change:?}");
        let words = Range::All.phrase(Some(&datetime_short(change.since(), 0)));
        let text = delta_text(Some(change.count()), &words);
        assert!(
            text.starts_with('+') && text.ends_with(" since 9 Dec, 12:09"),
            "{text}"
        );
        let chart = series.chart(
            Range::All,
            &[Line {
                kind: SeriesKind::Height,
                ..CPU[0]
            }],
        );
        let span = chart.xs.last().unwrap() - chart.xs[0];
        assert!(span > 70.0 * 3_600.0, "{span:?}");
        for range in Range::ALL {
            for first in [None, Some("9 Dec, 12:09")] {
                let words = range.phrase(first);
                assert!(!words.contains("launcher"), "{range:?}: {words}");
            }
        }
        assert_eq!(Range::All.phrase(None), "in the stored history");
    }

    /// Seed 14: the chart memos ran every second with the page's clock, and a chart with a gap
    /// (NaN) never equals itself, so every chart was laid out again each second. A memo of the
    /// series now runs once per version, whatever the clock does and however many NaN it holds.
    #[test]
    fn a_chart_memo_runs_once_per_series_version() {
        let owner = Owner::new();
        owner.with(|| {
            let mut rows = long_run();
            // A stop: a gap in the line.
            for row in rows.iter_mut().skip(3_500).take(3) {
                row.up = false;
            }
            let series = RwSignal::new(fetched(&rows[..3_550], Span::H1));
            let range = RwSignal::new(Range::Hour1);
            let clock = RwSignal::new(UNIX_EPOCH);
            let built = Arc::new(AtomicUsize::new(0));
            let counted = built.clone();
            let chart = memo(series, range, move |series, range| {
                clock.get();
                counted.fetch_add(1, Ordering::Relaxed);
                series.chart(range, &CPU)
            });
            let laid_out = Arc::new(AtomicUsize::new(0));
            let counted = laid_out.clone();
            let layout = Memo::new(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
                chart.with(|data| data.len())
            });
            let runs = || {
                layout.get_untracked();
                (
                    built.load(Ordering::Relaxed),
                    laid_out.load(Ordering::Relaxed),
                )
            };
            assert!(
                chart.with_untracked(|data| data.series[0].values.iter().any(|v| v.is_nan())),
                "the stop is a gap"
            );
            assert_eq!(runs(), (1, 1));
            // The clock ticks: the builder reads it, as the charts once did, but not tracked.
            for tick in 1..=3 {
                clock.set(UNIX_EPOCH + Duration::from_secs(tick));
                assert_eq!(runs(), (1, 1), "tick {tick}");
            }
            // An answer with nothing new: no new version.
            let at = rows[3_549].t;
            let empty = |kind| {
                (
                    kind,
                    SeriesReply {
                        at,
                        since: Some(at),
                        series: Vec::new(),
                    },
                )
            };
            series.update(|series| {
                assert!(!series.apply(KINDS.map(empty)));
            });
            assert_eq!(runs(), (1, 1), "nothing new");
            // New rows: one new version, one build and one layout.
            series.update(|series| {
                let asks = series.asks();
                assert!(series.apply(asks.into_iter().map(|(kind, _, since)| {
                    (kind, answer(&rows, &[], kind, Span::H1, since))
                })));
            });
            assert_eq!(runs(), (2, 2));
            assert_eq!(runs(), (2, 2), "read again");
            // The range is an input too.
            range.set(Range::Min15);
            assert_eq!(runs(), (3, 3));
        });
    }

    /// A refresh asks only for the rows after the newest it has and adds their points, as if
    /// it had asked for the whole span; a coarse tier's open step is read again.
    #[test]
    fn a_refresh_adds_the_new_points_as_the_whole_span_has_them() {
        let rows = long_run();
        let (old, new) = (&rows[..3_000], &rows[..3_003]);
        for span in [Span::H1, Span::H6, Span::All] {
            let mut series = fetched(old, span);
            let asks = series.asks();
            let (_, names, since) = &asks[0];
            assert_eq!(names, &[NODE.to_owned(), MACHINE.to_owned()]);
            let at = old.last().unwrap().t;
            assert_eq!(
                *since,
                Some(if span == Span::All {
                    at - at % 600 - 1
                } else {
                    at
                })
            );
            assert_eq!(asks[2].1, [NODE.to_owned()], "read rates: the node's");
            let version = series.version();
            assert!(
                series.apply(
                    asks.into_iter()
                        .map(|(kind, _, since)| (kind, answer(new, &[], kind, span, since)))
                )
            );
            assert_eq!(series.version(), version + 1);
            let newest = new.last().unwrap().t as f64;
            if span == Span::H6 {
                // A whole answer of 6 h is thinned to 720 points; the refresh adds the new rows'
                // own and keeps 6 h.
                let height = series.window(SeriesKind::Height, NODE, Range::All);
                assert_eq!(height.len(), 722, "the oldest point left the 6 h");
                assert_eq!(
                    height[719..].iter().map(|(x, _)| *x).collect::<Vec<_>>(),
                    [newest - 20.0, newest - 10.0, newest]
                );
                assert!(height[0].0 > newest - 21_600.0);
                continue;
            }
            let whole = fetched(new, span);
            for kind in KINDS {
                assert_eq!(
                    series.window(kind, NODE, Range::All),
                    whole.window(kind, NODE, Range::All),
                    "{span:?} {kind:?}"
                );
            }
        }
        // An answer for the whole span (the clock stepped back) replaces the points.
        let mut series = fetched(old, Span::H1);
        let step_back = answer(&rows[..100], &[], SeriesKind::Height, Span::H1, None);
        series.apply([(SeriesKind::Height, step_back)]);
        assert_eq!(
            series.window(SeriesKind::Height, NODE, Range::All),
            fetched(&rows[..100], Span::H1).window(SeriesKind::Height, NODE, Range::All)
        );
        // Another node or span starts over, with a new version.
        let version = series.version();
        assert!(!series.follow(NODE, Span::H1, 0));
        assert!(series.follow(NODE, Span::H6, 0));
        assert!(series.version() > version);
        assert!(!series.has_points(SeriesKind::Height));
        assert!(series.asks().iter().all(|(_, _, since)| since.is_none()));
        // So does a deletion of the node's data.
        let mut series = fetched(old, Span::H6);
        assert!(series.has_points(SeriesKind::Height));
        assert!(series.follow(NODE, Span::H6, 1));
        assert!(!series.has_points(SeriesKind::Height));
        assert!(series.asks().iter().all(|(_, _, since)| since.is_none()));
        assert!(!series.follow(NODE, Span::H6, 1));
    }

    /// The computer's line beside the node's: one time axis, each line drawn where it has a
    /// value, through the other's times, and a gap where it has none.
    #[test]
    fn a_chart_of_two_lines_shares_their_times() {
        let mut rows = long_run();
        rows.truncate(30);
        // The node stops for its last 10 rows.
        for row in &mut rows[20..] {
            row.up = false;
        }
        let machine: Vec<Row> = (0..30)
            .map(|i| row(T0 + 10 * i, 3.0 * (10 * i) as f64, 0, 0))
            .collect();
        let mut series = DashSeries::new(NODE, Span::H1);
        series.apply([(
            SeriesKind::CpuCores,
            answer(&rows, &machine, SeriesKind::CpuCores, Span::H1, None),
        )]);
        let lines = [
            CPU[0],
            Line {
                of: Of::Machine,
                label: "Whole computer",
                class: "chart-series-muted",
                ..CPU[0]
            },
        ];
        let chart = series.chart(Range::Hour1, &lines);
        let names: Vec<_> = chart.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["This node", "Whole computer"]);
        assert_eq!(
            chart.len(),
            29,
            "from the first drawn point, not the first row's gap"
        );
        assert_eq!(drawn(&chart, 0), vec![2.0; 19]);
        assert_eq!(drawn(&chart, 1), vec![3.0; 29]);
        assert!(chart.series[0].values[19..].iter().all(|v| v.is_nan()));
        // A line with nothing to draw is left out, and a chart of none is empty.
        let none = DashSeries::new(NODE, Span::H1);
        assert_eq!(none.chart(Range::Hour1, &lines), ChartData::default());
        // Nor does a line of one drawn point after a gap (a node that just answered).
        let mut one = DashSeries::new(NODE, Span::H1);
        one.apply([(
            SeriesKind::Height,
            SeriesReply {
                at: T0 + 20,
                since: None,
                series: vec![Line_ {
                    node: NODE.to_owned(),
                    name: NODE.to_owned(),
                    x_is_height: false,
                    points: vec![((T0 + 10) as f64, None), ((T0 + 20) as f64, Some(5.0))],
                }],
            },
        )]);
        let height = Line {
            kind: SeriesKind::Height,
            ..CPU[0]
        };
        assert_eq!(one.chart(Range::Hour1, &[height]), ChartData::default());
        // Between two drawn points the line's value is where it passes.
        let points = [(0.0, Some(1.0)), (10.0, Some(3.0)), (20.0, None)];
        assert_eq!(value_at(&points, 5.0), 2.0);
        assert_eq!(value_at(&points, 10.0), 3.0);
        assert!(value_at(&points, 15.0).is_nan());
        assert!(value_at(&points, -1.0).is_nan());
        assert!(value_at(&points, 21.0).is_nan());
    }

    #[test]
    fn a_change_is_from_the_oldest_drawn_point_to_the_newest() {
        let mut rows = long_run();
        rows.truncate(100);
        rows[0].up = false;
        let series = fetched(&rows, Span::H1);
        let change = series.change(SeriesKind::Height, Range::Hour1).unwrap();
        assert_eq!(
            change.from,
            (T0 + 10) as f64,
            "the stopped row has no height"
        );
        assert_eq!(change.count(), 98);
        assert_eq!(change.since(), UNIX_EPOCH + Duration::from_secs(T0 + 10));
        assert_eq!(
            DashSeries::new(NODE, Span::H1).change(SeriesKind::Height, Range::Hour1),
            None
        );
    }

    /// 9 lines of different heights and history lengths, as a network's nodes and Zeal give
    /// them, on one axis of at most 720 whole heights from where all of them have begun.
    #[test]
    fn nine_lines_by_height_share_one_grid_of_at_most_720_heights() {
        // Line `i` starts at height 1,000 + 37 i and holds 200 + 450 i points, 3 blocks apart.
        let lines: Vec<(String, Vec<Point>)> = (0..9u32)
            .map(|i| {
                let points = (0..200 + 450 * i)
                    .map(|j| (f64::from(1_000 + 37 * i + 3 * j), Some(f64::from(j))))
                    .collect();
                (format!("node {i}"), points)
            })
            .collect();
        let named: Vec<(&str, &'static str, &[Point])> = lines
            .iter()
            .enumerate()
            .map(|(i, (name, points))| (name.as_str(), node_class(i % 8), points.as_slice()))
            .collect();
        let data = one_grid(&named, XKind::Height, GRID_POINTS, false);
        assert_eq!(data.x_kind, XKind::Height);
        assert_eq!(data.len(), GRID_POINTS);
        assert_eq!(
            data.xs[0],
            f64::from(1_000 + 37 * 8),
            "the highest first height"
        );
        assert_eq!(
            *data.xs.last().unwrap(),
            f64::from(1_000 + 37 * 8 + 3 * (200 + 450 * 8 - 1)),
            "the highest last height"
        );
        assert!(data.xs.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(data.xs.iter().all(|x| x.fract() == 0.0));
        assert_eq!(data.series.len(), 9);
        assert!(data.series.iter().all(|s| s.values.len() == GRID_POINTS));
        // Line 0 ends long before the last: a gap there, not a value.
        assert!(data.series[0].values.last().unwrap().is_nan());
        assert!(data.series[8].values.iter().all(|v| v.is_finite()));

        // By time the axis starts at the oldest point, and a short span holds fewer heights.
        let by_time = one_grid(&named, XKind::Time, GRID_POINTS, false);
        assert_eq!((by_time.len(), by_time.xs[0]), (GRID_POINTS, 1_000.0));
        let short = [("a", node_class(0), &lines[0].1[..20])];
        assert_eq!(
            one_grid(&short, XKind::Height, GRID_POINTS, false).len(),
            58
        );
        assert_eq!(
            one_grid(&short[..0], XKind::Height, GRID_POINTS, false),
            ChartData {
                x_kind: XKind::Height,
                ..ChartData::default()
            }
        );
    }

    /// With `rebase`, every line starts at 0 at the common lowest height, so the axis reads
    /// each node's cost over the same blocks.
    #[test]
    fn rebased_lines_start_at_zero_at_the_common_lowest_height() {
        let a: Vec<Point> = (0..=200u32)
            .map(|h| (f64::from(h), Some(2.0 * f64::from(h))))
            .collect();
        let b: Vec<Point> = (100..=300u32)
            .step_by(10)
            .map(|h| (f64::from(h), Some(3.0 * f64::from(h) + 7.0)))
            .collect();
        let lines = [
            ("a", node_class(0), a.as_slice()),
            ("b", node_class(1), b.as_slice()),
        ];
        let data = one_grid(&lines, XKind::Height, 201, true);
        assert_eq!(
            (data.xs[0], data.xs[100], data.xs[200]),
            (100.0, 200.0, 300.0)
        );
        assert_eq!(
            (data.series[0].values[0], data.series[1].values[0]),
            (0.0, 0.0)
        );
        assert_eq!(
            data.series[0].values[100], 200.0,
            "2 per block over 100 blocks"
        );
        assert_eq!(
            data.series[1].values[100], 300.0,
            "3 per block over 100 blocks"
        );
        assert_eq!(data.series[1].values[55], 165.0, "read between two points");
        assert!(data.series[0].values[200].is_nan(), "a ended at 200");
        let plain = one_grid(&lines, XKind::Height, 201, false);
        assert_eq!(plain.series[1].values[0], 307.0);
    }
}
