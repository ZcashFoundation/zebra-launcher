//! The Resources card (docs/RESOURCES.md): what the node's process tree uses, from the samples
//! the backend takes every 5 s from the spawn to the end of the run. Four tiles (CPU, Memory,
//! Disk or I/O, Processes) with one-minute rates, sparklines and three charts of the stored
//! history over the dashboard's range ([`crate::series`]), the table of the tree's processes,
//! and a line about the computer. The card stays hidden until
//! the node's first sample; a stopped node shows its last run, never live-looking numbers, and
//! a running node whose sampler stopped says it is not measured until the next run. Only the
//! Memory tile takes a tone: the warning while the verdict's memory rule holds
//! ([`MEMORY_RULES`]). The sentences are pure functions, tested natively.

use std::time::SystemTime;

use launcher_types::{
    MachineResources, NodeId, NodeInfo, NodeResources, Platform, history::SeriesKind,
};
use leptos::prelude::*;

use crate::{
    charts::{
        ChartData, Range, Unit, byte_rate, hhmm,
        line_chart::LineChart,
        tz_offset_min_at, uptime_text,
        widgets::{StatTile, Tone},
    },
    format::{bytes, cores, cores_number, mem_bytes, mem_of, share, thousands},
    insights::SyncStage,
    machine_history::volume_fresh,
    resource_history::{ProcessRate, RATE_WINDOW, RunSummary},
    series::{self, DashSeries, Line, Of},
};

use super::{Dash, tiles::MEMORY_RULES};

/// The card's subtitle: `zebrad and the processes it started · every 5 s`. On Windows the job
/// holds every process the node starts, so it says `every process`; on Unix a process that
/// leaves the group and is orphaned before it is first seen is missed.
pub fn subtitle(root: &str, platform: Platform) -> String {
    let which = if platform.tree_is_exact() {
        "every process"
    } else {
        "the processes"
    };
    format!("{root} and {which} it started · every 5 s")
}

/// What the figures mean on `platform`, said once instead of on every number.
pub fn basis_line(platform: Platform) -> String {
    let io = match platform {
        Platform::Linux => Some("disk bytes at the storage layer"),
        Platform::Macos => None,
        Platform::Windows => Some("I/O counts files, network and devices"),
    };
    match io {
        Some(io) => format!("{} · {io}", platform.memory_label()),
        None => platform.memory_label().to_owned(),
    }
}

/// The CPU tile's detail: the share of the computer, then why it is high while the node syncs
/// and the tree uses half the CPUs or more (`70 % of 8 CPUs · syncing uses every CPU`), or
/// the run's average otherwise (`3 % of 8 CPUs · 2.1 on average this run`).
pub fn cpu_detail(
    cores_now: Option<f64>,
    logical_cpus: Option<u32>,
    syncing: bool,
    run_average: Option<f64>,
) -> String {
    let mut parts = Vec::with_capacity(2);
    let cpus = logical_cpus.filter(|&cpus| cpus > 0);
    if let (Some(cores_now), Some(cpus)) = (cores_now, cpus) {
        parts.push(format!(
            "{} of {cpus} CPUs",
            share(cores_now / f64::from(cpus))
        ));
    }
    let busy = cores_now
        .zip(cpus)
        .is_some_and(|(cores, cpus)| cores / f64::from(cpus) >= 0.5);
    if syncing && busy {
        parts.push("syncing uses every CPU".to_owned());
    } else if let Some(average) = run_average {
        parts.push(format!("{} on average this run", cores_number(average)));
    }
    parts.join(" · ")
}

/// The Memory tile's detail: `38 % of 16 GiB · peak 6.4 GiB`, and on Windows the commit
/// charge, `· 7.0 GiB committed`.
pub fn memory_detail(memory: u64, total: Option<u64>, peak: u64, committed: Option<u64>) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(total) = total.filter(|&total| total > 0) {
        parts.push(format!(
            "{} of {}",
            share(memory as f64 / total as f64),
            mem_bytes(total)
        ));
    }
    parts.push(format!("peak {}", mem_bytes(peak)));
    if let Some(committed) = committed {
        parts.push(format!("{} committed", mem_bytes(committed)));
    }
    parts.join(" · ")
}

/// The Disk (or I/O) tile's value over the last minute, on two lines: `35.0 MB/s read`,
/// `95.0 MB/s written`. A no-break space joins each figure to its unit, so a narrow tile
/// breaks before the word, never inside the figure; the Processes tile does the same.
pub fn io_value(read: Option<f64>, written: Option<f64>) -> String {
    match (read, written) {
        (None, None) => "—".to_owned(),
        (read, written) => {
            let rate = |rate: Option<f64>| {
                rate.map_or_else(
                    || "—".to_owned(),
                    |rate| byte_rate(rate).replace(' ', "\u{a0}"),
                )
            };
            format!("{} read\n{} written", rate(read), rate(written))
        }
    }
}

/// The Disk (or I/O) tile's detail: the run's totals, `12.3 GB read, 40.1 GB written this
/// run`, and on Windows what the counters count.
pub fn io_detail(read: Option<u64>, written: Option<u64>, platform: Platform) -> String {
    let total = |value: Option<u64>| value.map_or_else(|| "—".to_owned(), bytes);
    let totals = if read.is_none() && written.is_none() {
        "the system does not report them".to_owned()
    } else {
        format!("{} read, {} written this run", total(read), total(written))
    };
    match platform {
        Platform::Windows => format!("{totals} · files, network and devices"),
        Platform::Linux | Platform::Macos => totals,
    }
}

/// The Processes tile's value, on two lines: `1 process`, `68 threads`; `2 processes` alone
/// without a thread count.
pub fn processes_value(processes: u32, threads: Option<u32>) -> String {
    let processes = match processes {
        1 => "1\u{a0}process".to_owned(),
        n => format!("{}\u{a0}processes", thousands(u64::from(n))),
    };
    match threads {
        Some(1) => format!("{processes}\n1\u{a0}thread"),
        Some(threads) => format!(
            "{processes}\n{}\u{a0}threads",
            thousands(u64::from(threads))
        ),
        None => processes,
    }
}

/// The Processes tile's detail: `412 open files`, `1,204 handles`.
pub fn descriptors_detail(descriptors: Option<u32>, platform: Platform) -> String {
    descriptors.map_or_else(String::new, |count| {
        format!(
            "{} {}",
            thousands(u64::from(count)),
            platform.descriptors_label()
        )
    })
}

/// What a stopped node's card says about its last run: `last run: average 2.1 cores · peak
/// 6.8 GiB · read 1,234.5 GB, wrote 340.2 GB · 3 h 12 min`, the run's length on the wall
/// clock ([`RunSummary::length`]). The copied summary has the same line.
pub fn last_run_text(summary: &RunSummary) -> String {
    let mut parts = Vec::with_capacity(4);
    if let Some(average) = summary.avg_cores {
        parts.push(format!("average {}", cores(average)));
    }
    parts.push(format!("peak {}", mem_bytes(summary.peak)));
    match (summary.read, summary.written) {
        (Some(read), Some(written)) => {
            parts.push(format!("read {}, wrote {}", bytes(read), bytes(written)));
        }
        (Some(read), None) => parts.push(format!("read {}", bytes(read))),
        (None, Some(written)) => parts.push(format!("wrote {}", bytes(written))),
        (None, None) => {}
    }
    parts.push(uptime_text(summary.length));
    format!("last run: {}", parts.join(" · "))
}

/// The name the card gives the node's first process: its kind's program, else the name the
/// newest sample has for it, else `The node`.
pub fn root_name(info: &NodeInfo, latest: Option<&NodeResources>) -> String {
    info.kind
        .program()
        .map(str::to_owned)
        .or_else(|| {
            latest
                .and_then(|sample| sample.members.first())
                .map(|member| member.name.clone())
        })
        .unwrap_or_else(|| "The node".to_owned())
}

/// The line under the tiles while no sample is live: the last run's line, unless the newest
/// sample is of the run still going (its first process is the node's `pid`). The backend
/// withdraws the sample when its reader panics, until the next run, and that run is not over.
pub fn idle_line(
    pid: Option<u32>,
    latest: Option<&NodeResources>,
    summary: Option<&RunSummary>,
    root: &str,
) -> Option<String> {
    let sampled_pid = latest
        .and_then(|sample| sample.members.first())
        .map(|member| member.pid);
    if pid.is_some() && pid == sampled_pid {
        Some(format!("Not measured until {root}'s next run"))
    } else {
        summary.map(last_run_text)
    }
}

/// The line about the computer: `This computer: 8 CPUs, 81 % busy · 16 GiB, 4.7 GiB
/// available · swap 0.3 of 2 GiB · 212.4 GB free on the data disk`, with the commit charge on
/// Windows and the memory pressure on macOS. `busy` is the CPUs it kept busy over the last
/// minute; the data disk is the volume that holds `node`'s data folder, while its reading is
/// fresh at `now` ([`volume_fresh`]).
pub fn machine_text(
    machine: &MachineResources,
    busy: Option<f64>,
    node: &NodeId,
    now: SystemTime,
) -> String {
    let cpus = match machine.logical_cpus {
        1 => "1 CPU".to_owned(),
        n => format!("{n} CPUs"),
    };
    let cpu = match busy {
        Some(busy) if machine.logical_cpus > 0 => format!(
            "{cpus}, {} busy",
            share(busy / f64::from(machine.logical_cpus))
        ),
        _ => cpus,
    };
    let memory = match machine.memory_available_bytes {
        Some(available) => format!(
            "{}, {} available",
            mem_bytes(machine.memory_total_bytes),
            mem_bytes(available)
        ),
        None => mem_bytes(machine.memory_total_bytes),
    };
    let mut parts = vec![cpu, memory];
    match (machine.swap_used_bytes, machine.swap_total_bytes) {
        (_, Some(0)) => parts.push("no swap".to_owned()),
        (Some(used), Some(total)) => parts.push(format!("swap {}", mem_of(used, total))),
        _ => {}
    }
    if let (Some(commit), Some(limit)) = (machine.commit_bytes, machine.commit_limit_bytes) {
        parts.push(format!("committed {}", mem_of(commit, limit)));
    }
    if let Some(pressure) = machine.pressure {
        parts.push(format!("memory pressure {}", pressure.as_str()));
    }
    if let Some(volume) = machine
        .volume_of(node)
        .filter(|volume| volume_fresh(volume, now))
    {
        parts.push(format!(
            "{} free on the data disk",
            bytes(volume.free_bytes)
        ));
    }
    format!("This computer: {}", parts.join(" · "))
}

/// One of the card's charts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartKind {
    /// Cores: this node's tree, and the whole computer.
    Cpu,
    /// Bytes: this node's tree, and what is in use on the computer.
    Memory,
    /// Bytes per second read and written by this node's tree.
    Io,
}

impl ChartKind {
    /// The chart's lines, from the stored history.
    fn lines(self) -> [Line; 2] {
        let node = |kind, label, class| Line {
            kind,
            of: Of::Node,
            label,
            class,
        };
        let machine = |kind, label| Line {
            kind,
            of: Of::Machine,
            label,
            class: "chart-series-muted",
        };
        match self {
            ChartKind::Cpu => [
                node(SeriesKind::CpuCores, "This node", "chart-series-1"),
                machine(SeriesKind::CpuCores, "Whole computer"),
            ],
            ChartKind::Memory => [
                node(SeriesKind::Memory, "This node", "chart-series-1"),
                machine(SeriesKind::Memory, "In use on this computer"),
            ],
            ChartKind::Io => [
                node(SeriesKind::ReadRate, "Read", "chart-series-1"),
                node(SeriesKind::WriteRate, "Written", "chart-series-2"),
            ],
        }
    }
}

/// What a chart's frame says with fewer than two points: the history has slid past the
/// range, or the samples are still coming.
pub fn chart_empty_text(has_history: bool, window_empty: bool, range: Range) -> String {
    if has_history && window_empty {
        format!("No samples {}", range.phrase(None))
    } else {
        "Measuring… updates every 30 s".to_owned()
    }
}

/// What one of the card's charts says while it has fewer than two points to draw: that the
/// system does not report what it plots (the newest sample has no CPU figure and the chart no
/// computer line either, or no I/O counters at all), and otherwise [`chart_empty_text`] of the
/// chart's node lines in the stored `series`. They have no samples in the range only once an
/// answer brought them and none has a drawn point there, while the node has no `live` run:
/// a live run's rows are on their way (its first rate is a gap, and the Dashboard asks again
/// every 30 s), so it is still measuring.
pub fn resource_chart_empty_text(
    kind: ChartKind,
    latest: Option<&NodeResources>,
    live: bool,
    data: &ChartData,
    series: &DashSeries,
    range: Range,
) -> String {
    match (kind, latest) {
        (ChartKind::Cpu, Some(sample)) if sample.cpu_cores.is_none() && data.series.is_empty() => {
            "CPU not available".to_owned()
        }
        (ChartKind::Io, Some(sample))
            if sample.read_bytes.is_none() && sample.written_bytes.is_none() =>
        {
            match sample.platform {
                Platform::Linux | Platform::Macos => {
                    "The system does not report disk I/O".to_owned()
                }
                Platform::Windows => "The system does not report I/O".to_owned(),
            }
        }
        _ => {
            let node = || {
                kind.lines()
                    .into_iter()
                    .filter(|line| line.of == Of::Node)
                    .map(|line| line.kind)
            };
            let has_history = !live && node().any(|kind| series.has_points(kind));
            let window_empty = !node().any(|kind| series.drawn_in(kind, range));
            chart_empty_text(has_history, window_empty, range)
        }
    }
}

/// The subtitle of the Disk (or I/O) chart.
pub fn io_chart_subtitle(platform: Platform) -> &'static str {
    match platform {
        Platform::Linux | Platform::Macos => "Read and written per second, at the storage layer",
        Platform::Windows => "Read and written per second: files, network and devices",
    }
}

/// One row of the process table.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessRow {
    pub pid: u32,
    pub name: String,
    /// How far under the first process: 0 for it and for processes whose parent is not in
    /// the tree, 1 for its children and so on.
    pub depth: usize,
    /// The name of the process that started it, when that one is in the table: the indent
    /// shows it, and the row says it to screen readers.
    pub parent: Option<String>,
    pub started_at: SystemTime,
    /// Cores over the last minute, `5.6`.
    pub cpu: String,
    pub memory: String,
    pub read: String,
    pub written: String,
    pub threads: String,
}

/// The process table's rows: the sample's processes in its order (tree order, each process
/// before its children), with the rates of [`ResourceHistory::process_rates`] beside them.
///
/// [`ResourceHistory::process_rates`]: crate::resource_history::ResourceHistory::process_rates
pub fn process_rows(sample: &NodeResources, rates: &[ProcessRate]) -> Vec<ProcessRow> {
    // The rows so far: pid, depth and name.
    let mut listed: Vec<(u32, usize, &str)> = Vec::with_capacity(sample.members.len());
    let dash = || "—".to_owned();
    sample
        .members
        .iter()
        .map(|member| {
            let parent = member
                .parent
                .and_then(|parent| listed.iter().find(|(pid, _, _)| *pid == parent))
                .map(|&(_, depth, name)| (depth + 1, name.to_owned()));
            let depth = parent.as_ref().map_or(0, |(depth, _)| *depth);
            listed.push((member.pid, depth, &member.name));
            let rate = rates.iter().find(|rate| rate.pid == member.pid);
            ProcessRow {
                pid: member.pid,
                name: member.name.clone(),
                depth,
                parent: parent.map(|(_, name)| name),
                started_at: member.started_at,
                cpu: rate
                    .and_then(|rate| rate.cores)
                    .map_or_else(dash, cores_number),
                memory: member.memory_bytes.map_or_else(dash, mem_bytes),
                read: rate
                    .and_then(|rate| rate.read_per_sec)
                    .map_or_else(dash, byte_rate),
                written: rate
                    .and_then(|rate| rate.written_per_sec)
                    .map_or_else(dash, byte_rate),
                threads: member
                    .threads
                    .map_or_else(dash, |threads| thousands(u64::from(threads))),
            }
        })
        .collect()
}

/// The last row when the sample lists fewer processes than the tree has: `and 12 more`.
pub fn more_text(sample: &NodeResources) -> Option<String> {
    let listed = u32::try_from(sample.members.len()).unwrap_or(u32::MAX);
    (sample.processes > listed).then(|| format!("and {} more", sample.processes - listed))
}

/// `value` while the node has a run, a dash otherwise.
fn while_live(
    live: Memo<bool>,
    value: impl Fn() -> String + Send + Sync + 'static,
) -> Signal<String> {
    Signal::derive(move || {
        if live.get() {
            value()
        } else {
            "—".to_owned()
        }
    })
}

/// Whether zebrad's own progress lines say it is catching up. They say so whenever it is
/// behind the tip, also while it has no peers to sync from.
fn is_syncing(stage: Option<SyncStage>) -> bool {
    matches!(
        stage,
        Some(SyncStage::Syncing | SyncStage::Slow | SyncStage::NearTip)
    )
}

/// The card, after the chart grid.
#[component]
pub(super) fn ResourcesCard(dash: Dash) -> impl IntoView {
    let state = dash.state;
    let history = move || state.node().resource_history;
    // The backend publishes a sample: it is live. Otherwise the history's newest sample is the
    // last run's last, or the last before the run's sampler stopped ([`idle_line`]).
    let live = Memo::new(move |_| state.node().resources.with(Option::is_some));
    let latest = Memo::new(move |_| history().with(|history| history.latest().cloned()));
    let shown = move || latest.with(Option::is_some);
    let summary = Memo::new(move |_| history().with(|history| history.last_run()));
    let machine = state.machine;

    let tone = Signal::derive(move || {
        if live.get() {
            Tone::Normal
        } else {
            Tone::Muted
        }
    });
    // From the stored history: each value its own interval's. Nothing to plot while the OS
    // does not report what it plots: a flat line would read as zero.
    let spark = move |kind: SeriesKind, reads: fn(&NodeResources) -> bool| {
        let values = series::memo(dash.series, dash.range, move |series, range| {
            series.spark(kind, range)
        });
        Signal::derive(move || {
            if latest.with(|sample| sample.as_ref().is_some_and(|sample| !reads(sample))) {
                Vec::new()
            } else {
                values.get()
            }
        })
    };

    // CPU: cores over the last minute, and the run's average once the sync is done.
    let cpu_rate = Memo::new(move |_| {
        let now = state.now.get();
        history().with(|history| history.cpu_cores(RATE_WINDOW, now))
    });
    let cpu_value = while_live(live, move || {
        cpu_rate
            .get()
            .map_or_else(|| "not available".to_owned(), cores)
    });
    let cpu_tone = Signal::derive(move || {
        if live.get() && cpu_rate.get().is_some() {
            Tone::Normal
        } else {
            Tone::Muted
        }
    });
    let cpu_detail = Signal::derive(move || {
        if !live.get() {
            return String::new();
        }
        let syncing = is_syncing(
            state
                .node()
                .insights
                .with(|insights| insights.sync().map(|sync| sync.stage)),
        );
        let cpus = machine.with(|machine| machine.as_ref().map(|machine| machine.logical_cpus));
        let average = summary.get().and_then(|summary| summary.avg_cores);
        cpu_detail(cpu_rate.get(), cpus, syncing, average)
    });

    // Memory: the live processes' memory and the run's peak, against the computer's.
    let memory_value = while_live(live, move || {
        latest
            .get()
            .map_or_else(|| "—".to_owned(), |sample| mem_bytes(sample.memory_bytes))
    });
    // The warning tone follows the verdict's memory rule, so tile and verdict agree.
    let memory_tone = Signal::derive(move || {
        if !live.get() {
            Tone::Muted
        } else if dash
            .verdict
            .with(|verdict| MEMORY_RULES.contains(&verdict.rule))
        {
            Tone::Warning
        } else {
            Tone::Normal
        }
    });
    let memory_detail = Signal::derive(move || {
        if !live.get() {
            return String::new();
        }
        let total = machine.with(|machine| machine.as_ref().map(|m| m.memory_total_bytes));
        latest.get().map_or_else(String::new, |sample| {
            memory_detail(
                sample.memory_bytes,
                total,
                sample.peak_memory_bytes,
                sample.committed_bytes,
            )
        })
    });

    // Disk or I/O: the read and write rates over the last minute and the run's totals. The
    // sparkline plots the write rate, the larger of the two while zebrad syncs.
    let io_rates = Memo::new(move |_| {
        let now = state.now.get();
        history().with(|history| history.io_rates(RATE_WINDOW, now))
    });
    let io_value = while_live(live, move || {
        let (read, written) = io_rates.get();
        io_value(read, written)
    });
    let io_detail = Signal::derive(move || {
        if !live.get() {
            return String::new();
        }
        latest.get().map_or_else(String::new, |sample| {
            io_detail(sample.read_bytes, sample.written_bytes, sample.platform)
        })
    });

    // Processes: the tree's processes and threads, and its open files or handles.
    let processes_value = while_live(live, move || {
        latest.get().map_or_else(
            || "—".to_owned(),
            |sample| processes_value(sample.processes, sample.threads),
        )
    });
    let processes_detail = Signal::derive(move || {
        if !live.get() {
            return String::new();
        }
        latest.get().map_or_else(String::new, |sample| {
            descriptors_detail(sample.descriptors, sample.platform)
        })
    });

    let rows = Memo::new(move |_| {
        history().with(|history| {
            history
                .latest()
                .map(|sample| process_rows(sample, &history.process_rates()))
                .unwrap_or_default()
        })
    });
    let more = Memo::new(move |_| latest.with(|sample| sample.as_ref().and_then(more_text)));

    // The charts: the stored history in the range, with the computer's figures beside the
    // node's; built again only with new points or another range.
    let chart = move |kind: ChartKind| {
        series::memo(dash.series, dash.range, move |series, range| {
            series.chart(range, &kind.lines())
        })
    };
    let (cpu_chart, memory_chart, io_chart) = (
        chart(ChartKind::Cpu),
        chart(ChartKind::Memory),
        chart(ChartKind::Io),
    );
    // Each chart says why it is empty: CPU or I/O the system does not report, no samples in
    // the stored history, or still measuring.
    let chart_empty = move |kind: ChartKind, data: Memo<ChartData>| {
        Signal::derive(move || {
            let range = dash.range.get();
            let live = live.get();
            latest.with(|sample| {
                data.with(|data| {
                    dash.series.with(|series| {
                        resource_chart_empty_text(kind, sample.as_ref(), live, data, series, range)
                    })
                })
            })
        })
    };

    view! {
        <Show when=shown>
            {move || {
                // The platform never changes while the launcher runs.
                let platform = latest
                    .with_untracked(|sample| sample.as_ref().map(|sample| sample.platform))
                    .unwrap_or(Platform::Linux);
                let root = state.node().info.with_untracked(|info| {
                    latest.with_untracked(|sample| root_name(info, sample.as_ref()))
                });
                let idle_root = root.clone();
                let threads = platform != Platform::Windows;
                let columns = if threads { "8" } else { "7" };
                let process_row = move |row: ProcessRow| {
                    let started = hhmm(row.started_at, tz_offset_min_at(row.started_at));
                    view! {
                        <tr>
                            <td>
                                <span
                                    class="dash-resources-name"
                                    style:padding-left=format!("{}em", row.depth as f64 * 1.2)
                                >
                                    {row.name}
                                    {row.parent.map(|parent| view! {
                                        <span class="visually-hidden">{format!(", started by {parent}")}</span>
                                    })}
                                </span>
                            </td>
                            <td class="dash-resources-wide">{row.pid}</td>
                            <td>{row.cpu}</td>
                            <td>{row.memory}</td>
                            <td class="dash-resources-wide">{row.read}</td>
                            <td class="dash-resources-wide">{row.written}</td>
                            {threads.then(|| view! { <td class="dash-resources-wide">{row.threads.clone()}</td> })}
                            <td class="dash-resources-wide">{started}</td>
                        </tr>
                    }
                };
                view! {
                    <section class="card dash-resources" aria-labelledby="dash-resources-title">
                        <div class="dash-resources-head">
                            <h3 id="dash-resources-title">"Resources"</h3>
                            <p class="chart-subtitle">{subtitle(&root, platform)}</p>
                        </div>
                        <p class="chart-subtitle dash-resources-basis">{basis_line(platform)}</p>
                        <div class="tile-row dash-resources-tiles" role="group" aria-label="Resources of this node">
                            <StatTile
                                label="CPU"
                                value=cpu_value
                                detail=cpu_detail
                                spark=spark(SeriesKind::CpuCores, |sample| sample.cpu_cores.is_some())
                                tone=cpu_tone
                            />
                            <StatTile
                                label="Memory"
                                value=memory_value
                                detail=memory_detail
                                spark=spark(SeriesKind::Memory, |_| true)
                                tone=memory_tone
                            />
                            <StatTile
                                label=platform.io_label()
                                value=io_value
                                detail=io_detail
                                spark=spark(SeriesKind::WriteRate, |sample| sample.written_bytes.is_some())
                                tone=tone
                            />
                            <StatTile
                                label="Processes"
                                value=processes_value
                                detail=processes_detail
                                tone=tone
                            />
                        </div>
                        <div class="dash-resources-charts">
                            <LineChart
                                title="CPU"
                                subtitle="Cores busy: this node's processes and the whole computer"
                                data=cpu_chart
                                empty=chart_empty(ChartKind::Cpu, cpu_chart)
                                unit=Unit::Cores
                                from_zero=true
                                area=true
                                separate=true
                            />
                            <LineChart
                                title="Memory"
                                subtitle="This node's processes, and what is in use on the computer"
                                data=memory_chart
                                empty=chart_empty(ChartKind::Memory, memory_chart)
                                unit=Unit::Memory
                                from_zero=true
                                area=true
                                separate=true
                            />
                            <LineChart
                                title=platform.io_label()
                                subtitle=io_chart_subtitle(platform)
                                data=io_chart
                                empty=chart_empty(ChartKind::Io, io_chart)
                                unit=Unit::BytesPerSec
                                from_zero=true
                            />
                        </div>
                        <Show
                            when=move || live.get()
                            fallback=move || {
                                let root = idle_root.clone();
                                view! {
                                    <p class="muted dash-resources-line">
                                        {move || {
                                            let pid = state.node().status.with(|status| status.pid);
                                            let summary = summary.get();
                                            history().with(|history| {
                                                idle_line(pid, history.latest(), summary.as_ref(), &root)
                                            })
                                        }}
                                    </p>
                                }
                            }
                        >
                            <div class="chart-table-wrap dash-resources-processes">
                                <table class="chart-table">
                                    <caption>"Processes of this node"</caption>
                                    <thead>
                                        <tr>
                                            <th scope="col">"Process"</th>
                                            <th scope="col" class="dash-resources-wide">"PID"</th>
                                            <th scope="col" title="Cores over the last minute">"CPU"</th>
                                            <th scope="col">"Memory"</th>
                                            <th scope="col" class="dash-resources-wide" title="Over the last minute">"Read"</th>
                                            <th scope="col" class="dash-resources-wide" title="Over the last minute">"Written"</th>
                                            {threads.then(|| view! { <th scope="col" class="dash-resources-wide">"Threads"</th> })}
                                            <th scope="col" class="dash-resources-wide">"Started"</th>
                                        </tr>
                                    </thead>
                                    <tbody>
                                        {move || rows.get().into_iter().map(process_row).collect_view()}
                                        {move || {
                                            more.get().map(|text| {
                                                view! {
                                                    <tr>
                                                        <td class="muted" colspan=columns>{text}</td>
                                                    </tr>
                                                }
                                            })
                                        }}
                                    </tbody>
                                </table>
                            </div>
                        </Show>
                        {move || {
                            let now = state.now.get();
                            let busy = state
                                .machine_history
                                .with(|history| history.busy_cores(RATE_WINDOW, now));
                            let node = state.node().info.with(|info| info.id.clone());
                            machine.with(|machine| {
                                machine.as_ref().map(|machine| {
                                    view! {
                                        <p class="muted dash-resources-line">
                                            {machine_text(machine, busy, &node, now)}
                                        </p>
                                    }
                                })
                            })
                        }}
                    </section>
                }
            }}
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use launcher_types::{
        MemoryPressure, ProcessUsage,
        history::{SeriesReply, Span},
    };

    use super::*;

    const GIB: u64 = 1 << 30;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn titles_say_what_is_measured() {
        assert_eq!(
            subtitle("zebrad", Platform::Linux),
            "zebrad and the processes it started · every 5 s"
        );
        assert_eq!(
            subtitle("zebrad", Platform::Windows),
            "zebrad and every process it started · every 5 s"
        );
        assert_eq!(
            basis_line(Platform::Linux),
            "Resident memory (RSS) · disk bytes at the storage layer"
        );
        assert_eq!(
            basis_line(Platform::Macos),
            "Memory as Activity Monitor shows it"
        );
        assert_eq!(
            basis_line(Platform::Windows),
            "Working set · I/O counts files, network and devices"
        );
    }

    #[test]
    fn tile_sentences() {
        assert_eq!(
            cpu_detail(Some(5.6), Some(8), true, Some(2.1)),
            "70 % of 8 CPUs · syncing uses every CPU"
        );
        assert_eq!(
            cpu_detail(Some(0.25), Some(8), false, Some(2.1)),
            "3 % of 8 CPUs · 2.1 on average this run"
        );
        // zebrad still says it syncs without peers, while its tree is nearly idle.
        assert_eq!(
            cpu_detail(Some(0.1), Some(8), true, Some(0.2)),
            "1 % of 8 CPUs · 0.2 on average this run"
        );
        assert_eq!(
            cpu_detail(Some(4.0), Some(8), true, Some(2.1)),
            "50 % of 8 CPUs · syncing uses every CPU"
        );
        assert_eq!(cpu_detail(None, Some(8), false, None), "");
        assert_eq!(
            cpu_detail(Some(1.0), None, false, Some(0.05)),
            "0.05 on average this run"
        );
        assert_eq!(
            memory_detail(6_549_000_000, Some(16 * GIB), 6_871_947_673, None),
            "38 % of 16 GiB · peak 6.4 GiB"
        );
        assert_eq!(
            memory_detail(6_549_000_000, None, 6_871_947_673, Some(7_516_192_768)),
            "peak 6.4 GiB · 7 GiB committed"
        );
        assert_eq!(
            io_value(Some(35_000_000.0), Some(95_000_000.0)),
            "35.0\u{a0}MB/s read\n95.0\u{a0}MB/s written"
        );
        assert_eq!(
            io_value(None, Some(1_000.0)),
            "— read\n1.0\u{a0}kB/s written"
        );
        assert_eq!(io_value(None, None), "—");
        assert_eq!(
            io_detail(Some(12_300_000_000), Some(40_100_000_000), Platform::Linux),
            "12.3 GB read, 40.1 GB written this run"
        );
        assert_eq!(
            io_detail(
                Some(12_300_000_000),
                Some(40_100_000_000),
                Platform::Windows
            ),
            "12.3 GB read, 40.1 GB written this run · files, network and devices"
        );
        assert_eq!(
            io_detail(None, None, Platform::Linux),
            "the system does not report them"
        );
        assert_eq!(
            processes_value(1, Some(68)),
            "1\u{a0}process\n68\u{a0}threads"
        );
        assert_eq!(processes_value(2, None), "2\u{a0}processes");
        assert_eq!(processes_value(1, Some(1)), "1\u{a0}process\n1\u{a0}thread");
        assert_eq!(
            processes_value(1_204, Some(12_000)),
            "1,204\u{a0}processes\n12,000\u{a0}threads"
        );
        assert_eq!(
            descriptors_detail(Some(412), Platform::Linux),
            "412 open files"
        );
        assert_eq!(
            descriptors_detail(Some(1204), Platform::Windows),
            "1,204 handles"
        );
        assert_eq!(descriptors_detail(None, Platform::Linux), "");
    }

    #[test]
    fn the_last_run_in_one_line() {
        let summary = RunSummary {
            run: 2,
            started_at: at(0),
            ended_at: at(11_520),
            length: Duration::from_secs(11_520),
            avg_cores: Some(2.1),
            peak: 7_301_444_403,
            read: Some(1_234_500_000_000),
            written: Some(340_200_000_000),
        };
        assert_eq!(
            last_run_text(&summary),
            "last run: average 2.1 cores · peak 6.8 GiB · read 1,234.5 GB, wrote 340.2 GB · 3 h 12 min"
        );
        let blind = RunSummary {
            avg_cores: None,
            read: None,
            written: None,
            length: Duration::from_secs(40),
            ..summary
        };
        assert_eq!(last_run_text(&blind), "last run: peak 6.8 GiB · 40 s");
    }

    #[test]
    fn a_running_node_without_samples_has_not_ended_its_run() {
        let summary = RunSummary {
            run: 1,
            started_at: at(1000),
            ended_at: at(1600),
            length: Duration::from_secs(600),
            avg_cores: Some(2.0),
            peak: 2 * GIB,
            read: None,
            written: None,
        };
        let last = NodeResources {
            run: 1,
            at: at(1600),
            spawned_at: at(1000),
            run_secs: 600.0,
            platform: Platform::Linux,
            cpu_secs: 1200.0,
            cpu_cores: Some(2.0),
            memory_bytes: GIB,
            peak_memory_bytes: 2 * GIB,
            committed_bytes: None,
            read_bytes: None,
            written_bytes: None,
            processes: 1,
            threads: None,
            descriptors: None,
            members: vec![member(4242, None, "zebrad")],
        };
        let idle = |pid| idle_line(pid, Some(&last), Some(&summary), "zebrad");
        // The sampler stopped while zebrad 4242 runs on.
        assert_eq!(
            idle(Some(4242)),
            Some("Not measured until zebrad's next run".to_owned())
        );
        // Stopped, or a new run before its first sample: the last run's line.
        let ended = Some("last run: average 2.0 cores · peak 2 GiB · 10 min".to_owned());
        assert_eq!(idle(None), ended);
        assert_eq!(idle(Some(4243)), ended);
        assert_eq!(idle_line(None, None, None, "zebrad"), None);
    }

    #[test]
    fn the_computer_in_one_line() {
        let machine = MachineResources {
            at: at(0),
            logical_cpus: 8,
            cpu_busy_cores: Some(6.5),
            memory_total_bytes: 16 * GIB,
            memory_available_bytes: Some(5_046_586_573),
            swap_total_bytes: Some(2 * GIB),
            swap_used_bytes: Some(322_122_547),
            commit_bytes: None,
            commit_limit_bytes: None,
            pressure: None,
            volumes: Vec::new(),
        };
        let node = NodeId::new("zebrad-mainnet").unwrap();
        let now = at(0);
        assert_eq!(
            machine_text(&machine, Some(6.5), &node, now),
            "This computer: 8 CPUs, 81 % busy · 16 GiB, 4.7 GiB available · swap 0.3 of 2 GiB"
        );
        let with_disk = MachineResources {
            volumes: vec![launcher_types::VolumeUsage {
                label: "/".into(),
                total_bytes: 1_000_200_000_000,
                free_bytes: 212_400_000_000,
                nodes: vec![node.clone()],
                measured_at: at(0),
            }],
            ..machine.clone()
        };
        assert_eq!(
            machine_text(&with_disk, Some(6.5), &node, now),
            "This computer: 8 CPUs, 81 % busy · 16 GiB, 4.7 GiB available · swap 0.3 of 2 GiB · 212.4 GB free on the data disk"
        );
        let other = NodeId::new("zebrad-testnet").unwrap();
        assert!(!machine_text(&with_disk, None, &other, now).contains("data disk"));
        // A reading stands for three of the sampler's 60 s intervals; one that stopped coming,
        // as from a folder whose read hangs, says nothing after that.
        assert!(
            machine_text(&with_disk, None, &node, at(180)).contains("data disk"),
            "a reading 180 s old"
        );
        assert!(
            !machine_text(&with_disk, None, &node, at(181)).contains("data disk"),
            "a reading 181 s old"
        );
        let first = MachineResources {
            cpu_busy_cores: None,
            swap_total_bytes: Some(0),
            swap_used_bytes: Some(0),
            ..machine.clone()
        };
        assert_eq!(
            machine_text(&first, None, &node, now),
            "This computer: 8 CPUs · 16 GiB, 4.7 GiB available · no swap"
        );
        let windows = MachineResources {
            swap_total_bytes: None,
            swap_used_bytes: None,
            commit_bytes: Some(15_139_759_309),
            commit_limit_bytes: Some(24 * GIB),
            ..machine.clone()
        };
        assert_eq!(
            machine_text(&windows, Some(6.5), &node, now),
            "This computer: 8 CPUs, 81 % busy · 16 GiB, 4.7 GiB available · committed 14.1 of 24 GiB"
        );
        let mac = MachineResources {
            pressure: Some(MemoryPressure::Normal),
            ..machine
        };
        assert!(
            machine_text(&mac, None, &node, now)
                .ends_with(" · swap 0.3 of 2 GiB · memory pressure normal"),
            "{}",
            machine_text(&mac, None, &node, now)
        );
    }

    fn member(pid: u32, parent: Option<u32>, name: &str) -> ProcessUsage {
        ProcessUsage {
            pid,
            parent,
            name: name.into(),
            started_at: at(1000 + u64::from(pid)),
            cpu_secs: 1.0,
            memory_bytes: Some(40 << 20),
            read_bytes: None,
            written_bytes: Some(0),
            threads: Some(2),
        }
    }

    #[test]
    fn process_rows_follow_the_tree() {
        let sample = NodeResources {
            run: 1,
            at: at(2000),
            spawned_at: at(1000),
            run_secs: 1000.0,
            platform: Platform::Linux,
            cpu_secs: 10.0,
            cpu_cores: Some(1.0),
            memory_bytes: 0,
            peak_memory_bytes: 0,
            committed_bytes: None,
            read_bytes: None,
            written_bytes: None,
            processes: 16,
            threads: None,
            descriptors: None,
            members: vec![
                member(10, None, "python3"),
                member(11, Some(10), "python3"),
                member(12, Some(11), "zebend-p2p"),
                member(13, Some(10), "python3"),
                // Its parent is not in the tree: it starts a line of its own.
                member(20, Some(1), "orphan"),
            ],
        };
        let rates = [ProcessRate {
            pid: 11,
            cores: Some(3.27),
            read_per_sec: None,
            written_per_sec: Some(2_500_000.0),
        }];
        let rows = process_rows(&sample, &rates);
        let depths: Vec<(u32, usize)> = rows.iter().map(|row| (row.pid, row.depth)).collect();
        assert_eq!(depths, vec![(10, 0), (11, 1), (12, 2), (13, 1), (20, 0)]);
        let parents: Vec<Option<&str>> = rows.iter().map(|row| row.parent.as_deref()).collect();
        assert_eq!(
            parents,
            vec![
                None,
                Some("python3"),
                Some("python3"),
                Some("python3"),
                None
            ],
            "the parent by its pid, not the row above"
        );
        assert_eq!(rows[1].cpu, "3.3");
        assert_eq!(rows[1].written, "2.5 MB/s");
        assert_eq!(rows[1].read, "—");
        assert_eq!(rows[0].cpu, "—", "no rate yet");
        assert_eq!(rows[0].memory, "40 MiB");
        assert_eq!(rows[0].threads, "2");
        assert_eq!(more_text(&sample), Some("and 11 more".to_owned()));
        let all = NodeResources {
            processes: 5,
            ..sample
        };
        assert_eq!(more_text(&all), None);
    }

    #[test]
    fn chart_frames_say_why_they_are_empty() {
        assert_eq!(
            chart_empty_text(false, true, Range::Hour1),
            "Measuring… updates every 30 s"
        );
        assert_eq!(
            chart_empty_text(true, true, Range::Min15),
            "No samples in the last 15 min"
        );
        assert_eq!(
            chart_empty_text(true, false, Range::Hour1),
            "Measuring… updates every 30 s",
            "one point in the range is still measuring"
        );
        assert_eq!(
            io_chart_subtitle(Platform::Windows),
            "Read and written per second: files, network and devices"
        );
    }

    #[test]
    fn a_chart_of_what_the_system_does_not_report_says_so() {
        let sample = NodeResources {
            run: 1,
            at: at(1000),
            spawned_at: at(400),
            run_secs: 600.0,
            platform: Platform::Linux,
            cpu_secs: 0.0,
            cpu_cores: None,
            memory_bytes: GIB,
            peak_memory_bytes: GIB,
            committed_bytes: None,
            read_bytes: None,
            written_bytes: None,
            processes: 1,
            threads: None,
            descriptors: None,
            members: vec![member(4242, None, "zebrad")],
        };
        let empty = ChartData::default();
        // A node stopped for the whole hour: its rows have no value.
        let stopped = stored(&[(1500.0, None), (4600.0, None)]);
        let text = |kind, sample: &NodeResources, data: &ChartData| {
            resource_chart_empty_text(kind, Some(sample), false, data, &stopped, Range::Hour1)
        };
        assert_eq!(
            text(ChartKind::Io, &sample, &empty),
            "The system does not report disk I/O"
        );
        let windows = NodeResources {
            platform: Platform::Windows,
            ..sample.clone()
        };
        assert_eq!(
            text(ChartKind::Io, &windows, &empty),
            "The system does not report I/O"
        );
        // No CPU and no computer line: nothing will come.
        assert_eq!(text(ChartKind::Cpu, &sample, &empty), "CPU not available");
        // The computer's line alone, still gathering its second point: it is coming.
        let computer = ChartData {
            times: vec![at(1000)],
            series: vec![crate::charts::Series {
                name: "Whole computer",
                class: "chart-series-muted",
                values: vec![2.5],
            }],
        };
        assert_eq!(
            resource_chart_empty_text(
                ChartKind::Cpu,
                Some(&sample),
                true,
                &computer,
                &stopped,
                Range::Hour1
            ),
            "Measuring… updates every 30 s"
        );
        // Memory is always read.
        assert_eq!(
            text(ChartKind::Memory, &sample, &empty),
            "No samples in the last hour"
        );
        // A sample that reads them: the usual text.
        let read = NodeResources {
            cpu_cores: Some(1.0),
            written_bytes: Some(0),
            ..sample
        };
        assert_eq!(
            text(ChartKind::Io, &read, &empty),
            "No samples in the last hour"
        );
        assert_eq!(
            text(ChartKind::Cpu, &read, &empty),
            "No samples in the last hour"
        );
        // No sample and no answer yet.
        let unanswered = DashSeries::new("zebrad-mainnet", Span::H1);
        assert_eq!(
            resource_chart_empty_text(
                ChartKind::Io,
                None,
                false,
                &empty,
                &unanswered,
                Range::Hour1
            ),
            "Measuring… updates every 30 s"
        );
    }

    /// The node's stored series of every kind the Dashboard asks for, each with `points`, the
    /// newest row taken at 4600 s.
    fn stored(points: &[crate::series::Point]) -> DashSeries {
        let mut series = DashSeries::new("zebrad-mainnet", Span::H1);
        series.apply(crate::series::KINDS.map(|kind| {
            let reply = SeriesReply {
                at: 4600,
                since: None,
                series: vec![launcher_types::history::Series {
                    node: "zebrad-mainnet".to_owned(),
                    name: "zebrad-mainnet".to_owned(),
                    x_is_height: false,
                    points: points.to_vec(),
                }],
            };
            (kind, reply)
        }));
        series
    }

    /// A running node's charts measure until the stored history has a point to draw: before
    /// the Dashboard's first answer, and while a new run has only its first row, whose rates
    /// are a gap. Only a node with no live run has no samples in the range.
    #[test]
    fn a_resource_chart_measures_until_the_stored_rows_come() {
        let sample = NodeResources {
            run: 1,
            at: at(4600),
            spawned_at: at(4595),
            run_secs: 5.0,
            platform: Platform::Linux,
            cpu_secs: 1.0,
            cpu_cores: Some(1.0),
            memory_bytes: GIB,
            peak_memory_bytes: GIB,
            committed_bytes: None,
            read_bytes: Some(0),
            written_bytes: Some(0),
            processes: 1,
            threads: None,
            descriptors: None,
            members: vec![member(4242, None, "zebrad")],
        };
        let empty = ChartData::default();
        let measuring = "Measuring… updates every 30 s";
        let text = |kind, live, series: &DashSeries| {
            resource_chart_empty_text(kind, Some(&sample), live, &empty, series, Range::Hour1)
        };
        let unanswered = DashSeries::new("zebrad-mainnet", Span::H1);
        // Stopped before the run, then its first row.
        let first_row = stored(&[(1500.0, None), (4600.0, None)]);
        let one_point = stored(&[(4590.0, None), (4600.0, Some(1.0))]);
        for kind in [ChartKind::Cpu, ChartKind::Memory, ChartKind::Io] {
            assert_eq!(text(kind, true, &unanswered), measuring, "{kind:?}");
            assert_eq!(text(kind, false, &unanswered), measuring, "{kind:?}");
            assert_eq!(text(kind, true, &first_row), measuring, "{kind:?}");
            assert_eq!(
                text(kind, false, &first_row),
                "No samples in the last hour",
                "{kind:?}"
            );
            assert_eq!(text(kind, false, &one_point), measuring, "{kind:?}");
        }
    }

    #[test]
    fn syncing_is_what_zebrad_says() {
        assert!(is_syncing(Some(SyncStage::Syncing)));
        assert!(is_syncing(Some(SyncStage::NearTip)));
        assert!(!is_syncing(Some(SyncStage::AtTip)));
        assert!(!is_syncing(Some(SyncStage::Stalled)));
        assert!(!is_syncing(None));
    }
}
