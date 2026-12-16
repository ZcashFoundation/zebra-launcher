//! A chart card: one or more lines over time or height, with a hover crosshair, keyboard
//! navigation, a legend whose items hide or show their lines, and a table view. The geometry
//! comes from [`crate::charts::geometry`]; a value not drawn is a gap in its line, and a
//! non-finite one a dash in the tooltip and the table.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

use crate::charts::{
    ChartData, Geometry, MAX_POINTS, PAD_B, PAD_L, PAD_R, PAD_T, Unit, VIEW_H, VIEW_W, XKind,
    YAxis, dot_path, downsample_indices, geometry, local_day, nearest_index, summary,
    tz_offset_min_at,
};

/// A coordinate in `viewBox` units, as an attribute value.
fn px(value: f64) -> String {
    format!("{value:.1}")
}

/// Whether the chart names its lines above the plot: always for two or more, and for a lone
/// line of a chart of `separate` quantities, whose one line could be either (the whole
/// computer's when this node's is not read).
fn shows_legend(series: usize, separate: bool) -> bool {
    series >= 2 || (separate && series == 1)
}

/// Whether the area under the line is washed: an `area` chart's lone line, when it is the
/// first series. A muted line (the whole computer's) is context, and a wash would make it read
/// as the chart's subject.
fn washes(area: bool, classes: &[&str]) -> bool {
    area && classes == ["chart-series-1"]
}

/// Hides the line named `name`, or shows it again. The last line shown stays: a chart of none
/// would read as one without data.
fn toggle(hidden: &mut Vec<String>, name: &str, data: &ChartData) {
    if let Some(at) = hidden.iter().position(|line| line == name) {
        hidden.remove(at);
    } else if (data.series.iter()).any(|s| s.name != name && !hidden.contains(&s.name)) {
        hidden.push(name.to_owned());
    }
}

/// A chart card. `data` is the range's samples; `empty` is what the frame says while there are
/// fewer than two of them.
#[component]
pub fn LineChart(
    title: &'static str,
    #[prop(into)] subtitle: Signal<String>,
    #[prop(into)] data: Signal<ChartData>,
    #[prop(into)] empty: Signal<String>,
    /// Start the y axis at zero (counts) instead of around the data (heights).
    #[prop(optional)]
    from_zero: bool,
    /// Wash the area under the line. Only a lone first series is washed: under one of two the
    /// wash would read as emphasis, and under a muted line as the chart's subject.
    #[prop(optional)]
    area: bool,
    /// What the Table button shows, when the table has columns the plot does not (a chart of
    /// one quantity beside the numbers it comes from). The plotted `data` otherwise.
    #[prop(into, optional)]
    table_data: Option<Signal<ChartData>>,
    /// A sentence that takes the plot's place while it applies (`At the tip for the whole
    /// range`); the table stays available.
    #[prop(into, optional)]
    note: Option<Signal<Option<String>>>,
    /// What the values measure: counts unless said otherwise.
    #[prop(optional)]
    unit: Unit,
    /// The lines are of different quantities (a node and the whole computer), so the tooltip
    /// gives no total of them, and a lone line is named in the legend.
    #[prop(optional)]
    separate: bool,
    /// A log y axis, its ticks at 1, 2 and 5 of each decade; a value at or below zero is not
    /// drawn. Over `from_zero`.
    #[prop(optional)]
    y_log: bool,
    /// The lines come in pairs, each node's values then their trend: the values are drawn as
    /// dots, one path per line, and the trend as a line in the same class, without end dots and
    /// labels.
    #[prop(optional)]
    dots: bool,
) -> impl IntoView {
    let y_axis = match (y_log, from_zero) {
        (true, _) => YAxis::Log,
        (false, true) => YAxis::FromZero,
        (false, false) => YAxis::Around,
    };
    // The lines the legend hides, by name, and the chart of the others; a chart of pairs keeps
    // its places.
    let hidden = RwSignal::new(Vec::<String>::new());
    let shown = Memo::new(move |_| hidden.with(|hidden| data.with(|d| d.without(hidden, dots))));
    // Lines of one quantity (bytes read and written) add up in the tooltip, all of them.
    let sums = Signal::derive(move || !separate && hidden.with(Vec::is_empty));
    let table = RwSignal::new(false);
    let table_data = table_data.unwrap_or(data);
    let note_text = move || note.and_then(|note| note.get());
    let hover = RwSignal::new(None::<usize>);
    // The plot's width in CSS pixels, measured by `Plot`, so one viewBox unit is one pixel and
    // text and strokes keep their size whatever the card's width.
    let width = RwSignal::new(VIEW_W);
    // Times read in the browser's zone at each instant (see `tz_offset_min_at`), so the labels
    // stay right across a daylight-saving switch while the launcher runs.
    let layout = Memo::new(move |_| {
        shown.with(|d| geometry(d, y_axis, unit, tz_offset_min_at, width.get()))
    });
    // Today, from the page clock, so a sample from an earlier day is dated. It changes only at
    // midnight, so the summary and the table are not built again every second.
    let state = crate::app::AppState::get();
    let today = Memo::new(move |_| {
        let now = state.now.get();
        local_day(now, tz_offset_min_at(now))
    });
    let label = Memo::new(move |_| {
        let today = today.get();
        shown.with(|d| summary(title, d, unit, today, tz_offset_min_at))
    });
    let legend = move || data.with(|d| shows_legend(d.series.len(), separate));

    view! {
        <div class="card chart-card">
            <div class="chart-head">
                <div class="chart-titles">
                    <h3>{title}</h3>
                    <p class="chart-subtitle">{subtitle}</p>
                </div>
                <button
                    class="chart-toggle"
                    aria-pressed=move || table.get().to_string()
                    on:click=move |_| table.update(|shown| *shown = !*shown)
                >
                    "Table"
                </button>
            </div>
            <Show when=legend>
                <ul class="chart-legend" aria-label="Series">
                    {move || {
                        data.with(|d| {
                            d.series
                                .iter()
                                .map(|s| {
                                    let name = s.name.clone();
                                    let on = {
                                        let name = name.clone();
                                        move || hidden.with(|h| !h.contains(&name)).to_string()
                                    };
                                    view! {
                                        <li>
                                            <button
                                                type="button"
                                                aria-pressed=on
                                                title="Show or hide this line"
                                                on:click=move |_| {
                                                    hidden.update(|h| data.with(|d| toggle(h, &name, d)))
                                                }
                                            >
                                                <span class=format!("chart-key {}", s.class) aria-hidden="true"></span>
                                                {s.name.clone()}
                                            </button>
                                        </li>
                                    }
                                })
                                .collect_view()
                        })
                    }}
                </ul>
            </Show>
            <Show
                when=move || layout.with(Option::is_some)
                fallback=move || {
                    view! {
                        <div class="chart-empty muted" role="status">{move || empty.get()}</div>
                    }
                }
            >
                <Show
                    when=move || table.get()
                    fallback=move || {
                        view! {
                            <Show
                                when=move || note_text().is_none()
                                fallback=move || {
                                    view! {
                                        <div class="chart-empty muted" role="status">{note_text}</div>
                                    }
                                }
                            >
                                <Plot layout data=shown label today hover width area unit sums dots />
                            </Show>
                        }
                    }
                >
                    <DataTable title data=table_data today unit />
                </Show>
            </Show>
        </div>
    }
}

/// The SVG plot with its crosshair and tooltip.
#[component]
fn Plot(
    layout: Memo<Option<Geometry>>,
    data: Memo<ChartData>,
    label: Memo<String>,
    today: Memo<i64>,
    hover: RwSignal<Option<usize>>,
    width: RwSignal<f64>,
    area: bool,
    unit: Unit,
    sums: Signal<bool>,
    dots: bool,
) -> impl IntoView {
    let plot_ref = NodeRef::<leptos::html::Div>::new();
    let count = move || layout.with(|l| l.as_ref().map_or(0, |g| g.xs.len()));
    let highlighted = move || hover.get().filter(|index| *index < count());
    let classes = move || data.with(|d| d.series.iter().map(|s| s.class).collect::<Vec<_>>());

    // Measure the plot once mounted, with every new sample (which also catches layout changes
    // without a window resize), on window resizes, and whenever the active tab changes. A
    // hidden page measures zero, which is skipped, so a resize made while another tab was
    // open is only seen once the dashboard shows again.
    let measure = move |plot: &web_sys::HtmlDivElement| {
        let measured = plot.get_bounding_client_rect().width();
        if measured > 0.0 && (measured - width.get_untracked()).abs() >= 0.5 {
            width.set(measured);
        }
    };
    let state = crate::app::AppState::get();
    Effect::new(move |_| {
        data.track();
        state.tab.track();
        if let Some(plot) = plot_ref.get() {
            measure(&plot);
        }
    });
    let resize = window_event_listener(leptos::ev::resize, move |_| {
        if let Some(plot) = plot_ref.get_untracked() {
            measure(&plot);
        }
    });
    on_cleanup(move || resize.remove());

    // The sample nearest to the pointer, from its offset in the SVG's own box.
    let locate = move |ev: &web_sys::PointerEvent| -> Option<usize> {
        let svg = ev.current_target()?.dyn_into::<web_sys::Element>().ok()?;
        let rect = svg.get_bounding_client_rect();
        if rect.width() <= 0.0 {
            return None;
        }
        layout.with(|l| {
            let g = l.as_ref()?;
            let x = (f64::from(ev.client_x()) - rect.left()) * g.width / rect.width();
            Some(nearest_index(&g.xs, x))
        })
    };
    let on_key = move |ev: web_sys::KeyboardEvent| {
        let count = count();
        if count == 0 {
            return;
        }
        let current = hover.get_untracked().unwrap_or(count - 1).min(count - 1);
        let next = match ev.key().as_str() {
            "ArrowLeft" => current.saturating_sub(1),
            "ArrowRight" => (current + 1).min(count - 1),
            "Home" => 0,
            "End" => count - 1,
            "Escape" => {
                hover.set(None);
                return;
            }
            _ => return,
        };
        ev.prevent_default();
        hover.set(Some(next));
    };
    let on_focus = move |_| {
        let count = count();
        if hover.get_untracked().is_none() && count > 0 {
            hover.set(Some(count - 1));
        }
    };

    let view_box = move || {
        let width = layout.with(|l| l.as_ref().map_or(VIEW_W, |g| g.width));
        format!("0 0 {width:.0} {VIEW_H:.0}")
    };
    let axes_and_lines = move || {
        layout.with(|l| {
            let g = l.as_ref()?;
            let classes = classes();
            let first_class = classes.first().copied().unwrap_or("chart-series-1");
            let wash = washes(area && !dots, &classes);
            let right = g.width - PAD_R;
            let label_end = g.ends[g.end_label_series].unwrap_or(g.xs.len() - 1);
            Some(view! {
                <g class="chart-axes">
                    <line
                        class="chart-axis-line"
                        x1=px(PAD_L)
                        x2=px(right)
                        y1=px(VIEW_H - PAD_B)
                        y2=px(VIEW_H - PAD_B)
                    />
                    {g
                        .y_ticks
                        .iter()
                        .map(|(y, text)| {
                            view! {
                                <line class="chart-grid-line" x1=px(PAD_L) x2=px(right) y1=px(*y) y2=px(*y) />
                                <text class="chart-axis chart-axis-y" x=px(PAD_L - 8.0) y=px(*y + 4.0)>
                                    {text.clone()}
                                </text>
                            }
                        })
                        .collect_view()}
                    {g
                        .x_ticks
                        .iter()
                        .map(|(x, text)| {
                            view! {
                                <text class="chart-axis chart-axis-x" x=px(*x) y=px(VIEW_H - 9.0)>
                                    {text.clone()}
                                </text>
                            }
                        })
                        .collect_view()}
                </g>
                {wash
                    .then(|| {
                        view! { <path class=format!("chart-area {first_class}") d=g.area.clone() /> }
                    })}
                {g
                    .lines
                    .iter()
                    .zip(&g.ys)
                    .zip(classes.iter())
                    .enumerate()
                    .map(|(i, ((line, ys), class))| {
                        let (kind, d) = if dots && i % 2 == 0 {
                            ("chart-dots", dot_path(&g.xs, ys))
                        } else {
                            ("chart-line", line.clone())
                        };
                        view! { <path class=format!("{kind} {class}") d=d /> }
                    })
                    .collect_view()}
                {(!dots)
                    .then(|| {
                        view! {
                            {g
                                .ys
                                .iter()
                                .zip(&g.ends)
                                .zip(classes.iter())
                                .filter_map(|((ys, end), class)| {
                                    let end = (*end)?;
                                    Some(view! {
                                        <circle class=format!("chart-dot {class}") cx=px(g.xs[end]) cy=px(ys[end]) r="4.5" />
                                    })
                                })
                                .collect_view()}
                            <text
                                class="chart-direct-label"
                                x=px(g.xs[label_end] + 10.0)
                                y=px(g.ys[g.end_label_series][label_end] + 4.0)
                            >
                                {g.end_label.clone()}
                            </text>
                        }
                    })}
            })
        })
    };
    let crosshair = move || {
        let index = highlighted()?;
        layout.with(|l| {
            let g = l.as_ref()?;
            let x = g.xs[index];
            Some(view! {
                <g class="chart-hover">
                    <line class="chart-crosshair" x1=px(x) x2=px(x) y1=px(PAD_T) y2=px(VIEW_H - PAD_B) />
                    {g
                        .ys
                        .iter()
                        .zip(classes())
                        .filter(|(ys, _)| ys[index].is_finite())
                        .map(|(ys, class)| {
                            view! { <circle class=format!("chart-dot {class}") cx=px(x) cy=px(ys[index]) r="4.5" /> }
                        })
                        .collect_view()}
                </g>
            })
        })
    };
    let tooltip = move || {
        let index = highlighted()?;
        let (x, width) = layout.with(|l| l.as_ref().map(|g| (g.xs[index], g.width)))?;
        let (x_kind, at, rows) = data.with(|d| {
            let mut rows: Vec<_> = d
                .series
                .iter()
                .map(|s| {
                    (
                        s.class,
                        s.name.clone(),
                        s.values
                            .get(index)
                            .map_or_else(|| "—".to_owned(), |v| unit.full(*v)),
                    )
                })
                .collect();
            // Two lines of one quantity (bytes read and written): their sum too, a dash unless
            // both have a reading.
            if d.series.len() >= 2 && sums.get() {
                let total = unit.full(d.total_at(index));
                rows.push(("chart-series-muted", "Total".to_owned(), total));
            }
            (d.x_kind, d.xs.get(index).copied(), rows)
        });
        let at = at?;
        let class = if x > width * 0.6 {
            "chart-tooltip chart-tooltip-left"
        } else {
            "chart-tooltip chart-tooltip-right"
        };
        Some(view! {
            <div class=class style:left=format!("{:.2}%", x / width * 100.0)>
                <div class="chart-tooltip-time">
                    {x_kind.text(at, today.get(), tz_offset_min_at)}
                </div>
                {rows
                    .into_iter()
                    .map(|(class, name, value)| {
                        view! {
                            <div class="chart-tooltip-row">
                                <span class=format!("chart-key {class}") aria-hidden="true"></span>
                                <strong>{value}</strong>
                                <span class="chart-tooltip-name">{name}</span>
                            </div>
                        }
                    })
                    .collect_view()}
            </div>
        })
    };

    view! {
        <div class="chart-plot" node_ref=plot_ref>
            <svg
                class="chart-svg"
                viewBox=view_box
                width="100%"
                height="220"
                tabindex="0"
                role="img"
                aria-label=move || {
                    format!(
                        "{} Use the left and right arrow keys to read one sample, or the Table button for all of them.",
                        label.get()
                    )
                }
                on:pointermove=move |ev| hover.set(locate(&ev))
                on:pointerleave=move |_| hover.set(None)
                on:focus=on_focus
                on:blur=move |_| hover.set(None)
                on:keydown=on_key
            >
                {axes_and_lines}
                {crosshair}
            </svg>
            // A persistent live region, so a tooltip moved by the arrow keys is announced.
            <div class="chart-tooltip-layer" role="status">{tooltip}</div>
        </div>
    }
}

/// The chart's values as a table: at most [`MAX_POINTS`] rows, picked evenly.
#[component]
fn DataTable(
    title: &'static str,
    data: Signal<ChartData>,
    today: Memo<i64>,
    unit: Unit,
) -> impl IntoView {
    view! {
        <div class="chart-table-wrap">
            <table class="chart-table" aria-label=format!("{title} samples")>
                <thead>
                    <tr>
                        <th scope="col">{move || data.with(|d| if d.x_kind == XKind::Height { "Height" } else { "Time" })}</th>
                        {move || {
                            data.with(|d| {
                                d.series
                                    .iter()
                                    .map(|s| view! { <th scope="col">{s.name.clone()}</th> })
                                    .collect_view()
                            })
                        }}
                    </tr>
                </thead>
                <tbody>
                    {move || {
                        let today = today.get();
                        data.with(|d| {
                            downsample_indices(d.len(), MAX_POINTS)
                                .into_iter()
                                .map(|index| {
                                    view! {
                                        <tr>
                                            <td>{d.x_kind.text(d.xs[index], today, tz_offset_min_at)}</td>
                                            {d
                                                .series
                                                .iter()
                                                .map(|s| view! { <td>{unit.full(s.values[index])}</td> })
                                                .collect_view()}
                                        </tr>
                                    }
                                })
                                .collect_view()
                        })
                    }}
                </tbody>
            </table>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lone_line_of_separate_quantities_is_named_and_a_muted_one_never_washed() {
        assert!(!shows_legend(1, false), "the dashboard's one-line charts");
        assert!(shows_legend(2, false));
        assert!(shows_legend(1, true), "the whole computer's line alone");
        assert!(!shows_legend(0, true));
        assert!(washes(true, &["chart-series-1"]));
        assert!(!washes(false, &["chart-series-1"]));
        assert!(!washes(true, &["chart-series-muted"]));
        assert!(!washes(true, &["chart-series-1", "chart-series-muted"]));
    }

    /// A legend item hides its line and shows it again; the last line shown stays.
    #[test]
    fn a_legend_click_hides_a_line_but_never_the_last() {
        let data = ChartData {
            x_kind: XKind::Height,
            xs: vec![1.0, 2.0],
            series: ["zebrad", "Zakura", "Zeal"]
                .iter()
                .enumerate()
                .map(|(i, name)| crate::charts::Series {
                    name: (*name).to_owned(),
                    class: crate::charts::node_class(i),
                    values: vec![1.0, 2.0],
                })
                .collect(),
        };
        let mut hidden = Vec::new();
        toggle(&mut hidden, "Zakura", &data);
        assert_eq!(hidden, ["Zakura"]);
        let names = |d: ChartData| d.series.into_iter().map(|s| s.name).collect::<Vec<_>>();
        assert_eq!(names(data.without(&hidden, false)), ["zebrad", "Zeal"]);
        toggle(&mut hidden, "zebrad", &data);
        toggle(&mut hidden, "Zeal", &data);
        assert_eq!(hidden, ["Zakura", "zebrad"], "Zeal is the last line shown");
        toggle(&mut hidden, "Zakura", &data);
        assert_eq!(hidden, ["zebrad"]);
        assert_eq!(names(data.without(&hidden, false)), ["Zakura", "Zeal"]);
    }
}
