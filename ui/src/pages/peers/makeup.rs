//! The Makeup card (docs/PEERS.md): each compared node's address book by state, now as a bar up
//! to the 5,000-entry cap, and over time as stacked columns on one scale.

use std::time::SystemTime;

use launcher_types::peers::{BOOK_EVERY, BookCounts, PeerColumn, PeerGauges, PeerSetKind};
use leptos::prelude::*;

use super::{PeersPage, Style, chart, charts, gauges, held, unix};
use crate::{
    app::AppState,
    charts::activity::Columns,
    components::log_insights::local_hhmm,
    format::{relative, thousands},
    node_state::NodeState,
};

/// The most entries a book holds, in zebrad and Zakura alike: where every bar ends.
const CAP: u32 = 5_000;
/// The states in [`BookCounts::states`]' order, which the gauges share without the last.
const STATES: [Style; 6] = [
    ("live", "peers-live", "chart-pattern-solid", false),
    ("stale", "peers-live", "chart-pattern-light", false),
    ("pending", "peers-pending", "chart-pattern-outline", false),
    ("new", "peers-new", "chart-pattern-dots", false),
    ("failed", "peers-failed", "chart-pattern-hatch", false),
    ("unknown", "peers-other", "chart-pattern-solid", false),
];
const NO_METRICS: &str = "Needs the node's metrics endpoint";

/// A node's book now: its entries by state, in [`STATES`]' order, and direction, `[not
/// inbound, inbound]`, and when the full book they come from was fetched, if they do.
#[derive(Debug, PartialEq)]
struct Bar {
    states: [[u32; 2]; 6],
    book: Option<SystemTime>,
}

/// The bar of a node with `gauges` and a full `book`: the book's counts while `books` (the
/// Address book set) is shown and the book is at most [`BOOK_EVERY`] old at `now`, otherwise
/// the gauges', which do not tell inbound entries apart. `None` without either.
fn now_bar(
    gauges: Option<PeerGauges>,
    book: Option<BookCounts>,
    books: bool,
    now: SystemTime,
) -> Option<Bar> {
    let fresh = |book: &BookCounts| {
        now.duration_since(unix(book.at))
            .is_ok_and(|age| age <= BOOK_EVERY)
    };
    if let Some(book) = book.filter(|book| books && fresh(book)) {
        let (states, book) = (book.states, Some(unix(book.at)));
        return Some(Bar { states, book });
    }
    let mut states = [[0; 2]; 6];
    for (state, count) in states.iter_mut().zip(gauges?.book) {
        state[0] = u32::from(count);
    }
    Some(Bar { states, book: None })
}

/// What a bar from the book fetched `at` says, at `now`.
fn book_label(at: SystemTime, now: SystemTime) -> String {
    let ago = relative(at, now);
    format!("from the address book, {ago}; inbound parts are lower bounds")
}

/// The bar's pieces from its left, as their classes and counts: each state's entries, then its
/// inbound part, marked, leaving out the empty ones.
fn pieces(bar: &Bar) -> Vec<(String, u32)> {
    let piece = |(state, parts): (usize, &[u32; 2])| {
        let class = format!("chart-key-block {} {}", STATES[state].1, STATES[state].2);
        let inbound = format!("{class} peers-inbound");
        [(class, parts[0]), (inbound, parts[1])]
    };
    let all = bar.states.iter().enumerate().flat_map(piece);
    all.filter(|(_, count)| *count > 0).collect()
}

/// Each node's book over time as a chart's columns, on one scale ([`charts`]).
fn over_time(nodes: &[&[PeerColumn]], name: fn(SystemTime) -> String) -> Vec<Option<Columns>> {
    let [live, stale, pending, new, failed, _] = STATES;
    let book = |column: &PeerColumn| Some(column.book?.map(u32::from));
    charts(nodes, [live, stale, pending, new, failed], book, name)
}

/// A bar on a track of [`CAP`] entries, then its counts by state and a book's label, whose age
/// follows the clock `now`.
fn bar_view(bar: Bar, now: RwSignal<SystemTime>) -> AnyView {
    // A u32 count is exact in f64.
    let share = |count: u32| format!("{:.2}%", f64::from(count) / f64::from(CAP) * 100.0);
    let piece = |(class, count)| view! { <span class=class style:width=share(count)></span> };
    let count = |(state, [out, inbound]): (usize, &[u32; 2])| {
        let (label, fill, pattern, _) = STATES[state];
        let total = out.saturating_add(*inbound);
        let part = (*inbound > 0).then(|| format!(" ({} inbound)", thousands((*inbound).into())));
        let key = format!("chart-key-block {fill} {pattern}");
        (state < 5 || total > 0).then(|| view! {
            <span><span class=key aria-hidden="true"></span>{label}" "{thousands(total.into())}{part}</span>
        })
    };
    view! {
        <div class="peers-bar" aria-hidden="true">{pieces(&bar).into_iter().map(piece).collect_view()}</div>
        <p class="peers-counts">{bar.states.iter().enumerate().filter_map(count).collect_view()}</p>
        {bar.book.map(|at| view! { <p class="muted">{move || book_label(at, now.get())}</p> })}
    }
    .into_any()
}

/// The Makeup card of the `compared` nodes.
#[component]
pub(super) fn Makeup(page: PeersPage, compared: Signal<Vec<NodeState>>) -> impl IntoView {
    let clock = AppState::get().now;
    let name = |node: NodeState| node.info.with(|info| info.name.clone());
    let bars = move || {
        let books = page.set.get() != PeerSetKind::Connected;
        // The report's time stands for now, so the bars change with it and not each second.
        let at = page.report.with(|report| Some(report.as_ref()?.at));
        let now = unix(at.unwrap_or(0));
        let bar = move |node: NodeState| {
            let book = page.peers(&node.id()).and_then(|peers| peers.book);
            let bar = now_bar(gauges(node), book, books, now);
            let none = || view! { <p class="muted">{NO_METRICS}</p> }.into_any();
            let bar = bar.map_or_else(none, |bar| bar_view(bar, clock));
            view! { <h4>{name(node)}</h4> {bar} }
        };
        compared.get().into_iter().map(bar).collect_view()
    };
    // Drawn again when the history changes, not with each tick's gauges.
    let over_time = move || {
        let nodes = compared.get();
        page.history.with(|history| {
            let data = over_time(&held(history.as_ref(), &nodes), local_hhmm);
            let title = "Address book entries by state over time";
            let chart = |data| chart(data, title, "No entries");
            let node = |(node, data)| view! { <div><h4>{name(node)}</h4> {chart(data)}</div> };
            nodes.into_iter().zip(data).map(node).collect_view()
        })
    };
    view! {
        <section class="card peers-card">
            <h2>"Makeup"</h2>
            <h3>"Now"</h3>
            <p class="muted">"Address book entries by state, out of the 5,000 a book holds at most"</p>
            {bars}
            <h3>"Over time"</h3>
            <div class="peers-multiples">{over_time}</div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charts::activity::geometry;

    const GAUGES: PeerGauges = PeerGauges {
        book: [37, 300, 2, 2_900, 1_600],
        v2: None,
    };

    fn at(secs: u64) -> SystemTime {
        unix(secs)
    }

    /// §4.6: a full book's counts while the Address book set is shown and the book is at most
    /// `BOOK_EVERY` old, labelled with its age; the gauges otherwise; and without either, the
    /// card's sentence.
    #[test]
    fn the_bar_takes_a_fresh_book_while_books_are_shown_and_the_gauges_otherwise() {
        let states = [[30, 7], [290, 10], [2, 0], [2_800, 0], [1_000, 600], [0, 1]];
        let book = Some(BookCounts { at: 1_000, states });
        let fresh = Bar {
            states,
            book: Some(at(1_000)),
        };
        assert_eq!(now_bar(Some(GAUGES), book, true, at(1_300)), Some(fresh));
        assert_eq!(
            book_label(at(1_000), at(1_300)),
            "from the address book, 5 min ago; inbound parts are lower bounds"
        );
        let gauges = now_bar(Some(GAUGES), None, true, at(1_000)).expect("the gauges");
        let read = (gauges.states[1], gauges.states[5], gauges.book.is_none());
        assert_eq!(read, ([300, 0], [0, 0], true));
        let gauged = |books, now| now_bar(Some(GAUGES), book, books, now);
        assert_eq!(
            gauged(true, at(1_301)),
            Some(gauges),
            "older than BOOK_EVERY"
        );
        assert_eq!(
            gauged(false, at(1_000)).and_then(|bar| bar.book),
            None,
            "Connected"
        );
        assert!(
            now_bar(None, book, true, at(1_000)).is_some(),
            "a book needs no metrics"
        );
        assert_eq!(now_bar(None, book, true, at(1_301)), None);
        assert_eq!(now_bar(None, None, false, at(1_000)), None);
        assert_eq!(NO_METRICS, "Needs the node's metrics endpoint");
    }

    #[test]
    fn the_bar_runs_in_state_order_with_each_inbound_part_marked_after_its_state() {
        let states = [[30, 7], [0, 0], [2, 0], [5, 1], [0, 4], [0, 1]];
        let bar = Bar { states, book: None };
        let block = |class: &str| format!("chart-key-block {class}");
        assert_eq!(
            pieces(&bar),
            [
                (block("peers-live chart-pattern-solid"), 30),
                (block("peers-live chart-pattern-solid peers-inbound"), 7),
                (block("peers-pending chart-pattern-outline"), 2),
                (block("peers-new chart-pattern-dots"), 5),
                (block("peers-new chart-pattern-dots peers-inbound"), 1),
                (block("peers-failed chart-pattern-hatch peers-inbound"), 4),
                (block("peers-other chart-pattern-solid peers-inbound"), 1),
            ]
        );
        let stale = Bar {
            states: [[0, 0], [9, 0], [0; 2], [0; 2], [0; 2], [0; 2]],
            book: None,
        };
        assert_eq!(
            pieces(&stale),
            [(block("peers-live chart-pattern-light"), 9)]
        );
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
}
