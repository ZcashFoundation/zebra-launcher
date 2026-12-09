//! A short history of the samples of a node's process tree, for the Resources card: its
//! one-minute rates, its sparklines, its charts and the last run of a stopped node. Pure Rust,
//! tested natively.

use std::{
    collections::VecDeque,
    time::{Duration, SystemTime},
};

use launcher_types::NodeResources;

use crate::{
    charts::{ChartData, MAX_POINTS, Series, downsample},
    machine_history::MachineHistory,
};

/// How many samples are kept: four hours of the sampler's 5-second readings.
pub const MAX_SAMPLES: usize = 4 * 60 * 60 / 5;

/// How many of the newest samples are kept whole, with their process lists: one minute.
pub const WHOLE_SAMPLES: usize = 12;

/// The window of the card's rates: the one-minute average Resource Monitor uses.
pub const RATE_WINDOW: Duration = Duration::from_secs(60);

/// A rate since the spawn, or since a process started, is averaged over at least this long,
/// like the backend's first CPU rate: a sample taken right at the spawn does not turn the
/// first reads from disk into many MB/s.
const MIN_RATE_SECS: f64 = 1.0;

/// A sparkline's or a chart's interval shorter than this, half the sampler's 5 s, is joined to
/// the one before it. The ResourceHub never reads a run again so soon on its tick, but a run's
/// final reading can come milliseconds after a tick's, and a rate over those milliseconds
/// would turn one clock tick of CPU into cores.
const MIN_INTERVAL_SECS: f64 = 2.5;

/// More than this between two samples is a gap in a chart's line: three of the sampler's
/// intervals. A restart is one too. An interval longer than this of the run's time
/// ([`spans_gap`]) gives no rate.
pub const GAP: Duration = Duration::from_secs(15);

/// One sample reduced to its totals.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub at: SystemTime,
    pub run: u64,
    pub run_secs: f64,
    pub cpu_secs: f64,
    pub memory: u64,
    pub peak: u64,
    pub read: Option<u64>,
    pub written: Option<u64>,
    pub processes: u32,
    /// The sample read CPU (it had a rate); `cpu_secs` is 0 otherwise.
    pub cpu_known: bool,
}

impl Point {
    fn of(sample: &NodeResources) -> Self {
        Point {
            at: sample.at,
            run: sample.run,
            run_secs: sample.run_secs,
            cpu_secs: sample.cpu_secs,
            memory: sample.memory_bytes,
            peak: sample.peak_memory_bytes,
            read: sample.read_bytes,
            written: sample.written_bytes,
            processes: sample.processes,
            cpu_known: sample.cpu_cores.is_some(),
        }
    }
}

/// One of the Resources card's charts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartKind {
    /// Cores: this node's tree, and the whole computer.
    Cpu,
    /// Bytes: this node's tree, and what is in use on the computer (its total less what is
    /// available).
    Memory,
    /// Bytes per second read and written by this node's tree.
    Io,
}

/// What a sparkline plots, over the newest run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SparkKind {
    /// Cores over each interval.
    Cpu,
    /// Bytes at each sample.
    Memory,
    /// Bytes written per second over each interval.
    Written,
}

/// What one process of the newest sample used over the kept minute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcessRate {
    pub pid: u32,
    pub cores: Option<f64>,
    pub read_per_sec: Option<f64>,
    pub written_per_sec: Option<f64>,
}

/// How the newest run went: what the card of a stopped node shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RunSummary {
    pub run: u64,
    pub started_at: SystemTime,
    pub ended_at: SystemTime,
    /// From the spawn to the last sample on the wall clock, a sleep included; at least the
    /// time the run was awake.
    pub length: Duration,
    /// `None` when CPU could not be read in that run.
    pub avg_cores: Option<f64>,
    pub peak: u64,
    pub read: Option<u64>,
    pub written: Option<u64>,
}

/// The samples since the launcher opened, oldest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResourceHistory {
    points: Vec<Point>,
    /// The newest [`WHOLE_SAMPLES`] samples as published.
    whole: VecDeque<NodeResources>,
    /// The run and read time of the last sample [`Self::push_ended`] took.
    ended: Option<(u64, SystemTime)>,
}

/// The growth of a counter between two points, per second of the run; `None` when either
/// point lacks it.
fn growth(a: Option<u64>, b: Option<u64>) -> Option<f64> {
    Some(b?.saturating_sub(a?) as f64)
}

/// Whether the interval from `earlier` to `later`, of one run, is longer than [`GAP`] of the
/// run's time: the UI missed the samples between (a hidden page gets no tick), so a rate over
/// it is an average over that whole time, not the rate at `later`. A sleep of the computer on
/// Linux or macOS is no gap: the run's clock stops with it.
fn spans_gap(earlier: &Point, later: &Point) -> bool {
    later.run_secs - earlier.run_secs > GAP.as_secs_f64()
}

impl ResourceHistory {
    /// Records a published sample. A sample of the newest sample's run that is not newer
    /// than it is a repeat and is ignored; past [`MAX_SAMPLES`] the oldest go.
    pub fn push(&mut self, sample: &NodeResources) {
        if self
            .points
            .last()
            .is_some_and(|last| last.run == sample.run && sample.run_secs <= last.run_secs)
        {
            return;
        }
        self.points.push(Point::of(sample));
        if self.points.len() > MAX_SAMPLES {
            let excess = self.points.len() - MAX_SAMPLES;
            self.points.drain(..excess);
        }
        self.whole.push_back(sample.clone());
        while self.whole.len() > WHOLE_SAMPLES {
            self.whole.pop_front();
        }
    }

    /// Records the last sample of a run whose sample the backend withdrew
    /// ([`NodeTick::ended`](launcher_types::NodeTick::ended)), before the tick's newest sample:
    /// on Linux the run's final reading, which the tick's `resources` no longer holds. A tick
    /// with every value carries it again, maybe after samples of the next run, so the sample
    /// this took last is not taken again.
    pub fn push_ended(&mut self, sample: &NodeResources) {
        let key = (sample.run, sample.at);
        if self.ended == Some(key) {
            return;
        }
        self.ended = Some(key);
        self.push(sample);
    }

    /// The newest sample, whole.
    pub fn latest(&self) -> Option<&NodeResources> {
        self.whole.back()
    }

    /// The points from `now - span` on, and the one just before, which starts the first
    /// interval in the window. All of them for `None`.
    fn window(&self, span: Option<Duration>, now: SystemTime) -> &[Point] {
        &self.points[self.window_start(span, now)..]
    }

    /// The index of [`Self::window`]'s first point.
    fn window_start(&self, span: Option<Duration>, now: SystemTime) -> usize {
        let Some(cutoff) = span.and_then(|span| now.checked_sub(span)) else {
            return 0;
        };
        self.points
            .partition_point(|p| p.at < cutoff)
            .saturating_sub(1)
    }

    /// Where the interval of a sparkline or a chart that ends at the point `index` starts: the
    /// newest earlier point of its run at least [`MIN_INTERVAL_SECS`] before it, so a shorter
    /// interval is joined to the one before it. `None` for the run's spawn. It may lie before
    /// the window.
    fn interval_start(&self, index: usize) -> Option<&Point> {
        let point = self.points.get(index)?;
        self.points[..index]
            .iter()
            .rev()
            .take_while(|earlier| earlier.run == point.run && earlier.run_secs < point.run_secs)
            .find(|earlier| point.run_secs - earlier.run_secs >= MIN_INTERVAL_SECS)
    }

    /// Whether the newest sample was taken within `span` of `now`.
    fn fresh(&self, span: Duration, now: SystemTime) -> Option<&NodeResources> {
        let newest = self.latest()?;
        let age = now.duration_since(newest.at).unwrap_or(Duration::ZERO);
        (age <= span).then_some(newest)
    }

    /// The intervals of the window within the newest run, as `(earlier, later)` pairs: after a
    /// restart, the previous run's last minute is not this run's. One that spans a gap
    /// ([`spans_gap`]) is left out: its earlier end may lie long before the window.
    fn intervals(
        &self,
        span: Duration,
        now: SystemTime,
    ) -> impl Iterator<Item = (&Point, &Point)> + '_ {
        let newest = self.points.last().map(|point| point.run);
        self.window(Some(span), now)
            .windows(2)
            .filter(move |pair| {
                Some(pair[1].run) == newest
                    && pair[0].run == pair[1].run
                    && pair[1].run_secs > pair[0].run_secs
                    && !spans_gap(&pair[0], &pair[1])
            })
            .map(|pair| (&pair[0], &pair[1]))
    }

    /// The cores the tree used over the last `span`: the CPU time's growth over the run time
    /// between the newest run's samples. Without such an interval (a single sample of the
    /// newest run, or the first after a gap), the newest sample's own rate: over its last
    /// interval, or since the spawn for a run's first. `None` without a recent sample, or when
    /// CPU cannot be read.
    pub fn cpu_cores(&self, span: Duration, now: SystemTime) -> Option<f64> {
        let newest = self.fresh(span, now)?;
        newest.cpu_cores?;
        let (cpu, secs) = self
            .intervals(span, now)
            .fold((0.0, 0.0), |(cpu, secs), (a, b)| {
                (
                    cpu + (b.cpu_secs - a.cpu_secs).max(0.0),
                    secs + (b.run_secs - a.run_secs),
                )
            });
        if secs > 0.0 {
            Some(cpu / secs)
        } else {
            newest.cpu_cores
        }
    }

    /// Bytes read and written per second over the last `span`, like [`Self::cpu_cores`]; a
    /// run's only sample gives its average since the spawn, over at least a second. The first
    /// sample after a gap gives none until the next: unlike CPU, a sample carries no I/O rate
    /// of its own, and the run's average is no more the last minute's than the gap's.
    pub fn io_rates(&self, span: Duration, now: SystemTime) -> (Option<f64>, Option<f64>) {
        let Some(newest) = self.fresh(span, now) else {
            return (None, None);
        };
        // The newest point is the newest sample's (`push` adds both or neither).
        let runs_first = self
            .points
            .iter()
            .rev()
            .nth(1)
            .is_none_or(|before| before.run != newest.run);
        let rate = |field: fn(&Point) -> Option<u64>| {
            let (bytes, secs) = self
                .intervals(span, now)
                .filter_map(|(a, b)| Some((growth(field(a), field(b))?, b.run_secs - a.run_secs)))
                .fold((0.0, 0.0), |(bytes, secs), (b, s)| (bytes + b, secs + s));
            if secs > 0.0 {
                Some(bytes / secs)
            } else if runs_first {
                let total = field(&Point::of(newest))? as f64;
                Some(total / newest.run_secs.max(MIN_RATE_SECS))
            } else {
                None
            }
        };
        (rate(|p| p.read), rate(|p| p.written))
    }

    /// What each process of the newest sample used over the kept minute: its growth since
    /// the oldest whole sample of the run that lists it, or, for a process seen once, its
    /// totals since it started, over at least a second. In the newest sample's order.
    pub fn process_rates(&self) -> Vec<ProcessRate> {
        let Some(newest) = self.latest() else {
            return Vec::new();
        };
        newest
            .members
            .iter()
            .map(|member| {
                let earlier = self
                    .whole
                    .iter()
                    .filter(|sample| sample.run == newest.run && sample.run_secs < newest.run_secs)
                    .find_map(|sample| {
                        let seen = sample
                            .members
                            .iter()
                            .find(|m| m.pid == member.pid && m.started_at == member.started_at)?;
                        Some((seen, newest.run_secs - sample.run_secs))
                    });
                let (base, secs) = match earlier {
                    Some((seen, secs)) => (Some(seen), secs),
                    None => (
                        None,
                        newest
                            .at
                            .duration_since(member.started_at)
                            .map_or(0.0, |age| age.as_secs_f64())
                            .max(MIN_RATE_SECS),
                    ),
                };
                let per_sec = |now: Option<u64>, then: Option<u64>| {
                    let grown = match base {
                        Some(_) => growth(then, now)?,
                        None => now? as f64,
                    };
                    (secs > 0.0).then(|| grown / secs)
                };
                let cpu = match base {
                    Some(seen) => (member.cpu_secs - seen.cpu_secs).max(0.0),
                    None => member.cpu_secs,
                };
                ProcessRate {
                    pid: member.pid,
                    cores: (newest.cpu_cores.is_some() && secs > 0.0).then(|| cpu / secs),
                    read_per_sec: per_sec(member.read_bytes, base.and_then(|b| b.read_bytes)),
                    written_per_sec: per_sec(
                        member.written_bytes,
                        base.and_then(|b| b.written_bytes),
                    ),
                }
            })
            .collect()
    }

    /// A sparkline's values over the newest run's samples in the range (all of them for
    /// `None`), at most [`MAX_POINTS`]. Each rate is over the interval that ends at its
    /// sample: since the run's previous sample, or since the spawn for its first, over at
    /// least a second; an interval under [`MIN_INTERVAL_SECS`] is joined to the one before
    /// it. A sparkline draws no gap, so a rate over one ([`spans_gap`]) is left out. Empty
    /// while the newest sample cannot read what it plots.
    pub fn spark(&self, kind: SparkKind, span: Option<Duration>, now: SystemTime) -> Vec<f64> {
        let Some(run) = self.points.last().map(|p| p.run) else {
            return Vec::new();
        };
        // Nothing to plot while the OS refuses the counter: a flat line would read as zero.
        let unreadable = match kind {
            SparkKind::Cpu => self.latest().is_some_and(|s| s.cpu_cores.is_none()),
            SparkKind::Memory => false,
            SparkKind::Written => self.points.last().is_some_and(|p| p.written.is_none()),
        };
        if unreadable {
            return Vec::new();
        }
        let start = self.window_start(span, now);
        let cutoff = span.and_then(|span| now.checked_sub(span));
        let values: Vec<f64> = self.points[start..]
            .iter()
            .enumerate()
            .filter(|(_, point)| point.run == run && cutoff.is_none_or(|cutoff| point.at >= cutoff))
            .filter_map(|(index, point)| {
                let from = self.interval_start(start + index);
                let (secs, base_cpu, base_written) = match from {
                    Some(p) => (point.run_secs - p.run_secs, p.cpu_secs, p.written),
                    None => (point.run_secs.max(MIN_RATE_SECS), 0.0, Some(0)),
                };
                Some(match kind {
                    SparkKind::Memory => point.memory as f64,
                    _ if from.is_some_and(|p| spans_gap(p, point)) => return None,
                    _ if secs <= 0.0 => 0.0,
                    SparkKind::Cpu => (point.cpu_secs - base_cpu).max(0.0) / secs,
                    SparkKind::Written => growth(base_written, point.written).unwrap_or(0.0) / secs,
                })
            })
            .collect();
        downsample(&values, MAX_POINTS)
    }

    /// A chart of the samples in the range (all of them for `None`): every sample, each rate
    /// over the interval that ends at it (the first of a run's since the spawn, over at least
    /// a second; one under [`MIN_INTERVAL_SECS`] joined to the one before), the computer's
    /// figures from its newest sample at or before it. A restart, or more than [`GAP`] between
    /// two samples, leaves a gap: a point between them without a value. The sample after a gap
    /// has no rate either ([`spans_gap`]). A series with no value in the range is left out: CPU
    /// or I/O the system does not report, or a computer that is not read.
    pub fn chart(
        &self,
        kind: ChartKind,
        span: Option<Duration>,
        now: SystemTime,
        machine: &MachineHistory,
    ) -> ChartData {
        let (first, second) = match kind {
            ChartKind::Cpu => (
                ("This node", "chart-series-1"),
                ("Whole computer", "chart-series-muted"),
            ),
            ChartKind::Memory => (
                ("This node", "chart-series-1"),
                ("In use on this computer", "chart-series-muted"),
            ),
            ChartKind::Io => (("Read", "chart-series-1"), ("Written", "chart-series-2")),
        };
        let start = self.window_start(span, now);
        let window = &self.points[start..];
        let cutoff = span.and_then(|span| now.checked_sub(span));
        let mut times = Vec::with_capacity(window.len());
        let mut values: [Vec<f64>; 2] = [
            Vec::with_capacity(window.len()),
            Vec::with_capacity(window.len()),
        ];
        let mut drawn: Option<&Point> = None;
        for (index, point) in window.iter().enumerate() {
            // The point before the range only starts the first interval.
            if cutoff.is_some_and(|cutoff| point.at < cutoff) {
                continue;
            }
            if let Some(last) = drawn {
                let apart = point.at.duration_since(last.at).unwrap_or_default();
                if point.run != last.run || apart > GAP {
                    times.push(last.at + apart / 2);
                    values[0].push(f64::NAN);
                    values[1].push(f64::NAN);
                }
            }
            drawn = Some(point);
            let (secs, base) = match self.interval_start(start + index) {
                Some(p) => (point.run_secs - p.run_secs, Some(p)),
                None => (point.run_secs.max(MIN_RATE_SECS), None),
            };
            let missed = base.is_some_and(|p| spans_gap(p, point));
            let rate = |now: Option<u64>, then: Option<u64>| -> f64 {
                if missed {
                    return f64::NAN;
                }
                let grown = match base {
                    Some(_) => growth(then, now),
                    None => now.map(|bytes| bytes as f64),
                };
                grown.map_or(f64::NAN, |bytes| bytes / secs)
            };
            let computer = machine.at(point.at, GAP);
            let pair = match kind {
                ChartKind::Cpu => (
                    if point.cpu_known && !missed {
                        (point.cpu_secs - base.map_or(0.0, |p| p.cpu_secs)).max(0.0) / secs
                    } else {
                        f64::NAN
                    },
                    computer
                        .and_then(|machine| machine.cpu_busy_cores)
                        .unwrap_or(f64::NAN),
                ),
                ChartKind::Memory => (
                    point.memory as f64,
                    computer
                        .and_then(|machine| {
                            let available = machine.memory_available_bytes?;
                            Some(machine.memory_total_bytes.saturating_sub(available) as f64)
                        })
                        .unwrap_or(f64::NAN),
                ),
                ChartKind::Io => (
                    rate(point.read, base.and_then(|p| p.read)),
                    rate(point.written, base.and_then(|p| p.written)),
                ),
            };
            times.push(point.at);
            values[0].push(pair.0);
            values[1].push(pair.1);
        }
        let series = [first, second]
            .into_iter()
            .zip(values)
            .filter(|(_, values)| values.iter().any(|value| value.is_finite()))
            .map(|((name, class), values)| Series {
                name,
                class,
                values,
            })
            .collect::<Vec<_>>();
        if series.is_empty() {
            return ChartData::default();
        }
        ChartData { times, series }
    }

    /// The tree's mean memory over the `span` up to its newest sample, within the newest run:
    /// steadier than one sample, for choosing the node that carries the memory verdict. `None`
    /// without a sample.
    pub fn memory_mean(&self, span: Duration) -> Option<u64> {
        let newest = self.points.last()?;
        let cutoff = newest.at.checked_sub(span);
        let (sum, count) = self
            .points
            .iter()
            .rev()
            .take_while(|point| {
                point.run == newest.run && cutoff.is_none_or(|cutoff| point.at >= cutoff)
            })
            .fold((0u128, 0u128), |(sum, count), point| {
                (sum + u128::from(point.memory), count + 1)
            });
        u64::try_from(sum / count.max(1)).ok()
    }

    /// The newest run as its last sample left it. Its length is on the wall clock, from the
    /// spawn, so it counts a sleep of the computer that `run_secs` misses; its average cores
    /// are over `run_secs`, the time it was awake to use them.
    pub fn last_run(&self) -> Option<RunSummary> {
        let point = self.points.last()?;
        // The newest whole sample is the newest point's: `push` adds both or neither.
        let sample = self.latest()?;
        let cpu_known = sample.cpu_cores.is_some();
        let awake = Duration::try_from_secs_f64(point.run_secs.max(0.0)).unwrap_or_default();
        // A wall clock stepped back since the spawn would make the run shorter than it was
        // awake, or end it before it began.
        let length = point
            .at
            .duration_since(sample.spawned_at)
            .unwrap_or_default()
            .max(awake);
        Some(RunSummary {
            run: point.run,
            started_at: sample.spawned_at,
            ended_at: point.at,
            length,
            avg_cores: (cpu_known && point.run_secs > 0.0).then(|| point.cpu_secs / point.run_secs),
            peak: point.peak,
            read: point.read,
            written: point.written,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use launcher_types::{MachineResources, Platform, ProcessUsage};

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// A one-process sample of `run`, `run_secs` into it, spawned at 1000 s.
    fn sample(run: u64, run_secs: u64, cpu: f64, written: u64) -> NodeResources {
        NodeResources {
            run,
            at: at(1000 + run_secs),
            spawned_at: at(1000),
            run_secs: run_secs as f64,
            platform: Platform::Linux,
            cpu_secs: cpu,
            cpu_cores: Some(1.0),
            memory_bytes: 1000 + run_secs,
            peak_memory_bytes: 2000,
            committed_bytes: None,
            read_bytes: Some(written / 2),
            written_bytes: Some(written),
            processes: 1,
            threads: Some(68),
            descriptors: Some(412),
            members: vec![ProcessUsage {
                pid: 42,
                parent: None,
                name: "zebrad".into(),
                started_at: at(1000),
                cpu_secs: cpu,
                memory_bytes: Some(1000 + run_secs),
                read_bytes: Some(written / 2),
                written_bytes: Some(written),
                threads: Some(68),
            }],
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn repeats_are_ignored_and_the_history_is_bounded() {
        let mut history = ResourceHistory::default();
        assert_eq!(history.latest(), None);
        history.push(&sample(1, 5, 1.0, 0));
        history.push(&sample(1, 5, 1.0, 0));
        assert_eq!(history.points.len(), 1, "the same sample twice");
        // A new run starts its own counters.
        history.push(&sample(2, 0, 0.0, 0));
        assert_eq!(history.points.len(), 2);
        for secs in 1..(MAX_SAMPLES as u64 + 10) {
            history.push(&sample(2, secs * 5, secs as f64, secs));
        }
        assert_eq!(history.points.len(), MAX_SAMPLES);
        assert_eq!(history.whole.len(), WHOLE_SAMPLES);
        assert_eq!(
            history.latest().map(|s| s.run_secs),
            Some(((MAX_SAMPLES as u64 + 9) * 5) as f64)
        );
    }

    #[test]
    fn rates_are_over_the_last_minute_within_runs() {
        let mut history = ResourceHistory::default();
        // Run 1 burns 4 cores; run 2 starts 100 s later and burns 2.
        for secs in (0..=60).step_by(5) {
            history.push(&sample(1, secs, 4.0 * secs as f64, 1_000_000 * secs));
        }
        let now = at(1060);
        assert!(close(history.cpu_cores(RATE_WINDOW, now).unwrap(), 4.0));
        let (read, written) = history.io_rates(RATE_WINDOW, now);
        assert!(close(written.unwrap(), 1_000_000.0));
        assert!(close(read.unwrap(), 500_000.0));
        // A stale history gives no rate.
        assert_eq!(history.cpu_cores(RATE_WINDOW, at(2000)), None);

        // The first sample of run 2 has nothing to pair with in its run: its own rate.
        let mut first = sample(2, 100, 200.0, 0);
        first.at = at(1170);
        first.cpu_cores = Some(2.0);
        history.push(&first);
        assert!(close(
            history.cpu_cores(RATE_WINDOW, at(1170)).unwrap(),
            2.0
        ));
        // Its I/O: the totals since the spawn.
        let (_, written) = history.io_rates(RATE_WINDOW, at(1170));
        assert!(close(written.unwrap(), 0.0));
        // The pair across the two runs never counts.
        let mut second = sample(2, 105, 210.0, 50);
        second.at = at(1175);
        history.push(&second);
        assert!(close(
            history.cpu_cores(RATE_WINDOW, at(1175)).unwrap(),
            2.0
        ));
        assert!(close(
            history.io_rates(RATE_WINDOW, at(1175)).1.unwrap(),
            10.0
        ));
    }

    #[test]
    fn a_restart_starts_the_rates_afresh() {
        // Run 1 burns 4 cores for 15 s, and run 2 starts within the same minute.
        let mut history = ResourceHistory::default();
        for secs in (0..=15).step_by(5) {
            history.push(&sample(1, secs, 4.0 * secs as f64, 1_000_000 * secs));
        }
        let mut first = sample(2, 4, 3.0, 400);
        first.at = at(1020);
        first.cpu_cores = Some(0.75);
        history.push(&first);
        let now = at(1020);
        assert!(close(history.cpu_cores(RATE_WINDOW, now).unwrap(), 0.75));
        let (read, written) = history.io_rates(RATE_WINDOW, now);
        assert!(close(read.unwrap(), 50.0), "{read:?}");
        assert!(close(written.unwrap(), 100.0), "{written:?}");
    }

    #[test]
    fn rates_right_at_the_spawn_are_over_a_second() {
        // The first sample, 2 ms after the spawn: the exec already read 147,456 bytes from a
        // cold disk and used 10 ms of CPU, and zebrad started 3 ms before the sample.
        let mut first = sample(1, 0, 0.01, 0);
        first.run_secs = 0.002;
        first.at = at(1000) + Duration::from_millis(3);
        first.read_bytes = Some(147_456);
        first.members[0].read_bytes = Some(147_456);
        let mut history = ResourceHistory::default();
        history.push(&first);
        let now = first.at;
        let (read, written) = history.io_rates(RATE_WINDOW, now);
        assert!(close(read.unwrap(), 147_456.0), "{read:?}");
        assert!(close(written.unwrap(), 0.0));
        let rates = history.process_rates();
        assert!(close(rates[0].cores.unwrap(), 0.01), "{rates:?}");
        assert!(
            close(rates[0].read_per_sec.unwrap(), 147_456.0),
            "{rates:?}"
        );
        assert_eq!(history.spark(SparkKind::Cpu, None, now), vec![0.01]);
    }

    #[test]
    fn unknown_cpu_and_io_give_no_rate() {
        let mut history = ResourceHistory::default();
        let mut blind = sample(1, 5, 0.0, 0);
        blind.cpu_cores = None;
        blind.read_bytes = None;
        blind.written_bytes = None;
        history.push(&blind);
        assert_eq!(history.cpu_cores(RATE_WINDOW, at(1005)), None);
        assert_eq!(history.io_rates(RATE_WINDOW, at(1005)), (None, None));
        assert!(history.spark(SparkKind::Written, None, at(1005)).is_empty());
        assert!(history.spark(SparkKind::Cpu, None, at(1005)).is_empty());
        assert_eq!(history.last_run().unwrap().avg_cores, None);
    }

    #[test]
    fn process_rates_use_the_kept_minute() {
        let mut history = ResourceHistory::default();
        for secs in (0..=30).step_by(5) {
            history.push(&sample(1, secs, 2.0 * secs as f64, 100 * secs));
        }
        // A child appears in the newest sample only, 5 s after it started.
        let mut newest = sample(1, 35, 70.0, 3500);
        newest.members.push(ProcessUsage {
            pid: 43,
            parent: Some(42),
            name: "sh".into(),
            started_at: at(1030),
            cpu_secs: 1.0,
            memory_bytes: Some(10),
            read_bytes: None,
            written_bytes: Some(500),
            threads: Some(1),
        });
        history.push(&newest);
        let rates = history.process_rates();
        assert_eq!(rates.len(), 2);
        assert_eq!(rates[0].pid, 42);
        assert!(close(rates[0].cores.unwrap(), 2.0), "{rates:?}");
        assert!(close(rates[0].written_per_sec.unwrap(), 100.0));
        assert!(close(rates[0].read_per_sec.unwrap(), 50.0));
        assert_eq!(rates[1].pid, 43);
        assert!(
            close(rates[1].cores.unwrap(), 0.2),
            "since it started: {rates:?}"
        );
        assert!(close(rates[1].written_per_sec.unwrap(), 100.0));
        assert_eq!(rates[1].read_per_sec, None);
    }

    #[test]
    fn sparks_cover_the_newest_run() {
        let mut history = ResourceHistory::default();
        history.push(&sample(1, 5, 50.0, 0));
        history.push(&sample(1, 10, 100.0, 0));
        for (secs, cpu) in [(5, 10.0), (10, 25.0), (15, 30.0)] {
            let mut s = sample(2, secs, cpu, 1000 * secs);
            s.at = at(2000 + secs);
            history.push(&s);
        }
        let now = at(2015);
        assert_eq!(
            history.spark(SparkKind::Cpu, None, now),
            vec![2.0, 3.0, 1.0],
            "the first since the spawn, then per interval"
        );
        assert_eq!(
            history.spark(SparkKind::Memory, None, now),
            vec![1005.0, 1010.0, 1015.0]
        );
        assert_eq!(
            history.spark(SparkKind::Written, None, now),
            vec![1000.0, 1000.0, 1000.0]
        );
        // A range that starts inside the run keeps the interval that ends in it.
        assert_eq!(
            history.spark(SparkKind::Cpu, Some(Duration::from_secs(7)), now),
            vec![3.0, 1.0]
        );
        assert!(
            ResourceHistory::default()
                .spark(SparkKind::Cpu, None, now)
                .is_empty()
        );
    }

    #[test]
    fn an_interval_of_a_few_milliseconds_is_joined_to_the_one_before() {
        // A run idles at 0.05 cores and writes 1 kB/s, read every 5 s. It exits just after its
        // reading at 15 s, and the hub's final reading comes 5 ms after that one, with one more
        // 10 ms clock tick of CPU and 500 bytes more written.
        let mut history = ResourceHistory::default();
        for (secs, cpu) in [(5, 0.25), (10, 0.5), (15, 0.75)] {
            history.push(&sample(1, secs, cpu, 1000 * secs));
        }
        let mut last = sample(1, 15, 0.76, 15_500);
        last.run_secs = 15.005;
        last.at = at(1015) + Duration::from_millis(5);
        history.push(&last);
        let now = last.at;
        // Over the 5.005 s from the reading at 10 s, not 2 cores over the last 5 ms.
        let cores = (0.76 - 0.5) / (15.005 - 10.0);
        let written = 5_500.0 / (15.005 - 10.0);

        let cpu = history.spark(SparkKind::Cpu, None, now);
        assert_eq!(cpu.len(), 4, "{cpu:?}");
        assert!(close(cpu[2], 0.05) && close(cpu[3], cores), "{cpu:?}");
        let disk = history.spark(SparkKind::Written, None, now);
        assert!(close(disk[3], written), "{disk:?}");
        // A range that starts between the two readings: the interval starts before the point
        // the range keeps to start it.
        let recent = history.spark(SparkKind::Cpu, Some(Duration::from_millis(3)), now);
        assert_eq!(recent.len(), 1, "{recent:?}");
        assert!(close(recent[0], cores), "{recent:?}");

        let none = MachineHistory::default();
        let chart = |kind, span| history.chart(kind, span, now, &none);
        let cpu = values(&chart(ChartKind::Cpu, None), 0);
        assert_eq!(cpu.len(), 4, "{cpu:?}");
        assert!(cpu[3].is_some_and(|value| close(value, cores)), "{cpu:?}");
        let disk = values(&chart(ChartKind::Io, None), 1);
        assert!(
            disk[3].is_some_and(|value| close(value, written)),
            "{disk:?}"
        );
        let recent = chart(ChartKind::Cpu, Some(Duration::from_millis(3)));
        assert_eq!(recent.times, vec![now]);
        assert!(
            values(&recent, 0)[0].is_some_and(|value| close(value, cores)),
            "{:?}",
            values(&recent, 0)
        );
    }

    /// The computer at `secs`, with `busy` cores and 4 GiB of 16 in use.
    fn computer(secs: u64, busy: f64) -> MachineResources {
        MachineResources {
            at: at(secs),
            logical_cpus: 8,
            cpu_busy_cores: Some(busy),
            memory_total_bytes: 16 << 30,
            memory_available_bytes: Some(12 << 30),
            swap_total_bytes: None,
            swap_used_bytes: None,
            commit_bytes: None,
            commit_limit_bytes: None,
            pressure: None,
            volumes: Vec::new(),
        }
    }

    fn values(data: &ChartData, series: usize) -> Vec<Option<f64>> {
        data.series[series]
            .values
            .iter()
            .map(|value| value.is_finite().then_some(*value))
            .collect()
    }

    #[test]
    fn charts_plot_every_sample_with_gaps() {
        let mut history = ResourceHistory::default();
        // Run 1 burns 2 cores and writes 1 MB/s; the UI misses its samples from 20 s to 60 s.
        for secs in [5, 10, 15, 20, 60] {
            history.push(&sample(1, secs, 2.0 * secs as f64, 1_000_000 * secs));
        }
        // Run 2 starts 40 s later and burns 1 core.
        for secs in [5, 10] {
            let mut s = sample(2, secs, secs as f64, 0);
            s.at = at(1100 + secs);
            history.push(&s);
        }
        let mut machine = MachineHistory::default();
        for secs in (1000..=1110).step_by(5) {
            machine.push(&computer(secs, 3.0));
        }
        let now = at(1110);
        let cpu = history.chart(ChartKind::Cpu, None, now, &machine);
        let names: Vec<_> = cpu.series.iter().map(|s| (s.name, s.class)).collect();
        assert_eq!(
            names,
            vec![
                ("This node", "chart-series-1"),
                ("Whole computer", "chart-series-muted")
            ]
        );
        let two = Some(2.0);
        assert_eq!(
            values(&cpu, 0),
            vec![two, two, two, two, None, None, None, Some(1.0), Some(1.0)],
            "a gap after 40 s without samples, no rate over them, and a gap at the restart"
        );
        assert_eq!(cpu.times[4], at(1040), "half way between the two samples");
        assert_eq!(cpu.times[6], at(1083) - Duration::from_millis(500));
        assert_eq!(values(&cpu, 1)[0], Some(3.0));
        assert_eq!(values(&cpu, 1)[4], None);

        let memory = history.chart(ChartKind::Memory, None, now, &machine);
        assert_eq!(memory.series[1].name, "In use on this computer");
        assert_eq!(values(&memory, 0)[0], Some(1005.0));
        assert_eq!(values(&memory, 1)[0], Some((4u64 << 30) as f64));

        let io = history.chart(ChartKind::Io, None, now, &machine);
        let names: Vec<_> = io.series.iter().map(|s| (s.name, s.class)).collect();
        assert_eq!(
            names,
            vec![("Read", "chart-series-1"), ("Written", "chart-series-2")]
        );
        let mb = Some(1_000_000.0);
        assert_eq!(values(&io, 1)[..5], [mb, mb, mb, mb, None]);
        assert_eq!(values(&io, 1)[5], None, "no rate over the 40 s it missed");
        assert_eq!(
            values(&io, 1)[7],
            Some(0.0),
            "the restart's first, since its spawn"
        );
        assert_eq!(values(&io, 0)[0], Some(500_000.0));
        // The tooltip's total: of both lines at a sample, a dash at a gap and at the restart,
        // where nothing was measured.
        let total = |index| crate::charts::Unit::BytesPerSec.full(io.total_at(index));
        assert_eq!(total(0), "1.5 MB/s");
        assert_eq!((total(4).as_str(), total(6).as_str()), ("—", "—"));

        // A range: its first rate is over the interval that ends in it.
        let recent = history.chart(ChartKind::Cpu, Some(Duration::from_secs(7)), now, &machine);
        assert_eq!(recent.times, vec![at(1105), at(1110)]);
        assert_eq!(values(&recent, 0), vec![Some(1.0), Some(1.0)]);
    }

    #[test]
    fn a_rate_over_a_hidden_page_is_not_the_last_minutes() {
        // A node syncs at 3 cores and 50 MB/s, read every 5 s for 10 min. The page is then
        // hidden for an hour, which gets it no tick: the node syncs on for 55 min, reaches the
        // tip and idles at 0.2 cores and 0.1 MB/s. Shown again, the tick brings its newest
        // sample, whose own rate is the idle one.
        let mut history = ResourceHistory::default();
        for secs in (5..=600).step_by(5) {
            history.push(&sample(1, secs, 3.0 * secs as f64, 50_000_000 * secs));
        }
        let mut shown = sample(
            1,
            4200,
            1800.0 + 3.0 * 3300.0 + 0.2 * 300.0,
            30_000_000_000 + 165_000_000_000 + 30_000_000,
        );
        shown.cpu_cores = Some(0.2);
        history.push(&shown);
        let now = shown.at;
        // Not the hour's 2.77 cores and 54 MB/s as the last minute's.
        assert_eq!(history.cpu_cores(RATE_WINDOW, now), Some(0.2));
        assert_eq!(history.io_rates(RATE_WINDOW, now), (None, None));
        let quarter = Some(Duration::from_secs(15 * 60));
        assert!(history.spark(SparkKind::Cpu, quarter, now).is_empty());
        assert!(history.spark(SparkKind::Written, quarter, now).is_empty());
        assert_eq!(history.spark(SparkKind::Memory, quarter, now), vec![5200.0]);
        let all = history.spark(SparkKind::Cpu, None, now);
        assert!(all.iter().all(|&cores| close(cores, 3.0)), "{all:?}");
        let none = MachineHistory::default();
        let cpu = values(&history.chart(ChartKind::Cpu, None, now, &none), 0);
        assert_eq!(cpu.last(), Some(&None), "{cpu:?}");

        // The next sample has an interval of its own.
        let mut next = sample(1, 4205, shown.cpu_secs + 1.0, 195_030_500_000);
        next.cpu_cores = Some(0.2);
        history.push(&next);
        let now = next.at;
        assert!(close(history.cpu_cores(RATE_WINDOW, now).unwrap(), 0.2));
        let (_, written) = history.io_rates(RATE_WINDOW, now);
        assert!(close(written.unwrap(), 100_000.0), "{written:?}");
        let cpu = history.spark(SparkKind::Cpu, quarter, now);
        assert_eq!(cpu.len(), 1);
        assert!(close(cpu[0], 0.2), "{cpu:?}");

        // A sleep of the computer is no gap: the run's clock stopped with it, so the interval
        // across it is the 5 s the node was awake.
        let mut woken = sample(1, 4210, next.cpu_secs + 1.0, 195_031_000_000);
        woken.at = next.at + Duration::from_secs(3600 + 5);
        history.push(&woken);
        let (_, written) = history.io_rates(RATE_WINDOW, woken.at);
        assert!(close(written.unwrap(), 100_000.0), "{written:?}");
    }

    #[test]
    fn charts_leave_out_what_is_not_read() {
        let mut history = ResourceHistory::default();
        for secs in [5, 10] {
            let mut blind = sample(1, secs, 0.0, 0);
            blind.cpu_cores = None;
            blind.read_bytes = None;
            blind.written_bytes = None;
            history.push(&blind);
        }
        let now = at(1010);
        // No computer either: the CPU chart has nothing to draw.
        let none = MachineHistory::default();
        assert_eq!(
            history.chart(ChartKind::Cpu, None, now, &none),
            ChartData::default()
        );
        assert_eq!(
            history.chart(ChartKind::Io, None, now, &none),
            ChartData::default()
        );
        let memory = history.chart(ChartKind::Memory, None, now, &none);
        assert_eq!(memory.series.len(), 1);
        assert_eq!(memory.series[0].name, "This node");
        // With the computer, its line alone.
        let mut machine = MachineHistory::default();
        machine.push(&computer(1004, 2.5));
        machine.push(&computer(1009, 2.5));
        let cpu = history.chart(ChartKind::Cpu, None, now, &machine);
        assert_eq!(cpu.series.len(), 1);
        assert_eq!(cpu.series[0].name, "Whole computer");
        assert!(
            ResourceHistory::default()
                .chart(ChartKind::Memory, None, now, &machine)
                .series
                .is_empty()
        );
    }

    #[test]
    fn memory_is_averaged_over_the_newest_runs_minute() {
        assert_eq!(ResourceHistory::default().memory_mean(RATE_WINDOW), None);
        let mut history = ResourceHistory::default();
        // Run 1's memory is 1000 + its seconds: 1005 to 1100.
        for secs in (5..=100).step_by(5) {
            history.push(&sample(1, secs, 0.0, 0));
        }
        // The samples from 40 s to 100 s: 1040 to 1100.
        assert_eq!(history.memory_mean(RATE_WINDOW), Some(1070));
        // A new run's first sample stands alone.
        let mut first = sample(2, 5, 0.0, 0);
        first.at = at(1200);
        history.push(&first);
        assert_eq!(history.memory_mean(RATE_WINDOW), Some(1005));
    }

    #[test]
    fn the_last_run_is_the_newest_runs_last_sample() {
        assert_eq!(ResourceHistory::default().last_run(), None);
        let mut history = ResourceHistory::default();
        history.push(&sample(1, 100, 50.0, 0));
        history.push(&sample(2, 3600, 7200.0, 4_000_000));
        let summary = history.last_run().unwrap();
        assert_eq!(summary.run, 2);
        assert_eq!(summary.length, Duration::from_secs(3600));
        assert_eq!(summary.ended_at, at(4600));
        assert_eq!(summary.started_at, at(1000));
        assert!(close(summary.avg_cores.unwrap(), 2.0));
        assert_eq!(summary.peak, 2000);
        assert_eq!(summary.written, Some(4_000_000));
        assert_eq!(summary.read, Some(2_000_000));
    }

    #[test]
    fn a_run_that_spans_a_sleep_reads_its_wall_clock_length() {
        // Spawned at T, the run is read 5 s in; the computer then sleeps 6 h, so the run is
        // read again at T + 9 h with only 3 h of the monotonic clock behind it.
        let t = 1_800_000_000;
        let mut history = ResourceHistory::default();
        let mut first = sample(1, 5, 5.0, 0);
        first.at = at(t + 5);
        first.spawned_at = at(t);
        history.push(&first);
        // 3 h 5 s awake, at 2 cores.
        let mut last = sample(1, 10_805, 21_610.0, 0);
        last.at = at(t + 9 * 3600);
        last.spawned_at = at(t);
        history.push(&last);
        let summary = history.last_run().unwrap();
        assert_eq!(summary.length, Duration::from_secs(9 * 3600));
        assert_eq!(summary.started_at, last.spawned_at);
        assert_eq!(summary.ended_at, last.at);
        let text = crate::pages::dashboard::resources::last_run_text(&summary);
        assert!(text.ends_with("9 h 0 min"), "{text}");
        // The average is over the time the run was awake: 2 cores, not a third of that.
        assert!(close(summary.avg_cores.unwrap(), 2.0));
    }

    #[test]
    fn a_clock_stepped_back_leaves_a_run_as_long_as_it_was_awake() {
        // The wall clock went back 2 h during a run of 1 h: its last sample is dated before
        // its spawn.
        let mut stepped = sample(1, 3600, 0.0, 0);
        stepped.spawned_at = at(10_000);
        stepped.at = at(10_000 + 3600 - 2 * 3600);
        let mut history = ResourceHistory::default();
        history.push(&stepped);
        let summary = history.last_run().unwrap();
        assert_eq!(summary.length, Duration::from_secs(3600));
        assert_eq!(summary.started_at, at(10_000));
    }
}
