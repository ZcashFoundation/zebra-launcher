//! Inline SVG charts and stat tiles for the dashboard, with no chart library.
//!
//! This file holds the pure geometry and formatting helpers, unit-tested natively. The Leptos
//! views live in [`line_chart`] (the chart cards) and [`widgets`] (range control, stat tiles,
//! sparklines, the sync meter). [`activity`] holds the stacked column chart, `ColumnChart`,
//! its geometry beside its view; the log's lines per minute use it from
//! `components/log_insights.rs`.

pub mod activity;
pub mod line_chart;
pub mod widgets;

use std::{
    fmt::Write as _,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{MAX_NODES, Phase};

use crate::{
    format::{
        bytes, cores, cores_number, day_month, mem_bytes, month_year, rough_duration, thousands,
    },
    pages::dashboard::tiles::rate_text,
    series::time_of,
    stats_history::Sample,
};

/// The chart's drawing surface: one `viewBox` unit per CSS pixel, as wide as the card gives
/// (`VIEW_W` until measured, or when the measurement is useless) and `VIEW_H` tall.
pub const VIEW_W: f64 = 640.0;
pub const VIEW_H: f64 = 220.0;
/// Narrower than this and the plot would have no room between its paddings.
pub const MIN_VIEW_W: f64 = 240.0;
/// Room for the y-axis labels.
pub const PAD_L: f64 = 64.0;
/// Room for the end-dot and the direct label after the last sample.
pub const PAD_R: f64 = 56.0;
pub const PAD_T: f64 = 14.0;
/// The x-axis band.
pub const PAD_B: f64 = 30.0;

/// The sparkline's surface: `0 0 120 32`.
pub const SPARK_W: f64 = 120.0;
pub const SPARK_H: f64 = 32.0;

/// At most this many sparkline points and table rows.
pub const MAX_POINTS: usize = 60;

/// How long after a range's start its first value may come and still stand for the whole
/// range ([`Range::since`]): a few of the steps between the values, which are 10 s for the
/// statistics and the stored rows, 30 s for the metrics.
pub const LATE_START: Duration = Duration::from_secs(60);

/// The time range the dashboard's rates, tiles and charts cover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Range {
    Min15,
    #[default]
    Hour1,
    Hour4,
    All,
}

impl Range {
    pub const ALL: [Range; 4] = [Range::Min15, Range::Hour1, Range::Hour4, Range::All];

    pub fn label(self) -> &'static str {
        match self {
            Range::Min15 => "15 min",
            Range::Hour1 => "1 h",
            Range::Hour4 => "4 h",
            Range::All => "All",
        }
    }

    /// How far back the range reaches; `None` is all of the stored history.
    pub fn span(self) -> Option<Duration> {
        match self {
            Range::Min15 => Some(Duration::from_secs(15 * 60)),
            Range::Hour1 => Some(Duration::from_secs(60 * 60)),
            Range::Hour4 => Some(Duration::from_secs(4 * 60 * 60)),
            Range::All => None,
        }
    }

    /// Words for a delta or an average: `+1,240 in the last hour`. A figure whose values start
    /// at `first` reads from then, `since 23 Oct, 21:13` (as [`crate::format::datetime_short`]
    /// writes it): over All, which can reach days back, and over a shorter range whose values
    /// start after it does ([`Range::since`] gives which). All without one is `in the stored
    /// history`.
    pub fn phrase(self, first: Option<&str>) -> String {
        match (self, first) {
            (_, Some(first)) => format!("since {first}"),
            (Range::Min15, None) => "in the last 15 min".to_owned(),
            (Range::Hour1, None) => "in the last hour".to_owned(),
            (Range::Hour4, None) => "in the last 4 h".to_owned(),
            (Range::All, None) => "in the stored history".to_owned(),
        }
    }

    /// The start a figure over the range names ([`Range::phrase`]'s `first`) when its first
    /// value was taken at `first` and the range reaches back from `end`: over All always, and
    /// over a shorter range when the value came more than [`LATE_START`] after the range's
    /// start, as the page's own samples do for the hours after Zeal or the page starts. A
    /// figure over minutes then does not read as the whole range's.
    pub fn since(self, first: Option<SystemTime>, end: SystemTime) -> Option<SystemTime> {
        let first = first?;
        match self.span() {
            None => Some(first),
            Some(span) => {
                let start = end.checked_sub(span)?;
                first
                    .duration_since(start)
                    .is_ok_and(|late| late > LATE_START)
                    .then_some(first)
            }
        }
    }

    /// The range `by` steps to the right (negative: left), wrapping around.
    pub fn step(self, by: i32) -> Range {
        let index = Range::ALL.iter().position(|r| *r == self).unwrap_or(0) as i32;
        let len = Range::ALL.len() as i32;
        Range::ALL[(index + by).rem_euclid(len) as usize]
    }
}

/// The unit a magnitude is written in: `1e3` and `K` for thousands, up to trillions.
fn unit_for(magnitude: f64) -> (f64, &'static str) {
    const UNITS: [(f64, &str); 4] = [(1e12, "T"), (1e9, "B"), (1e6, "M"), (1e3, "K")];
    UNITS
        .into_iter()
        .find(|(unit, _)| magnitude >= *unit)
        .unwrap_or((1.0, ""))
}

/// A count with three significant figures: `999`, `12.3K`, `2.95M`, `1.20B`.
pub fn compact(value: u64) -> String {
    if value < 1000 {
        return value.to_string();
    }
    // 999,500 reads `1.00M`, not `1000K`: round to three figures before picking the unit, so
    // the unit and the printed rounding cannot disagree.
    let step = 10f64.powi(value.ilog10() as i32 - 2);
    let rounded = (value as f64 / step).round() * step;
    let (unit, suffix) = unit_for(rounded);
    let scaled = rounded / unit;
    let text = if scaled < 9.995 {
        format!("{scaled:.2}")
    } else if scaled < 99.95 {
        format!("{scaled:.1}")
    } else {
        format!("{scaled:.0}")
    };
    format!("{text}{suffix}")
}

/// Clean tick values covering `min..=max`: a 1, 2 or 5 step, at most `count + 1` ticks, the
/// first at or below `min` and the last at or above `max`.
pub fn nice_ticks(min: f64, max: f64, count: usize) -> Vec<f64> {
    let (mut lo, mut hi) = if min <= max { (min, max) } else { (max, min) };
    if !lo.is_finite() || !hi.is_finite() {
        return vec![0.0, 1.0];
    }
    if hi - lo <= f64::EPSILON * hi.abs().max(1.0) {
        let pad = (hi.abs() * 0.001).max(1.0);
        if lo >= 0.0 && lo < pad {
            // Non-negative data at or near zero: a band above it, never below zero, so the
            // axis keeps a true zero and no two ticks read "0".
            hi += 2.0 * pad;
        } else {
            lo -= pad;
            hi += pad;
        }
    }
    let max_ticks = count.max(2) + 1;
    let raw = (hi - lo) / (max_ticks - 1) as f64;
    let mut magnitude = 10f64.powf(raw.log10().floor());
    loop {
        for factor in [1.0, 2.0, 5.0] {
            let step = factor * magnitude;
            let start = (lo / step).floor() * step;
            let end = (hi / step).ceil() * step;
            let steps = ((end - start) / step).round() as usize;
            if steps < max_ticks {
                return (0..=steps).map(|i| start + step * i as f64).collect();
            }
        }
        magnitude *= 10.0;
    }
}

/// Labels for value ticks: compact, with just enough decimals to tell neighbours apart, or
/// the full number when even three decimals would not. A zero tick is `0`, whatever the unit.
pub fn tick_labels(ticks: &[f64]) -> Vec<String> {
    let full = |tick: &f64| thousands(tick.round().max(0.0) as u64);
    let max = ticks.iter().fold(0.0f64, |max, tick| max.max(tick.abs()));
    if max < 1000.0 {
        return ticks.iter().map(full).collect();
    }
    let (unit, suffix) = unit_for(max);
    for decimals in 0..=3 {
        let labels: Vec<String> = ticks
            .iter()
            .map(|tick| {
                if *tick == 0.0 {
                    "0".to_owned()
                } else {
                    format!("{:.*}{suffix}", decimals, tick / unit)
                }
            })
            .collect();
        let distinct = labels
            .iter()
            .enumerate()
            .all(|(i, label)| labels[..i].iter().all(|other| other != label));
        if distinct {
            return labels;
        }
    }
    ticks.iter().map(full).collect()
}

/// Ticks like [`nice_ticks`], a whole number apart at least: what an axis of whole things
/// (peers, log lines, GiB) draws, so no gridline sits at a 0.5 that its label rounds away.
pub fn whole_ticks(lo: f64, hi: f64) -> Vec<f64> {
    let ticks = nice_ticks(lo, hi, 3);
    let step = match ticks.as_slice() {
        [first, second, ..] => second - first,
        _ => 1.0,
    };
    if step >= 1.0 || !lo.is_finite() || !hi.is_finite() {
        return ticks;
    }
    let start = lo.min(hi).floor();
    let end = lo.max(hi).ceil().max(start + 1.0);
    let steps = (end - start).round() as usize;
    (0..=steps).map(|i| start + i as f64).collect()
}

/// Tick labels in `unit` (`1e6` for MB/s), with `suffix` after every tick but zero and the
/// fewest decimals that keep neighbours apart (a 0.5 step gets one).
fn scaled_labels(ticks: &[f64], unit: f64, suffix: &str) -> Vec<String> {
    let step = match ticks {
        [first, second, ..] => (second - first) / unit,
        _ => 1.0,
    };
    let decimals = if step >= 0.95 {
        0
    } else if step >= 0.095 {
        1
    } else {
        2
    };
    ticks
        .iter()
        .map(|tick| {
            if *tick == 0.0 {
                "0".to_owned()
            } else {
                format!("{:.*}{suffix}", decimals, tick / unit)
            }
        })
        .collect()
}

const KIB: f64 = 1024.0;
const MIB: f64 = 1024.0 * KIB;
const GIB: f64 = 1024.0 * MIB;

/// The decimal unit of a transfer rate: `(1e6, " MB/s")` for 45,000,000 bytes per second.
fn rate_unit(magnitude: f64) -> (f64, &'static str) {
    const UNITS: [(f64, &str); 3] = [(1e9, " GB/s"), (1e6, " MB/s"), (1e3, " kB/s")];
    UNITS
        .into_iter()
        .find(|(unit, _)| magnitude >= *unit)
        .unwrap_or((1.0, " B/s"))
}

/// What a chart's values measure: how its axis, end label, tooltip, table and summary write
/// them. A chart of counts, the default, writes them as the dashboard's first charts do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Unit {
    /// A count: `12.3K` on the axis and the end label, `12,345` in full.
    #[default]
    Count,
    /// Logical CPUs kept busy: `2.4` on the axis and the end label, `2.4 cores` in full.
    Cores,
    /// Bytes of memory in binary units, as the OS tools count them: ticks on whole GiB (whole
    /// MiB below 1 GiB), so the axis reads `5 GiB`, `10 GiB`; `6.1 GiB` at the end and in full.
    Memory,
    /// Bytes per second in decimal units, like the other disk figures: `45 MB/s` on the axis
    /// and the end label, `45.0 MB/s` in full.
    BytesPerSec,
    /// Milliseconds: `1.5` or `1,234` on the axis, `1.42 ms` or `1,234 ms` in full.
    Ms,
}

impl Unit {
    /// The y axis's ticks around `lo..=hi`: at most four, the first at or below `lo` and the
    /// last at or above `hi`.
    pub fn ticks(self, lo: f64, hi: f64) -> Vec<f64> {
        match self {
            Unit::Count => whole_ticks(lo, hi),
            Unit::Cores | Unit::BytesPerSec | Unit::Ms => nice_ticks(lo, hi, 3),
            Unit::Memory => {
                let unit = if lo.abs().max(hi.abs()) >= GIB {
                    GIB
                } else {
                    MIB
                };
                whole_ticks(lo / unit, hi / unit)
                    .into_iter()
                    .map(|tick| tick * unit)
                    .collect()
            }
        }
    }

    /// The labels of [`Unit::ticks`]. A zero tick is `0`, whatever the unit.
    pub fn tick_labels(self, ticks: &[f64]) -> Vec<String> {
        let max = ticks.iter().fold(0.0f64, |max, tick| max.max(tick.abs()));
        match self {
            Unit::Count => tick_labels(ticks),
            Unit::Cores | Unit::Ms => scaled_labels(ticks, 1.0, ""),
            Unit::Memory if max >= GIB => scaled_labels(ticks, GIB, " GiB"),
            Unit::Memory => scaled_labels(ticks, MIB, " MiB"),
            Unit::BytesPerSec => {
                let (unit, suffix) = rate_unit(max);
                scaled_labels(ticks, unit, suffix)
            }
        }
    }

    /// A value as the direct label at a line's end: `12.3K`, `2.4`, `6.1 GiB`, `45 MB/s`.
    pub fn short(self, value: f64) -> String {
        let value = if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        };
        match self {
            Unit::Count => compact(value.round() as u64),
            Unit::Cores => cores_number(value),
            Unit::Ms => ms_text(value),
            Unit::Memory => mem_bytes(value.round() as u64),
            Unit::BytesPerSec => {
                let (unit, suffix) = rate_unit(value);
                let scaled = value / unit;
                if scaled < 9.95 && unit > 1.0 {
                    format!("{scaled:.1}{suffix}")
                } else {
                    format!("{scaled:.0}{suffix}")
                }
            }
        }
    }

    /// A value in full, for the tooltip, the table and the summary: `12,345`, `2.4 cores`,
    /// `6.1 GiB`, `45.0 MB/s`. A non-finite value is a cell without a reading (a metric before
    /// its first snapshot, a gap in the line): `—`.
    pub fn full(self, value: f64) -> String {
        if !value.is_finite() {
            return "—".to_owned();
        }
        let value = value.max(0.0);
        match self {
            Unit::Count => thousands(value.round() as u64),
            Unit::Cores => cores(value),
            Unit::Memory => mem_bytes(value.round() as u64),
            Unit::BytesPerSec => byte_rate(value),
            Unit::Ms => format!("{} ms", ms_text(value)),
        }
    }
}

/// A count of ms: to 0.01 below 100, whole with separators from there.
fn ms_text(value: f64) -> String {
    if value < 100.0 {
        format!("{value:.2}")
    } else {
        // Cast: not negative here, and `as` saturates.
        thousands(value.round() as u64)
    }
}

/// The index of the last finite value: a line's end, before any gap at its end.
pub fn last_finite(values: &[f64]) -> Option<usize> {
    values.iter().rposition(|value| value.is_finite())
}

/// A linear map from a data domain to a drawing range.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scale {
    domain: (f64, f64),
    range: (f64, f64),
}

pub fn scale(domain: (f64, f64), range: (f64, f64)) -> Scale {
    Scale { domain, range }
}

impl Scale {
    pub fn apply(&self, value: f64) -> f64 {
        let (d0, d1) = self.domain;
        let (r0, r1) = self.range;
        if (d1 - d0).abs() <= f64::EPSILON {
            return (r0 + r1) / 2.0;
        }
        r0 + (value - d0) / (d1 - d0) * (r1 - r0)
    }
}

/// Whether a point can be drawn: a non-finite coordinate is a gap in the line.
fn drawable((x, y): &(f64, f64)) -> bool {
    x.is_finite() && y.is_finite()
}

/// An SVG path through the points, one decimal per coordinate: `M64.0,190.0 L80.5,120.2`. A
/// point that cannot be drawn is a gap: the path starts a new subpath after it.
pub fn line_path(points: &[(f64, f64)]) -> String {
    let mut d = String::with_capacity(points.len() * 14);
    let mut drawing = false;
    for point in points {
        if !drawable(point) {
            drawing = false;
            continue;
        }
        if !d.is_empty() {
            d.push(' ');
        }
        let (x, y) = point;
        let _ = write!(d, "{}{x:.1},{y:.1}", if drawing { 'L' } else { 'M' });
        drawing = true;
    }
    d
}

/// The line closed down to `baseline`, for an area wash: each run between gaps closed on its
/// own.
pub fn area_path(points: &[(f64, f64)], baseline: f64) -> String {
    let mut d = String::new();
    for run in points.split(|point| !drawable(point)) {
        let (Some(first), Some(last)) = (run.first(), run.last()) else {
            continue;
        };
        if !d.is_empty() {
            d.push(' ');
        }
        d.push_str(&line_path(run));
        let _ = write!(
            d,
            " L{:.1},{baseline:.1} L{:.1},{baseline:.1} Z",
            last.0, first.0
        );
    }
    d
}

/// The index of the value in the sorted `xs` closest to `x`; 0 when empty.
pub fn nearest_index(xs: &[f64], x: f64) -> usize {
    if xs.is_empty() {
        return 0;
    }
    let after = xs.partition_point(|&v| v < x);
    if after == 0 {
        return 0;
    }
    if after >= xs.len() {
        return xs.len() - 1;
    }
    if x - xs[after - 1] <= xs[after] - x {
        after - 1
    } else {
        after
    }
}

/// Indices that pick at most `max_rows` of `len` items evenly, first and last included.
pub fn downsample_indices(len: usize, max_rows: usize) -> Vec<usize> {
    if len <= max_rows {
        return (0..len).collect();
    }
    match max_rows {
        0 => Vec::new(),
        1 => vec![len - 1],
        _ => (0..max_rows)
            .map(|i| i * (len - 1) / (max_rows - 1))
            .collect(),
    }
}

/// At most `max_rows` of the items, picked evenly, first and last included.
pub fn downsample<T: Copy>(items: &[T], max_rows: usize) -> Vec<T> {
    downsample_indices(items.len(), max_rows)
        .into_iter()
        .map(|index| items[index])
        .collect()
}

fn epoch_secs(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Seconds into the day at `time` in a zone `tz_offset_min` minutes behind UTC (the
/// `Date.getTimezoneOffset()` convention; 0 is UTC).
fn day_seconds(time: SystemTime, tz_offset_min: i32) -> u64 {
    let local = epoch_secs(time) - i64::from(tz_offset_min) * 60;
    local.rem_euclid(86_400) as u64
}

/// `18:35` at `time`, in the zone `tz_offset_min` minutes behind UTC.
pub fn hhmm(time: SystemTime, tz_offset_min: i32) -> String {
    let secs = day_seconds(time, tz_offset_min);
    format!("{:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

/// `18:35:01` at `time`, in the zone `tz_offset_min` minutes behind UTC.
pub fn hhmmss(time: SystemTime, tz_offset_min: i32) -> String {
    let secs = day_seconds(time, tz_offset_min);
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// The local day `time` falls on, as days since 1 Jan 1970, in the zone `tz_offset_min`
/// minutes behind UTC: two instants are on one day when their days are equal.
pub fn local_day(time: SystemTime, tz_offset_min: i32) -> i64 {
    (epoch_secs(time) - i64::from(tz_offset_min) * 60).div_euclid(86_400)
}

/// A sample's time in a chart's tooltip, table and summary: `03:10:00` on the local day
/// `today` ([`local_day`]), else `9 Dec, 03:10:00`, so a point from days ago in the All range
/// does not read as today's. In the zone `tz_offset_min` minutes behind UTC, the one in force
/// at `time`.
pub fn sample_time(time: SystemTime, today: i64, tz_offset_min: i32) -> String {
    let clock = hhmmss(time, tz_offset_min);
    if local_day(time, tz_offset_min) == today {
        clock
    } else {
        format!("{}, {clock}", day_month(time, tz_offset_min))
    }
}

/// The browser's zone at `time`, as minutes behind UTC (the `Date.getTimezoneOffset()`
/// convention), for [`hhmm`] and [`hhmmss`]. Per instant, so a label follows the
/// daylight-saving rule in force at its own time, not at the time the chart was built.
pub fn tz_offset_min_at(time: SystemTime) -> i32 {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_millis() as f64);
    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(millis)).get_timezone_offset() as i32
}

/// Tick times for the x axis: at most four on a clean step (15 s up to 52 weeks, so the All
/// range's two years of stored history get some too), aligned to the local midnight of the
/// zone `tz_offset_min` minutes behind UTC, inside `start..=end`. The flag says whether the
/// labels need seconds to differ.
pub fn time_ticks(
    start: SystemTime,
    end: SystemTime,
    tz_offset_min: i32,
) -> (Vec<SystemTime>, bool) {
    const DAY: i64 = 86_400;
    // Each step at most four times the one before, so a span too long for four ticks of one
    // holds a tick of the next.
    const STEPS: [i64; 21] = [
        15,
        30,
        60,
        120,
        300,
        600,
        900,
        1800,
        3600,
        7200,
        14_400,
        21_600,
        43_200,
        DAY,
        2 * DAY,
        7 * DAY,
        14 * DAY,
        28 * DAY,
        91 * DAY,
        182 * DAY,
        364 * DAY,
    ];
    let shift = i64::from(tz_offset_min) * 60;
    let (lo, hi) = (epoch_secs(start) - shift, epoch_secs(end) - shift);
    for step in STEPS {
        let first = lo + (step - lo.rem_euclid(step)) % step;
        if first > hi {
            // No clean time of this step inside the span, so none of a larger step either.
            break;
        }
        let count = (hi - first) / step + 1;
        if count <= 4 {
            let ticks = (0..count)
                .map(|i| {
                    let secs = (first + i * step + shift).max(0) as u64;
                    UNIX_EPOCH + Duration::from_secs(secs)
                })
                .collect();
            return (ticks, step < 60);
        }
    }
    (Vec::new(), false)
}

/// Tick heights for the x axis: the whole heights inside `first..=last` on the smallest 1, 2 or
/// 5 × 10^k step that leaves at most four, as [`time_ticks`] has. Where that step leaves one,
/// the step before it does instead, so the axis keeps a scale: it leaves five, since a span
/// holding one multiple of a 5 × 10^k step is under 10^(k+1), five 2 × 10^k steps at most.
pub fn height_ticks(first: f64, last: f64) -> Vec<f64> {
    // At most five per step, so a step far too small for the span costs nothing.
    let on = |step: f64| -> Vec<f64> {
        std::iter::successors(Some((first / step).ceil() * step), |tick| Some(tick + step))
            .take_while(|tick| *tick <= last)
            .take(5)
            .collect()
    };
    let mut before = None;
    // Heights are below 2^32, so a step of 10^10 leaves at most one.
    for step in (0..=10).flat_map(|k| [1.0, 2.0, 5.0].map(|factor| factor * 10f64.powi(k))) {
        let ticks = on(step);
        if ticks.len() <= 4 {
            return match before {
                Some(before) if ticks.len() == 1 => on(before),
                _ => ticks,
            };
        }
        before = Some(step);
    }
    Vec::new()
}

/// `about 2 h left`, `about 12 min left`, `under a minute left`.
pub fn eta_text(eta: Duration) -> String {
    if eta < Duration::from_secs(60) {
        "under a minute left".to_owned()
    } else {
        format!("about {} left", rough_duration(eta))
    }
}

/// An uptime: `45 s`, `12 min`, `3 h 5 min`, `2 d 4 h`.
pub fn uptime_text(uptime: Duration) -> String {
    let secs = uptime.as_secs();
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        3600..86_400 => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
        _ => format!("{} d {} h", secs / 86_400, secs % 86_400 / 3600),
    }
}

/// A delta with its sign and thousands separators: `+1,240`, `-3`, `0`.
pub fn signed(delta: i64) -> String {
    let magnitude = thousands(delta.unsigned_abs());
    match delta {
        0 => magnitude,
        d if d > 0 => format!("+{magnitude}"),
        _ => format!("-{magnitude}"),
    }
}

/// A transfer rate in decimal units with one decimal: `1.2 MB/s`, `512 bytes/s`. A negative
/// or non-finite rate reads as nothing moving.
pub fn byte_rate(bytes_per_sec: f64) -> String {
    let rounded = if bytes_per_sec.is_finite() && bytes_per_sec > 0.0 {
        bytes_per_sec.round() as u64
    } else {
        0
    };
    format!("{}/s", bytes(rounded))
}

/// A size delta with its sign: `+1.1 GB`, `-3.0 MB`, `0 bytes`.
pub fn signed_bytes(delta: i64) -> String {
    let magnitude = bytes(delta.unsigned_abs());
    match delta {
        0 => magnitude,
        d if d > 0 => format!("+{magnitude}"),
        _ => format!("-{magnitude}"),
    }
}

/// The sync hero's figure: a progress fraction with one decimal, rounded down so `99.99 %`
/// never reads `100.0 %` before the tip. Kept apart from [`crate::format::percent`] (two
/// decimals, rounded to nearest) for that floor.
pub fn percent_1(fraction: f64) -> String {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let tenths = (fraction * 1000.0 + 1e-6).floor() / 10.0;
    format!("{tenths:.1} %")
}

/// The words of the sync hero's line for a phase other than running.
pub fn phase_note(phase: &Phase) -> Option<&'static str> {
    match phase {
        Phase::Running => None,
        Phase::Starting => Some("zebrad is starting"),
        Phase::Stopping => Some("zebrad is stopping"),
        Phase::Stopped => Some("zebrad is stopped"),
        Phase::Backoff { .. } => Some("zebrad is restarting"),
        Phase::Failed { .. } => Some("zebrad failed"),
    }
}

/// The note of a phase after which zebrad answers only once the user starts it: stopping,
/// stopped or failed (not [`Phase::is_active`]). A card with no data yet says it, not that it
/// waits for an answer that will not come; `None` while zebrad starts, runs or waits to
/// restart.
pub fn idle_note(phase: &Phase) -> Option<&'static str> {
    if phase.is_active() {
        None
    } else {
        phase_note(phase)
    }
}

/// What the sync hero shows.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncSummary {
    /// The hero number: `94.6 %`, `100 %`, or `—` without data.
    pub figure: String,
    /// The line under the meter.
    pub line: String,
    /// The meter's fill, 0 to 1.
    pub fraction: f64,
    /// Synced: the line gets a check icon.
    pub at_tip: bool,
    /// No data yet: the line is muted.
    pub waiting: bool,
}

/// The sync hero's texts from the newest sample, the range's rate and ETA, and the phase.
pub fn sync_summary(
    latest: Option<&Sample>,
    rate: Option<f64>,
    eta: Option<Duration>,
    note: Option<&str>,
) -> SyncSummary {
    let Some(sample) = latest else {
        // A phase note says why there is nothing: zebrad is not running, not slow to answer.
        return SyncSummary {
            figure: "—".to_owned(),
            line: note.map_or_else(|| "Waiting for zebrad's RPC…".to_owned(), str::to_owned),
            fraction: 0.0,
            at_tip: false,
            waiting: true,
        };
    };
    let mut parts = Vec::with_capacity(4);
    let (figure, fraction) = if sample.at_tip() {
        parts.push(format!(
            "At the chain tip · height {}",
            thousands(sample.height)
        ));
        ("100 %".to_owned(), 1.0)
    } else {
        parts.push(format!(
            "{} of {} blocks",
            thousands(sample.height),
            thousands(sample.estimated_height)
        ));
        match rate {
            // A phase note means zebrad is not running: nothing is being estimated.
            None if note.is_some() => {}
            None => parts.push("estimating…".to_owned()),
            Some(rate) => {
                parts.push(format!("{} blocks/min", rate_text(rate)));
                parts.push(match eta {
                    Some(eta) => eta_text(eta),
                    None => "not catching up".to_owned(),
                });
            }
        }
        (
            percent_1(sample.verification_progress),
            sample.verification_progress.clamp(0.0, 1.0),
        )
    };
    if let Some(note) = note {
        parts.push(note.to_owned());
    }
    SyncSummary {
        figure,
        line: parts.join(" · "),
        fraction,
        at_tip: sample.at_tip(),
        waiting: false,
    }
}

/// The paths of a sparkline over `values`: the whole line, its last segment, and the end point.
/// `None` with fewer than two values.
pub fn spark_paths(values: &[f64]) -> Option<(String, String, (f64, f64))> {
    if values.len() < 2 {
        return None;
    }
    const PAD: f64 = 3.0;
    let (lo, hi) = values
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(*v), hi.max(*v))
        });
    if !lo.is_finite() || !hi.is_finite() {
        return None;
    }
    let x = scale((0.0, (values.len() - 1) as f64), (PAD, SPARK_W - PAD));
    let y = scale((lo, hi), (SPARK_H - PAD, PAD));
    let points: Vec<(f64, f64)> = values
        .iter()
        .enumerate()
        .map(|(i, v)| (x.apply(i as f64), y.apply(*v)))
        .collect();
    let last = points[points.len() - 1];
    Some((
        line_path(&points),
        line_path(&points[points.len() - 2..]),
        last,
    ))
}

/// One line of a chart.
#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    pub name: String,
    /// The CSS class that sets `--series`: `chart-series-1` to `chart-series-8` (a node's, by
    /// [`node_class`]), [`ZEAL_CLASS`] or `chart-series-muted`.
    pub class: &'static str,
    pub values: Vec<f64>,
}

/// The series classes of a network's nodes, in the order of its node list. The first three are
/// the Dashboard's; one per node Zeal can run, so no two nodes of a network share a colour.
pub const NODE_CLASSES: [&str; MAX_NODES] = [
    "chart-series-1",
    "chart-series-2",
    "chart-series-3",
    "chart-series-4",
    "chart-series-5",
    "chart-series-6",
    "chart-series-7",
    "chart-series-8",
];

/// Zeal's own line beside its nodes': muted and dashed.
pub const ZEAL_CLASS: &str = "chart-series-zeal";

/// The class of the node at `position` in its network's node list: its colour in every chart
/// and table of the network.
pub fn node_class(position: usize) -> &'static str {
    NODE_CLASSES[position % NODE_CLASSES.len()]
}

/// A line's points as dots in one path: a zero-length segment at each `(x, y)`, which the round
/// cap of `.chart-dots` draws as a dot. A point that cannot be drawn is left out.
pub fn dot_path(xs: &[f64], ys: &[f64]) -> String {
    let mut d = String::with_capacity(xs.len() * 16);
    for (x, y) in xs.iter().zip(ys).filter(|(x, y)| drawable(&(**x, **y))) {
        let _ = write!(d, "M{x:.1},{y:.1}h0");
    }
    d
}

/// How a chart's y axis spans its values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum YAxis {
    /// Around the values (heights).
    #[default]
    Around,
    /// From zero (counts).
    FromZero,
    /// On a log scale, its ticks at 1, 2 and 5 of each decade. A value at or below zero is not
    /// drawn.
    Log,
}

/// A log axis's ticks around `lo..=hi`, both above zero: 1, 2 and 5 of each decade, from the
/// last at or below `lo` to the first at or above `hi`; past 7 of them, only the 1s, of every
/// decade or of every few, at most 9.
pub fn log_ticks(lo: f64, hi: f64) -> Vec<f64> {
    // 10^d as an exact quotient below 1, so 0.05 is 5 / 100 and prints as `0.05`.
    let tick = |m: f64, d: i32| {
        if d >= 0 {
            m * 10f64.powi(d)
        } else {
            m / 10f64.powi(-d)
        }
    };
    // The logs of finite values above zero lie within ±400, so the casts are exact.
    let (first, last) = (lo.log10().floor() as i32, hi.log10().ceil() as i32);
    let all: Vec<f64> = (first..=last)
        .flat_map(|d| [1.0, 2.0, 5.0].map(|m| tick(m, d)))
        .collect();
    let start = all.iter().rposition(|t| *t <= lo).unwrap_or(0);
    let end = all.iter().position(|t| *t >= hi).unwrap_or(all.len() - 1);
    let end = end.max(start + 1).min(all.len() - 1);
    if end - start < 7 {
        return all[start..=end].to_vec();
    }
    let step = (last - first + 7) / 8;
    let last = first + step * ((last - first + step - 1) / step);
    (first..=last)
        .step_by(usize::try_from(step).unwrap_or(1))
        .map(|d| tick(1.0, d))
        .collect()
}

/// A log tick's label: a count or ms as `0.05`, `20`, `5K`; any other unit as its end label
/// writes it.
fn log_label(unit: Unit, tick: f64) -> String {
    match unit {
        Unit::Count | Unit::Ms if tick < 1000.0 => tick.to_string(),
        Unit::Count | Unit::Ms => {
            let (scale, suffix) = unit_for(tick);
            format!("{}{suffix}", tick / scale)
        }
        _ => unit.short(tick),
    }
}

/// A line of a chart of samples, for the tests: its name, class and the field it reads.
#[cfg(test)]
pub type SampleLine = (&'static str, &'static str, fn(&Sample) -> u64);

/// What a chart's x values are: Unix seconds or block heights.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum XKind {
    #[default]
    Time,
    Height,
}

impl XKind {
    /// An x value in the tooltip, the table and the summary: a time as [`sample_time`] writes
    /// it for the local day `today`, in the zone `tz_at` gives at it, or a height in full.
    pub fn text(self, x: f64, today: i64, tz_at: impl Fn(SystemTime) -> i32) -> String {
        match self {
            XKind::Time => {
                let time = time_of(x).unwrap_or(UNIX_EPOCH);
                sample_time(time, today, tz_at(time))
            }
            // Heights are whole numbers below 2^32, exact in an f64; `as` saturates the rest.
            XKind::Height => thousands(x.round().max(0.0) as u64),
        }
    }
}

/// What a chart plots: its x values, ascending, and one value per series per x.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChartData {
    pub x_kind: XKind,
    pub xs: Vec<f64>,
    pub series: Vec<Series>,
}

impl ChartData {
    /// The window's samples as series, one per `(name, class, field)`, each field read from a
    /// sample by its function.
    #[cfg(test)]
    pub fn from_samples(samples: &[Sample], fields: &[SampleLine]) -> Self {
        let secs = |at: SystemTime| at.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        ChartData {
            x_kind: XKind::Time,
            xs: samples.iter().map(|s| secs(s.at)).collect(),
            series: fields
                .iter()
                .map(|&(name, class, field)| Series {
                    name: name.to_owned(),
                    class,
                    // The tests' counts are far below 2^53, exact in an f64.
                    values: samples.iter().map(|s| field(s) as f64).collect(),
                })
                .collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.xs.len()
    }

    /// The sum of the lines at `index`, for the tooltip's total of two lines of one quantity
    /// (peers by direction, bytes read and written). It is non-finite, so a dash, unless every
    /// line has a reading there: at a gap nothing was measured, which is not 0.
    pub fn total_at(&self, index: usize) -> f64 {
        self.series
            .iter()
            .map(|s| s.values.get(index).copied().unwrap_or(f64::NAN))
            .sum()
    }

    /// The chart without the lines named in `hidden`, those its legend hides; with `keep`,
    /// they keep their places without a value, so a chart of pairs keeps its pairs.
    pub fn without(&self, hidden: &[String], keep: bool) -> ChartData {
        let hide = |mut s: Series| {
            if hidden.contains(&s.name) {
                s.values.fill(f64::NAN);
            }
            s
        };
        ChartData {
            x_kind: self.x_kind,
            xs: self.xs.clone(),
            series: (self.series.iter())
                .filter(|s| keep || !hidden.contains(&s.name))
                .cloned()
                .map(hide)
                .collect(),
        }
    }
}

/// Everything the chart view draws, in `viewBox` units.
#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    /// The `viewBox` width the coordinates assume.
    pub width: f64,
    /// The x of every sample.
    pub xs: Vec<f64>,
    /// The y of every sample, per series.
    pub ys: Vec<Vec<f64>>,
    /// One path per series.
    pub lines: Vec<String>,
    /// The first series closed down to the baseline.
    pub area: String,
    /// `(y, label)` per horizontal gridline.
    pub y_ticks: Vec<(f64, String)>,
    /// `(x, label)` per x-axis label.
    pub x_ticks: Vec<(f64, String)>,
    /// Where each series ends: its last value drawn, `None` for a series with none. A gap at
    /// the end of a line ends it before the last sample.
    pub ends: Vec<Option<usize>>,
    /// The series the direct end label belongs to: the one that ends highest (the first of
    /// equals), so two lines get one label and it sits on the upper one.
    pub end_label_series: usize,
    /// The direct label at that series' end.
    pub end_label: String,
}

/// Lays out `data` for a plot `width` units wide; `None` with fewer than two samples, or
/// without a value to draw. The y domain has `unit`'s ticks around the values, from zero by
/// [`YAxis::FromZero`], or [`log_ticks`] around those above zero by [`YAxis::Log`]; a value
/// not drawn is a gap. `tz_at` is the zone offset (minutes behind UTC) at an instant, so each
/// time label reads in its own instant's zone across a daylight-saving switch. A chart by
/// height has its ticks on whole heights, by [`height_ticks`].
pub fn geometry(
    data: &ChartData,
    y_axis: YAxis,
    unit: Unit,
    tz_at: impl Fn(SystemTime) -> i32,
    width: f64,
) -> Option<Geometry> {
    let width = if width.is_finite() && width >= MIN_VIEW_W {
        width
    } else {
        VIEW_W
    };
    let n = data.len();
    let (first, last) = (*data.xs.first()?, *data.xs.last()?);
    let span = last - first;
    if n < 2 || data.series.is_empty() || !span.is_finite() || span <= 0.0 {
        return None;
    }
    let x = scale((first, last), (PAD_L, width - PAD_R));
    let xs: Vec<f64> = data.xs.iter().map(|at| x.apply(*at)).collect();

    let log = y_axis == YAxis::Log;
    // Where a value sits on the axis: its log on a log axis, where one at or below zero has none.
    let at = |value: f64| match (log, value > 0.0) {
        (false, _) => value,
        (true, true) => value.log10(),
        (true, false) => f64::NAN,
    };
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for value in data.series.iter().flat_map(|s| s.values.iter()) {
        if !log || at(*value).is_finite() {
            lo = lo.min(*value);
            hi = hi.max(*value);
        }
    }
    if y_axis == YAxis::FromZero {
        lo = lo.min(0.0);
    }
    if !lo.is_finite() || !hi.is_finite() {
        return None;
    }
    let (ticks, labels) = if log {
        let ticks = log_ticks(lo, hi);
        let labels = ticks.iter().map(|tick| log_label(unit, *tick)).collect();
        (ticks, labels)
    } else {
        let ticks = unit.ticks(lo, hi);
        let labels = unit.tick_labels(&ticks);
        (ticks, labels)
    };
    let baseline = VIEW_H - PAD_B;
    let y = scale(
        (at(ticks[0]), at(ticks[ticks.len() - 1])),
        (baseline, PAD_T),
    );
    let y_ticks = ticks
        .iter()
        .zip(labels)
        .map(|(tick, label)| (y.apply(at(*tick)), label))
        .collect();
    let x_ticks = match data.x_kind {
        XKind::Height => height_ticks(first, last)
            .into_iter()
            .map(|tick| (x.apply(tick), XKind::Height.text(tick, 0, &tz_at)))
            .collect(),
        XKind::Time => {
            let (first, last) = (time_of(first)?, time_of(last)?);
            // Ticks align to the newest sample's zone; each label then reads in its own.
            let align = tz_at(last);
            let (times, with_seconds) = time_ticks(first, last, align);
            // A chart across a midnight names its days: a tick on a midnight reads as its
            // date. That midnight is the aligning zone's, so a day tick keeps its date across
            // a daylight-saving switch, where its own zone's clock reads 23:00 or 01:00. Over
            // more than a year, where a date can recur, the ticks read as month and year.
            let days = local_day(first, tz_at(first)) != local_day(last, align);
            let years = span > 365.0 * 86_400.0;
            times
                .iter()
                .map(|time| {
                    let tz = tz_at(*time);
                    let label = if days && day_seconds(*time, align) == 0 {
                        if years {
                            month_year(*time, align)
                        } else {
                            day_month(*time, align)
                        }
                    } else if with_seconds {
                        hhmmss(*time, tz)
                    } else {
                        hhmm(*time, tz)
                    };
                    // Tick times are whole seconds below 2^53, exact in an f64.
                    (x.apply(epoch_secs(*time) as f64), label)
                })
                .collect()
        }
    };

    let ys: Vec<Vec<f64>> = data
        .series
        .iter()
        .map(|s| s.values.iter().map(|v| y.apply(at(*v))).collect())
        .collect();
    let points = |series: &[f64]| -> Vec<(f64, f64)> {
        xs.iter().copied().zip(series.iter().copied()).collect()
    };
    let lines = ys.iter().map(|series| line_path(&points(series))).collect();
    let area = area_path(&points(&ys[0]), baseline);
    let ends: Vec<Option<usize>> = ys
        .iter()
        .map(|ys| last_finite(&ys[..ys.len().min(n)]))
        .collect();
    let (end_label_series, end_value) = data
        .series
        .iter()
        .zip(&ends)
        .enumerate()
        .filter_map(|(index, (s, end))| Some((index, s.values[(*end)?])))
        .fold(
            None,
            |best: Option<(usize, f64)>, (index, value)| match best {
                Some((_, top)) if top >= value => best,
                _ => Some((index, value)),
            },
        )?;
    Some(Geometry {
        width,
        xs,
        ys,
        lines,
        area,
        y_ticks,
        x_ticks,
        ends,
        end_label_series,
        end_label: unit.short(end_value),
    })
}

/// The chart in one sentence, for its `aria-label`: each series' latest value is its last
/// finite one, in `unit`. Its x values are as [`XKind::text`] writes them for the local day
/// `today`; `tz_at` is as for [`geometry`].
pub fn summary(
    title: &str,
    data: &ChartData,
    unit: Unit,
    today: i64,
    tz_at: impl Fn(SystemTime) -> i32,
) -> String {
    let n = data.len();
    let (Some(first), Some(last)) = (data.xs.first(), data.xs.last()) else {
        return format!("{title}: no samples yet");
    };
    let latest: Vec<String> = data
        .series
        .iter()
        .filter_map(|s| {
            let end = last_finite(&s.values)?;
            Some(format!("{} {}", s.name, unit.full(s.values[end])))
        })
        .collect();
    format!(
        "{title}: {n} samples from {} to {}. Latest: {}.",
        data.x_kind.text(*first, today, &tz_at),
        data.x_kind.text(*last, today, &tz_at),
        latest.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fields the charts' tests draw.
    fn height(sample: &Sample) -> u64 {
        sample.height
    }

    fn estimated(sample: &Sample) -> u64 {
        sample.estimated_height
    }

    fn behind(sample: &Sample) -> u64 {
        sample.remaining()
    }

    fn peer_count(sample: &Sample) -> u64 {
        u64::from(sample.peers)
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn sample(secs: u64, height: u64, peers: u32) -> Sample {
        Sample {
            at: at(secs),
            height,
            estimated_height: 3_120_000,
            peers,
            mempool_transactions: 10,
            verification_progress: height as f64 / 3_120_000.0,
        }
    }

    #[test]
    fn range_steps_and_words() {
        assert_eq!(Range::default(), Range::Hour1);
        assert_eq!(Range::Hour1.step(1), Range::Hour4);
        assert_eq!(Range::Min15.step(-1), Range::All);
        assert_eq!(Range::All.step(1), Range::Min15);
        assert_eq!(Range::Hour4.span(), Some(Duration::from_secs(14_400)));
        assert_eq!(Range::All.span(), None);
        assert_eq!(Range::Min15.label(), "15 min");
        assert_eq!(Range::Hour1.phrase(None), "in the last hour");
        assert_eq!(
            Range::Hour1.phrase(Some("9 Dec, 12:09")),
            "since 9 Dec, 12:09"
        );
        assert_eq!(
            Range::All.phrase(Some("9 Dec, 12:09")),
            "since 9 Dec, 12:09"
        );
    }

    /// M3 review: the tiles' figures from the page's own samples, which start when the page
    /// does, read "in the last 4 h" for the 4 h after each start of Zeal, while they spanned a
    /// few minutes. A figure over a range whose values start late names when they start.
    #[test]
    fn a_figure_whose_values_start_after_its_range_says_since_when() {
        let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
        let end = at(100_000);
        // Values from the range's start, or a step or two after it: the whole range.
        assert_eq!(Range::Hour4.since(Some(at(100_000 - 14_400)), end), None);
        assert_eq!(Range::Hour4.since(Some(at(100_000 - 14_370)), end), None);
        // Values from 5 minutes ago: since then.
        assert_eq!(
            Range::Hour4.since(Some(at(100_000 - 300)), end),
            Some(at(100_000 - 300))
        );
        assert_eq!(
            Range::Min15.since(Some(at(100_000 - 300)), end),
            Some(at(100_000 - 300))
        );
        // All always names its start; nothing has none.
        assert_eq!(Range::All.since(Some(at(5)), end), Some(at(5)));
        assert_eq!(Range::Hour1.since(None, end), None);
    }

    #[test]
    fn compact_numbers() {
        assert_eq!(compact(0), "0");
        assert_eq!(compact(999), "999");
        assert_eq!(compact(1000), "1.00K");
        assert_eq!(compact(12_345), "12.3K");
        assert_eq!(compact(999_499), "999K");
        // The rounding boundary: `{:.0}` of 999.5 is "1000", so the unit must move up with it.
        assert_eq!(compact(999_500), "1.00M");
        assert_eq!(compact(999_999), "1.00M");
        assert_eq!(compact(999_500_000), "1.00B");
        assert_eq!(compact(999_500_000_000), "1.00T");
        assert_eq!(compact(2_950_120), "2.95M");
        assert_eq!(compact(9_995_000), "10.0M");
        assert_eq!(compact(1_200_000_000), "1.20B");
        assert_eq!(compact(3_400_000_000_000), "3.40T");
    }

    #[test]
    fn ticks_are_clean_and_few() {
        assert_eq!(nice_ticks(0.0, 8.0, 3), vec![0.0, 5.0, 10.0]);
        assert_eq!(nice_ticks(0.0, 12.0, 3), vec![0.0, 5.0, 10.0, 15.0]);
        assert_eq!(
            nice_ticks(2_950_000.0, 2_953_000.0, 3),
            vec![2_950_000.0, 2_951_000.0, 2_952_000.0, 2_953_000.0]
        );
        assert_eq!(
            nice_ticks(2_950_000.0, 3_120_000.0, 3),
            vec![2_900_000.0, 3_000_000.0, 3_100_000.0, 3_200_000.0]
        );
        // A flat series still gets a band around it.
        let flat = nice_ticks(8.0, 8.0, 3);
        assert!(flat.len() >= 2 && flat[0] <= 8.0 && flat[flat.len() - 1] >= 8.0);
        // A flat series at zero (an inactive mempool, no peers) gets its band above zero, so
        // the baseline is a true zero and the labels are distinct.
        assert_eq!(nice_ticks(0.0, 0.0, 3), vec![0.0, 1.0, 2.0]);
        let near_zero = nice_ticks(0.5, 0.5, 3);
        assert!(near_zero[0] >= 0.0 && near_zero[near_zero.len() - 1] >= 0.5);
        assert_eq!(tick_labels(&nice_ticks(0.0, 0.0, 3)), vec!["0", "1", "2"]);
        // Reversed bounds and non-finite values do not panic.
        assert_eq!(nice_ticks(10.0, 0.0, 3), vec![0.0, 5.0, 10.0]);
        assert_eq!(nice_ticks(f64::NAN, 1.0, 3), vec![0.0, 1.0]);
        for (lo, hi) in [(0.0, 1.0), (3.0, 97.0), (1234.0, 1236.0), (0.0, 1e9)] {
            let ticks = nice_ticks(lo, hi, 3);
            assert!((2..=4).contains(&ticks.len()), "{lo}..{hi}: {ticks:?}");
            assert!(ticks[0] <= lo && ticks[ticks.len() - 1] >= hi);
        }
    }

    #[test]
    fn tick_labels_tell_neighbours_apart() {
        assert_eq!(tick_labels(&[0.0, 5.0, 10.0]), vec!["0", "5", "10"]);
        assert_eq!(
            tick_labels(&[2_900_000.0, 3_000_000.0, 3_100_000.0]),
            vec!["2.9M", "3.0M", "3.1M"]
        );
        assert_eq!(
            tick_labels(&[2_950_000.0, 2_955_000.0, 2_960_000.0]),
            vec!["2.950M", "2.955M", "2.960M"]
        );
        assert_eq!(
            tick_labels(&[3_119_990.0, 3_119_995.0, 3_120_000.0]),
            vec!["3,119,990", "3,119,995", "3,120,000"]
        );
        assert_eq!(
            tick_labels(&[0.0, 20_000.0, 40_000.0]),
            vec!["0", "20K", "40K"]
        );
        assert_eq!(
            tick_labels(&[0.0, 100_000.0, 200_000.0]),
            vec!["0", "100K", "200K"]
        );
    }

    #[test]
    fn scales_and_paths() {
        let s = scale((0.0, 10.0), (100.0, 0.0));
        assert_eq!(s.apply(0.0), 100.0);
        assert_eq!(s.apply(5.0), 50.0);
        assert_eq!(s.apply(10.0), 0.0);
        assert_eq!(scale((3.0, 3.0), (0.0, 10.0)).apply(3.0), 5.0);
        assert_eq!(line_path(&[]), "");
        assert_eq!(
            line_path(&[(64.0, 190.0), (80.54, 120.25), (97.0, 14.0)]),
            "M64.0,190.0 L80.5,120.2 L97.0,14.0"
        );
        assert_eq!(
            area_path(&[(64.0, 190.0), (97.0, 14.0)], 190.0),
            "M64.0,190.0 L97.0,14.0 L97.0,190.0 L64.0,190.0 Z"
        );
        assert_eq!(area_path(&[], 190.0), "");
    }

    #[test]
    fn nearest_and_downsample() {
        let xs = [0.0, 10.0, 20.0, 30.0];
        assert_eq!(nearest_index(&xs, -5.0), 0);
        assert_eq!(nearest_index(&xs, 4.9), 0);
        assert_eq!(nearest_index(&xs, 5.0), 0, "ties go to the earlier sample");
        assert_eq!(nearest_index(&xs, 5.1), 1);
        assert_eq!(nearest_index(&xs, 26.0), 3);
        assert_eq!(nearest_index(&xs, 99.0), 3);
        assert_eq!(nearest_index(&[], 1.0), 0);

        assert_eq!(downsample_indices(3, 60), vec![0, 1, 2]);
        assert_eq!(downsample_indices(5, 3), vec![0, 2, 4]);
        assert_eq!(downsample_indices(5, 1), vec![4]);
        assert_eq!(downsample_indices(5, 0), Vec::<usize>::new());
        let picked = downsample_indices(2880, MAX_POINTS);
        assert_eq!(picked.len(), MAX_POINTS);
        assert_eq!((picked[0], picked[MAX_POINTS - 1]), (0, 2879));
        assert!(picked.windows(2).all(|w| w[0] < w[1]));
        let values: Vec<u64> = (0..100).collect();
        assert_eq!(downsample(&values, 5), vec![0, 24, 49, 74, 99]);
    }

    #[test]
    fn clock_text() {
        let time = at(1_000_000_000); // 2001-09-09 01:46:40 UTC
        assert_eq!(hhmm(time, 0), "01:46");
        assert_eq!(hhmmss(time, 0), "01:46:40");
        assert_eq!(hhmm(time, 300), "20:46", "UTC-5 is the evening before");
        assert_eq!(hhmm(time, -330), "07:16", "UTC+5:30");
    }

    #[test]
    fn time_ticks_pick_a_clean_step() {
        let start = at(1_000_000_000 + 25); // 01:47:05
        let (ticks, with_seconds) = time_ticks(start, start + Duration::from_secs(14 * 60), 0);
        assert!(!with_seconds);
        assert_eq!(
            ticks.iter().map(|t| hhmm(*t, 0)).collect::<Vec<_>>(),
            vec!["01:50", "01:55", "02:00"]
        );
        // One hour of data: 15-minute ticks.
        let (ticks, _) = time_ticks(start, start + Duration::from_secs(3600), 0);
        assert_eq!(
            ticks.iter().map(|t| hhmm(*t, 0)).collect::<Vec<_>>(),
            vec!["02:00", "02:15", "02:30", "02:45"]
        );
        // The first seconds: 15 s ticks with seconds in the labels.
        let (ticks, with_seconds) = time_ticks(start, start + Duration::from_secs(40), 0);
        assert!(with_seconds);
        assert_eq!(
            ticks.iter().map(|t| hhmmss(*t, 0)).collect::<Vec<_>>(),
            vec!["01:47:15", "01:47:30", "01:47:45"]
        );
        // Shorter than the smallest step with no clean time inside: no ticks.
        let (ticks, _) = time_ticks(start, start + Duration::from_secs(3), 0);
        assert!(ticks.is_empty());
        // Hour ticks align to the local hour in a half-hour zone.
        let (ticks, _) = time_ticks(start, start + Duration::from_secs(4 * 3600), -330);
        assert_eq!(hhmm(ticks[0], -330), "08:00");
        assert!(ticks.len() <= 4);
    }

    #[test]
    fn durations_and_numbers() {
        assert_eq!(eta_text(Duration::from_secs(30)), "under a minute left");
        assert_eq!(eta_text(Duration::from_secs(12 * 60)), "about 12 min left");
        assert_eq!(eta_text(Duration::from_secs(2 * 3600)), "about 2 h left");
        assert_eq!(uptime_text(Duration::from_secs(45)), "45 s");
        assert_eq!(uptime_text(Duration::from_secs(12 * 60)), "12 min");
        assert_eq!(
            uptime_text(Duration::from_secs(3 * 3600 + 5 * 60)),
            "3 h 5 min"
        );
        assert_eq!(
            uptime_text(Duration::from_secs(2 * 86_400 + 4 * 3600)),
            "2 d 4 h"
        );
        assert_eq!(signed(1240), "+1,240");
        assert_eq!(signed(-3), "-3");
        assert_eq!(signed(0), "0");
        assert_eq!(byte_rate(1_234_567.8), "1.2 MB/s");
        assert_eq!(byte_rate(512.0), "512 bytes/s");
        assert_eq!(byte_rate(0.0), "0 bytes/s");
        assert_eq!(byte_rate(-5.0), "0 bytes/s");
        assert_eq!(byte_rate(f64::NAN), "0 bytes/s");
        assert_eq!(signed_bytes(1_100_000_000), "+1.1 GB");
        assert_eq!(signed_bytes(-3_000_000), "-3.0 MB");
        assert_eq!(signed_bytes(0), "0 bytes");
        assert_eq!(percent_1(0.946), "94.6 %");
        assert_eq!(percent_1(0.99995), "99.9 %");
        assert_eq!(percent_1(0.0), "0.0 %");
        assert_eq!(percent_1(f64::NAN), "0.0 %");
        assert_eq!(percent_1(1.5), "100.0 %");
    }

    #[test]
    fn hero_summary() {
        let waiting = sync_summary(None, None, None, None);
        assert_eq!(waiting.figure, "—");
        assert_eq!(waiting.line, "Waiting for zebrad's RPC…");
        assert!(waiting.waiting && !waiting.at_tip);
        // No sample and not running: the phase says why, not the RPC.
        let stopped = sync_summary(None, None, None, Some("zebrad is stopped"));
        assert_eq!(
            (stopped.figure.as_str(), stopped.line.as_str()),
            ("—", "zebrad is stopped")
        );
        assert!(stopped.waiting);

        let syncing = sample(0, 2_950_120, 8);
        let estimating = sync_summary(Some(&syncing), None, None, None);
        assert_eq!(estimating.figure, "94.5 %");
        assert_eq!(
            estimating.line,
            "2,950,120 of 3,120,000 blocks · estimating…"
        );
        assert!((estimating.fraction - 0.9455).abs() < 1e-3);
        // Nothing is estimated for a node that is not running.
        let idle = sync_summary(Some(&syncing), None, None, Some("zebrad is stopped"));
        assert_eq!(
            idle.line,
            "2,950,120 of 3,120,000 blocks · zebrad is stopped"
        );

        let known = sync_summary(
            Some(&syncing),
            Some(1240.4),
            Some(Duration::from_secs(2 * 3600 + 100)),
            Some("zebrad is stopped"),
        );
        assert_eq!(
            known.line,
            "2,950,120 of 3,120,000 blocks · 1,240 blocks/min · about 2 h left · zebrad is stopped"
        );
        // A pace under 10 a minute keeps its decimal, as the Blocks per minute tile does: a
        // node that verifies 6 blocks in 15 min is slow, not stuck at "0 blocks/min".
        let slow = sync_summary(
            Some(&sample(0, 3_118_000, 8)),
            Some(0.4),
            Some(Duration::from_secs(300_000)),
            None,
        );
        assert_eq!(
            slow.line,
            "3,118,000 of 3,120,000 blocks · 0.4 blocks/min · about 3 days left"
        );
        let stuck = sync_summary(Some(&syncing), Some(0.0), None, None);
        assert_eq!(
            stuck.line,
            "2,950,120 of 3,120,000 blocks · 0.0 blocks/min · not catching up"
        );

        let tip = sync_summary(
            Some(&sample(0, 3_120_000, 8)),
            Some(5.0),
            Some(Duration::ZERO),
            None,
        );
        assert_eq!(tip.figure, "100 %");
        assert_eq!(tip.line, "At the chain tip · height 3,120,000");
        assert!(tip.at_tip && tip.fraction == 1.0);

        assert_eq!(phase_note(&Phase::Running), None);
        assert_eq!(phase_note(&Phase::Stopped), Some("zebrad is stopped"));
        // No answer comes until the user starts zebrad; a start or restart brings one.
        assert_eq!(idle_note(&Phase::Stopped), Some("zebrad is stopped"));
        assert_eq!(idle_note(&Phase::Stopping), Some("zebrad is stopping"));
        let failed = Phase::Failed {
            class: launcher_types::ExitClass::PortInUse,
        };
        assert_eq!(idle_note(&failed), Some("zebrad failed"));
        assert_eq!(idle_note(&Phase::Starting), None);
        assert_eq!(idle_note(&Phase::Running), None);
        let backoff = Phase::Backoff {
            until: std::time::UNIX_EPOCH,
            crashes: 1,
        };
        assert_eq!(idle_note(&backoff), None);
    }

    #[test]
    fn sparkline_paths() {
        assert_eq!(spark_paths(&[1.0]), None);
        let (line, last, end) = spark_paths(&[1.0, 3.0, 2.0]).unwrap();
        assert_eq!(line, "M3.0,29.0 L60.0,3.0 L117.0,16.0");
        assert_eq!(last, "M60.0,3.0 L117.0,16.0");
        assert_eq!(end, (117.0, 16.0));
        // A flat line sits in the middle.
        let (line, _, _) = spark_paths(&[5.0, 5.0]).unwrap();
        assert_eq!(line, "M3.0,16.0 L117.0,16.0");
    }

    #[test]
    fn chart_geometry() {
        let samples: Vec<Sample> = (0..4)
            .map(|i| sample(i * 5, 2_950_000 + i * 100, 8))
            .collect();
        let fields: [SampleLine; 2] = [
            ("Height", "chart-series-1", height),
            ("Estimated height", "chart-series-muted", estimated),
        ];
        let data = ChartData::from_samples(&samples, &fields);
        assert_eq!(data.len(), 4);
        assert_eq!(data.series[1].values, vec![3_120_000.0; 4]);

        let g = geometry(&data, YAxis::Around, Unit::Count, |_| 0, VIEW_W).unwrap();
        assert_eq!(g.width, VIEW_W);
        assert_eq!(g.xs.len(), 4);
        assert_eq!(g.xs[0], PAD_L);
        assert_eq!(g.xs[3], VIEW_W - PAD_R);
        assert!(g.xs.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(g.lines.len(), 2);
        assert!(g.lines[0].starts_with("M64.0,"));
        assert!(g.area.ends_with(" Z"));
        assert!((2..=5).contains(&g.y_ticks.len()), "{:?}", g.y_ticks);
        // The estimated height is the top of the domain, so it sits at or above the plot top.
        assert!(g.ys[1][0] >= PAD_T && g.ys[1][0] < g.ys[0][0]);
        // The direct label goes on the line that ends higher: the estimate.
        assert_eq!(g.end_label_series, 1);
        assert_eq!(g.end_label, "3.12M");
        // 15 s of data from a clean time: 15 s ticks at both ends, with seconds.
        let labels: Vec<_> = g.x_ticks.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(labels, vec!["00:00:00", "00:00:15"]);
        assert_eq!(g.x_ticks[0].0, PAD_L);

        // From zero for a count.
        let peers = ChartData::from_samples(&samples, &[("Peers", "chart-series-1", peer_count)]);
        let g = geometry(&peers, YAxis::FromZero, Unit::Count, |_| 0, 1000.0).unwrap();
        assert_eq!(g.y_ticks[0].1, "0");
        assert_eq!(g.y_ticks[0].0, VIEW_H - PAD_B);
        assert_eq!((g.width, g.xs[3]), (1000.0, 1000.0 - PAD_R));
        assert_eq!((g.end_label_series, g.end_label.as_str()), (0, "8"));
        // Two series ending equal: the first keeps the label.
        let twin = ChartData::from_samples(
            &samples,
            &[
                ("Peers", "chart-series-1", peer_count),
                ("Also", "chart-series-2", peer_count),
            ],
        );
        assert_eq!(
            geometry(&twin, YAxis::FromZero, Unit::Count, |_| 0, VIEW_W)
                .unwrap()
                .end_label_series,
            0
        );
        // A count that is zero for the whole range: the line sits on the baseline, the area
        // wash is empty and no two gridlines read the same.
        let idle: Vec<Sample> = (0..4).map(|i| sample(i * 5, 2_950_000, 0)).collect();
        let idle = ChartData::from_samples(&idle, &[("Peers", "chart-series-1", peer_count)]);
        let g = geometry(&idle, YAxis::FromZero, Unit::Count, |_| 0, VIEW_W).unwrap();
        let labels: Vec<_> = g.y_ticks.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(labels, vec!["0", "1", "2"]);
        assert_eq!(g.y_ticks[0].0, VIEW_H - PAD_B);
        assert!(
            g.ys[0].iter().all(|y| *y == VIEW_H - PAD_B),
            "{:?}",
            g.ys[0]
        );
        assert_eq!(g.end_label, "0");
        // A count in the thousands from zero: the zero tick is plain.
        let behind = ChartData::from_samples(&samples, &[("Behind", "chart-series-1", behind)]);
        let g = geometry(&behind, YAxis::FromZero, Unit::Count, |_| 0, VIEW_W).unwrap();
        assert_eq!(g.y_ticks[0].1, "0");
        // A useless width falls back to the default.
        assert_eq!(
            geometry(&peers, YAxis::FromZero, Unit::Count, |_| 0, 0.0)
                .unwrap()
                .width,
            VIEW_W
        );
        assert_eq!(
            geometry(&peers, YAxis::FromZero, Unit::Count, |_| 0, f64::NAN)
                .unwrap()
                .width,
            VIEW_W
        );

        // Too little data.
        assert_eq!(
            geometry(
                &ChartData::from_samples(&samples[..1], &fields),
                YAxis::Around,
                Unit::Count,
                |_| 0,
                VIEW_W
            ),
            None
        );
        assert_eq!(
            geometry(
                &ChartData::default(),
                YAxis::Around,
                Unit::Count,
                |_| 0,
                VIEW_W
            ),
            None
        );

        assert_eq!(
            summary("Block height", &data, Unit::Count, 0, |_| 0),
            "Block height: 4 samples from 00:00:00 to 00:00:15. Latest: Height 2,950,300, Estimated height 3,120,000."
        );
        assert_eq!(
            summary("Peers", &ChartData::default(), Unit::Count, 0, |_| 0),
            "Peers: no samples yet"
        );
    }

    /// Two of the dashboard's charts drawn in full: the Blocks behind the tip chart and a
    /// chart of two lines of counts (the peers by direction, as the Peers chart once drew
    /// them), at two widths. Every path, tick and label is written out, so a change to the
    /// chart code that moves any of them shows here.
    #[test]
    fn the_dashboards_charts_keep_their_drawing() {
        let samples: Vec<Sample> = [
            (0, 2_950_000, 8),
            (5, 2_950_120, 9),
            (10, 2_950_260, 9),
            (15, 2_950_300, 11),
            (20, 2_950_480, 12),
        ]
        .into_iter()
        .map(|(secs, height, peers)| sample(secs, height, peers))
        .collect();
        let behind = ChartData::from_samples(&samples, &[("Behind", "chart-series-1", behind)]);
        let peers = ChartData {
            x_kind: XKind::Time,
            xs: behind.xs.clone(),
            series: vec![
                Series {
                    name: "Outbound".to_owned(),
                    class: "chart-series-1",
                    values: vec![5.0, 6.0, 6.0, 7.0, 8.0],
                },
                Series {
                    name: "Inbound".to_owned(),
                    class: "chart-series-2",
                    values: vec![3.0, 3.0, 3.0, 4.0, 4.0],
                },
            ],
        };
        let owned = |pairs: &[(f64, &str)]| -> Vec<(f64, String)> {
            pairs
                .iter()
                .map(|(at, label)| (*at, (*label).to_owned()))
                .collect()
        };

        let g = geometry(&behind, YAxis::FromZero, Unit::Count, |_| 0, VIEW_W).unwrap();
        assert_eq!(
            g.lines,
            vec!["M64.0,40.4 L194.0,40.5 L324.0,40.6 L454.0,40.7 L584.0,40.8"]
        );
        assert_eq!(
            g.area,
            "M64.0,40.4 L194.0,40.5 L324.0,40.6 L454.0,40.7 L584.0,40.8 L584.0,190.0 L64.0,190.0 Z"
        );
        assert_eq!(
            g.y_ticks,
            owned(&[(190.0, "0"), (102.0, "100K"), (14.0, "200K")])
        );
        assert_eq!(g.x_ticks, owned(&[(64.0, "00:00:00"), (454.0, "00:00:15")]));
        assert_eq!((g.end_label_series, g.end_label.as_str()), (0, "170K"));
        assert_eq!(
            summary("Blocks behind the tip", &behind, Unit::Count, 0, |_| 0),
            "Blocks behind the tip: 5 samples from 00:00:00 to 00:00:20. Latest: Behind 169,520."
        );

        let g = geometry(&peers, YAxis::FromZero, Unit::Count, |_| 0, 470.0).unwrap();
        assert_eq!(
            g.lines,
            vec![
                "M64.0,102.0 L151.5,84.4 L239.0,84.4 L326.5,66.8 L414.0,49.2",
                "M64.0,137.2 L151.5,137.2 L239.0,137.2 L326.5,119.6 L414.0,119.6"
            ]
        );
        assert_eq!(
            g.area,
            "M64.0,102.0 L151.5,84.4 L239.0,84.4 L326.5,66.8 L414.0,49.2 L414.0,190.0 L64.0,190.0 Z"
        );
        assert_eq!(
            g.y_ticks,
            owned(&[(190.0, "0"), (102.0, "5"), (14.0, "10")])
        );
        assert_eq!(g.x_ticks, owned(&[(64.0, "00:00:00"), (326.5, "00:00:15")]));
        assert_eq!((g.end_label_series, g.end_label.as_str()), (0, "8"));
        assert_eq!(g.ys[1][4], 119.6);
        assert_eq!(
            summary("Peers", &peers, Unit::Count, 0, |_| 0),
            "Peers: 5 samples from 00:00:00 to 00:00:20. Latest: Outbound 8, Inbound 4."
        );
    }

    #[test]
    fn units_write_their_values() {
        let gib = |value: f64| value * GIB;
        assert_eq!(Unit::Memory.full(gib(6.1)), "6.1 GiB");
        assert_eq!(Unit::Memory.short(gib(6.1)), "6.1 GiB");
        assert_eq!(Unit::Memory.full(650.0 * MIB), "650 MiB");
        assert_eq!(Unit::Cores.full(2.4), "2.4 cores");
        assert_eq!(Unit::Cores.full(0.05), "0.05 cores");
        assert_eq!(Unit::Cores.short(5.62), "5.6");
        assert_eq!(Unit::BytesPerSec.short(45_000_000.0), "45 MB/s");
        assert_eq!(Unit::BytesPerSec.short(1_234_000.0), "1.2 MB/s");
        assert_eq!(Unit::BytesPerSec.short(400.0), "400 B/s");
        assert_eq!(Unit::BytesPerSec.full(45_000_000.0), "45.0 MB/s");
        assert_eq!(Unit::Count.short(12_345.0), "12.3K");
        assert_eq!(Unit::Count.full(12_345.0), "12,345");
        for unit in [Unit::Count, Unit::Cores, Unit::Memory, Unit::BytesPerSec] {
            assert_eq!(unit.full(f64::NAN), "—", "{unit:?}");
        }
        assert_eq!(Unit::default(), Unit::Count);
    }

    #[test]
    fn unit_ticks_are_round_in_their_unit() {
        let gib = |value: f64| value * GIB;
        // Whole GiB, never 0.5 GiB steps.
        let ticks = Unit::Memory.ticks(0.0, gib(1.2));
        assert_eq!(ticks, vec![0.0, gib(1.0), gib(2.0)]);
        assert_eq!(
            Unit::Memory.tick_labels(&ticks),
            vec!["0", "1 GiB", "2 GiB"]
        );
        let ticks = Unit::Memory.ticks(0.0, gib(11.6));
        assert_eq!(
            Unit::Memory.tick_labels(&ticks),
            vec!["0", "5 GiB", "10 GiB", "15 GiB"]
        );
        // Under 1 GiB: whole MiB.
        let ticks = Unit::Memory.ticks(0.0, 650.0 * MIB);
        assert_eq!(
            Unit::Memory.tick_labels(&ticks),
            vec!["0", "500 MiB", "1000 MiB"]
        );
        let ticks = Unit::BytesPerSec.ticks(0.0, 105_000_000.0);
        assert_eq!(
            Unit::BytesPerSec.tick_labels(&ticks),
            vec!["0", "50 MB/s", "100 MB/s", "150 MB/s"]
        );
        let ticks = Unit::Cores.ticks(0.0, 0.3);
        assert_eq!(
            Unit::Cores.tick_labels(&ticks),
            vec!["0", "0.1", "0.2", "0.3"]
        );
        let ticks = Unit::Cores.ticks(0.0, 6.4);
        assert_eq!(Unit::Cores.tick_labels(&ticks), vec!["0", "5", "10"]);
        // Counts keep the dashboard's labels.
        let ticks = Unit::Count.ticks(0.0, 200_000.0);
        assert_eq!(Unit::Count.tick_labels(&ticks), tick_labels(&ticks));
    }

    #[test]
    fn a_count_axis_has_no_half_steps() {
        // Peers between 0 and 1: a 0.5 gridline would read "1", like the one above it.
        let ticks = Unit::Count.ticks(0.0, 1.0);
        assert_eq!(ticks, vec![0.0, 1.0]);
        assert_eq!(Unit::Count.tick_labels(&ticks), vec!["0", "1"]);
        let ticks = Unit::Count.ticks(5.0, 6.0);
        assert_eq!(Unit::Count.tick_labels(&ticks), vec!["5", "6"]);
        let peers: Vec<Sample> = [0, 1, 1, 0]
            .iter()
            .zip(0..)
            .map(|(peers, i)| sample(i * 5, 2_950_000, *peers))
            .collect();
        let peers = ChartData::from_samples(&peers, &[("Peers", "chart-series-1", peer_count)]);
        let g = geometry(&peers, YAxis::FromZero, Unit::Count, |_| 0, VIEW_W).unwrap();
        let labels: Vec<_> = g.y_ticks.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(labels, vec!["0", "1"]);
        // Wider ranges keep their steps.
        assert_eq!(Unit::Count.ticks(0.0, 8.0), vec![0.0, 5.0, 10.0]);
        assert_eq!(Unit::Count.ticks(0.0, 0.0), vec![0.0, 1.0, 2.0]);
    }

    #[test]
    fn a_gap_breaks_the_line() {
        let points = [
            (64.0, 100.0),
            (80.0, f64::NAN),
            (96.0, 50.0),
            (112.0, 40.0),
            (128.0, f64::NAN),
        ];
        assert_eq!(line_path(&points), "M64.0,100.0 M96.0,50.0 L112.0,40.0");
        assert_eq!(
            area_path(&points, 190.0),
            "M64.0,100.0 L64.0,190.0 L64.0,190.0 Z M96.0,50.0 L112.0,40.0 L112.0,190.0 L96.0,190.0 Z"
        );
        assert_eq!(area_path(&[(64.0, f64::NAN)], 190.0), "");
        assert_eq!(last_finite(&[1.0, 2.0, f64::NAN]), Some(1));
        assert_eq!(last_finite(&[f64::NAN]), None);

        // A line that ends in a gap: its dot and the end label sit on its last value, and the
        // summary reads it.
        let data = ChartData {
            x_kind: XKind::Time,
            xs: (0..4u32).map(|i| f64::from(i * 5)).collect(),
            series: vec![
                Series {
                    name: "This node".to_owned(),
                    class: "chart-series-1",
                    values: vec![2.0, f64::NAN, 3.0, f64::NAN],
                },
                Series {
                    name: "Whole computer".to_owned(),
                    class: "chart-series-muted",
                    values: vec![1.0, 1.5, 2.5, 2.0],
                },
            ],
        };
        let g = geometry(&data, YAxis::FromZero, Unit::Cores, |_| 0, VIEW_W).unwrap();
        assert_eq!(g.ends, vec![Some(2), Some(3)]);
        assert_eq!((g.end_label_series, g.end_label.as_str()), (0, "3.0"));
        assert!(!g.lines[0].contains("NaN"), "{}", g.lines[0]);
        assert_eq!(g.lines[0].matches('M').count(), 2, "{}", g.lines[0]);
        assert_eq!(
            summary("CPU", &data, Unit::Cores, 0, |_| 0),
            "CPU: 4 samples from 00:00:00 to 00:00:15. Latest: This node 3.0 cores, Whole computer 2.0 cores."
        );
        // Nothing to draw at all.
        let blank = ChartData {
            x_kind: XKind::Time,
            xs: data.xs.clone(),
            series: vec![Series {
                name: "This node".to_owned(),
                class: "chart-series-1",
                values: vec![f64::NAN; 4],
            }],
        };
        assert_eq!(
            geometry(&blank, YAxis::FromZero, Unit::Cores, |_| 0, VIEW_W),
            None
        );
    }

    #[test]
    fn a_total_needs_a_reading_of_every_line() {
        let data = ChartData {
            x_kind: XKind::Time,
            xs: (0..3u32).map(|i| f64::from(i * 5)).collect(),
            series: vec![
                Series {
                    name: "Read".to_owned(),
                    class: "chart-series-1",
                    values: vec![1.0, f64::NAN, f64::NAN],
                },
                Series {
                    name: "Written".to_owned(),
                    class: "chart-series-2",
                    values: vec![2.0, 4.0, f64::NAN],
                },
            ],
        };
        assert_eq!(data.total_at(0), 3.0);
        // One line missing is no total, and a gap in both is not 0.
        assert_eq!(Unit::Count.full(data.total_at(1)), "—");
        assert_eq!(Unit::BytesPerSec.full(data.total_at(2)), "—");
        assert_eq!(Unit::Count.full(data.total_at(3)), "—", "past the end");
    }

    #[test]
    fn time_labels_follow_each_instants_zone() {
        // An autumn daylight-saving switch at 02:00 UTC: UTC+2 before it, UTC+1 from then on.
        // Samples every five minutes from half an hour before to half an hour after.
        let switch = at(1_000_000_800); // 2001-09-09 02:00:00 UTC
        let tz_at = |time: SystemTime| if time < switch { -120 } else { -60 };
        let samples: Vec<Sample> = (0..13)
            .map(|i| sample(1_000_000_800 - 1800 + i * 300, 2_950_000 + i, 8))
            .collect();
        let data = ChartData::from_samples(&samples, &[("Peers", "chart-series-1", peer_count)]);
        let g = geometry(&data, YAxis::FromZero, Unit::Count, tz_at, VIEW_W).unwrap();
        let labels: Vec<_> = g.x_ticks.iter().map(|(_, label)| label.as_str()).collect();
        // The wall clock read 03:30, then 03:00 at the switch, then 03:30 again. One offset
        // for every tick would have read 03:30, 04:00, 04:30.
        assert_eq!(labels, vec!["03:30", "03:00", "03:30"]);
        let today = local_day(switch, tz_at(switch));
        assert_eq!(
            summary("Peers", &data, Unit::Count, today, tz_at),
            "Peers: 13 samples from 03:30:00 to 03:30:00. Latest: Peers 8."
        );
    }

    /// A chart by height (the overlay of nodes' costs over the same blocks) writes its x values
    /// as heights with thousands separators: on the axis, ticks on a 1, 2 or 5 step and only
    /// whole heights, and in the summary, the tooltip and the table.
    #[test]
    fn x_labels_by_height_use_thousands() {
        let mut data = ChartData {
            x_kind: XKind::Height,
            xs: (0..=720u32).map(|i| f64::from(3_651_100 + i)).collect(),
            series: vec![Series {
                name: "zakura-a".to_owned(),
                class: "chart-series-1",
                values: (0..=720u32).map(f64::from).collect(),
            }],
        };
        let labels = |data: &ChartData| -> Vec<(f64, String)> {
            geometry(data, YAxis::FromZero, Unit::Count, |_| 0, VIEW_W)
                .unwrap()
                .x_ticks
        };
        let owned = |pairs: &[(f64, &str)]| -> Vec<(f64, String)> {
            pairs
                .iter()
                .map(|(at, label)| (*at, (*label).to_owned()))
                .collect()
        };
        let x = scale((3_651_100.0, 3_651_820.0), (PAD_L, VIEW_W - PAD_R));
        assert_eq!(
            labels(&data),
            owned(&[
                (x.apply(3_651_200.0), "3,651,200"),
                (x.apply(3_651_400.0), "3,651,400"),
                (x.apply(3_651_600.0), "3,651,600"),
                (x.apply(3_651_800.0), "3,651,800"),
            ])
        );
        assert_eq!(
            summary("CPU-s", &data, Unit::Count, 0, |_| 0),
            "CPU-s: 721 samples from 3,651,100 to 3,651,820. Latest: zakura-a 720."
        );
        assert_eq!(XKind::Height.text(3_651_100.0, 0, |_| 0), "3,651,100");
        // Two blocks: a tick between them would read as one of theirs.
        data.xs = vec![3_651_100.0, 3_651_101.0];
        data.series[0].values = vec![1.0, 2.0];
        let ticks: Vec<_> = labels(&data).into_iter().map(|(_, label)| label).collect();
        assert_eq!(ticks, ["3,651,100", "3,651,101"]);
        // 9,804 blocks: a 5,000 step would leave one tick, 2,250,000, and no scale, so the axis
        // has the five of a 2,000 step.
        data.xs = vec![2_245_183.0, 2_254_987.0];
        let ticks: Vec<_> = labels(&data).into_iter().map(|(_, label)| label).collect();
        assert_eq!(
            ticks.join(" "),
            "2,246,000 2,248,000 2,250,000 2,252,000 2,254,000"
        );
    }

    /// Height ticks keep a scale: over every span of up to 3,000 blocks from a few starts, two to
    /// five whole heights inside the span on one step, and five only on a 2 × 10^k step whose
    /// next, 5 × 10^k, would leave one.
    #[test]
    fn height_ticks_keep_a_scale() {
        for first in [0.0, 6.0, 2_245_183.0, 3_651_100.0] {
            for last in (1..=3_000u32).map(|span| first + f64::from(span)) {
                let ticks = height_ticks(first, last);
                let case = format!("{first}..={last}: {ticks:?}");
                assert!((2..=5).contains(&ticks.len()), "{case}");
                let inside = |t: &f64| t.fract() == 0.0 && (first..=last).contains(t);
                assert!(ticks.iter().all(inside), "{case}");
                let step = ticks[1] - ticks[0];
                assert!(ticks.windows(2).all(|w| w[1] - w[0] == step), "{case}");
                if ticks.len() == 5 {
                    let next = step * 2.5;
                    let leaves = (last / next).floor() - (first / next).ceil() + 1.0;
                    assert_eq!(leaves, 1.0, "{case}");
                }
            }
        }
        assert_eq!(height_ticks(6.0, 14.0), [6.0, 8.0, 10.0, 12.0, 14.0]);
    }

    /// Monday 14 Dec 2026, 00:00 UTC.
    const MONDAY: u64 = 1_797_206_400;
    const DAY: u64 = 86_400;
    const HOUR: u64 = 3600;

    /// A Peers chart from `from` to `to`, sampled every 10 min as the All range's stored tier is.
    fn peers_over(from: u64, to: u64) -> ChartData {
        let samples: Vec<Sample> = (from..=to)
            .step_by(600)
            .map(|secs| sample(secs, 2_950_000, 8))
            .collect();
        ChartData::from_samples(&samples, &[("Peers", "chart-series-1", peer_count)])
    }

    /// The x axis of an All chart over the stored history: one over several days names the
    /// days, and a tick still falls on a clean step past four days, up to the two years the
    /// history keeps.
    #[test]
    fn a_chart_over_days_names_its_days() {
        let labels = |data: &ChartData, tz_at: &dyn Fn(SystemTime) -> i32| -> Vec<String> {
            geometry(data, YAxis::FromZero, Unit::Count, tz_at, VIEW_W)
                .unwrap()
                .x_ticks
                .into_iter()
                .map(|(_, label)| label)
                .collect()
        };
        let utc = |_: SystemTime| 0;
        let week = peers_over(MONDAY - 7 * DAY + 10 * HOUR, MONDAY + 10 * HOUR);
        // Clocks went back on Sunday 1 Nov 2026 at 06:00 UTC, from EDT to EST.
        let switch = 1_793_512_800;
        let us_eastern = |time: SystemTime| if time < at(switch) { 240 } else { 300 };
        let two_years = time_ticks(at(MONDAY - 730 * DAY), at(MONDAY), 0).0.len();
        // Friday 22 Oct 2027, 10:00 UTC.
        let friday = MONDAY + 312 * DAY + 10 * HOUR;
        assert_eq!(
            [
                // Three days: a tick on each midnight, with its date, not "00:00" three times.
                labels(
                    &peers_over(MONDAY - 3 * DAY + 10 * HOUR, MONDAY + 10 * HOUR),
                    &utc
                ),
                // A week: no step of a day or less fits in four ticks, so every other day.
                labels(&week, &utc),
                // The days are the user's: three days to Monday 02:00 UTC are three days to
                // Sunday 21:00 at UTC-5.
                labels(
                    &peers_over(MONDAY - 3 * DAY + 2 * HOUR, MONDAY + 2 * HOUR),
                    &|_| 300
                ),
                // A day and a half: 12 h ticks, the midnight between them dated.
                labels(&peers_over(MONDAY - 18 * HOUR, MONDAY + 18 * HOUR), &utc),
                // Four hours across one midnight, as the 4 h range can be.
                labels(&peers_over(MONDAY - 2 * HOUR, MONDAY + 2 * HOUR), &utc),
                // Day ticks align to the midnights of the newest sample's zone (EST), which
                // are 01:00 in EDT before the switch, and keep their dates.
                labels(
                    &peers_over(switch - DAY - 14 * HOUR, switch + DAY + 11 * HOUR),
                    &us_eastern
                ),
                // Over more than a year a tick carries its year: two years of 52-week ticks
                // fall a day earlier each year, and without it read as three days backwards.
                labels(&peers_over(friday - 730 * DAY, friday), &utc),
                // A year and a half of 26-week ticks.
                labels(
                    &peers_over(MONDAY - 548 * DAY + 10 * HOUR, MONDAY + 10 * HOUR),
                    &utc
                ),
            ]
            .map(|labels| labels.join(" ")),
            [
                "12 Dec 13 Dec 14 Dec",
                "9 Dec 11 Dec 13 Dec",
                "11 Dec 12 Dec 13 Dec",
                "12:00 14 Dec 12:00",
                "22:00 14 Dec 02:00",
                "31 Oct 1 Nov 2 Nov",
                "Oct 2025 Oct 2026 Oct 2027",
                "Oct 2025 Apr 2026 Oct 2026",
            ]
        );
        // Two years, all the stored history keeps: still a few ticks.
        assert!((1..=4).contains(&two_years), "{two_years} ticks");
    }

    /// The tooltip, the table and the summary of a chart over days date a sample from an
    /// earlier day than today.
    #[test]
    fn a_sample_from_an_earlier_day_is_dated() {
        let today = local_day(at(MONDAY + 10 * HOUR), 0);
        let monday_0310_utc = at(MONDAY + 3 * HOUR + 600);
        // Today is the user's: 03:10 UTC on Monday is 22:10 on Sunday at UTC-5.
        let today_at_utc_minus_5 = local_day(at(MONDAY + 10 * HOUR), 300);
        assert_eq!(
            [
                sample_time(monday_0310_utc, today, 0),
                sample_time(at(MONDAY - 5 * DAY + 3 * HOUR + 600), today, 0),
                sample_time(monday_0310_utc, today_at_utc_minus_5, 300),
                summary(
                    "Peers",
                    &peers_over(MONDAY - 3 * DAY + 10 * HOUR, MONDAY + 10 * HOUR),
                    Unit::Count,
                    today,
                    |_| 0
                ),
            ],
            [
                "03:10:00",
                "9 Dec, 03:10:00",
                "13 Dec, 22:10:00",
                "Peers: 433 samples from 11 Dec, 10:00:00 to 10:00:00. Latest: Peers 8.",
            ]
        );
    }

    fn line(name: &str, class: &'static str, values: Vec<f64>) -> Series {
        Series {
            name: name.to_owned(),
            class,
            values,
        }
    }

    /// A node's colour is its place in its network's node list; the Dashboard's three keep
    /// their classes and their colours in both themes, and each of the 8 has its own.
    #[test]
    fn a_node_is_coloured_by_its_place_in_the_list() {
        assert_eq!(
            (0..MAX_NODES).map(node_class).collect::<Vec<_>>(),
            (1..=8)
                .map(|i| format!("chart-series-{i}"))
                .collect::<Vec<_>>()
        );
        let tokens = include_str!("../styles.css");
        for unchanged in [
            "--series-1: #3987e5;",
            "--series-2: #d95926;",
            "--series-3: #199e70;",
            "--series-1: #2a78d6;",
            "--series-2: #eb6834;",
            "--series-3: #1baf7a;",
        ] {
            assert!(tokens.contains(unchanged), "{unchanged}");
        }
        let classes = include_str!("../styles/charts.css");
        for i in 4..=8 {
            assert_eq!(
                tokens.matches(&format!("--series-{i}: #")).count(),
                2,
                "both themes"
            );
            assert!(classes.contains(&format!(
                ".chart-series-{i} {{\n  --series: var(--series-{i});"
            )));
        }
        assert!(classes.contains(&format!(".{ZEAL_CLASS} {{")));
    }

    /// A hidden line leaves the chart, and the axis spans the lines still shown.
    #[test]
    fn a_hidden_line_leaves_the_chart() {
        let data = ChartData {
            x_kind: XKind::Height,
            xs: vec![10.0, 20.0, 30.0],
            series: vec![
                line("zebrad", node_class(0), vec![1.0, 2.0, 3.0]),
                line("Zakura", node_class(1), vec![100.0, 200.0, 300.0]),
            ],
        };
        let hidden = vec!["Zakura".to_owned()];
        let shown = data.without(&hidden, false);
        assert_eq!(shown.xs, data.xs);
        assert_eq!(shown.series, data.series[..1]);
        let g = geometry(&shown, YAxis::FromZero, Unit::Count, |_| 0, VIEW_W).unwrap();
        assert_eq!(g.lines.len(), 1);
        assert_eq!(g.y_ticks.last().unwrap().1, "3");
        assert_eq!(data.without(&[], false), data);
        let kept = data.without(&hidden, true);
        assert_eq!(kept.series[0], data.series[0]);
        assert!(
            kept.series[1].values.iter().all(|v| v.is_nan()),
            "in its place"
        );
    }

    /// A log axis has its ticks at 1, 2 and 5 of each decade, only the decades over a wide
    /// span, and leaves out the values at or below zero.
    #[test]
    fn a_log_axis_ticks_decades_and_drops_values_at_or_below_zero() {
        assert_eq!(log_ticks(12.0, 180.0), [10.0, 20.0, 50.0, 100.0, 200.0]);
        assert_eq!(log_ticks(0.06, 0.4), [0.05, 0.1, 0.2, 0.5]);
        assert_eq!(log_ticks(10.0, 10.0), [10.0, 20.0]);
        assert_eq!(log_ticks(3.0, 4000.0), [1.0, 10.0, 100.0, 1000.0, 10_000.0]);
        let wide = log_ticks(1e-3, 1e12);
        assert!(wide.len() <= 9, "{wide:?}");
        assert!(wide[0] <= 1e-3 && *wide.last().unwrap() >= 1e12, "{wide:?}");
        assert_eq!(
            [0.05, 0.5, 20.0, 1000.0, 5000.0, 2e6].map(|tick| log_label(Unit::Count, tick)),
            ["0.05", "0.5", "20", "1K", "5K", "2M"]
        );

        let data = ChartData {
            x_kind: XKind::Height,
            xs: vec![1.0, 2.0, 3.0, 4.0, 5.0],
            series: vec![line(
                "getblock",
                node_class(0),
                vec![0.0, 3.0, -1.0, 40.0, 900.0],
            )],
        };
        let g = geometry(&data, YAxis::Log, Unit::Count, |_| 0, VIEW_W).unwrap();
        let labels: Vec<&str> = g.y_ticks.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(labels, ["1", "10", "100", "1K"]);
        assert!(g.ys[0][0].is_nan() && g.ys[0][2].is_nan(), "{:?}", g.ys[0]);
        assert!(
            g.ys[0][1] > g.ys[0][3] && g.ys[0][3] > g.ys[0][4],
            "higher is up"
        );
        assert_eq!(g.lines[0].matches('M').count(), 2, "{}", g.lines[0]);
        assert_eq!(g.ends, [Some(4)]);
        // Nothing above zero: nothing to draw.
        let flat = ChartData {
            series: vec![line("getblock", node_class(0), vec![0.0; 5])],
            ..data
        };
        assert_eq!(
            geometry(&flat, YAxis::Log, Unit::Count, |_| 0, VIEW_W),
            None
        );
    }

    /// Each line's dots are one path: a zero-length segment per point, none for a gap.
    #[test]
    fn a_line_of_720_dots_is_one_path() {
        let xs: Vec<f64> = (0..720u32).map(f64::from).collect();
        let ys: Vec<f64> = (0..720u32).map(|i| f64::from(i % 50)).collect();
        let d = dot_path(&xs, &ys);
        assert_eq!(d.matches('M').count(), 720);
        assert_eq!(d.matches("h0").count(), 720);
        assert!(d.starts_with("M0.0,0.0h0M1.0,1.0h0"), "{}", &d[..40]);
        assert_eq!(dot_path(&[1.0, 2.0], &[f64::NAN, 3.0]), "M2.0,3.0h0");
    }
}
