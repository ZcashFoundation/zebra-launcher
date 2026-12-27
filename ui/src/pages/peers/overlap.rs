//! The Overlap card (docs/PEERS.md): which peers the compared nodes share, keyed by IP, as an
//! UpSet table: a column per node with its set's size and source, and a row per membership
//! pattern, the largest first.

use launcher_types::{
    Network, NodeId,
    peers::{NodePeers, PeerGauges, PeerSetKind, PeersReport, SetSource, project},
};
use leptos::prelude::*;

use super::{PeersPage, STATES, chosen, compared_sets, gauges, name};
use crate::app::AppState;
use launcher_types::thousands;

/// The patterns with a row of their own, the largest; the rest share one.
const ROWS: usize = 15;
const ONE_PER_IP: &str = "Zebra and Zakura peers keep one connection per IP, so nodes on one \
    machine rarely share a connected peer: their address books show more.";
const BOOK_STATES: &str = "live and stale are zebrad's connected, with a message in the last \
    119 s or not, which is not \"connected now\"; failed includes every closed connection, \
    inbound ones too.";
const NO_BOOK: &str = "A node without getnodeaddresses has no address book to compare.";
const GOSSIPED: &str =
    "A gossiped set has no states and no inbound entries, so it takes part under All only.";

/// The UpSet table: each column's node, IPs and source; each row's marks in the columns' order,
/// and its IPs; then how many patterns share the last row, and their IPs.
type Upset = (Vec<Column>, Vec<(Vec<bool>, u32)>, (usize, u32));
type Column = (NodeId, u32, SetSource);

/// The IPs of `patterns`.
fn ips<'a>(patterns: impl IntoIterator<Item = &'a (u8, u32)>) -> u32 {
    (patterns.into_iter()).fold(0, |sum, (_, count)| sum.saturating_add(*count))
}

/// The UpSet table of the `report`'s `chosen` nodes, or which node to pick on `network`.
fn upset(report: &PeersReport, chosen: u8, network: Network) -> Result<Upset, String> {
    if chosen.count_ones() < 2 {
        let network = network.as_str();
        return Err(format!("Pick a second node on {network} to compare"));
    }
    let patterns = project(&report.masks, chosen);
    let bits: Vec<_> = compared_sets(report, chosen).collect();
    let column = |&(bit, node): &(usize, &NodePeers)| {
        let has = patterns.iter().filter(|(mask, _)| mask & 1 << bit != 0);
        (node.node.clone(), ips(has), node.source)
    };
    let row = |&(mask, count): &(u8, u32)| {
        let marks = bits.iter().map(|(bit, _)| mask & 1 << bit != 0).collect();
        (marks, count)
    };
    let rest = patterns.get(ROWS..).unwrap_or_default();
    let (columns, rows) = (bits.iter().map(column), patterns.iter().take(ROWS).map(row));
    Ok((columns.collect(), rows.collect(), (rest.len(), ips(rest))))
}

/// A column's source: connected peers, a full book in the state picked, a gossiped set, or none.
fn source_label(source: SetSource, set: PeerSetKind) -> String {
    let state = match (source, set) {
        (SetSource::Connected { .. }, _) => return "connected".into(),
        (SetSource::Book { .. }, PeerSetKind::Book { state }) => state,
        (SetSource::Gossiped { .. }, _) => return "gossiped set".into(),
        (SetSource::NoBook, _) => return "no book".into(),
        _ => return "waiting".into(),
    };
    let label = STATES.iter().find(|(picked, _)| *picked == state);
    let label = label.map_or("", |(_, label)| label).to_lowercase();
    format!("full book, {label}")
}

/// Zakura's caption for the P2P v2 connections of the node `name`, which `getpeerinfo` lists
/// only when they were upgraded from a legacy handshake (DESIGN-PEERS §2.5).
fn v2_caption(name: &str, gauges: Option<PeerGauges>) -> Option<String> {
    let v2 = thousands(gauges?.v2.filter(|v2| *v2 > 0)?);
    let text = "P2P v2 connections; those not upgraded from a legacy handshake are not listed";
    Some(format!("{name}: {v2} {text}"))
}

/// The card's captions for the `set` of nodes whose sets come from `sources`.
fn captions(set: PeerSetKind, sources: &[SetSource]) -> Vec<&'static str> {
    if set == PeerSetKind::Connected {
        return vec![ONE_PER_IP];
    }
    let gossiped = |source: &SetSource| matches!(source, SetSource::Gossiped { .. });
    let mut captions = vec![BOOK_STATES];
    captions.extend(sources.contains(&SetSource::NoBook).then_some(NO_BOOK));
    captions.extend(sources.iter().any(gossiped).then_some(GOSSIPED));
    captions
}

/// The card's one line under the table; [`captions`] are its tooltip.
fn caption_line(set: PeerSetKind) -> &'static str {
    match set {
        PeerSetKind::Connected => "IPs the nodes are connected to · one connection per IP",
        PeerSetKind::Book { .. } => "IPs in the nodes' address books",
    }
}

/// The Overlap card of the report's chosen nodes, or which node to pick.
#[component]
pub(super) fn Overlap(page: PeersPage, network: Signal<Network>) -> impl IntoView {
    let table = move || {
        let report = page.report.read();
        let &(set, ref report) = report.as_ref()?;
        let mask = page.off.with(|off| chosen(report, off));
        let (columns, rows, (others, other)) = match upset(report, mask, network.get()) {
            Ok(upset) => upset,
            Err(text) => return Some(view! { <p class="muted">{text}</p> }.into_any()),
        };
        let largest = f64::from(rows.iter().map(|row| row.1).fold(other, u32::max).max(1));
        let count = move |count: u32| {
            let width = f64::from(count) / largest * 100.0;
            view! { <td><span class="peers-upset-bar" style:width=format!("{width:.1}%")></span></td><td>{thousands(count)}</td> }
        };
        let head = |(id, ips, source): &Column| {
            let (ips, source) = (thousands(*ips), source_label(*source, set));
            view! { <th scope="col">{name(id)}<span class="muted">{format!("{ips} IPs · {source}")}</span></th> }
        };
        let mark = |on| view! { <td aria-label=if on { "in" } else { "not in" }>{if on { "●" } else { "○" }}</td> };
        let row = |(marks, ips): (Vec<bool>, u32)| {
            view! { <tr>{marks.into_iter().map(mark).collect_view()}{count(ips)}</tr> }
        };
        let span = columns.len().to_string();
        let rest = (others > 0).then(|| {
            view! { <tr><td colspan=span>{format!("other patterns ({others})")}</td>{count(other)}</tr> }
        });
        let sources: Vec<SetSource> = columns.iter().map(|column| column.2).collect();
        // Zakura's caption, while the connected peers are compared (§2.3).
        let v2 =
            |(id, ..): &Column| v2_caption(&name(id), AppState::get().find(id).and_then(gauges));
        let v2 = (set == PeerSetKind::Connected).then(|| columns.iter().filter_map(v2));
        // One short line, the set's notes in its tooltip; Zakura's v2 counts are figures and stay.
        let line = caption_line(set);
        let detail = captions(set, &sources).join(" ");
        let v2 = v2.into_iter().flatten();
        Some(view! {
            <table class="peers-upset">
                <thead><tr>{columns.iter().map(head).collect_view()}<th scope="col" colspan="2">"IPs"</th></tr></thead>
                <tbody>{rows.into_iter().map(row).collect_view()}{rest}</tbody>
            </table>
            <p class="muted" title=detail>{line}</p>
            {v2.map(|text| view! { <p class="muted">{text}</p> }).collect_view()}
        }
        .into_any())
    };
    view! { <section class="card peers-card"><h2>"Overlap"</h2>{table}</section> }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use launcher_types::peers::BookState;

    use super::*;

    const FULL: SetSource = SetSource::Book { at: 1 };

    fn id(text: &str) -> NodeId {
        NodeId::new(text).expect("the tests name their nodes with lowercase slugs")
    }

    /// A report whose nodes list `sets` of IPs, counted as the core counts them: each IP once,
    /// under the mask of the nodes whose sets hold it.
    fn report(sets: &[(&str, &[u32])]) -> PeersReport {
        let mut masks: BTreeMap<u32, u8> = BTreeMap::new();
        for (bit, (_, ips)) in sets.iter().enumerate() {
            for ip in *ips {
                *masks.entry(*ip).or_default() |= 1 << bit;
            }
        }
        let each: Vec<(u8, u32)> = masks.into_values().map(|mask| (mask, 1)).collect();
        let node = |(name, _): &(&str, &[u32])| NodePeers {
            node: id(name),
            source: FULL,
            dropped: 0,
            truncated: false,
            counts: Default::default(),
            connected: None,
            book: None,
            problem: None,
        };
        PeersReport {
            nodes: sets.iter().map(node).collect(),
            masks: project(&each, u8::MAX),
            ..PeersReport::default()
        }
    }

    /// The 15 largest patterns get a row each, the largest first, and one row holds the rest;
    /// together they hold every IP once. A column holds its node's IPs.
    #[test]
    fn the_15_largest_patterns_get_rows_and_the_rest_share_one() {
        let mut five = report(&[("a", &[]), ("b", &[]), ("c", &[]), ("d", &[]), ("e", &[])]);
        // The pattern of mask m holds m IPs, so the largest is all five nodes'.
        five.masks = (1..=31u8)
            .rev()
            .map(|mask| (mask, u32::from(mask)))
            .collect();
        let (columns, rows, other) = upset(&five, 0b11111, Network::Mainnet).expect("5 nodes");
        let counts: Vec<u32> = rows.iter().map(|row| row.1).collect();
        assert_eq!(counts, (17..=31).rev().collect::<Vec<_>>());
        assert_eq!(rows[0].0, [true; 5]);
        assert_eq!(rows[1].0, [false, true, true, true, true], "mask 30");
        assert_eq!(other, (16, (1..=16).sum()));
        assert_eq!(ips(&five.masks), counts.iter().sum::<u32>() + other.1);
        let odd: u32 = (1..=31).step_by(2).sum();
        assert_eq!(columns[0], (id("a"), odd, FULL), "a is in every odd mask");
    }

    /// One node chosen asks for a second; two give a column each and a row per pattern of
    /// theirs, the same rows a fresh report on those two nodes gives.
    #[test]
    fn a_chip_change_projects_the_rows_a_fresh_report_gives() {
        let (a, b, c): (&[u32], &[u32], &[u32]) = (&[1, 2, 3], &[3, 4], &[2, 3, 5, 6]);
        let three = report(&[("a", a), ("b", b), ("c", c)]);
        assert_eq!(
            upset(&three, 0b001, Network::Testnet),
            Err("Pick a second node on Testnet to compare".into())
        );
        let projected = upset(&three, 0b101, Network::Testnet).expect("2 nodes");
        let fresh = upset(&report(&[("a", a), ("c", c)]), 0b11, Network::Testnet);
        assert_eq!(fresh.as_ref(), Ok(&projected));
        let (columns, rows, other) = projected;
        assert_eq!(columns, [(id("a"), 3, FULL), (id("c"), 4, FULL)]);
        // c alone holds 5 and 6, both 2 and 3, a alone 1: ties go by mask.
        let rows_wanted = [
            (vec![false, true], 2),
            (vec![true, true], 2),
            (vec![true, false], 1),
        ];
        assert_eq!(rows, rows_wanted);
        assert_eq!(other, (0, 0));
    }

    #[test]
    fn captions_and_sources_follow_the_set_and_its_sources() {
        let gossiped = SetSource::Gossiped {
            at: 1,
            refused: false,
        };
        let connected = SetSource::Connected { at: 1 };
        assert_eq!(captions(PeerSetKind::Connected, &[connected]), [ONE_PER_IP]);
        assert_eq!(source_label(connected, PeerSetKind::Connected), "connected");
        let waiting = source_label(SetSource::Waiting, PeerSetKind::Connected);
        assert_eq!(waiting, "waiting", "no list yet is not an empty one");
        let all = PeerSetKind::Book { state: None };
        assert_eq!(captions(all, &[FULL, FULL]), [BOOK_STATES]);
        let mixed = [FULL, SetSource::NoBook, gossiped];
        assert_eq!(captions(all, &mixed), [BOOK_STATES, NO_BOOK, GOSSIPED]);
        assert_eq!(source_label(FULL, all), "full book, all");
        let live = PeerSetKind::Book {
            state: Some(BookState::Live),
        };
        let sources = [FULL, gossiped, SetSource::NoBook, SetSource::Waiting];
        let labels = sources.map(|source| source_label(source, live));
        assert_eq!(
            labels,
            ["full book, live", "gossiped set", "no book", "waiting"]
        );
    }

    /// A Zakura node's column lists only its connections upgraded from a legacy handshake, and
    /// the card says how many P2P v2 connections it has.
    #[test]
    fn zakura_names_the_p2p_v2_connections_it_does_not_list() {
        let gauges = |v2| Some(PeerGauges { book: [0; 5], v2 });
        assert_eq!(
            v2_caption("Zakura", gauges(Some(1_234))).as_deref(),
            Some(
                "Zakura: 1,234 P2P v2 connections; those not upgraded from a legacy handshake \
                 are not listed"
            )
        );
        assert_eq!(v2_caption("Zakura", gauges(Some(0))), None, "legacy");
        assert_eq!(v2_caption("Zebra", gauges(None)), None, "zebrad");
        assert_eq!(v2_caption("Zebra", None), None, "no metrics");
    }
}
