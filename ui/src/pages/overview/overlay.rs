//! The Overview's "Over time" chart (docs/MULTI-NODE.md, "Overview"): every node's CPU, memory,
//! disk I/O (reads and writes) or network traffic (in and out) on one chart by time, with Zeal's
//! own dashed line, in the units of the Now table. The lines are read on one grid of at most 720
//! x values ([`one_grid`]). While it is on screen it asks `get_series` for each kind the figure
//! adds up at once and every 30 s, each time only for the rows after those it holds.

use launcher_types::history::{SeriesKind, SeriesReply, ZEAL};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::{AppState, Tab},
    charts::{
        ChartData, Range, Unit, XKind, ZEAL_CLASS,
        line_chart::LineChart,
        node_class,
        widgets::{CompactEmpty, RangeControl, focus_sibling},
    },
    pages::dashboard::ask_while,
    series::{
        GRID_POINTS, Kind, Point, SERIES_INTERVAL, one_grid, since_last_fall, span_of, value_at,
    },
};

/// What the chart shows: a figure of the Now table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Figure {
    Cpu,
    Memory,
    Disk,
    Network,
}

impl Figure {
    const ALL: [Figure; 4] = [Figure::Cpu, Figure::Memory, Figure::Disk, Figure::Network];

    /// Its name on the switch and the chart.
    fn name(self) -> &'static str {
        match self {
            Figure::Cpu => "CPU",
            Figure::Memory => "Memory",
            Figure::Disk => "Disk I/O",
            Figure::Network => "Network",
        }
    }

    /// The kinds it adds up: one, or two whose values are summed.
    fn kinds(self) -> (SeriesKind, Option<SeriesKind>) {
        match self {
            Figure::Cpu => (SeriesKind::CpuCores, None),
            Figure::Memory => (SeriesKind::Memory, None),
            Figure::Disk => (SeriesKind::ReadRate, Some(SeriesKind::WriteRate)),
            Figure::Network => (SeriesKind::NetInRate, Some(SeriesKind::NetOutRate)),
        }
    }

    fn unit(self) -> Unit {
        match self {
            Figure::Cpu => Unit::Cores,
            Figure::Memory => Unit::Memory,
            Figure::Disk | Figure::Network => Unit::BytesPerSec,
        }
    }

    /// The chart's subtitle.
    fn subtitle(self) -> &'static str {
        match self {
            Figure::Cpu | Figure::Memory => "Each node, and Zeal dashed",
            Figure::Disk => "Read and written, each node, and Zeal dashed",
            Figure::Network => "Received and sent, each node, and Zeal dashed",
        }
    }
}

/// `a`'s lines with `b`'s line of the same name added at each of their points: a point is drawn
/// where both lines are ([`value_at`]), a gap elsewhere. The reads and writes of one node come
/// from the same rows, so their points sit at the same times.
pub fn sum_kinds(a: &Kind, b: &Kind) -> Kind {
    let other = |name: &str| {
        b.lines
            .iter()
            .find(|(line, _)| line == name)
            .map_or(&[][..], |(_, points)| points.as_slice())
    };
    let lines = (a.lines.iter())
        .map(|(name, points)| {
            let other = other(name);
            let summed = (points.iter())
                .map(|&(x, y)| {
                    let with = value_at(other, x);
                    (x, y.filter(|_| with.is_finite()).map(|y| y + with))
                })
                .collect();
            (name.clone(), summed)
        })
        .collect();
    Kind { at: a.at, lines }
}

/// `data` with every line that has no value named "<name> · no history yet".
fn mark_empty(mut data: ChartData) -> ChartData {
    for series in &mut data.series {
        if !series.values.iter().any(|v| v.is_finite()) {
            series.name = format!("{} · no history yet", series.name);
        }
    }
    data
}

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

/// Asks for `wanted` while it is something, at once and every 30 s; what it holds.
fn lane(wanted: Memo<Option<Ask>>) -> RwSignal<Option<(Ask, Kind)>> {
    let state = AppState::get();
    let (held, failing) = (RwSignal::new(None::<(Ask, Kind)>), StoredValue::new(false));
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
    held
}

/// The switch of figures, a radio group operable with the arrow keys, as [`RangeControl`].
#[component]
fn FigureSwitch(value: RwSignal<Figure>) -> impl IntoView {
    let button = move |option: Figure| {
        let selected = move || value.get() == option;
        view! {
            <button
                type="button"
                role="radio"
                aria-checked=move || selected().to_string()
                tabindex=move || if selected() { "0" } else { "-1" }
                on:click=move |_| value.set(option)
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    let by: i32 = match ev.key().as_str() {
                        "ArrowRight" | "ArrowDown" => 1,
                        "ArrowLeft" | "ArrowUp" => -1,
                        _ => return,
                    };
                    ev.prevent_default();
                    let at = Figure::ALL.iter().position(|f| *f == option).unwrap_or(0);
                    // Cast: 4 figures.
                    let next = (at as i32 + by).rem_euclid(Figure::ALL.len() as i32) as usize;
                    value.set(Figure::ALL[next]);
                    focus_sibling(&ev, by);
                }
            >
                {option.name()}
            </button>
        }
    };
    view! {
        <div class="dash-segmented" role="radiogroup" aria-label="Figure">
            {Figure::ALL.into_iter().map(button).collect_view()}
        </div>
    }
}

/// Every node's line of the figure picked, over the range picked.
#[component]
pub fn Overlay() -> impl IntoView {
    let state = AppState::get();
    let (figure, range) = (RwSignal::new(Figure::Cpu), RwSignal::new(Range::Hour1));
    let want = move |kind: Option<SeriesKind>| {
        let shown = state.tab.get() == Tab::Overview && state.shown.get();
        let ids = state
            .scoped_nodes()
            .iter()
            .map(|n| n.id().to_string())
            .collect();
        let kind = kind.filter(|_| shown)?;
        Some((kind, range.get(), names(kind, ids)))
    };
    let first = Memo::new(move |_| want(Some(figure.get().kinds().0)));
    let second = Memo::new(move |_| want(figure.get().kinds().1));
    let (first_held, second_held) = (lane(first), lane(second));
    let data = Memo::new(move |_| {
        let nodes = state.scoped_nodes();
        let label = |name: &str| match nodes.iter().position(|n| n.id().as_str() == name) {
            Some(place) => (nodes[place].info.with(|info| info.name.clone()), place),
            None => ("Zeal".to_owned(), 0),
        };
        let (first, second) = (first.get(), second.get());
        let drawn_first = first_held.with(|held| drawn(held, first.as_ref()).cloned());
        let ((kind, range, names), lines) = drawn_first?;
        let lines = match &second {
            None => lines,
            Some(_) => {
                let other = second_held.with(|held| drawn(held, second.as_ref()).cloned())?;
                sum_kinds(&lines, &other.1)
            }
        };
        // Every node asked for has a line, if only in the legend.
        let mut lines = lines;
        for name in names {
            if !lines.lines.iter().any(|(line, _)| *line == name) {
                lines.lines.push((name, Vec::new()));
            }
        }
        Some(mark_empty(overlay(kind, range, &lines, label)))
    });
    // Only these remount the chart: a new point keeps its hover and its Table toggle.
    let enough = Memo::new(move |_| data.with(|d| d.as_ref().map_or(0, |d| d.xs.len()) >= 2));
    let reading = Memo::new(move |_| data.with(Option::is_none));
    let chart = move || {
        let figure = figure.get();
        if !enough.get() {
            let text = if reading.get() {
                "Reading the nodes' history…"
            } else {
                "No history yet: the first points come within a minute."
            };
            return view! { <CompactEmpty text /> }.into_any();
        }
        let data = Signal::derive(move || data.get().unwrap_or_default());
        view! {
            <LineChart
                title=figure.name()
                subtitle=figure.subtitle()
                data
                empty="Reading the nodes' history…"
                unit=figure.unit()
                from_zero=true
                separate=true
            />
        }
        .into_any()
    };
    view! {
        <section class="overview-over-time" aria-labelledby="overview-overlay">
            <div class="overview-head">
                <h3 id="overview-overlay">"Over time"</h3>
                <FigureSwitch value=figure />
                <RangeControl value=range />
            </div>
            {chart}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Disk I/O and Network add two kinds at each point of the first: a point is drawn where
    /// both lines have one, a gap where either has none; a node without points is named "no
    /// history yet" in the legend.
    #[test]
    fn two_kinds_add_up_point_by_point() {
        let reads = Kind {
            at: Some(90),
            lines: vec![
                (
                    "a".to_owned(),
                    vec![(0.0, Some(1.0)), (30.0, Some(2.0)), (60.0, Some(3.0))],
                ),
                ("b".to_owned(), vec![(0.0, Some(5.0))]),
            ],
        };
        let writes = Kind {
            at: Some(90),
            lines: vec![(
                "a".to_owned(),
                vec![(0.0, Some(10.0)), (30.0, None), (60.0, Some(30.0))],
            )],
        };
        let sum = sum_kinds(&reads, &writes);
        assert_eq!(sum.at, Some(90));
        assert_eq!(
            sum.lines[0].1,
            [(0.0, Some(11.0)), (30.0, None), (60.0, Some(33.0))]
        );
        assert_eq!(sum.lines[1].1, [(0.0, None)], "b has no writes");

        let data = mark_empty(ChartData {
            x_kind: XKind::Time,
            xs: vec![0.0, 60.0],
            series: vec![
                crate::charts::Series {
                    name: "Zebra".into(),
                    class: "chart-series-1",
                    values: vec![1.0, 2.0],
                },
                crate::charts::Series {
                    name: "Zakura".into(),
                    class: "chart-series-2",
                    values: vec![f64::NAN, f64::NAN],
                },
            ],
        });
        assert_eq!(data.series[0].name, "Zebra");
        assert_eq!(data.series[1].name, "Zakura · no history yet");
    }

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
