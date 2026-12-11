//! What Zeal learns about a node's peers, in counts only.

use std::{cmp::Reverse, fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    Network, NodeId, RpcProblemKind,
    history::{GAP_STEPS, Row},
};

/// How often Zeal asks each Running node for its connected peers (`getpeerinfo`).
pub const PEERS_EVERY: Duration = Duration::from_secs(60);

/// How often a book view fetches a node's address book (`getnodeaddresses`), at most.
pub const BOOK_EVERY: Duration = Duration::from_secs(300);
/// How long Zeal keeps a node's address book after a book view last asked for it.
pub const BOOK_KEEP: Duration = Duration::from_secs(600);

/// The most Running nodes of one network that a peer report compares: a node is a bit of a `u8`.
pub const MAX_COMPARED: usize = 8;

/// The most IPs a report lists ([`ReportDetail::members`]).
pub const MAX_MEMBERS: usize = 200;

/// The peer set of each node that a report compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerSetKind {
    /// Its connected peers, from its latest `getpeerinfo`.
    Connected,
    /// Its address book's entries in `state`, or all; a gossiped set takes part in all only.
    Book { state: Option<BookState> },
}

/// An address-book entry's state: zebrad's `connected` split into live (a message within
/// 119 s of Zeal's fetch) and stale, `connecting`, `never_connected`, `failed`, and any other
/// (a connected entry whose last message is in the future too).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookState {
    Live,
    Stale,
    Pending,
    New,
    Failed,
    Other,
}

/// What `get_peers` asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeersQuery {
    /// The network whose Running nodes are compared: the first [`MAX_COMPARED`] in the list's
    /// order.
    pub network: Network,
    pub set: PeerSetKind,
    /// The IPs to list, `(chosen, pattern)`: those in the sets of the `pattern` nodes among the
    /// `chosen` ones, and of no other chosen one. Node `i` of the report is bit `i`.
    #[serde(default)]
    pub members: Option<(u8, u8)>,
}

/// The peer sets of a network's Running nodes compared by IP: what `get_peers` answers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeersReport {
    /// When it was built, in Unix seconds.
    pub at: u64,
    /// The network's first [`MAX_COMPARED`] Running nodes, in the list's order.
    pub nodes: Vec<NodePeers>,
    /// How many IPs are in the sets of exactly the nodes of each mask, for every mask that has
    /// any: most first, then by mask. They sum to the union of the sets.
    pub masks: Vec<(u8, u32)>,
    pub detail: ReportDetail,
}

/// One node's set in a [`PeersReport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePeers {
    pub node: NodeId,
    pub source: SetSource,
    /// Its last list's entries left out for an unusable address; for a book, also its IPs
    /// whose agent found no room among the 256 a book keeps.
    pub dropped: u32,
    /// It listed more peers than Zeal keeps.
    pub truncated: bool,
    pub counts: PeerCounts,
    /// Its whole address book by state, for a full book only; desktop only.
    pub book: Option<BookCounts>,
    /// Its last poll's failure, or for a book its last fetch's; `None` once one succeeds.
    pub problem: Option<RpcProblemKind>,
}

/// A full address book fetched at `at` (Unix seconds): its entries by [`BookState`], in its
/// order, and direction, `[not inbound, inbound]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookCounts {
    pub at: u64,
    pub states: [[u32; 2]; 6],
}

/// Where a node's set in a report comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetSource {
    /// Its latest `getpeerinfo`, taken at `at` (Unix seconds).
    Connected { at: u64 },
    /// Its whole address book, fetched at `at`.
    Book { at: u64 },
    /// The set it gossips, fetched at `at`: it `refused` verbose (its RPC has no
    /// authentication) or ignored it.
    Gossiped { at: u64, refused: bool },
    /// No list: before its run's first good poll, after 3 failed polls in a row, or before its
    /// first book.
    Waiting,
    /// It has no `getnodeaddresses`, so its book cannot be listed.
    NoBook,
}

/// A peer set in numbers only, which the website may serve.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCounts {
    /// Its entries, one per address and port.
    pub total: u32,
    /// Its IPv4 and IPv6 entries.
    pub family: [u32; 2],
    /// Its inbound entries; `None` when the set does not tell.
    pub inbound: Option<u32>,
    /// Its outbound entries on the network's own port (8233, or 18233 on Testnet). An inbound
    /// entry has the remote's ephemeral port.
    pub canonical_port: u32,
    pub groups: Groups,
    /// Its IPs with a user agent by implementation: Zebra, Zakura, zcashd (`MagicBean`), other.
    pub implementations: [u32; 4],
    /// Its IPs with a protocol version, `(version, IPs)`: the 5 most common, then the rest as
    /// version 0.
    pub versions: Vec<(u32, u32)>,
}

/// A set's entries by group: an IPv4 address's /16, an IPv6 address's /32.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Groups {
    pub distinct: u32,
    /// The entries of the 10 largest groups, largest first.
    pub top: Vec<u32>,
    /// The entries of the rest.
    pub other: u32,
}

/// The strings behind a report's counts, for the desktop only. Its `Debug` prints counts only,
/// so a log line cannot quote an IP or an agent.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportDetail {
    /// Each node's largest groups as prefixes, such as `198.51.0.0/16`, as [`Groups::top`].
    pub group_labels: Vec<Vec<String>>,
    /// Each node's 5 most common user agents, with their IPs.
    pub agents: Vec<Vec<(String, u32)>>,
    /// The IPs [`PeersQuery::members`] asks for, sorted, at most [`MAX_MEMBERS`].
    pub members: Option<Vec<String>>,
}

impl fmt::Debug for ReportDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn lens<T>(lists: &[Vec<T>]) -> Vec<usize> {
            lists.iter().map(Vec::len).collect()
        }
        f.debug_struct("ReportDetail")
            .field("group_labels", &lens(&self.group_labels))
            .field("agents", &lens(&self.agents))
            .field("members", &self.members.as_ref().map(Vec::len))
            .finish()
    }
}

/// [`PeersReport::masks`] over the `chosen` nodes only: each mask narrowed to them, summed, and
/// ordered the same way. Exact, since a report counts each IP once, under its whole mask.
pub fn project(masks: &[(u8, u32)], chosen: u8) -> Vec<(u8, u32)> {
    let mut sums = [0u32; 256];
    for &(mask, count) in masks {
        let sum = &mut sums[usize::from(mask & chosen)];
        *sum = sum.saturating_add(count);
    }
    let mut patterns: Vec<(u8, u32)> = (1..=u8::MAX)
        .zip(sums.into_iter().skip(1))
        .filter(|&(_, count)| count > 0)
        .collect();
    patterns.sort_by_key(|&(mask, count)| (Reverse(count), mask));
    patterns
}

/// A node's address-book gauges from its metrics page ([`crate::MetricsSnapshot::peers`]):
/// zebrad's and Zakura's `candidate_set_*` families, and Zakura's P2P v2 connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGauges {
    /// The book's entries by state: live, stale, pending, new and failed (`recently_live`,
    /// `disconnected`, `pending`, `gossiped` and `failed`). They add up to the book's size.
    pub book: [u16; 5],
    /// Zakura's P2P v2 connections (`zakura_p2p_conn_active`); `None` for zebrad.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2: Option<u32>,
}

/// The most columns a peer history has: as many as the log activity chart draws.
pub const COLUMNS: usize = 60;

/// One column of a node's peer history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerColumn {
    /// Its start, in Unix seconds: a multiple of its width, so every node's columns line up.
    pub t: u64,
    /// The newest address book of its rows ([`Row::book`]).
    pub book: Option<[u16; 5]>,
    /// The peers that joined and left in it: how far [`Row::churn`] grew since the column before
    /// with rows. `None` when that one starts more than [`GAP_STEPS`] columns earlier, or when a
    /// counter fell.
    pub churn: Option<[u32; 4]>,
}

/// The peer history of a network's Running nodes, from the Recorder's stored rows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHistory {
    /// When the newest row it reads was taken, as [`crate::history::SeriesReply::at`].
    pub at: u64,
    /// The `since` asked for, as [`crate::history::SeriesReply::since`]: `Some` when the columns
    /// start at the one holding it, and replace the chart's from there. Only columns of the
    /// same `width`, for the same nodes, line up with those the chart holds: All's width grows
    /// with the history, and pruning moves it, so on any change the chart asks again without
    /// `since`.
    pub since: Option<u64>,
    /// The columns' width in seconds: each starts at a multiple of it.
    pub width: u64,
    /// Each node's columns, oldest first, in the order asked.
    pub nodes: Vec<(NodeId, Vec<PeerColumn>)>,
}

/// The columns `width` seconds wide that a node's `rows` (in the order they were taken) fall
/// in, from the one holding `from`, at most [`COLUMNS`] of the newest. Rows before `from` count
/// only toward the first column's churn. After the clock stepped back, the rows taken since
/// replace the columns they reach again.
pub fn peer_columns(rows: &[Row], width: u64, from: u64) -> Vec<PeerColumn> {
    let width = width.max(1);
    let mut columns: Vec<Column> = Vec::new();
    for row in rows {
        let t = row.t - row.t % width;
        while columns.last().is_some_and(|column| column.0 > t) {
            columns.pop();
        }
        match columns.last_mut() {
            Some((start, book, counted)) if *start == t => {
                *book = row.book.or(*book);
                *counted = row.churn.or(*counted);
            }
            _ => columns.push((t, row.book, row.churn)),
        }
    }
    let first = from - from % width;
    let reach = width.saturating_mul(GAP_STEPS);
    let mut before: Option<(u64, Option<[u32; 4]>)> = None;
    let mut out = Vec::new();
    for (t, book, counted) in columns {
        let joined = before.filter(|(then, _)| t.abs_diff(*then) <= reach);
        let churn = joined.and_then(|(_, was)| grew(counted?, was?));
        before = Some((t, counted));
        if t >= first {
            out.push(PeerColumn { t, book, churn });
        }
    }
    let older = out.len().saturating_sub(COLUMNS);
    out.split_off(older)
}

/// A column's start, and the newest address book and lifetime counter of its rows.
type Column = (u64, Option<[u16; 5]>, Option<[u32; 4]>);

/// How far each of `now` grew from `before`; `None` if one fell.
fn grew(now: [u32; 4], before: [u32; 4]) -> Option<[u32; 4]> {
    let mut growth = [0; 4];
    for ((grown, now), before) in growth.iter_mut().zip(now).zip(before) {
        *grown = now.checked_sub(before)?;
    }
    Some(growth)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A multiple of every width here.
    const T0: u64 = 1_800_000_000;

    /// The minute row `i` after `T0`: `i` peers joined and left of each kind but outbound
    /// departures, and `i` live entries in the book, which row 3 lacks.
    fn row(i: u32) -> Row {
        Row {
            t: T0 + 60 * u64::from(i),
            churn: Some([i, 2 * i, 0, i]),
            book: (i != 3).then_some([u16::try_from(i).expect("a short test"), 0, 0, 0, 0]),
            ..Row::default()
        }
    }

    #[test]
    fn columns_line_up_and_hold_the_newest_book_and_the_churn_since_the_one_before() {
        // Rows 0 to 11, a hole of 4 minutes, 16 and 17, a hole of 8 minutes, then 26 to 29
        // with the counter of 29 fallen.
        let mut rows: Vec<Row> = (0..=11).chain(16..=17).chain(26..=29).map(row).collect();
        rows.last_mut().expect("rows").churn = Some([0; 4]);
        let columns = peer_columns(&rows, 120, T0 + 130);
        let at = |i: u64| T0 + 120 * i;
        let (book, churn): (Vec<_>, Vec<_>) = columns
            .iter()
            .map(|column| ((column.t, column.book.map(|book| book[0])), column.churn))
            .unzip();
        // From the column holding `from`, the second; one per two minutes with rows; the
        // newest book of each, row 3's empty one skipped.
        let want = [
            (1, 2),
            (2, 5),
            (3, 7),
            (4, 9),
            (5, 11),
            (8, 17),
            (13, 27),
            (14, 29),
        ];
        assert_eq!(book, want.map(|(i, row)| (at(i), Some(row))));
        // Two rows' growth a column, from the row before `from` on too, and across a hole of
        // three columns; none across a longer one, or where the counter fell.
        let two = Some([2, 4, 0, 2]);
        assert_eq!(
            churn,
            [two, two, two, two, two, Some([6, 12, 0, 6]), None, None]
        );

        // At most 60 columns: the newest, every one of them a minute.
        let rows: Vec<Row> = (0..180).map(row).collect();
        let columns = peer_columns(&rows, 60, T0);
        assert_eq!(columns.len(), COLUMNS);
        assert_eq!(columns[0].t, T0 + 120 * 60);
        assert!(columns.windows(2).all(|pair| pair[1].t == pair[0].t + 60));
    }

    /// SplitMix64 (Steele, Lea and Flood 2014): seeded, so a failure replays.
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (z ^ (z >> 31)) % n
        }
    }

    #[test]
    fn project_equals_the_brute_force_intersection_of_the_chosen_sets() {
        let mut rng = SplitMix64(0x5EED_0011);
        for _ in 0..200 {
            let nodes = 2 + rng.below(7);
            // Each IP is in the sets of a random non-empty mask of the nodes.
            let ips: Vec<u8> = (0..rng.below(600))
                .map(|_| u8::try_from(1 + rng.below((1 << nodes) - 1)).expect("below 256"))
                .collect();
            let sets: Vec<Vec<usize>> = (0..nodes)
                .map(|node| {
                    (0..ips.len())
                        .filter(|&ip| (ips[ip] >> node) & 1 == 1)
                        .collect()
                })
                .collect();
            let mut masks = std::collections::BTreeMap::<u8, u32>::new();
            for &mask in &ips {
                *masks.entry(mask).or_default() += 1;
            }
            let masks: Vec<(u8, u32)> = masks.into_iter().rev().collect();
            let chosen = u8::try_from(1 + rng.below((1 << nodes) - 1)).expect("below 256");

            // For each IP, the chosen nodes whose sets hold it.
            let mut want = std::collections::BTreeMap::<u8, u32>::new();
            for ip in 0..ips.len() {
                let pattern = (0..nodes)
                    .filter(|&node| (chosen >> node) & 1 == 1)
                    .filter(|&node| sets[usize::try_from(node).expect("< 8")].contains(&ip))
                    .fold(0u8, |pattern, node| pattern | (1 << node));
                if pattern != 0 {
                    *want.entry(pattern).or_default() += 1;
                }
            }
            let mut want: Vec<(u8, u32)> = want.into_iter().collect();
            want.sort_by_key(|&(mask, count)| (Reverse(count), mask));
            assert_eq!(project(&masks, chosen), want, "chosen {chosen:#010b}");
        }
    }

    #[test]
    fn a_report_survives_serde_and_a_query_names_a_known_network() {
        let node = |id: &str| NodeId::new(id).expect("a valid id");
        let counts = PeerCounts {
            total: 3,
            family: [2, 1],
            inbound: Some(1),
            canonical_port: 2,
            groups: Groups {
                distinct: 2,
                top: vec![2, 1],
                other: 0,
            },
            implementations: [1, 1, 0, 1],
            versions: vec![(170_140, 2), (0, 1)],
        };
        let report = PeersReport {
            at: T0,
            nodes: vec![
                NodePeers {
                    node: node("a"),
                    source: SetSource::Book { at: T0 - 5 },
                    dropped: 1,
                    truncated: true,
                    counts,
                    book: Some(BookCounts {
                        at: T0 - 5,
                        states: [[1, 0], [0, 0], [0, 0], [1, 0], [0, 1], [0, 0]],
                    }),
                    problem: None,
                },
                NodePeers {
                    node: node("b"),
                    source: SetSource::Gossiped {
                        at: T0,
                        refused: true,
                    },
                    dropped: 0,
                    truncated: false,
                    counts: PeerCounts::default(),
                    book: None,
                    problem: Some(RpcProblemKind::Rpc(-32601)),
                },
            ],
            masks: vec![(1, 2), (3, 1)],
            detail: ReportDetail {
                group_labels: vec![vec!["198.51.0.0/16".into(), "2001:db8::/32".into()], vec![]],
                agents: vec![vec![("/Zebra:7.3.0/".into(), 2)], vec![]],
                members: Some(vec!["198.51.100.9".into()]),
            },
        };
        let json = serde_json::to_string(&report).expect("a report serializes");
        let back: PeersReport = serde_json::from_str(&json).expect("and reads back");
        assert_eq!(back, report);

        let query = |network: &str| {
            let set = r#"{"book":{"state":"live"}}"#;
            let json = format!(r#"{{"network":"{network}","set":{set},"members":[3,1]}}"#);
            serde_json::from_str::<PeersQuery>(&json)
        };
        let testnet = query("testnet").expect("a known network");
        let live = PeerSetKind::Book {
            state: Some(BookState::Live),
        };
        assert_eq!(
            (testnet.network, testnet.set, testnet.members),
            (Network::Testnet, live, Some((3, 1)))
        );
        assert!(
            query("regtest").is_err(),
            "get_peers refuses an unknown network"
        );
    }

    #[test]
    fn a_report_detail_prints_no_ip_and_no_agent() {
        let detail = ReportDetail {
            group_labels: vec![vec!["198.51.0.0/16".into(), "2001:db8::/32".into()]],
            agents: vec![vec![("/Zebra:7.3.0/".into(), 2)]],
            members: Some(vec!["198.51.100.9".into(), "2001:db8::1".into()]),
        };
        assert_eq!(
            format!("{detail:?}"),
            "ReportDetail { group_labels: [2], agents: [1], members: Some(2) }"
        );
        let report = PeersReport {
            detail,
            ..PeersReport::default()
        };
        let printed = format!("{report:?} {report:#?}");
        for quoted in ["198.51.", "2001:db8", "Zebra"] {
            assert!(!printed.contains(quoted), "{printed}");
        }
    }
}
