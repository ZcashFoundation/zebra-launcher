//! The Diversity card (docs/PEERS.md): how concentrated each compared node's peers are, by
//! address family, port, direction, subnet group, implementation and user agent. For an address
//! book it counts the entries in the state picked.

use launcher_types::peers::{
    NodePeers, PeerCounts, PeerSetKind,
    SetSource::{self, Book, Gossiped, NoBook, Waiting},
};
use leptos::prelude::*;

use super::{PeersPage, chosen, compared_sets, name};
use crate::format::share;
use launcher_types::thousands;

/// [`PeerCounts::implementations`]' order, which keys their pieces alike on every node's bar.
const IMPLEMENTATIONS: [&str; 4] = ["Zebra", "Zakura", "zcashd", "other"];
/// A 100 % bar's pieces take a pattern each, then the bare track, so none rests on colour alone.
const COLOURS: [&str; 3] = ["live", "new", "failed"];
const PATTERNS: [&str; 5] = ["solid", "dots", "hatch", "light", "outline"];
/// The card's one line; [`CAPTION`] is its tooltip.
const LINE: &str = "Groups are /16 (IPv4) and /32 (IPv6) networks";
const CAPTION: &str = "Groups are an IPv4 address's /16 and an IPv6 address's /32. The \
    canonical port is 8233, or 18233 on Testnet: an inbound entry has the remote's ephemeral \
    one. Inbound shares are lower bounds for a book. Implementations and user agents count each \
    IP with an agent once.";
const NO_SET: &str = "No chosen node has a set to show here: see the notes above.";
const GOSSIPED: &str = " · gossiped set";

/// `part` of `whole` as a whole percentage, or a dash when `whole` is 0.
fn of(part: u32, whole: u32) -> String {
    match whole {
        0 => "—".into(),
        _ => share(f64::from(part) / f64::from(whole)),
    }
}

/// A node's figures in the concentration table, after its name: a book's inbound share is a
/// lower bound.
fn figures(counts: &PeerCounts, book: bool) -> [String; 7] {
    let (total, top) = (counts.total, &counts.groups.top);
    let largest = top.first().copied().unwrap_or(0);
    let three = (top.iter().take(3)).fold(0u32, |sum, count| sum.saturating_add(*count));
    let outbound = total.saturating_sub(counts.inbound.unwrap_or(0));
    let (all, bound) = (|part| of(part, total), if book { "≥ " } else { "" });
    [
        thousands(total),
        format!("{} / {}", all(counts.family[0]), all(counts.family[1])),
        of(counts.canonical_port, outbound),
        (counts.inbound.filter(|_| total > 0))
            .map_or("—".into(), |n| format!("{bound}{}", all(n))),
        thousands(counts.groups.distinct),
        format!("{} ({})", thousands(largest), all(largest)),
        all(three),
    ]
}

/// Whether a set from `source` has figures under `set`: a gossiped set has no states (§4.6).
fn has_figures(source: SetSource, set: PeerSetKind) -> bool {
    let state = matches!(set, PeerSetKind::Book { state: Some(_) });
    !matches!(source, Waiting | NoBook) && !(state && matches!(source, Gossiped { .. }))
}

/// What Zeal left out of a node's list (`dropped N`), and whether it listed more than Zeal keeps.
fn left_out(node: &NodePeers) -> Option<String> {
    let dropped = (node.dropped > 0).then(|| format!("dropped {}", thousands(node.dropped)));
    let truncated = node.truncated.then(|| "listed more than Zeal keeps".into());
    let parts: Vec<String> = dropped.into_iter().chain(truncated).collect();
    Some(parts.join(" · ")).filter(|text| !text.is_empty())
}

/// A node's group bars: its 10 largest groups, named by prefix in `labels` on the desktop and by
/// rank without them, then the rest.
fn groups(counts: &PeerCounts, labels: &[String]) -> Vec<(String, u32)> {
    let label = |rank: usize| labels.get(rank).cloned();
    let label = |rank| label(rank).unwrap_or_else(|| format!("group {}", rank + 1));
    let top = counts.groups.top.iter().enumerate();
    let mut bars: Vec<(String, u32)> = top.map(|(rank, count)| (label(rank), *count)).collect();
    let named = u32::try_from(bars.len()).unwrap_or(u32::MAX);
    let others = counts.groups.distinct.saturating_sub(named);
    bars.extend((others > 0).then(|| (format!("{others} other groups"), counts.groups.other)));
    bars
}

/// A node's IPs with an agent, and them by implementation and by agent: the 5 most common, then
/// the rest. An agent shows its first 64 characters (printable ASCII, so no character is split).
fn makeup(counts: &PeerCounts, agents: &[(String, u32)]) -> (u32, [Vec<(String, u32)>; 2]) {
    let all = (counts.implementations.iter()).fold(0u32, |sum, ips| sum.saturating_add(*ips));
    let named = (agents.iter()).fold(0u32, |sum, (_, ips)| sum.saturating_add(*ips));
    let kinds = IMPLEMENTATIONS.iter().zip(counts.implementations);
    let kinds = kinds.map(|(kind, ips)| ((*kind).into(), ips));
    let shown = |(agent, ips): &(String, u32)| (agent.chars().take(64).collect(), *ips);
    let mut agents: Vec<_> = agents.iter().map(shown).collect();
    agents.extend((all > named).then(|| ("other".into(), all - named)));
    (all, [kinds.collect(), agents])
}

/// The classes of a 100 % bar's piece `at`: the 6th, only ever the agents' "other", is the track.
fn key(at: usize) -> String {
    let style = |pattern| format!("peers-{} chart-pattern-{pattern}", COLOURS[at % 3]);
    let style = PATTERNS.get(at).map_or("peers-track".into(), style);
    format!("chart-key-block {style}")
}

/// `rows` out of `whole`, but those of none: a table while `table`, otherwise a bar each, or with
/// `stacked` one bar of 100 % with a key, a piece's [`key`] from its place in `rows`.
fn list(rows: Vec<(String, u32)>, whole: u32, table: bool, stacked: bool) -> AnyView {
    let width = move |count| format!("{:.2}%", f64::from(count) / f64::from(whole.max(1)) * 100.0);
    let rows = rows.into_iter().enumerate().filter(|(_, row)| row.1 > 0);
    let rows: Vec<_> = rows.collect();
    if rows.is_empty() {
        view! { <p class="muted">"None"</p> }.into_any()
    } else if table {
        let row = |(_, (label, count)): (usize, (String, u32))| {
            view! { <tr><td>{label}</td><td>{thousands(count)}</td><td>{of(count, whole)}</td></tr> }
        };
        let rows = rows.into_iter().map(row).collect_view();
        view! { <table class="chart-table"><tbody>{rows}</tbody></table> }.into_any()
    } else if stacked {
        let piece = |(at, (_, count)): &(usize, (String, u32))| {
            view! { <span class=key(*at) style:width=width(*count)></span> }
        };
        let named = |(at, (label, count)): (usize, (String, u32))| {
            view! { <span><span class=key(at) aria-hidden="true"></span>{label}" "{of(count, whole)}</span> }
        };
        let pieces = rows.iter().map(piece).collect_view();
        view! {
            <div class="peers-bar" aria-hidden="true">{pieces}</div>
            <p class="peers-counts">{rows.into_iter().map(named).collect_view()}</p>
        }
        .into_any()
    } else {
        let bar = |(_, (label, count)): (usize, (String, u32))| {
            let figure = format!("{} · {}", thousands(count), of(count, whole));
            view! { <div class="peers-share"><span>{label}</span><span class="peers-share-bar"><span style:width=width(count)></span></span><span>{figure}</span></div> }
        };
        rows.into_iter().map(bar).collect_view().into_any()
    }
}

/// The Diversity card of the report's chosen nodes that have a set.
#[component]
pub(super) fn Diversity(page: PeersPage) -> impl IntoView {
    let table = RwSignal::new(false);
    let card = move || {
        let report = page.report.read();
        let &(set, ref report) = report.as_ref()?;
        let (mask, shown) = (page.off.with(|off| chosen(report, off)), table.get());
        let listed = |(_, node): &(usize, &NodePeers)| has_figures(node.source, set);
        let nodes: Vec<_> = compared_sets(report, mask).filter(listed).collect();
        if nodes.is_empty() {
            return Some(view! { <p class="muted">{NO_SET}</p> }.into_any());
        }
        let row = |&(_, node): &(usize, &NodePeers)| {
            let cells = figures(&node.counts, matches!(node.source, Book { .. }))
                .map(|figure| view! { <td>{figure}</td> });
            view! { <tr><th scope="row">{name(&node.node)}{matches!(node.source, Gossiped { .. }).then_some(GOSSIPED)}</th>{cells.into_iter().collect_view()}</tr> }
        };
        let detail = |&(bit, node): &(usize, &NodePeers)| {
            let (labels, agents) = (&report.detail.group_labels, &report.detail.agents);
            let labels = labels.get(bit).map_or(&[][..], Vec::as_slice);
            let counts = &node.counts;
            let (ips, [kinds, agents]) = makeup(counts, agents.get(bit).map_or(&[], Vec::as_slice));
            view! {
                <h3>{name(&node.node)}{matches!(node.source, Gossiped { .. }).then_some(GOSSIPED)}</h3>{left_out(node).map(|text| view! { <p class="muted">{text}</p> })}
                <div class="peers-multiples">
                    <div><h4>"Largest groups"</h4>{list(groups(counts, labels), counts.total, shown, false)}</div>
                    <div><h4>"Implementations, by IP"</h4>{list(kinds, ips, shown, true)}
                        <h4>"User agents, by IP"</h4>{list(agents, ips, shown, true)}</div>
                </div>
            }
        };
        Some(view! {
            <div class="chart-table-wrap"><table class="chart-table">
                <thead><tr><th scope="col">"Node"</th><th scope="col">"Entries"</th><th scope="col">"IPv4 / IPv6"</th>
                    <th scope="col">"Canonical port, not inbound"</th><th scope="col">"Inbound"</th><th scope="col">"Groups"</th>
                    <th scope="col">"Largest group"</th><th scope="col">"Top 3 groups"</th></tr></thead>
                <tbody>{nodes.iter().map(row).collect_view()}</tbody>
            </table></div>
            {nodes.iter().map(detail).collect_view()}
        }
        .into_any())
    };
    view! {
        <section class="card peers-card">
            <div class="peers-head"><h2>"Diversity"</h2>
                <button class="chart-toggle" aria-pressed=move || table.get().to_string()
                    on:click=move |_| table.update(|table| *table = !*table)>"Table"</button></div>
            <p class="muted" title=CAPTION>{LINE}</p>
            {card}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::peers::{BookState, Groups};

    use super::*;

    fn counts(total: u32, inbound: Option<u32>, top: Vec<u32>, distinct: u32) -> PeerCounts {
        PeerCounts {
            total,
            family: [total * 3 / 4, total / 4],
            inbound,
            canonical_port: 120,
            groups: Groups {
                distinct,
                top,
                other: 85,
            },
            implementations: [5, 3, 0, 2],
        }
    }

    #[test]
    fn the_concentration_table_reads_a_fixed_set() {
        let set = counts(200, Some(40), vec![50, 30, 20, 10, 5], 30);
        // 120 of the 160 entries that are not inbound; the top 3 hold 100.
        let want = [
            "200",
            "75 % / 25 %",
            "75 %",
            "≥ 20 %",
            "30",
            "50 (25 %)",
            "50 %",
        ];
        assert_eq!(figures(&set, true), want);
        assert_eq!(
            figures(&set, false)[3],
            "20 %",
            "a connected set's inbound is exact"
        );
        let gossiped = counts(200, None, vec![50], 1);
        assert_eq!(
            figures(&gossiped, false)[2..4],
            ["60 %", "—"],
            "120 of 200; inbound unknown"
        );
        let empty = figures(&counts(0, Some(0), vec![], 0), true);
        assert_eq!(empty, ["0", "— / —", "—", "—", "0", "0 (—)", "—"]);
    }

    /// A gossiped set is listed under All only, and a node without a set never.
    #[test]
    fn a_gossiped_set_has_figures_under_all_only() {
        let gossiped = Gossiped {
            at: 1,
            refused: false,
        };
        let all = PeerSetKind::Book { state: None };
        let live = PeerSetKind::Book {
            state: Some(BookState::Live),
        };
        assert!(has_figures(gossiped, all) && !has_figures(gossiped, live));
        assert!(has_figures(Book { at: 1 }, live));
        assert!(has_figures(
            SetSource::Connected { at: 1 },
            PeerSetKind::Connected
        ));
        assert!(!has_figures(Waiting, all) && !has_figures(NoBook, all));
    }

    /// A node's list says how many entries Zeal dropped and whether it listed more than Zeal
    /// keeps, and nothing when Zeal left nothing out.
    #[test]
    fn a_list_says_what_zeal_left_out() {
        let node = |dropped, truncated| NodePeers {
            node: launcher_types::NodeId::new("a").expect("a is a lowercase slug"),
            source: Book { at: 1 },
            dropped,
            truncated,
            counts: PeerCounts::default(),
            connected: None,
            book: None,
            problem: None,
        };
        assert_eq!(left_out(&node(0, false)), None);
        assert_eq!(
            left_out(&node(1200, false)).as_deref(),
            Some("dropped 1,200")
        );
        let both = left_out(&node(3, true));
        let both_wanted = "dropped 3 · listed more than Zeal keeps";
        assert_eq!(both.as_deref(), Some(both_wanted));
    }

    /// The groups are named by prefix where the report names them, by rank otherwise, and the
    /// rest share a bar.
    #[test]
    fn group_bars_are_named_by_prefix_or_rank_then_the_rest() {
        let set = counts(200, Some(40), vec![50, 30], 5);
        let labels = ["198.51.0.0/16".to_owned(), "2001:db8::/32".to_owned()];
        let named = [
            ("198.51.0.0/16", 50),
            ("2001:db8::/32", 30),
            ("3 other groups", 85),
        ];
        assert_eq!(
            groups(&set, &labels),
            named.map(|(label, n)| (label.to_owned(), n))
        );
        let ranked = groups(&set, &[]);
        assert_eq!(
            (ranked[0].0.as_str(), ranked[1].0.as_str()),
            ("group 1", "group 2")
        );
        assert_eq!(
            groups(&counts(200, None, vec![50, 30], 2), &labels).len(),
            2,
            "no rest"
        );
    }

    /// The 100 % bars count IPs with an agent: by implementation, each in its place so it keys
    /// its piece alike on every node's bar, and by agent, the report's 5 most common and then
    /// the rest.
    #[test]
    fn implementation_and_agent_bars_count_ips_with_an_agent() {
        let agents = [
            ("/Zebra:7.3.0/", 4),
            ("/Zakura:1.9.1/", 3),
            ("/Zebra:7.2.0/", 1),
        ];
        let agents = agents.map(|(agent, ips)| (agent.to_owned(), ips));
        let (all, [kinds, bars]) = makeup(&counts(200, None, vec![], 0), &agents);
        assert_eq!(all, 10);
        let kinds_wanted = [("Zebra", 5), ("Zakura", 3), ("zcashd", 0), ("other", 2)];
        assert_eq!(
            kinds,
            kinds_wanted.map(|(kind, ips)| (kind.to_owned(), ips))
        );
        assert_eq!(bars[..3], agents);
        assert_eq!(bars[3], ("other".into(), 2));
        let long = [("/".repeat(256), 10)];
        let (_, [_, bars]) = makeup(&counts(200, None, vec![], 0), &long);
        assert_eq!(bars, [("/".repeat(64), 10)], "an agent shows 64 characters");
    }

    /// No two pieces of a bar share a pattern: 5 named agents take the 5 patterns, and "other"
    /// after them is the bare track.
    #[test]
    fn no_two_pieces_of_a_bar_share_a_pattern() {
        let keys: Vec<String> = (0..6).map(key).collect();
        let patterns: std::collections::BTreeSet<&str> = keys[..5]
            .iter()
            .filter_map(|key| key.split(' ').nth(2))
            .collect();
        assert_eq!(patterns.len(), 5, "{keys:?}");
        assert_eq!(keys[5], "chart-key-block peers-track");
    }
}
