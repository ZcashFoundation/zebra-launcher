//! The Overview's overlay (docs/MULTI-NODE.md, "Overview"): every node's history of one kind on
//! one chart, by time, or by height for the CPU-seconds and bytes written, with Zeal's own
//! dashed line where it has one. The lines are read on one grid of at most 720 x values
//! ([`one_grid`]); by height each starts at 0 where all have begun, so the cursor reads each
//! node's cost over the same blocks. While it is on screen it asks `get_series` for them at once
//! and every 30 s, each time only for the rows after those it holds (by height, for the whole
//! range each time).

use launcher_types::history::{SeriesKind, SeriesReply, ZEAL};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::{AppState, Tab},
    charts::{
        ChartData, Range, Unit, XKind, ZEAL_CLASS, line_chart::LineChart, node_class,
        widgets::RangeControl,
    },
    pages::dashboard::ask_while,
    series::{GRID_POINTS, Kind, Point, SERIES_INTERVAL, one_grid, since_last_fall, span_of},
};

/// The kinds the overlay offers, each with its name and unit. Every one but the height starts
/// at 0.
const KINDS: [(SeriesKind, &str, Unit); 12] = [
    (SeriesKind::CpuCores, "CPU", Unit::Cores),
    (SeriesKind::Memory, "Memory", Unit::Memory),
    (SeriesKind::Height, "Height", Unit::Count),
    (SeriesKind::Behind, "Blocks behind", Unit::Count),
    (SeriesKind::WriteRate, "Writes", Unit::BytesPerSec),
    (SeriesKind::ReadRate, "Reads", Unit::BytesPerSec),
    (SeriesKind::NetInRate, "Network in", Unit::BytesPerSec),
    (SeriesKind::NetOutRate, "Network out", Unit::BytesPerSec),
    (SeriesKind::DataSize, "Data size", Unit::Memory),
    (SeriesKind::Peers, "Peers", Unit::Count),
    (
        SeriesKind::CpuByHeight,
        "CPU-seconds by height",
        Unit::Count,
    ),
    (
        SeriesKind::WrittenByHeight,
        "Bytes written by height",
        Unit::Memory,
    ),
];

/// What the overlay asks for: a kind over a range, of these names.
type Ask = (SeriesKind, Range, Vec<String>);

/// The names asked for `kind`: the nodes', and Zeal's for its CPU, memory, disk and P2P bytes.
fn names(kind: SeriesKind, nodes: Vec<String>) -> Vec<String> {
    use SeriesKind::*;
    let zeal = matches!(
        kind,
        CpuCores | Memory | WriteRate | ReadRate | NetInRate | NetOutRate
    );
    nodes
        .into_iter()
        .chain(zeal.then(|| ZEAL.to_owned()))
        .collect()
}

/// The chart of `lines` of `kind` in `range`, each named by `label` and coloured by its place
/// among the nodes asked, Zeal muted and dashed. By time each line keeps its range's points.
pub fn overlay(
    kind: SeriesKind,
    range: Range,
    lines: &Kind,
    label: impl Fn(&str) -> (String, usize),
) -> ChartData {
    let by_height = kind.x_is_height();
    // Unix seconds are below 2^53, exact in an f64.
    let cutoff =
        (range.span().zip(lines.at)).map(|(span, at)| at.saturating_sub(span.as_secs()) as f64);
    // A line's points in the range: by height, from its last new sync.
    let start = |points: &[Point]| match by_height {
        true => points.len() - since_last_fall(points).len(),
        false => cutoff.map_or(0, |c| points.partition_point(|(x, _)| *x <= c)),
    };
    let named: Vec<(String, &'static str, &[Point])> = (lines.lines.iter())
        .map(|(name, points)| {
            let (label, place) = label(name);
            let class = if name == ZEAL {
                ZEAL_CLASS
            } else {
                node_class(place)
            };
            (label, class, &points[start(points)..])
        })
        .collect();
    let refs: Vec<_> = (named.iter())
        .map(|(name, class, points)| (name.as_str(), *class, *points))
        .collect();
    let x_kind = if by_height {
        XKind::Height
    } else {
        XKind::Time
    };
    one_grid(&refs, x_kind, GRID_POINTS, by_height)
}

/// The `since` to ask `want` from, given the lines `held`: after the rows held, by time. By
/// height a point's x is no time, so an answer from a `since` cannot be joined to the held
/// points, and the whole range is asked for each time.
fn asked_since(want: &Ask, held: &Option<(Ask, Kind)>) -> Option<u64> {
    let step = span_of(want.1).step_secs();
    (held.as_ref())
        .filter(|(ask, _)| ask == want && !want.0.x_is_height())
        .and_then(|(_, lines)| lines.since(step))
}

/// The lines `held` to draw while `wanted` is asked for: only an answer to that ask, so lines of
/// another kind, range or set of nodes never show under its title, unit and names.
fn drawn<'a>(held: &'a Option<(Ask, Kind)>, wanted: Option<&Ask>) -> Option<&'a (Ask, Kind)> {
    held.as_ref().filter(|(ask, _)| Some(ask) == wanted)
}

/// Takes `result`, the answer to `want` asked from `since`, into `held`, and keeps `failing`.
/// The text for the banner, for the first failure of a streak only; nothing once the overlay
/// went.
fn land(
    wanted: Memo<Option<Ask>>,
    held: RwSignal<Option<(Ask, Kind)>>,
    failing: StoredValue<bool>,
    want: Ask,
    since: Option<u64>,
    result: api::ApiResult<SeriesReply>,
) -> Option<String> {
    let span = span_of(want.1);
    let was = failing.try_update_value(|f| std::mem::replace(f, result.is_err()));
    match result {
        // An answer to an ask no longer wanted is dropped, and so is one that lands after the
        // overlay went (it is mounted only while the Overview is shown): reading its disposed
        // values would panic.
        Ok(reply) if wanted.try_get_untracked().flatten().as_ref() == Some(&want) => {
            held.try_update(|held| {
                let kept = held
                    .take()
                    .filter(|(ask, _)| since.is_some() && *ask == want);
                let mut lines = kept.map(|(_, lines)| lines).unwrap_or_default();
                lines.take(want.0, reply, span.secs());
                *held = Some((want, lines));
            });
            None
        }
        Err(error) if was == Some(false) => Some(format!("Reading the overlay: {error}")),
        _ => None,
    }
}

/// Every node's line of the kind picked, over the range picked.
#[component]
pub fn Overlay() -> impl IntoView {
    let state = AppState::get();
    let (kind, range) = (
        RwSignal::new(SeriesKind::CpuCores),
        RwSignal::new(Range::Hour1),
    );
    let (held, failing) = (RwSignal::new(None::<(Ask, Kind)>), StoredValue::new(false));
    let wanted = Memo::new(move |_| {
        let shown = state.tab.get() == Tab::Overview && state.shown.get();
        let ids = state
            .scoped_nodes()
            .iter()
            .map(|n| n.id().to_string())
            .collect();
        shown.then(|| (kind.get(), range.get(), names(kind.get(), ids)))
    });
    let ask = move |want: &Ask, fresh: bool| {
        let want = want.clone();
        let span = span_of(want.1);
        let since = if fresh {
            None
        } else {
            held.with_untracked(|held| asked_since(&want, held))
        };
        spawn_local(async move {
            let result = api::get_series(&want.2, want.0, span, since).await;
            if let Some(error) = land(wanted, held, failing, want, since, result) {
                state.backend_error.set(Some(error));
            }
        });
    };
    ask_while(
        wanted,
        SERIES_INTERVAL,
        move |want| ask(want, true),
        move |want| ask(want, false),
    );
    let data = Memo::new(move |_| {
        let nodes = state.scoped_nodes();
        let label = |name: &str| match nodes.iter().position(|n| n.id().as_str() == name) {
            Some(place) => (nodes[place].info.with(|info| info.name.clone()), place),
            None => ("Zeal".to_owned(), 0),
        };
        let wanted = wanted.get();
        held.with(|held| {
            let ((kind, range, _), lines) = drawn(held, wanted.as_ref())?;
            Some(overlay(*kind, *range, lines, label))
        })
        .unwrap_or_default()
    });
    let pick = move |event: leptos::ev::Event| {
        let picked = event_target_value(&event).parse::<usize>().ok();
        if let Some(&(picked, ..)) = picked.and_then(|i| KINDS.get(i)) {
            kind.set(picked);
        }
    };
    let options = KINDS.iter().enumerate().map(|(i, &(option, name, ..))| {
        view! { <option value=i.to_string() selected=move || kind.get() == option>{name}</option> }
    });
    let chart = move || {
        let kind = kind.get();
        let &(_, name, unit) = KINDS.iter().find(|(k, ..)| *k == kind)?;
        let from_zero = kind != SeriesKind::Height;
        let subtitle = if kind.x_is_height() {
            "Each node's from the height all have reached, against the height"
        } else {
            "Each node's, and Zeal's own where it has one, dashed"
        };
        Some(view! {
            <LineChart title=name subtitle data empty="Reading the nodes' history… updates every 30 s" unit from_zero separate=true />
        })
    };
    view! {
        <section class="overview-wide" aria-labelledby="overview-overlay">
            <h3 id="overview-overlay">"Compare over time"</h3>
            <div class="overview-head">
                <label class="field"><span>"Show"</span><select on:change=pick>{options.collect_view()}</select></label>
                <RangeControl value=range />
            </div>
            {chart}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two nodes and Zeal by time: each node in its colour, Zeal muted and dashed, every line
    /// kept to its range; by height, each starts at 0 where both have begun, and Zeal has no
    /// line there.
    #[test]
    fn the_overlay_draws_each_line_in_its_colour_on_one_grid() {
        let t0 = 1_765_000_000.0;
        let line = |from: f64, per: f64| -> Vec<Point> {
            (0..120)
                .map(|i| (from + f64::from(i) * 30.0, Some(per * f64::from(i))))
                .collect()
        };
        let lines = Kind {
            at: Some(1_765_003_570),
            lines: vec![
                ("zebrad-a".to_owned(), line(t0, 1.0)),
                ("zakura-b".to_owned(), line(t0 + 60.0, 2.0)),
                (ZEAL.to_owned(), line(t0, 0.5)),
            ],
        };
        let label = |name: &str| match name {
            "zebrad-a" => ("Zebra".to_owned(), 0),
            "zakura-b" => ("Zakura".to_owned(), 1),
            _ => ("Zeal".to_owned(), 0),
        };
        let data = overlay(SeriesKind::CpuCores, Range::Min15, &lines, label);
        let named: Vec<(&str, &str)> = data
            .series
            .iter()
            .map(|s| (s.name.as_str(), s.class))
            .collect();
        assert_eq!(
            named,
            [
                ("Zebra", "chart-series-1"),
                ("Zakura", "chart-series-2"),
                ("Zeal", ZEAL_CLASS)
            ]
        );
        assert_eq!(data.x_kind, XKind::Time);
        assert!(
            data.xs[0] > 1_765_002_670.0,
            "the last 15 minutes: {}",
            data.xs[0]
        );
        assert_eq!(names(SeriesKind::CpuCores, vec!["a".into()]), ["a", ZEAL]);
        assert_eq!(names(SeriesKind::CpuByHeight, vec!["a".into()]), ["a"]);
        let by_height = Kind {
            at: lines.at,
            lines: vec![
                ("zebrad-a".to_owned(), line(1_000.0, 1.0)),
                ("zakura-b".to_owned(), line(1_300.0, 2.0)),
            ],
        };
        let data = overlay(SeriesKind::CpuByHeight, Range::Min15, &by_height, label);
        assert_eq!((data.x_kind, data.xs[0]), (XKind::Height, 1_300.0));
        assert_eq!(
            (data.series[0].values[0], data.series[1].values[0]),
            (0.0, 0.0)
        );
    }

    /// Sweep 5, W7: the overlay is mounted only while the Overview is shown, so an answer can
    /// land after it went. Its check of what the overlay wants read the disposed memo, which
    /// panics, and in wasm stops the whole UI. Now the answer is dropped, and so is a failure:
    /// the failure streak was the overlay's.
    #[test]
    fn an_answer_that_lands_after_the_overview_went_is_dropped() {
        let app = Owner::new();
        app.with(|| {
            let want: Ask = (SeriesKind::CpuCores, Range::Hour1, vec!["zebrad-a".into()]);
            let page = app.child();
            let (wanted, held, failing) = page.with(|| {
                let shown = want.clone();
                (
                    Memo::new(move |_| Some(shown.clone())),
                    RwSignal::new(None::<(Ask, Kind)>),
                    StoredValue::new(false),
                )
            });
            assert_eq!(wanted.get_untracked(), Some(want.clone()));
            page.cleanup();
            let reply = SeriesReply {
                at: 1_765_000_000,
                since: None,
                series: Vec::new(),
            };
            assert_eq!(
                land(wanted, held, failing, want.clone(), None, Ok(reply)),
                None
            );
            assert_eq!(
                land(
                    wanted,
                    held,
                    failing,
                    want,
                    None,
                    Err(api::ApiError("timed out".into()))
                ),
                None
            );
        });
    }

    /// R38 (review wave): a node whose state version changed syncs again from 0 on the same
    /// network, so its by-height points fall back. Read as if heights only rose, its line came
    /// out mixed, or empty (it ended below where it began). Only its points from its last fall
    /// of more than 1,000 blocks are drawn, as `compare_nodes` reads them.
    #[test]
    fn a_node_that_synced_again_draws_its_line_from_its_last_fall() {
        let height = |from: u32, to: u32| (from..=to).map(|h| (f64::from(h), Some(f64::from(h))));
        let points: Vec<Point> = height(1_000, 1_100)
            .chain([(550.0, None)])
            .chain(height(0, 50))
            .collect();
        let lines = Kind {
            at: Some(1_765_000_000),
            lines: vec![("zebrad-a".to_owned(), points)],
        };
        let label = |_: &str| ("Zebra".to_owned(), 0);
        let data = overlay(SeriesKind::CpuByHeight, Range::All, &lines, label);
        assert_eq!((data.xs.first(), data.xs.last()), (Some(&0.0), Some(&50.0)));
        // A fall of 1,000 blocks or fewer is no new sync.
        let points: Vec<Point> = height(1_000, 1_100).chain(height(990, 1_200)).collect();
        assert_eq!(since_last_fall(&points).len(), points.len());
    }

    /// R37 (review wave): after a switch of kind, range or nodes, the lines held for the last
    /// ask were drawn under the new kind's title and unit (CPU cores as "2 B" of memory) until
    /// the answer landed, and for as long as it failed; after a network switch every line was
    /// labelled Zeal. Only the lines of the ask wanted are drawn.
    #[test]
    fn only_the_lines_of_the_ask_wanted_are_drawn() {
        let want = |kind| (kind, Range::Hour1, vec!["zebrad-a".to_owned()]);
        let held = Some((want(SeriesKind::CpuCores), Kind::default()));
        assert!(drawn(&held, Some(&want(SeriesKind::CpuCores))).is_some());
        assert!(drawn(&held, Some(&want(SeriesKind::Memory))).is_none());
        let other = (
            SeriesKind::CpuCores,
            Range::Hour1,
            vec!["zebrad-b".to_owned()],
        );
        assert!(drawn(&held, Some(&other)).is_none());
        assert!(drawn(&held, None).is_none());
    }

    /// Sweep 5, W8: by height a point's x is a height, not a time. Taking an answer cut every
    /// point older than the range's reach by time, which every height is, so the by-height
    /// charts were empty on every range but All; and a later answer from a `since` kept every
    /// held point by time and appended the rows read again. By height the overlay now asks for
    /// the whole range each time, and its answer replaces the lines.
    #[test]
    fn the_by_height_overlay_keeps_its_points_and_asks_for_all_of_them() {
        use launcher_types::history::Series;

        let at = 1_765_000_000;
        let reply = |since| SeriesReply {
            at,
            since,
            series: vec![Series {
                node: "zebrad-a".into(),
                name: "Zebra".into(),
                x_is_height: true,
                points: (1_000..=1_100)
                    .map(|h| (f64::from(h), Some(f64::from(h - 1_000))))
                    .collect(),
            }],
        };
        let span = span_of(Range::Hour1);
        let mut lines = Kind::default();
        lines.take(SeriesKind::CpuByHeight, reply(None), span.secs());
        assert_eq!(lines.lines[0].1.len(), 101, "every height is kept");
        let label = |_: &str| ("Zebra".to_owned(), 0);
        let data = overlay(SeriesKind::CpuByHeight, Range::Hour1, &lines, label);
        assert!(!data.xs.is_empty(), "the 1 h by-height chart draws");

        let want = |kind| (kind, Range::Hour1, vec!["zebrad-a".to_owned()]);
        let held = Some((want(SeriesKind::CpuByHeight), lines.clone()));
        assert_eq!(asked_since(&want(SeriesKind::CpuByHeight), &held), None);
        let held = Some((want(SeriesKind::CpuCores), lines));
        assert_eq!(
            asked_since(&want(SeriesKind::CpuCores), &held),
            held.as_ref().unwrap().1.since(span.step_secs()),
            "by time it asks only for the rows after those it holds"
        );
    }
}
