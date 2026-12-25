//! The range row (specification 3.4): the range control and the freshness sentence; and the
//! tile row (3.5): Height, Blocks per minute, Peers, Mempool, Disk and Uptime, each a
//! [`StatTile`] with the tone the specification gives. The Height and Peers sparklines and
//! figures, and the Blocks per minute from the heights, come from the stored history
//! ([`crate::series`]), which reaches past a start of Zeal or of the page; the rest from the
//! page's own samples, whose words name when they start when that is after the range's start
//! ([`Range::since`]). The sentences are pure functions, tested natively.

use std::time::{Duration, SystemTime};

use launcher_types::{ExitInfo, NodeKind, Phase, history::SeriesKind, metrics::METRICS_INTERVAL};
use leptos::prelude::*;

use crate::{
    charts::{
        MAX_POINTS, Range, compact, downsample, idle_note, phase_note, signed, signed_bytes,
        uptime_text,
        widgets::{RangeControl, StatTile, Tone},
    },
    clock,
    format::{bytes, exit_class_text, exit_code_note, local_datetime_short, named, relative},
    health::STALE_AFTER,
    machine_history::volume_fresh,
    series::{self, Change, DashSeries},
    stats_history::{Field, MIN_RATE_SPAN, StatsHistory},
};
use launcher_types::thousands;

use super::{Dash, Icon};

/// The verdict rules that drive the Peers tile's warning tone, so tile and verdict agree.
pub const PEER_RULES: [u8; 2] = [8, 12];
/// The verdict rules that drive the Disk tile's: the disk almost full or low (19), and the
/// chain that may not fit (21).
pub const DISK_RULES: [u8; 2] = [19, 21];
/// The verdict rule that drives the Resources card's Memory tile's: the computer's memory
/// nearly exhausted or low (20).
pub const MEMORY_RULES: [u8; 1] = [20];

/// What the freshness sentence says and whether it warns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Freshness {
    pub icon: Option<Icon>,
    pub warning: bool,
    pub text: String,
}

/// The freshness sentence: when the RPC, the metrics page and the log last answered, against
/// `now`; a warning once the RPC is silent for [`STALE_AFTER`] while zebrad runs (the limit of
/// the verdict's rule 7, so the two agree). As rule 7's, the silence counts from the computer's
/// last wake from a sleep, `woke_at` (`AppState::woke_at`), at the earliest: nobody polled the
/// node across it. In any other phase, that phase's note and the last answer.
pub fn freshness(
    phase: &Phase,
    rpc_at: Option<SystemTime>,
    metrics_at: Option<SystemTime>,
    log_at: Option<SystemTime>,
    now: SystemTime,
    woke_at: Option<SystemTime>,
) -> Freshness {
    let plain = |text: String| Freshness {
        icon: None,
        warning: false,
        text,
    };
    if let Some(note) = phase_note(phase) {
        return plain(match rpc_at {
            Some(at) => format!("{note} · last answer {}", relative(at, now)),
            None => note.to_owned(),
        });
    }
    let Some(rpc_at) = rpc_at else {
        return plain("Waiting for the first answer".to_owned());
    };
    let since = |at: SystemTime| now.duration_since(at).unwrap_or(Duration::ZERO);
    let age = since(rpc_at);
    let age = woke_at.map_or(age, |woke| age.min(since(woke)));
    if age > STALE_AFTER {
        return Freshness {
            icon: Some(Icon::Warning),
            warning: true,
            text: format!("No RPC answer for {}", crate::format::rough_duration(age)),
        };
    }
    let mut parts = vec![format!("RPC answered {}", relative(rpc_at, now))];
    if let Some(at) = metrics_at {
        parts.push(format!("metrics {}", relative(at, now)));
    }
    if let Some(at) = log_at {
        parts.push(format!("log {}", relative(at, now)));
    }
    plain(parts.join(" · "))
}

/// A blocks-per-minute figure: whole with separators from 10 up, one decimal below (the
/// chain's own pace at the tip is under one block a minute). The Blocks per minute tile, the
/// sync hero and the verdict's sync line all show it, so a slow pace never reads "0".
pub fn rate_text(rate: f64) -> String {
    let rate = rate.max(0.0);
    if rate >= 9.95 {
        thousands(rate.round() as u64)
    } else {
        format!("{rate:.1}")
    }
}

/// `+2,640 in the last hour`, or an em dash without two samples. `over` is the range's words
/// ([`Range::phrase`]).
pub fn delta_text(delta: Option<i64>, over: &str) -> String {
    delta.map_or_else(
        || "—".to_owned(),
        |delta| format!("{} {over}", signed(delta)),
    )
}

/// How a count changed over `range`, and the start its words name ([`Range::since`]): from
/// the stored history's series of `kind` when it has two points in the range, as the tile's
/// sparkline, so the two agree and reach past a start of Zeal or of the page; otherwise from
/// the page's own samples of `field`, which start with the page. `now` is the page's clock.
pub fn count_change(
    series: &DashSeries,
    kind: Option<SeriesKind>,
    history: &StatsHistory,
    field: Field,
    range: Range,
    now: SystemTime,
) -> (Option<i64>, Option<SystemTime>) {
    if let Some(change) = kind.and_then(|kind| series.change(kind, range)) {
        return (
            Some(change.count()),
            range.since(Some(change.since()), change.until()),
        );
    }
    let first = history.window(range.span(), now).first().map(|s| s.at);
    (
        history.delta(field, range.span(), now),
        range.since(first, now),
    )
}

/// Blocks per minute over a change of the height; `None` until it spans [`MIN_RATE_SPAN`].
pub fn rate_of(change: &Change) -> Option<f64> {
    let secs = change.to - change.from;
    (secs >= MIN_RATE_SPAN.as_secs_f64()).then(|| change.by / (secs / 60.0))
}

/// `last seen 12 min ago`: a tile's detail while zebrad is stopped.
pub fn last_seen_text(at: SystemTime, now: SystemTime) -> String {
    format!("last seen {}", relative(at, now))
}

/// The Blocks per minute tile's detail: the average's window (`over`, [`Range::phrase`]), or
/// the rate zebrad's own log reports while the window is too short to estimate.
pub fn rate_detail(rate: Option<f64>, from_logs: Option<f64>, over: &str) -> String {
    match (rate, from_logs) {
        (None, Some(logged)) => format!("from logs: {}", rate_text(logged)),
        _ => format!("average {over}"),
    }
}

/// The mempool is not active yet: zebrad activates it near the tip, so an empty mempool far
/// from the tip in a run without an activation line is expected, not empty.
pub fn mempool_inactive(active_since: Option<SystemTime>, at_tip: bool, count: u64) -> bool {
    active_since.is_none() && !at_tip && count == 0
}

/// `1.2 MB · +14 in the last hour`.
pub fn mempool_detail(size: Option<u64>, delta: Option<i64>, over: &str) -> String {
    match size {
        Some(size) => format!("{} · {}", bytes(size), delta_text(delta, over)),
        None => delta_text(delta, over),
    }
}

/// `+1.1 GB in the last hour`; without a delta yet, how the number arrives, every
/// [`METRICS_INTERVAL`], from the metrics of the program of `kind`. Then the free space on the
/// node's data volume, when it is read: `· 212.4 GB free`.
pub fn disk_detail(delta: Option<i64>, over: &str, free: Option<u64>, kind: NodeKind) -> String {
    let growth = match delta {
        Some(delta) => format!("{} {over}", signed_bytes(delta)),
        None => named(
            &format!(
                "from zebrad's metrics, every {} s",
                METRICS_INTERVAL.as_secs()
            ),
            kind,
        ),
    };
    match free {
        Some(free) => format!("{growth} · {} free", bytes(free)),
        None => growth,
    }
}

/// The Disk tile's detail before the metrics give the database's size, naming the program of
/// `kind`: `waiting for zakurad's metrics · 212.4 GB free`, or the phase's note while no
/// metrics will come ([`idle_note`]): `zebrad is stopped · 212.4 GB free`.
pub fn disk_waiting(free: Option<u64>, idle: Option<&str>, kind: NodeKind) -> String {
    let why = named(idle.unwrap_or("waiting for zebrad's metrics"), kind);
    match free {
        Some(free) => format!("{why} · {} free", bytes(free)),
        None => why,
    }
}

/// The Peers tile's detail: `8 outbound · 4 inbound` from the peer list of the newest poll,
/// or the delta over the range until a list lands.
pub fn peers_detail(split: Option<(u32, u32)>, delta: Option<i64>, over: &str) -> String {
    match split {
        Some((inbound, outbound)) => format!("{outbound} outbound · {inbound} inbound"),
        None => delta_text(delta, over),
    }
}

/// `since 23 Oct, 21:13 · 2 restarts`; the restarts, the backend's automatic ones since Zeal
/// started ([`launcher_types::Status::restarts`], as the Overview counts them), only when there
/// were any.
pub fn uptime_detail(since: &str, restarts: u32) -> String {
    match restarts {
        0 => format!("since {since}"),
        1 => format!("since {since} · 1 restart"),
        n => format!("since {since} · {n} restarts"),
    }
}

/// The Uptime tile's detail while zebrad is stopped: how the last run ended.
pub fn stopped_detail(exit: Option<&ExitInfo>, now: SystemTime) -> String {
    match exit {
        Some(exit) => format!(
            "{} {}{}",
            exit_class_text(exit.class),
            relative(exit.at, now),
            exit_code_note(exit)
        ),
        None => "not started in this session".to_owned(),
    }
}

/// The range control with the freshness sentence at its right.
#[component]
pub(super) fn RangeRow(dash: Dash) -> impl IntoView {
    let state = dash.state;
    let fresh = Memo::new(move |_| {
        let now = state.now.get();
        // A sample from before this run says nothing about this run's RPC: until the first
        // answer the sentence waits, as the verdict's rule 7 does.
        let started = state.node().status.with(|status| status.started_at);
        let rpc_at = dash
            .latest
            .get()
            .map(|sample| sample.at)
            .filter(|at| started.is_none_or(|started| *at >= started));
        let metrics_at = dash.metrics.get().map(|facts| facts.at);
        let log_at = state.node().insights.with(|insights| insights.last_at());
        state.node().status.with(|status| {
            let mut fresh = freshness(
                &status.phase,
                rpc_at,
                metrics_at,
                log_at,
                now,
                state.woke_at.get(),
            );
            fresh.text = named(&fresh.text, status.kind);
            fresh
        })
    });
    view! {
        <div class="dash-range-row">
            <RangeControl value=dash.range />
            <p class=move || {
                if fresh.with(|f| f.warning) { "dash-fresh dash-fresh-warning" } else { "dash-fresh" }
            }>
                {move || fresh.with(|f| f.icon).map(Icon::view)}
                <span>{move || fresh.with(|f| f.text.clone())}</span>
            </p>
        </div>
    }
}

/// The six tiles.
#[component]
pub(super) fn Tiles(dash: Dash) -> impl IntoView {
    let state = dash.state;
    let latest = dash.latest;
    let range = dash.range;
    let running = Signal::derive(move || dash.running());
    let stopped_tone = move |tone: Tone| if running.get() { tone } else { Tone::Muted };

    // The words for a figure over the range, from the start `Range::since` names: over All
    // since its first value, and over a shorter range since its first value when that came
    // after the range's start.
    let over = move |since: Option<SystemTime>| {
        range
            .get()
            .phrase(since.map(local_datetime_short).as_deref())
    };
    // A count's change over the range, with its words: from the stored series for a count
    // that has one, as its sparkline; otherwise the page's own samples.
    let delta = move |field: Field| -> (Option<i64>, String) {
        let kind = match field {
            Field::Height => Some(SeriesKind::Height),
            Field::Peers => Some(SeriesKind::Peers),
            _ => None,
        };
        let range = range.get();
        let now = state.now.get();
        let (delta, since) = dash.series.with(|series| {
            state
                .node()
                .history
                .with(|history| count_change(series, kind, history, field, range, now))
        });
        (delta, over(since))
    };
    // A counted field's detail: the delta over the range while running, when the last sample
    // was taken once zebrad stopped.
    let counted_detail = move |field: Field| {
        Signal::derive(move || match latest.get() {
            Some(sample) if !running.get() => last_seen_text(sample.at, state.now.get()),
            _ => {
                let (delta, over) = delta(field);
                delta_text(delta, &over)
            }
        })
    };
    // From the stored history, as the charts: built again only with new points.
    let spark = move |kind: SeriesKind| {
        series::memo(dash.series, range, move |series, range| {
            series.spark(kind, range)
        })
    };
    // The mempool has no stored series: the page's own samples in the range. A memo, so the
    // sparkline is drawn again only when they change, not with every second of the clock.
    let mempool_spark = Memo::new(move |_| {
        let (span, now) = (dash.span(), state.now.get());
        state.node().history.with(|history| {
            downsample(history.window(span, now), MAX_POINTS)
                .iter()
                // A count of transactions is far below 2^53, exact in an f64.
                .map(|s| s.get(Field::Mempool) as f64)
                .collect::<Vec<f64>>()
        })
    });
    let dash_or = move |pick: fn(&crate::stats_history::Sample) -> String| {
        Signal::derive(move || latest.get().map_or_else(|| "—".to_owned(), |s| pick(&s)))
    };
    let value_tone = Signal::derive(move || {
        if latest.get().is_none() {
            Tone::Muted
        } else {
            stopped_tone(Tone::Normal)
        }
    });

    // Blocks per minute over the range, with the start its words name: from the stored heights,
    // as the Height tile, which reach past a start of Zeal or of the page; until they answer,
    // from the page's samples. The hero's pace is the status card's.
    let rate = Memo::new(move |_| -> Option<(f64, Option<SystemTime>)> {
        let range = range.get();
        let stored = dash
            .series
            .with(|series| series.change(SeriesKind::Height, range))
            .and_then(|change| {
                Some((
                    rate_of(&change)?,
                    range.since(Some(change.since()), change.until()),
                ))
            });
        stored.or_else(|| {
            let (span, now) = (dash.span(), state.now.get());
            state.node().history.with(|history| {
                let first = history.window(span, now).first().map(|s| s.at);
                Some((history.block_rate(span, now)?, range.since(first, now)))
            })
        })
    });
    let rate_value = Signal::derive(move || {
        if !running.get() {
            "—".to_owned()
        } else {
            rate.get()
                .map_or_else(|| "estimating…".to_owned(), |(rate, _)| rate_text(rate))
        }
    });
    let rate_tone = Signal::derive(move || {
        if running.get() && rate.get().is_some() {
            Tone::Normal
        } else {
            Tone::Muted
        }
    });
    // The log's own rate stands in while the window is too short; a stopped node's log rate
    // is a stale fact, so the detail names the window instead.
    let rate_detail = Signal::derive(move || {
        let from_logs = if running.get() {
            state
                .node()
                .insights
                .with(|insights| insights.sync_rate_from_logs())
        } else {
            None
        };
        let rate = rate.get();
        let since = rate.and_then(|(_, since)| since);
        rate_detail(rate.map(|(rate, _)| rate), from_logs, &over(since))
    });

    // Peers: by direction once the peer list landed; the warning tone follows the verdict's
    // peer rules.
    let peers_detail = Signal::derive(move || match latest.get() {
        Some(sample) if !running.get() => last_seen_text(sample.at, state.now.get()),
        Some(sample) => {
            let (delta, over) = delta(Field::Peers);
            let split = state
                .node()
                .history
                .with(|history| history.peer_split_at(sample.at));
            peers_detail(split, delta, &over)
        }
        None => "—".to_owned(),
    });
    let peers_tone = Signal::derive(move || {
        if latest.get().is_none() {
            Tone::Muted
        } else if running.get() && dash.verdict.with(|v| PEER_RULES.contains(&v.rule)) {
            Tone::Warning
        } else {
            stopped_tone(Tone::Normal)
        }
    });

    // Mempool: muted with its reason while zebrad has not activated it yet.
    let mempool_inactive = Memo::new(move |_| {
        let Some(sample) = latest.get() else {
            return false;
        };
        let active_since = state
            .node()
            .insights
            .with(|insights| insights.mempool().active_since);
        mempool_inactive(active_since, sample.at_tip(), sample.mempool_transactions)
    });
    let mempool_tone = Signal::derive(move || {
        if latest.get().is_none() || mempool_inactive.get() {
            Tone::Muted
        } else {
            stopped_tone(Tone::Normal)
        }
    });
    let mempool_detail = Signal::derive(move || {
        if mempool_inactive.get() {
            return "activates near the chain tip".to_owned();
        }
        match latest.get() {
            Some(sample) if !running.get() => last_seen_text(sample.at, state.now.get()),
            _ => {
                // The bytes from the poll that gave the count; the metrics gauge otherwise.
                let size = dash
                    .details
                    .with(|details| details.as_ref().and_then(|details| details.mempool_bytes))
                    .or_else(|| dash.metrics.get().and_then(|facts| facts.mempool_bytes));
                let (delta, over) = delta(Field::Mempool);
                mempool_detail(size, delta, &over)
            }
        }
    });

    // Disk: the state database's size from the metrics page, its growth over the range and the
    // free space on its volume; the warning tone follows the verdict's disk rules.
    let disk_bytes = Memo::new(move |_| dash.metrics.get().and_then(|facts| facts.disk_bytes));
    let disk_value = Signal::derive(move || disk_bytes.get().map_or_else(|| "—".to_owned(), bytes));
    // A reading that stopped coming (its folder's read hangs) is left out, as the verdict
    // leaves it out.
    let free = Memo::new(move |_| {
        let node = state.node().info.with(|info| info.id.clone());
        let now = state.now.get();
        state.machine.with(|machine| {
            machine
                .as_ref()
                .and_then(|machine| machine.volume_of(&node))
                .filter(|volume| volume_fresh(volume, now))
                .map(|volume| volume.free_bytes)
        })
    });
    let disk_tone = Signal::derive(move || {
        if running.get() && dash.verdict.with(|v| DISK_RULES.contains(&v.rule)) {
            Tone::Warning
        } else if disk_bytes.get().is_none() {
            Tone::Muted
        } else {
            stopped_tone(Tone::Normal)
        }
    });
    let disk_detail = Signal::derive(move || {
        let (kind, idle) = state
            .node()
            .status
            .with(|status| (status.kind, idle_note(&status.phase)));
        if disk_bytes.get().is_none() {
            return disk_waiting(free.get(), idle, kind);
        }
        let now = state.now.get();
        let span = dash.span();
        let (delta, first) = state.node().metrics_history.with(|history| {
            let first = history
                .window(span, now)
                .first()
                .map(|snapshot| snapshot.at);
            (history.disk_delta(span, now), first)
        });
        disk_detail(
            delta,
            &over(range.get().since(first, now)),
            free.get(),
            kind,
        )
    });

    // Uptime: since the run was spawned; stopped, how the last run ended.
    let started = Memo::new(move |_| state.node().status.with(|status| status.started_at));
    let uptime_value = Signal::derive(move || match started.get() {
        Some(started) => {
            let now = state.now.get();
            uptime_text(now.duration_since(started).unwrap_or(Duration::ZERO))
        }
        None => "—".to_owned(),
    });
    let uptime_tone = Signal::derive(move || {
        if started.get().is_some() {
            Tone::Normal
        } else {
            Tone::Muted
        }
    });
    let since = Memo::new(move |_| started.get().map(local_datetime_short));
    // The exact start as the value's tooltip, beside the short form in the detail.
    let started_full = Signal::derive(move || {
        started.get().map_or_else(String::new, |started| {
            format!("started {}", clock::local_string(started))
        })
    });
    let uptime_detail = Signal::derive(move || match since.get() {
        Some(since) => {
            let restarts = state.node().status.with(|status| status.restarts);
            uptime_detail(&since, restarts)
        }
        None => {
            let now = state.now.get();
            state
                .node()
                .status
                .with(|s| named(&stopped_detail(s.last_exit.as_ref(), now), s.kind))
        }
    });

    view! {
        <div class="tile-row" role="group" aria-label="Node statistics">
            <StatTile
                label="Height"
                value=dash_or(|s| compact(s.height))
                full_value=dash_or(|s| thousands(s.height))
                detail=counted_detail(Field::Height)
                spark=spark(SeriesKind::Height)
                tone=value_tone
            />
            <StatTile label="Blocks per minute" value=rate_value detail=rate_detail tone=rate_tone />
            <StatTile
                label="Peers"
                value=dash_or(|s| s.peers.to_string())
                detail=peers_detail
                spark=spark(SeriesKind::Peers)
                tone=peers_tone
            />
            <StatTile
                label="Mempool"
                value=dash_or(|s| compact(s.mempool_transactions))
                full_value=dash_or(|s| thousands(s.mempool_transactions))
                detail=mempool_detail
                spark=mempool_spark
                tone=mempool_tone
            />
            <StatTile label="Disk" value=disk_value detail=disk_detail tone=disk_tone />
            <StatTile
                label="Uptime"
                value=uptime_value
                full_value=started_full
                detail=uptime_detail
                tone=uptime_tone
            />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use launcher_types::ExitClass;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// M3 review: the Height and Peers sparklines came from the stored history, but their
    /// figures over 15 min, 1 h and 4 h from the page's own samples, which start with the page,
    /// and read "in the last 4 h" all the same: for the 4 h after each start of Zeal, a tile
    /// showed a 4 h sparkline beside "+600 in the last 4 h" counted over 5 minutes. A count with
    /// a stored series now reads it over every range; one without names when its samples start.
    #[test]
    fn a_count_over_a_range_comes_from_the_stored_history_and_says_since_when_it_does_not() {
        use launcher_types::{
            NodeStats,
            history::{self, SeriesReply, Span},
        };

        use crate::format::datetime_short;

        const NODE: &str = "zebrad-mainnet";
        let t = 1_800_000_000;
        let now = at(t);
        // Six hours of stored rows, 10 s apart, a block each. Times and heights are below 2^53,
        // exact in an f64.
        let points = (0..=2_160u64)
            .map(|i| ((t - 21_600 + 10 * i) as f64, Some((1_000_000 + i) as f64)))
            .collect();
        let mut stored = DashSeries::new(NODE, Span::H6);
        stored.apply([(
            SeriesKind::Height,
            SeriesReply {
                at: t,
                since: None,
                series: vec![history::Series {
                    node: NODE.into(),
                    name: "Zebra".into(),
                    x_is_height: false,
                    points,
                }],
            },
        )]);
        // The page opened 5 minutes ago.
        let mut page = StatsHistory::default();
        for i in 0..=30u64 {
            page.push(&NodeStats {
                height: 1_002_130 + i,
                estimated_height: 3_000_000,
                best: None,
                verification_progress: 0.4,
                peers: 8,
                mempool_transactions: i,
                chain: "main".into(),
                zebrad_version: "7.3.0".into(),
                warning: None,
                ready: None,
                eos: None,
                updated_at: at(t - 300 + 10 * i),
            });
        }
        let words = |range: Range, since: Option<SystemTime>| {
            range.phrase(since.map(|since| datetime_short(since, 0)).as_deref())
        };

        // The stored history spans the range, as the sparkline: the whole 4 h.
        let (delta, since) = count_change(
            &stored,
            Some(SeriesKind::Height),
            &page,
            Field::Height,
            Range::Hour4,
            now,
        );
        assert_eq!((delta, since), (Some(1_439), None));
        assert_eq!(words(Range::Hour4, since), "in the last 4 h");

        // Before the stored history answers, and for the mempool, which has none: the page's
        // own samples, since when they start.
        let empty = DashSeries::new(NODE, Span::H6);
        let (delta, since) = count_change(
            &empty,
            Some(SeriesKind::Height),
            &page,
            Field::Height,
            Range::Hour4,
            now,
        );
        assert_eq!((delta, since), (Some(30), Some(at(t - 300))));
        let (delta, since) = count_change(&stored, None, &page, Field::Mempool, Range::Hour4, now);
        assert_eq!(delta, Some(30));
        assert_eq!(
            words(Range::Hour4, since),
            format!("since {}", datetime_short(at(t - 300), 0))
        );
        // Five minutes of samples are late for 15 minutes too.
        let (_, since) = count_change(&empty, None, &page, Field::Mempool, Range::Min15, now);
        assert_eq!(since, Some(at(t - 300)));
    }

    #[test]
    fn freshness_sentences() {
        let now = at(1000);
        let running = Phase::Running;
        let fresh = freshness(
            &running,
            Some(at(997)),
            Some(at(992)),
            Some(at(999)),
            now,
            None,
        );
        assert_eq!(
            fresh,
            Freshness {
                icon: None,
                warning: false,
                text: "RPC answered 3 s ago · metrics 8 s ago · log just now".into()
            }
        );
        // Sources that have not answered are left out.
        assert_eq!(
            freshness(&running, Some(at(997)), None, None, now, None).text,
            "RPC answered 3 s ago"
        );
        let stale = freshness(&running, Some(at(950)), Some(at(995)), None, now, None);
        assert!(stale.warning);
        assert_eq!(stale.icon, Some(Icon::Warning));
        assert_eq!(stale.text, "No RPC answer for 50 s");
        assert_eq!(
            freshness(&running, Some(at(955)), None, None, now, None).text,
            "RPC answered 45 s ago",
            "exactly the limit is not stale yet"
        );
        assert_eq!(
            freshness(&running, None, None, None, now, None).text,
            "Waiting for the first answer"
        );
        let stopped = freshness(&Phase::Stopped, Some(at(280)), None, None, now, None);
        assert!(!stopped.warning);
        assert_eq!(stopped.text, "zebrad is stopped · last answer 12 min ago");
        assert_eq!(
            freshness(&Phase::Stopped, None, None, None, now, None).text,
            "zebrad is stopped"
        );
        assert_eq!(
            freshness(&Phase::Starting, None, None, None, now, None).text,
            "zebrad is starting"
        );
        assert_eq!(
            freshness(&Phase::Stopping, Some(at(999)), None, None, now, None).text,
            "zebrad is stopping · last answer just now"
        );
        // Sweep 2 T1: after an 8 h sleep, the RPC's last answer from before it is 8 h old until
        // the monitor's first poll after the wake. Its silence counts from the wake, as rule 7's
        // does: no warning right after it, and one for a silence that goes on after it.
        let woke = at(1000 + 8 * 60 * 60);
        let after_wake = |secs: u64| {
            let now = woke + Duration::from_secs(secs);
            freshness(&running, Some(at(997)), None, None, now, Some(woke))
        };
        let said = |fresh: Freshness| (fresh.warning, fresh.text);
        assert_eq!(
            said(after_wake(5)),
            (false, "RPC answered 8 h ago".to_owned())
        );
        assert_eq!(
            said(after_wake(60)),
            (true, "No RPC answer for 1 min".to_owned())
        );
    }

    #[test]
    fn rates_and_deltas() {
        assert_eq!(rate_text(3_747.4), "3,747");
        assert_eq!(rate_text(10.0), "10");
        assert_eq!(rate_text(9.96), "10");
        assert_eq!(rate_text(0.84), "0.8");
        assert_eq!(rate_text(-2.0), "0.0");
        let words = |range: Range| range.phrase((range == Range::All).then_some("9 Dec, 12:09"));
        assert_eq!(
            delta_text(Some(2_640), &words(Range::Hour1)),
            "+2,640 in the last hour"
        );
        assert_eq!(
            delta_text(Some(-3), &words(Range::Min15)),
            "-3 in the last 15 min"
        );
        assert_eq!(
            delta_text(Some(25_920), &words(Range::All)),
            "+25,920 since 9 Dec, 12:09"
        );
        assert_eq!(delta_text(None, &words(Range::All)), "—");
        assert_eq!(
            rate_detail(Some(3_747.0), Some(997.0), &words(Range::Hour1)),
            "average in the last hour"
        );
        assert_eq!(
            rate_detail(None, Some(997.4), &words(Range::Hour1)),
            "from logs: 997"
        );
        assert_eq!(
            rate_detail(None, None, &words(Range::Hour4)),
            "average in the last 4 h"
        );
        assert_eq!(
            rate_detail(Some(4.0), None, &words(Range::All)),
            "average since 9 Dec, 12:09"
        );
        // Over the stored heights: 1,200 blocks in 2 h; nothing under 30 s.
        let change = |secs: f64| Change {
            from: 1_000.0,
            to: 1_000.0 + secs,
            by: 1_200.0,
        };
        assert_eq!(rate_of(&change(7_200.0)), Some(10.0));
        assert_eq!(rate_of(&change(29.0)), None);
        assert_eq!(last_seen_text(at(280), at(1000)), "last seen 12 min ago");
    }

    #[test]
    fn mempool_words() {
        assert!(mempool_inactive(None, false, 0));
        assert!(!mempool_inactive(Some(at(0)), false, 0));
        assert!(!mempool_inactive(None, true, 0));
        assert!(!mempool_inactive(None, false, 3));
        let hour = "in the last hour";
        assert_eq!(
            mempool_detail(Some(1_234_000), Some(14), hour),
            "1.2 MB · +14 in the last hour"
        );
        assert_eq!(mempool_detail(None, Some(14), hour), "+14 in the last hour");
        assert_eq!(mempool_detail(Some(0), None, hour), "0 bytes · —");
    }

    #[test]
    fn disk_and_uptime_words() {
        let hour = "in the last hour";
        let zebrad = NodeKind::Zebrad;
        assert_eq!(
            disk_detail(Some(1_100_000_000), hour, None, zebrad),
            "+1.1 GB in the last hour"
        );
        assert_eq!(
            disk_detail(Some(-200_000_000), "since 9 Dec, 12:09", None, zebrad),
            "-200.0 MB since 9 Dec, 12:09"
        );
        // Without two readings in the range: how often the backend reads them.
        assert_eq!(
            disk_detail(None, hour, None, zebrad),
            "from zebrad's metrics, every 30 s"
        );
        assert_eq!(
            disk_detail(Some(0), hour, None, zebrad),
            "0 bytes in the last hour"
        );
        assert_eq!(
            disk_detail(Some(1_100_000_000), hour, Some(212_400_000_000), zebrad),
            "+1.1 GB in the last hour · 212.4 GB free"
        );
        // Before the metrics give the database's size.
        assert_eq!(
            disk_waiting(Some(212_400_000_000), None, zebrad),
            "waiting for zebrad's metrics · 212.4 GB free"
        );
        assert_eq!(
            disk_waiting(None, None, zebrad),
            "waiting for zebrad's metrics"
        );
        // V5: a stopped or failed node gives no size until the user starts it; the tile
        // said "waiting for zebrad's metrics" under a hero that read "zebrad failed".
        assert_eq!(
            disk_waiting(Some(212_400_000_000), Some("zebrad failed"), zebrad),
            "zebrad failed · 212.4 GB free"
        );
        assert_eq!(
            disk_waiting(None, Some("zebrad is stopped"), zebrad),
            "zebrad is stopped"
        );
        // A Zakura node's tile names zakurad; it said zebrad.
        let zakura = NodeKind::Zakura;
        assert_eq!(
            disk_waiting(Some(212_400_000_000), None, zakura),
            "waiting for zakurad's metrics · 212.4 GB free"
        );
        assert_eq!(
            disk_waiting(None, Some("zebrad is stopped"), zakura),
            "zakurad is stopped"
        );
        assert_eq!(
            disk_detail(None, hour, None, zakura),
            "from zakurad's metrics, every 30 s"
        );
        // The tiles take their tones from the verdict's rules: the disk's and the memory's.
        assert_eq!(DISK_RULES, [19, 21]);
        assert_eq!(MEMORY_RULES, [20]);
        assert!(
            DISK_RULES
                .iter()
                .chain(&MEMORY_RULES)
                .all(|rule| !PEER_RULES.contains(rule))
        );
        assert_eq!(
            peers_detail(Some((4, 8)), Some(6), hour),
            "8 outbound · 4 inbound"
        );
        assert_eq!(peers_detail(None, Some(6), hour), "+6 in the last hour");
        assert_eq!(peers_detail(None, None, hour), "—");
        assert_eq!(uptime_detail("23 Oct, 21:13", 0), "since 23 Oct, 21:13");
        assert_eq!(
            uptime_detail("23 Oct, 21:13", 1),
            "since 23 Oct, 21:13 · 1 restart"
        );
        assert_eq!(
            uptime_detail("23 Oct, 21:13", 2),
            "since 23 Oct, 21:13 · 2 restarts"
        );
        let now = at(1000);
        let exit = ExitInfo {
            code: Some(0),
            class: ExitClass::Clean,
            detail: None,
            at: at(280),
            requested: true,
            spawned: true,
        };
        assert_eq!(
            stopped_detail(Some(&exit), now),
            "stopped cleanly 12 min ago (code 0)"
        );
        let killed = ExitInfo {
            code: None,
            class: ExitClass::Crash,
            ..exit
        };
        assert_eq!(
            stopped_detail(Some(&killed), now),
            "zebrad crashed 12 min ago (killed by a signal)"
        );
        // A spawn that failed never ran: no signal killed it.
        let not_spawned = ExitInfo {
            code: None,
            class: ExitClass::SpawnFailed,
            spawned: false,
            ..killed.clone()
        };
        assert_eq!(
            stopped_detail(Some(&not_spawned), now),
            "zebrad could not be started 12 min ago"
        );
        assert_eq!(stopped_detail(None, now), "not started in this session");
    }
}
