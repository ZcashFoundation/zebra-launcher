//! A stacked column chart, [`ColumnChart`]: up to [`COLUMNS`] columns of N layers on a nice
//! scale, the layers above zero stacked up from the zero line and those below it (churn's
//! "left") stacked down. Each layer is one `<path>` and carries a pattern besides its colour;
//! hover and the keyboard pick a column from x. The log's lines per minute are one
//! (`LogActivityChart`). The geometry is pure Rust, tested natively.

use std::sync::atomic::{AtomicUsize, Ordering};

use launcher_types::peers::COLUMNS;
use leptos::prelude::*;
use wasm_bindgen::JsCast;

use crate::charts::{tick_labels, whole_ticks};

/// The chart's drawing space; it is scaled to the card's width.
pub const VIEW_WIDTH: f32 = 640.0;
pub const VIEW_HEIGHT: f32 = 160.0;
pub const PLOT_LEFT: f32 = 36.0;
pub const PLOT_RIGHT: f32 = 634.0;
pub const PLOT_TOP: f32 = 8.0;
pub const PLOT_BOTTOM: f32 = 140.0;
/// The surface-coloured gap between stacked segments and between columns.
pub const GAP: f32 = 2.0;
pub const MAX_COLUMN_WIDTH: f32 = 24.0;
pub const CORNER: f32 = 4.0;

/// The mark that a layer of the `chart-pattern-dots` or `chart-pattern-hatch` pattern draws on
/// a 4-unit tile of its colour; the other patterns are CSS alone (charts.css).
fn mark(pattern: &str) -> Option<&'static str> {
    match pattern {
        "chart-pattern-dots" => Some("M1.4,2a0.6,0.6 0 1 0 1.2,0a0.6,0.6 0 1 0 -1.2,0"),
        "chart-pattern-hatch" => Some("M-1,1l2,-2M0,4l4,-4M3,5l2,-2"),
        _ => None,
    }
}

/// One layer of a [`ColumnChart`]: a value in every column, stacked in the order given.
#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub label: &'static str,
    /// The class that sets its colour (`color`: the chart draws in `currentColor`).
    pub fill: &'static str,
    /// What marks it besides its colour, so no state rests on colour alone: a
    /// `chart-pattern-*` class, `solid`, `light`, `outline`, `dots` or `hatch`.
    pub pattern: &'static str,
    /// Stacked down from the zero line instead of up from it: churn's "left".
    pub below: bool,
    /// Its value in each column, oldest first; a missing one is zero.
    pub values: Vec<u32>,
}

impl Layer {
    pub fn at(&self, column: usize) -> u32 {
        self.values.get(column).copied().unwrap_or(0)
    }
}

/// A [`ColumnChart`]'s data.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Columns {
    /// Each column's name (`HH:MM`), oldest first, on the axis, in the tooltip and the table.
    pub names: Vec<String>,
    /// The columns whose values are not known: an outline, not a column of zeros.
    pub unknown: Vec<bool>,
    pub layers: Vec<Layer>,
    /// The stacks above and below zero that the scale reaches at least, so charts side by side
    /// can share one scale; zero for a scale of the chart's own.
    pub reach: [f64; 2],
}

impl Columns {
    /// How many columns are drawn: one per name, [`COLUMNS`] at most.
    pub fn count(&self) -> usize {
        self.names.len().min(COLUMNS)
    }

    pub fn unknown(&self, column: usize) -> bool {
        self.unknown.get(column).copied().unwrap_or(false)
    }

    /// Every layer's value in `column`, added up.
    pub fn sum(&self, column: usize) -> u64 {
        self.layers
            .iter()
            .map(|layer| u64::from(layer.at(column)))
            .sum()
    }

    /// Whether every column is known and its values add up to zero: the chart's `empty` text
    /// stands in. A chart with an unknown column draws its outline, not a claim of zeros.
    pub fn blank(&self) -> bool {
        (0..self.count()).all(|column| !self.unknown(column) && self.sum(column) == 0)
    }

    /// The tallest stack of its columns above zero, or below it, and at least its `reach`.
    pub fn tallest(&self, below: bool) -> f64 {
        let side = || self.layers.iter().filter(|layer| layer.below == below);
        // f64 adds u32 values exactly.
        let stack = |column| side().map(|layer| f64::from(layer.at(column))).sum::<f64>();
        (0..self.count())
            .map(stack)
            .fold(self.reach[usize::from(below)], f64::max)
    }

    /// The layers as they read top to bottom: the stack above zero from its top, then the one
    /// below it from the zero line. The legend, the tooltip and the table follow it.
    pub fn read_order(&self) -> impl Iterator<Item = &Layer> {
        let above = self.layers.iter().rev().filter(|layer| !layer.below);
        above.chain(self.layers.iter().filter(|layer| layer.below))
    }
}

/// Which end of a segment is rounded: the outer end of a column's stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Round {
    None,
    Top,
    Bottom,
}

/// A drawn piece of a column.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    /// The index of its layer.
    pub layer: usize,
    pub y: f32,
    pub height: f32,
    pub round: Round,
}

/// A drawn column.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// The left edge of the column's slot, the hover target.
    pub slot_x: f32,
    pub slot_width: f32,
    pub x: f32,
    pub width: f32,
    pub segments: Vec<Segment>,
    pub unknown: bool,
}

impl Column {
    pub fn center(&self) -> f32 {
        self.slot_x + self.slot_width / 2.0
    }
}

/// Where everything goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    /// The gridlines off the zero line, `(value, label)`, on the line charts' clean steps;
    /// those below zero are labelled by their size.
    pub ticks: Vec<(i64, String)>,
    /// The values at the top and the bottom of the plot.
    pub top: i64,
    pub bottom: i64,
    pub columns: Vec<Column>,
}

impl Geometry {
    pub fn y_of(&self, value: f64) -> f32 {
        // The ticks span more than zero, so the scale has a height; i64 → f64 is exact for
        // any sum of u32 columns, and f32 is a pixel's precision.
        let span = (self.top - self.bottom).max(1) as f64;
        let above_bottom = ((value - self.bottom as f64) / span) as f32;
        PLOT_BOTTOM - above_bottom * (PLOT_BOTTOM - PLOT_TOP)
    }
}

/// Lays out `data`'s columns as stacked columns on a scale with the same ticks the line
/// charts would draw for it.
pub fn geometry(data: &Columns) -> Geometry {
    let count = data.count();
    let values = whole_ticks(-data.tallest(true), data.tallest(false));
    // Each size is labelled once: a scale often has the same size on both sides of zero, and
    // tick_labels falls back to full numbers when two labels are the same.
    let mut sizes: Vec<f64> = values.iter().map(|value| value.abs()).collect();
    sizes.sort_by(f64::total_cmp);
    sizes.dedup();
    let labels = tick_labels(&sizes);
    let label = |value: &f64| {
        let index = sizes.iter().position(|size| *size == value.abs());
        index
            .and_then(|index| labels.get(index))
            .cloned()
            .expect("sizes holds every tick's size, and tick_labels labels each of them")
    };
    let ticks: Vec<(i64, String)> = values
        .iter()
        // Whole ticks a step past the tallest stack: far inside i64.
        .map(|value| (value.round() as i64, label(value)))
        .filter(|(value, _)| *value != 0)
        .collect();
    // The ticks go up, and span more than zero.
    let top = ticks.last().map_or(0, |(value, _)| *value).max(0);
    let bottom = ticks.first().map_or(0, |(value, _)| *value).min(0);
    let mut layout = Geometry {
        ticks,
        top,
        bottom,
        columns: Vec::with_capacity(count),
    };
    // At most COLUMNS (60): exact in f32.
    let slot_width = (PLOT_RIGHT - PLOT_LEFT) / count.max(1) as f32;
    let width = (slot_width - GAP).clamp(1.0, MAX_COLUMN_WIDTH);
    for index in 0..count {
        // Below COLUMNS: exact in f32.
        let slot_x = PLOT_LEFT + index as f32 * slot_width;
        let mut segments = Vec::new();
        for below in [false, true] {
            let sign = if below { -1.0 } else { 1.0 };
            let drawn: Vec<(usize, u32)> = data
                .layers
                .iter()
                .enumerate()
                .filter(|(_, layer)| layer.below == below)
                .map(|(n, layer)| (n, layer.at(index)))
                .filter(|(_, value)| *value > 0)
                .collect();
            let mut stacked = 0.0;
            for (n, (layer, value)) in drawn.iter().enumerate() {
                let inner = layout.y_of(sign * stacked);
                stacked += f64::from(*value);
                let outer = layout.y_of(sign * stacked);
                let raw = (inner - outer).abs();
                // The gap sits on the zero side of every segment but the first, which stands
                // on the zero line; a sliver keeps at least one pixel so it is still visible.
                let height = if n > 0 {
                    (raw - GAP).max(raw.min(1.0))
                } else {
                    raw.max(1.0)
                };
                // The first is placed by its zero-side edge, the rest by their outer edge.
                let edge = if n == 0 { inner } else { outer };
                let y = if below == (n > 0) {
                    edge - height
                } else {
                    edge
                };
                let round = match (n + 1 == drawn.len(), below) {
                    (false, _) => Round::None,
                    (true, false) => Round::Top,
                    (true, true) => Round::Bottom,
                };
                let layer = *layer;
                segments.push(Segment {
                    layer,
                    y,
                    height,
                    round,
                });
            }
        }
        layout.columns.push(Column {
            slot_x,
            slot_width,
            x: slot_x + (slot_width - width) / 2.0,
            width,
            segments,
            unknown: data.unknown(index),
        });
    }
    layout
}

/// Each layer's segments, every column's, as one path: `layers` paths in layer order, so a
/// chart draws one `<path>` per layer whatever its columns.
pub fn layer_paths(layout: &Geometry, layers: usize) -> Vec<String> {
    let mut paths = vec![String::new(); layers];
    for column in &layout.columns {
        for segment in &column.segments {
            let (x, width, s) = (column.x, column.width, segment);
            if let Some(path) = paths.get_mut(s.layer) {
                path.push_str(&segment_path(x, s.y, width, s.height, s.round));
            }
        }
    }
    paths
}

/// The column under `x`, in the view's units: the one whose slot holds it, the first or the
/// last past the plot's ends, `None` without columns.
pub fn column_at(x: f32, count: usize) -> Option<usize> {
    let last = count.min(COLUMNS).checked_sub(1)?;
    // At most COLUMNS (60): exact in f32; f32 → usize saturates, and NaN gives 0.
    let slot = (x - PLOT_LEFT) / ((PLOT_RIGHT - PLOT_LEFT) / (last + 1) as f32);
    Some((slot.floor().max(0.0) as usize).min(last))
}

/// A column segment as an SVG path: square except, when `round` says so, at its top or its
/// bottom, rounded by up to [`CORNER`].
pub fn segment_path(x: f32, y: f32, width: f32, height: f32, round: Round) -> String {
    let r = if round == Round::None {
        0.0
    } else {
        CORNER.min(width / 2.0).min(height)
    };
    if r <= 0.0 {
        return format!("M{x:.1},{y:.1}h{width:.1}v{height:.1}h{:.1}z", -width);
    }
    if round == Round::Bottom {
        return format!(
            "M{x:.1},{y:.1}h{width:.1}v{:.1}a{r:.1},{r:.1} 0 0 1 {:.1},{r:.1}h{:.1}a{r:.1},{r:.1} 0 0 1 {:.1},{:.1}z",
            height - r,
            -r,
            2.0 * r - width,
            -r,
            -r,
        );
    }
    format!(
        "M{x:.1},{:.1}a{r:.1},{r:.1} 0 0 1 {r:.1},{:.1}h{:.1}a{r:.1},{r:.1} 0 0 1 {r:.1},{r:.1}v{:.1}h{:.1}z",
        y + r,
        -r,
        width - 2.0 * r,
        height - r,
        -width,
    )
}

/// The tooltip's class for a column centred at `center`: centred on the column, or hung to
/// the right of a column near the left edge and to the left of one near the right edge, so
/// it stays inside the plot.
pub fn tooltip_class(center: f32) -> &'static str {
    let fraction = center / VIEW_WIDTH;
    if fraction < 0.15 {
        "chart-tooltip chart-tooltip-start"
    } else if fraction > 0.85 {
        "chart-tooltip chart-tooltip-end"
    } else {
        "chart-tooltip chart-tooltip-centred"
    }
}

/// A layer's key: a square in its colour and pattern.
fn key(layer: &Layer) -> AnyView {
    let class = format!("chart-key-block {} {}", layer.fill, layer.pattern);
    view! { <span class=class aria-hidden="true"></span> }.into_any()
}

/// Numbers the charts on screen, so each one's pattern tiles have ids of their own.
static CHARTS: AtomicUsize = AtomicUsize::new(0);

/// A stacked column chart of `data`, with a legend, a tooltip per column that the pointer and
/// the Left, Right, Home and End keys move, and a table view. `title` names it to a screen
/// reader, `axis` heads the table's names, `unknown` is what an unknown column says, `empty`
/// stands in while every column is known and zero ([`Columns::blank`]), and `total`, when
/// given, is the word for a column's sum (`lines`).
#[component]
pub fn ColumnChart(
    #[prop(into)] data: Signal<Columns>,
    title: &'static str,
    axis: &'static str,
    unknown: &'static str,
    empty: &'static str,
    #[prop(optional)] total: Option<&'static str>,
) -> impl IntoView {
    let layout = Memo::new(move |_| data.with(geometry));
    let blank = Memo::new(move |_| data.with(Columns::blank));
    let show_table = RwSignal::new(false);
    let picked = RwSignal::new(None::<usize>);
    let number = CHARTS.fetch_add(1, Ordering::Relaxed);
    let tile = move |layer: usize| format!("column-chart-{number}-{layer}");

    let on_key = move |event: web_sys::KeyboardEvent| {
        let Some(last) = data.with_untracked(Columns::count).checked_sub(1) else {
            return;
        };
        let current = picked.get_untracked().map(|index| index.min(last));
        picked.set(match event.key().as_str() {
            "ArrowLeft" => Some(current.map_or(last, |index| index.saturating_sub(1))),
            "ArrowRight" => Some(current.map_or(last, |index| (index + 1).min(last))),
            "Home" => Some(0),
            "End" => Some(last),
            "Escape" => None,
            _ => return,
        });
        event.prevent_default();
    };
    // The column under the pointer, from its offset in the svg's own box.
    let locate = move |event: &web_sys::PointerEvent| {
        let svg = event
            .current_target()?
            .dyn_into::<web_sys::Element>()
            .ok()?;
        let rect = svg.get_bounding_client_rect();
        // The svg keeps its view's aspect, so x scales with its width; f32 is a pixel's
        // precision.
        let x = (f64::from(event.client_x()) - rect.left()) / rect.width();
        column_at(x as f32 * VIEW_WIDTH, data.with_untracked(Columns::count))
    };
    let on_move = move |event: web_sys::PointerEvent| {
        let column = locate(&event);
        // Moves within a column change nothing.
        if picked.get_untracked() != column {
            picked.set(column);
        }
    };

    let pick = move || {
        let index = picked.get()?;
        layout.with(|layout| {
            let column = layout.columns.get(index)?;
            let (x, width, height) = (column.slot_x, column.slot_width, PLOT_BOTTOM - PLOT_TOP);
            Some(view! {
                <rect class="column-chart-pick" x=x y=PLOT_TOP width=width height=height />
            })
        })
    };
    let chart = move || {
        data.with(|data| {
            layout.with(|layout| {
                let grid = layout
                    .ticks
                    .iter()
                    .map(|(tick, label)| {
                        // A tick is a whole number near the column sums: exact in f64.
                        let y = layout.y_of(*tick as f64);
                        view! {
                            <line class="chart-grid-line" x1=PLOT_LEFT x2=PLOT_RIGHT y1=y y2=y />
                            <text class="chart-axis" x=PLOT_LEFT - 6.0 y=y + 3.5 text-anchor="end">
                                {label.clone()}
                            </text>
                        }
                    })
                    .collect_view();
                // Dots and hatch fill from a tile of the layer's colour with the marks on it.
                let tiles = data
                    .layers
                    .iter()
                    .enumerate()
                    .filter_map(|(index, layer)| {
                        let mark = mark(layer.pattern)?;
                        let class = format!("column-chart-tile {}", layer.fill);
                        Some(view! {
                            <pattern id=tile(index) width="4" height="4"
                                patternUnits="userSpaceOnUse">
                                <rect class=class width="4" height="4" />
                                <path class="column-chart-mark" d=mark />
                            </pattern>
                        })
                    })
                    .collect_view();
                let layers = layer_paths(layout, data.layers.len())
                    .into_iter()
                    .zip(&data.layers)
                    .enumerate()
                    .map(|(index, (path, layer))| {
                        let class = format!("column-chart-layer {} {}", layer.fill, layer.pattern);
                        let fill = mark(layer.pattern).map(|_| format!("url(#{})", tile(index)));
                        view! { <path class=class style:fill=fill d=path /> }
                    })
                    .collect_view();
                // The columns whose values are not known: a faint outline, not empty columns.
                let height = PLOT_BOTTOM - PLOT_TOP;
                let unknown: String = layout
                    .columns
                    .iter()
                    .filter(|column| column.unknown)
                    .map(|column| {
                        segment_path(column.x, PLOT_TOP, column.width, height, Round::None)
                    })
                    .collect();
                let count = layout.columns.len();
                let mut labelled = vec![0, count / 3, count * 2 / 3, count.saturating_sub(1)];
                labelled.dedup();
                let labels = labelled
                    .into_iter()
                    .filter_map(|index| {
                        let column = layout.columns.get(index)?;
                        let (x, anchor) = match index {
                            0 => (column.slot_x, "start"),
                            i if i + 1 == count => (column.slot_x + column.slot_width, "end"),
                            _ => (column.center(), "middle"),
                        };
                        Some(view! {
                            <text class="chart-axis" x=x y=VIEW_HEIGHT - 4.0 text-anchor=anchor>
                                {data.names.get(index).cloned()}
                            </text>
                        })
                    })
                    .collect_view();
                let zero = layout.y_of(0.0);
                view! {
                    <defs>{tiles}</defs>
                    {grid}
                    <path class="column-chart-unknown" d=unknown />
                    {layers}
                    <line class="chart-axis-line" x1=PLOT_LEFT x2=PLOT_RIGHT y1=zero y2=zero />
                    {labels}
                }
            })
        })
    };

    let tooltip = move || {
        let index = picked.get()?;
        let center = layout.with(|layout| layout.columns.get(index).map(Column::center))?;
        data.with(|data| {
            let name = data.names.get(index)?.clone();
            // A fraction of the tooltip layer, which is exactly as wide as the svg.
            let left = format!("{:.1}%", center / VIEW_WIDTH * 100.0);
            let known = !data.unknown(index);
            let sum = total
                .filter(|_| known)
                .map(|word| format!(" · {} {word}", data.sum(index)));
            let rows = data.read_order().filter(|_| known).map(|layer| {
                view! {
                    <div class="column-chart-row">
                        {key(layer)}
                        <strong>{layer.at(index).to_string()}</strong>
                        <span>{layer.label}</span>
                    </div>
                }
            });
            Some(view! {
                <div class=tooltip_class(center) style:left=left>
                    <div class="chart-tooltip-time">{name}{sum}</div>
                    {(!known).then(|| view! { <div>{unknown}</div> })}
                    {rows.collect_view()}
                </div>
            })
        })
    };

    let table = move || {
        data.with(|data| {
            let heads = data
                .read_order()
                .map(|layer| view! { <th scope="col">{layer.label}</th> })
                .collect_view();
            let rows = (0..data.count())
                .filter(|&index| data.unknown(index) || data.sum(index) > 0)
                .map(|index| {
                    // A column whose values are not known: a dash, not a zero.
                    let known = !data.unknown(index);
                    let text =
                        |value: u64| known.then_some(value).map_or("—".into(), |v| v.to_string());
                    let cell = |value: u64| view! { <td>{text(value)}</td> };
                    let cells = data
                        .read_order()
                        .map(|layer| cell(u64::from(layer.at(index))))
                        .collect_view();
                    view! {
                        <tr>
                            <th scope="row">{data.names.get(index).cloned()}</th>
                            {cells}
                            {total.map(|_| cell(data.sum(index)))}
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="chart-table-wrap">
                    <table class="chart-table">
                        <caption class="visually-hidden">{title}</caption>
                        <thead>
                            <tr>
                                <th scope="col">{axis}</th>
                                {heads}
                                {total.map(|_| view! { <th scope="col">"Total"</th> })}
                            </tr>
                        </thead>
                        <tbody>{rows}</tbody>
                    </table>
                </div>
            }
        })
    };

    let legend = move || {
        data.with(|data| {
            data.read_order()
                .map(|layer| {
                    view! {
                        <span class="column-chart-legend-item">{key(layer)}{layer.label}</span>
                    }
                })
                .collect_view()
        })
    };

    view! {
        <div class="column-chart">
            <div class="column-chart-bar">
                <div class="column-chart-legend" aria-hidden="true">{legend}</div>
                <button
                    class="chart-toggle"
                    aria-pressed=move || show_table.get().to_string()
                    on:click=move |_| show_table.update(|table| *table = !*table)
                >
                    "Table"
                </button>
            </div>
            <Show
                when=move || !blank.get()
                fallback=move || view! { <p class="muted column-chart-empty">{empty}</p> }
            >
                <Show when=move || !show_table.get() fallback=table>
                    <div class="column-chart-plot" on:pointerleave=move |_| picked.set(None)>
                        <svg
                            viewBox=format!("0 0 {VIEW_WIDTH} {VIEW_HEIGHT}")
                            role="img"
                            aria-label=format!(
                                "{title}. Use the left and right arrow keys to read one column, or switch to the table."
                            )
                            tabindex="0"
                            on:pointermove=on_move
                            on:keydown=on_key
                            on:blur=move |_| picked.set(None)
                        >
                            {pick}
                            {chart}
                        </svg>
                        <div class="chart-tooltip-layer" role="status">{tooltip}</div>
                    </div>
                </Show>
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::{
        components::log_insights::log_columns,
        insights::{ACTIVITY_MINUTES, MinuteBucket},
    };

    fn bucket(minute: u64, info: u32, warn: u32, error: u32, other: u32) -> MinuteBucket {
        MinuteBucket {
            minute_start: UNIX_EPOCH + Duration::from_secs(minute * 60),
            info,
            warn,
            error,
            other,
            unknown: false,
        }
    }

    /// The log chart's columns, unnamed: naming a minute needs the browser's zone.
    fn log_geometry(buckets: &[MinuteBucket]) -> Geometry {
        geometry(&log_columns(buckets, |_| String::new()))
    }

    fn tick_values(layout: &Geometry) -> Vec<i64> {
        layout.ticks.iter().map(|(value, _)| *value).collect()
    }

    fn layer(below: bool, values: Vec<u32>) -> Layer {
        Layer {
            label: "layer",
            fill: "fill",
            pattern: "chart-pattern-solid",
            below,
            values,
        }
    }

    fn columns(count: usize, layers: Vec<Layer>) -> Columns {
        Columns {
            names: (0..count).map(|index| index.to_string()).collect(),
            layers,
            ..Columns::default()
        }
    }

    #[test]
    fn geometry_stacks_with_gaps_and_a_nice_scale() {
        let buckets: Vec<MinuteBucket> = (0..ACTIVITY_MINUTES as u64)
            .map(|i| match i {
                59 => bucket(i, 40, 5, 2, 3),
                10 => bucket(i, 1, 0, 0, 0),
                _ => bucket(i, 0, 0, 0, 0),
            })
            .collect();
        let data = log_columns(&buckets, |_| String::new());
        // INFO at the bottom of the stack, ERROR at its top, each from its own count, nothing
        // below zero.
        let minute: Vec<(&str, u32)> = data
            .layers
            .iter()
            .map(|layer| (layer.label, layer.at(59)))
            .collect();
        assert_eq!(
            minute,
            [
                ("INFO", 40),
                ("Other", 3),
                ("WARN", 5),
                ("ERROR and stderr", 2)
            ]
        );
        assert!(data.layers.iter().all(|layer| !layer.below));
        let layout = geometry(&data);
        // 50 lines at most: the line charts' 1-2-5 steps give 20, 40, 60.
        assert_eq!(tick_values(&layout), [20, 40, 60]);
        assert_eq!((layout.top, layout.bottom), (60, 0));
        assert_eq!(layout.ticks[0].1, "20");
        assert_eq!(layout.columns.len(), ACTIVITY_MINUTES);
        let slot = (PLOT_RIGHT - PLOT_LEFT) / 60.0;
        let column = &layout.columns[59];
        assert!((column.slot_width - slot).abs() < 0.01);
        assert!(column.width <= MAX_COLUMN_WIDTH && column.width <= slot - GAP);
        let layers: Vec<usize> = column.segments.iter().map(|s| s.layer).collect();
        assert_eq!(layers, [0, 1, 2, 3]);
        assert_eq!(column.segments[3].round, Round::Top);
        assert_eq!(column.segments[0].round, Round::None);
        // The baseline segment touches the axis; the ones above leave a gap below them.
        let info = &column.segments[0];
        assert!((info.y + info.height - PLOT_BOTTOM).abs() < 0.01);
        for pair in column.segments.windows(2) {
            let gap = pair[0].y - (pair[1].y + pair[1].height);
            assert!((gap - GAP).abs() < 0.01, "gap {gap}");
        }
        // The total height matches the scale.
        let top = column.segments[3].y;
        assert!((top - layout.y_of(50.0)).abs() < 0.01);
        // A single line is still a visible sliver.
        let sliver = &layout.columns[10];
        assert_eq!(sliver.segments.len(), 1);
        assert!(sliver.segments[0].height >= 1.0);
        assert_eq!(sliver.segments[0].round, Round::Top);
        // Empty columns draw nothing.
        assert!(layout.columns[0].segments.is_empty());
        // Nothing at all still has a scale, above zero.
        let empty = log_geometry(&[]);
        assert_eq!(tick_values(&empty), [1, 2]);
        assert_eq!(empty.top, 2);
        assert!(empty.columns.is_empty());
        // Thousands of lines a minute: the labels are compact, as on the line charts.
        let busy = [bucket(0, 25_000, 0, 0, 0)];
        let layout = log_geometry(&busy);
        assert_eq!(tick_values(&layout), [10_000, 20_000, 30_000]);
        let labels: Vec<&str> = layout
            .ticks
            .iter()
            .map(|(_, label)| label.as_str())
            .collect();
        assert_eq!(labels, ["10K", "20K", "30K"]);
        // One line in the busiest minute: one gridline at 1, not a 0.5 one that rounds to 1
        // too.
        let quiet = log_geometry(&[bucket(0, 1, 0, 0, 0)]);
        assert_eq!(quiet.ticks, [(1, "1".to_owned())]);
        assert_eq!(quiet.top, 1);
    }

    #[test]
    fn layers_below_zero_stack_down_from_the_zero_line() {
        // Churn: 30 joined above zero; 12 and then 3 left below it.
        let data = columns(
            2,
            vec![
                layer(false, vec![30, 0]),
                layer(true, vec![12, 0]),
                layer(true, vec![3, 1]),
            ],
        );
        let layout = geometry(&data);
        assert_eq!(tick_values(&layout), [-20, 20, 40]);
        // Below zero, a tick is labelled by its size.
        assert_eq!(layout.ticks[0].1, "20");
        let zero = layout.y_of(0.0);
        assert!(zero > PLOT_TOP && zero < PLOT_BOTTOM);
        let segments = &layout.columns[0].segments;
        let [joined, left, more] = segments.as_slice() else {
            panic!("three segments: {segments:?}");
        };
        assert!((joined.y + joined.height - zero).abs() < 0.01);
        assert_eq!(joined.round, Round::Top);
        // The first one below stands on the zero line, the next leaves a gap above it, and
        // the outermost is rounded at its bottom, at the scale's 15.
        assert!((left.y - zero).abs() < 0.01);
        assert_eq!(left.round, Round::None);
        assert!((more.y - (left.y + left.height) - GAP).abs() < 0.01);
        assert!((more.y + more.height - layout.y_of(-15.0)).abs() < 0.01);
        assert_eq!(more.round, Round::Bottom);
        // A lone one below is the column's outermost, and a sliver of one still shows.
        let lone = &layout.columns[1].segments;
        assert_eq!(lone.len(), 1);
        assert_eq!(lone[0].round, Round::Bottom);
        assert!(lone[0].y >= zero && lone[0].height >= 1.0);
        // The same size on both sides keeps its compact label, as on the line charts.
        let thousands = geometry(&columns(
            1,
            vec![layer(false, vec![1_500]), layer(true, vec![1_200])],
        ));
        assert_eq!(tick_values(&thousands), [-2_000, 2_000]);
        let labels: Vec<&str> = thousands.ticks.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(labels, ["2K", "2K"]);
        // Only below zero: the zero line is the top of the plot.
        let left_only = geometry(&columns(1, vec![layer(true, vec![50])]));
        assert_eq!(tick_values(&left_only), [-60, -40, -20]);
        assert!((left_only.y_of(0.0) - PLOT_TOP).abs() < 0.01);
    }

    #[test]
    fn at_most_sixty_columns_are_drawn() {
        let data = columns(75, vec![layer(false, vec![1; 75])]);
        assert_eq!(data.count(), COLUMNS);
        let layout = geometry(&data);
        assert_eq!(layout.columns.len(), COLUMNS);
        let last = &layout.columns[COLUMNS - 1];
        assert!((last.slot_x + last.slot_width - PLOT_RIGHT).abs() < 0.01);
        assert_eq!(column_at(PLOT_RIGHT + 10.0, 75), Some(COLUMNS - 1));
    }

    #[test]
    fn each_layer_draws_one_path() {
        let mut data = columns(
            ACTIVITY_MINUTES,
            vec![
                layer(false, (0..60).collect()),
                layer(false, vec![0; 60]),
                layer(true, (0..60).map(|i| i % 2).collect()),
            ],
        );
        data.unknown = vec![true; 3];
        let layout = geometry(&data);
        let paths = layer_paths(&layout, data.layers.len());
        assert_eq!(paths.len(), 3);
        // One piece per non-zero column, all in the layer's one path.
        let pieces = |path: &str| path.matches('M').count();
        assert_eq!(pieces(&paths[0]), 59);
        assert_eq!(pieces(&paths[1]), 0);
        assert_eq!(pieces(&paths[2]), 30);
        assert!(paths[0].starts_with('M') && paths[0].ends_with('z'));
        // Dots and hatch fill from a tile of their own; the other patterns are CSS alone.
        assert!(mark("chart-pattern-dots").is_some() && mark("chart-pattern-hatch").is_some());
        assert!(mark("chart-pattern-solid").is_none() && mark("chart-pattern-outline").is_none());
    }

    /// The `empty` text claims every column was zero: a column whose values are not known is
    /// an outline, so a chart of them, or of them and zeros, is not blank.
    #[test]
    fn only_known_zero_columns_are_blank() {
        let mut data = columns(2, vec![layer(false, vec![0, 0]), layer(true, vec![0, 0])]);
        assert!(data.blank(), "every column known and zero");
        data.unknown = vec![true, true];
        assert!(!data.blank(), "nothing was recorded");
        data.unknown = vec![false, true];
        assert!(!data.blank(), "one column was not recorded");
        data.unknown = Vec::new();
        data.layers[1].values[1] = 3;
        assert!(!data.blank(), "a value below zero");
    }

    #[test]
    fn x_picks_the_column_under_it() {
        let data = columns(ACTIVITY_MINUTES, vec![layer(false, vec![1; 60])]);
        let layout = geometry(&data);
        for (index, column) in layout.columns.iter().enumerate() {
            assert_eq!(column_at(column.center(), 60), Some(index));
            assert_eq!(column_at(column.slot_x + 0.01, 60), Some(index));
        }
        // Past the plot's ends: the first and the last column.
        assert_eq!(column_at(0.0, 60), Some(0));
        assert_eq!(column_at(PLOT_LEFT, 60), Some(0));
        assert_eq!(column_at(PLOT_RIGHT, 60), Some(59));
        assert_eq!(column_at(VIEW_WIDTH, 60), Some(59));
        assert_eq!(column_at(f32::NAN, 60), Some(0));
        // The middle of the plot, between columns 29 and 30.
        assert_eq!(
            column_at((PLOT_LEFT + PLOT_RIGHT) / 2.0 + 0.01, 60),
            Some(30)
        );
        assert_eq!(column_at(PLOT_RIGHT, 1), Some(0));
        assert_eq!(column_at(PLOT_LEFT, 0), None);
    }

    #[test]
    fn tooltip_hangs_inward_near_the_edges() {
        let buckets: Vec<MinuteBucket> = (0..ACTIVITY_MINUTES as u64)
            .map(|i| bucket(i, 1, 0, 0, 0))
            .collect();
        let layout = log_geometry(&buckets);
        let class_of = |index: usize| tooltip_class(layout.columns[index].center());
        // The oldest and newest minutes (Home and End) would otherwise overhang the plot.
        assert_eq!(class_of(0), "chart-tooltip chart-tooltip-start");
        assert_eq!(class_of(5), "chart-tooltip chart-tooltip-start");
        assert_eq!(class_of(6), "chart-tooltip chart-tooltip-centred");
        assert_eq!(class_of(30), "chart-tooltip chart-tooltip-centred");
        assert_eq!(class_of(50), "chart-tooltip chart-tooltip-centred");
        assert_eq!(class_of(51), "chart-tooltip chart-tooltip-end");
        assert_eq!(
            class_of(ACTIVITY_MINUTES - 1),
            "chart-tooltip chart-tooltip-end"
        );
    }

    #[test]
    fn segment_paths() {
        assert_eq!(
            segment_path(10.0, 20.0, 8.0, 30.0, Round::None),
            "M10.0,20.0h8.0v30.0h-8.0z"
        );
        let rounded = segment_path(10.0, 20.0, 8.0, 30.0, Round::Top);
        assert!(
            rounded.starts_with(
                "M10.0,24.0a4.0,4.0 0 0 1 4.0,-4.0h0.0a4.0,4.0 0 0 1 4.0,4.0v26.0h-8.0z"
            ),
            "{rounded}"
        );
        assert_eq!(
            segment_path(10.0, 20.0, 8.0, 30.0, Round::Bottom),
            "M10.0,20.0h8.0v26.0a4.0,4.0 0 0 1 -4.0,4.0h0.0a4.0,4.0 0 0 1 -4.0,-4.0z"
        );
        // The corner shrinks to fit a short segment.
        let short = segment_path(0.0, 0.0, 8.0, 2.0, Round::Top);
        assert!(short.contains("a2.0,2.0"), "{short}");
    }
}
