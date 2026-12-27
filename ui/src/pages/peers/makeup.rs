//! The Makeup card (docs/PEERS.md): each compared node's address book by state, from its
//! metrics' gauges: now as a bar up to the 5,000-entry cap, and over time as stacked columns on
//! one scale.

use std::time::SystemTime;

use launcher_types::peers::PeerColumn;
use leptos::prelude::*;

use super::{PeersPage, Style, chart, charts, gauges, history_charts, pick};
use launcher_types::thousands;

use crate::{charts::activity::Columns, node_state::NodeState};

/// The most entries a book holds, in zebrad and Zakura alike: where every bar ends.
const CAP: u16 = 5_000;
/// The states in the order of the gauges' `book`.
const STATES: [Style; 5] = [
    ("live", "peers-live", "chart-pattern-solid", false),
    ("stale", "peers-live", "chart-pattern-light", false),
    ("pending", "peers-pending", "chart-pattern-outline", false),
    ("new", "peers-new", "chart-pattern-dots", false),
    ("failed", "peers-failed", "chart-pattern-hatch", false),
];
const NO_METRICS: &str = "Needs the node's metrics endpoint";

/// The key block's classes of each state, with its entries in `book`, leaving out the empty ones:
/// the bar's pieces from its left.
fn pieces(book: [u16; 5]) -> Vec<(String, u16)> {
    let piece = |(&(_, fill, pattern, _), count): (&Style, u16)| {
        (count > 0).then(|| (format!("chart-key-block {fill} {pattern}"), count))
    };
    STATES.iter().zip(book).filter_map(piece).collect()
}

/// Each node's book over time as a chart's columns, on one scale ([`charts`]).
fn over_time(nodes: &[&[PeerColumn]], name: fn(SystemTime) -> String) -> Vec<Option<Columns>> {
    let book = |column: &PeerColumn| Some(column.book?.map(u32::from));
    charts(nodes, STATES, book, name)
}

/// A bar of `book` on a track of [`CAP`] entries, then its counts by state.
fn bar_view(book: [u16; 5]) -> impl IntoView {
    let share = |count| format!("{:.2}%", f64::from(count) / f64::from(CAP) * 100.0);
    let piece = |(class, count)| view! { <span class=class style:width=share(count)></span> };
    let count = |(&(label, fill, pattern, _), count): (&Style, u16)| {
        let key = format!("chart-key-block {fill} {pattern}");
        view! { <span><span class=key aria-hidden="true"></span>{label}" "{thousands(count)}</span> }
    };
    view! {
        <div class="peers-bar" aria-hidden="true">{pieces(book).into_iter().map(piece).collect_view()}</div>
        <p class="peers-counts">{STATES.iter().zip(book).map(count).collect_view()}</p>
    }
}

/// The Makeup card of the `compared` nodes.
#[component]
pub(super) fn Makeup(page: PeersPage, compared: Signal<Vec<NodeState>>) -> impl IntoView {
    let name = |node: NodeState| node.info.with(|info| info.name.clone());
    let bars = move || {
        let bar = move |node: NodeState| match gauges(node) {
            Some(gauges) => view! { <h4>{name(node)}</h4> {bar_view(gauges.book)} }.into_any(),
            None => view! { <h4>{name(node)}</h4> <p class="muted">{NO_METRICS}</p> }.into_any(),
        };
        compared.get().into_iter().map(bar).collect_view()
    };
    let all = history_charts(page, compared, over_time);
    let title = "Address book entries by state over time";
    let node = move |node: NodeState| {
        let chart = chart(pick(all, node.id()), title, "No entries");
        view! { <div><h4>{name(node)}</h4> {chart}</div> }
    };
    // No compared node has a book to show: one line instead of a card of empty parts.
    let empty = move || compared.with(|nodes| nodes.iter().all(|node| gauges(*node).is_none()));
    view! {
        <Show
            when=move || !empty()
            fallback=|| view! {
                <section class="card peers-card peers-card-empty">
                    <p><strong>"Makeup"</strong>" · "<span class="muted">{NO_METRICS}</span></p>
                </section>
            }
        >
            <section class="card peers-card">
                <h2>"Makeup"</h2>
                <h3>"Now"</h3>
                <p class="muted" title=format!("Out of the {} entries a book holds at most", thousands(CAP))>
                    "Address book entries by state"
                </p>
                {bars}
                <h3>"Over time"</h3>
                <div class="peers-multiples">
                    <For each=move || compared.get() key=NodeState::id children=node />
                </div>
            </section>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charts::activity::geometry;

    /// The bar runs in the gauges' order, live to failed, and leaves out the empty states.
    #[test]
    fn the_bar_runs_in_state_order_leaving_out_the_empty_states() {
        let block = |class: &str| format!("chart-key-block {class}");
        assert_eq!(
            pieces([30, 0, 2, 2_900, 1_600]),
            [
                (block("peers-live chart-pattern-solid"), 30),
                (block("peers-pending chart-pattern-outline"), 2),
                (block("peers-new chart-pattern-dots"), 2_900),
                (block("peers-failed chart-pattern-hatch"), 1_600),
            ]
        );
        assert_eq!(
            pieces([0, 9, 0, 0, 0]),
            [(block("peers-live chart-pattern-light"), 9)]
        );
        assert_eq!(NO_METRICS, "Needs the node's metrics endpoint");
    }

    /// §4.6: the nodes' charts over time stand on one scale, the tallest book's; a node with
    /// fewer than 2 columns is still collecting.
    #[test]
    fn the_charts_over_time_share_one_scale() {
        let column = |t, live| PeerColumn {
            t,
            book: Some([live, 10, 0, 0, 0]),
            churn: None,
        };
        let small = [column(0, 5), column(60, 6)];
        let big = [
            column(0, 4_000),
            PeerColumn {
                book: None,
                ..column(60, 0)
            },
        ];
        let data = over_time(&[&small, &big, &[column(0, 9)]], |_| String::new());
        let [Some(small), Some(big), None] = data.as_slice() else {
            panic!("two charts and one collecting: {data:?}");
        };
        assert_eq!(big.unknown, [false, true]);
        assert_eq!(big.layers[0].values, [4_000, 0]);
        let (small_top, big_top) = (geometry(small).top, geometry(big).top);
        assert!(
            small_top == big_top && big_top >= 4_010,
            "{small_top} and {big_top}"
        );
        let own = Columns {
            reach: [0.0; 2],
            ..small.clone()
        };
        assert!(
            geometry(&own).top < 100,
            "alone it would have a scale of its own"
        );
    }

    /// A node whose book was not recorded in any column (stopped, or no metrics) is outlined as
    /// "Not recorded", not said to have "No entries".
    #[test]
    fn a_book_never_recorded_is_not_an_empty_book() {
        let unrecorded = |t| PeerColumn {
            t,
            book: None,
            churn: None,
        };
        let data = over_time(&[&[unrecorded(0), unrecorded(60)]], |_| String::new());
        let [Some(chart)] = data.as_slice() else {
            panic!("one chart: {data:?}");
        };
        assert_eq!(chart.unknown, [true, true]);
        assert!(!chart.blank(), "drawn as outlines, not as \"No entries\"");
    }
}
