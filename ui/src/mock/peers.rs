//! The Peers page's backend: `get_peers` and `get_peer_history` over the Running nodes of a
//! network, with documentation addresses only (RFC 5737's 192.0.2.0/24, 198.51.100.0/24 and
//! 203.0.113.0/24, RFC 3849's 2001:db8::/32 and RFC 9637's 3fff::/20).
//!
//! Every node draws its sets from one pool of [`POOL`] entries, each its own IP, so the sets
//! overlap as real nodes' do:
//!
//! | Node | Connected | Address book |
//! | --- | --- | --- |
//! | the mock's zebrad | about 10 peers; with `?rpcfail`, none and a failing poll | the full book with its states, a few in an unknown one |
//! | another zebrad | about 10 peers | the gossiped set: the first refuses verbose, the others ignore it |
//! | Zakura | about 10 peers | none: it has no `getnodeaddresses` |
//!
//! The first book view's fetch takes [`FETCH`], so the page shows its books waiting first.

use std::{
    cell::Cell,
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    Network, NodeInfo, NodeKind, Phase, RpcProblemKind, Status,
    peers::{
        BookCounts, BookState, Groups, MAX_COMPARED, NodePeers, PeerColumn, PeerCounts, PeerGauges,
        PeerHistory, PeerSetKind, PeersQuery, PeersReport, SetSource, project,
    },
};

use leptos::prelude::*;

use super::{herd, mock, nodes, sleep};
use crate::clock;

/// Entries in the pool the nodes' sets are drawn from.
const POOL: usize = 600;
/// How long the first book fetch takes.
const FETCH: Duration = Duration::from_secs(3);
/// One per implementation, in `PeerCounts::implementations`' order.
const AGENTS: [&str; 4] = [
    "/Zebra:7.3.0/",
    "/Zakura:1.9.1/",
    "/MagicBean:6.10.0/",
    "/Ywallet:1.0/",
];
const STATES: [BookState; 10] = [
    BookState::Live,
    BookState::Stale,
    BookState::Stale,
    BookState::New,
    BookState::New,
    BookState::New,
    BookState::New,
    BookState::Failed,
    BookState::Failed,
    BookState::Pending,
];

thread_local! {
    /// When the first book view asked, which starts every book's fetch.
    static BOOK_ASKED: Cell<Option<SystemTime>> = const { Cell::new(None) };
}

/// One entry of the pool.
struct Entry {
    ip: IpAddr,
    inbound: bool,
    state: BookState,
    /// Its index in [`AGENTS`], which is its implementation's in [`PeerCounts`] too.
    agent: usize,
    /// Its group as a prefix: an IPv4 address's /16, an IPv6 address's /32.
    group: String,
}

fn entry(k: usize) -> Entry {
    let host = u8::try_from(k / 5 + 1).expect("k < POOL = 600, so the host is at most 120");
    let (ip, group): (IpAddr, String) = match k % 5 {
        0 => (Ipv4Addr::new(192, 0, 2, host).into(), "192.0.0.0/16".into()),
        1 => (
            Ipv4Addr::new(198, 51, 100, host).into(),
            "198.51.0.0/16".into(),
        ),
        2 => (
            Ipv4Addr::new(203, 0, 113, host).into(),
            "203.0.0.0/16".into(),
        ),
        3 => (
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, host.into()).into(),
            "2001:db8::/32".into(),
        ),
        _ => {
            let net = u16::from(host % 12);
            (
                Ipv6Addr::new(0x3fff, net, 0, 0, 0, 0, 0, host.into()).into(),
                format!("3fff:{net:x}::/32"),
            )
        }
    };
    let state = if k % 97 == 13 {
        BookState::Other
    } else {
        STATES[k % 10]
    };
    Entry {
        ip,
        inbound: k.is_multiple_of(7),
        state,
        agent: k % 4,
        group,
    }
}

/// Whether the `n`th node of a network holds entry `k` in its book, and in its connected set.
fn holds(n: usize, k: usize, connected: bool) -> bool {
    match connected {
        true => k < 60 && ((k / 2 + n).is_multiple_of(5) || k.is_multiple_of(13)),
        false => (k * 13 + n * 7) % 10 < 7,
    }
}

/// The network's Running nodes, the first [`MAX_COMPARED`] in node order, with their status.
fn running(network: Network) -> Vec<(NodeInfo, Status)> {
    let main = mock();
    let status = |info: &NodeInfo| match main.info.with_untracked(|main| main.id == info.id) {
        true => Some(main.status.get_untracked()),
        false => herd::status(&info.id),
    };
    (nodes::list().into_iter())
        .filter(|info| info.network == network)
        .filter_map(|info| Some((status(&info)?, info)))
        .filter(|(status, _)| status.phase == Phase::Running)
        .map(|(status, info)| (info, status))
        .take(MAX_COMPARED)
        .collect()
}

fn unix(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The report `get_peers` gives for `query`.
pub async fn get_peers(query: PeersQuery) -> PeersReport {
    sleep(50).await;
    let now = clock::now();
    let at = unix(now);
    let main = mock();
    let state = match query.set {
        PeerSetKind::Connected => None,
        PeerSetKind::Book { state } => Some(state),
    };
    let fetched = match query.set {
        PeerSetKind::Connected => true,
        PeerSetKind::Book { .. } => {
            let asked = BOOK_ASKED.get().unwrap_or(now);
            BOOK_ASKED.set(Some(asked));
            now.duration_since(asked)
                .is_ok_and(|waited| waited >= FETCH)
        }
    };
    let mut masks: BTreeMap<usize, u8> = BTreeMap::new();
    let mut report = PeersReport {
        at,
        ..PeersReport::default()
    };
    let mut gossipers = 0;
    for (n, (info, _)) in running(query.network).iter().enumerate() {
        let is_main = main.info.with_untracked(|main| main.id == info.id);
        let failing = is_main && main.stats.with_untracked(Option::is_none);
        let (source, full) = match (state, info.kind) {
            (None, _) if failing => (SetSource::Waiting, false),
            (None, _) => (
                SetSource::Connected {
                    at: at.saturating_sub(20),
                },
                false,
            ),
            (Some(_), NodeKind::Zakura) => (SetSource::NoBook, false),
            (Some(_), _) if !fetched => (SetSource::Waiting, false),
            (Some(_), _) if is_main => (
                SetSource::Book {
                    at: at.saturating_sub(40),
                },
                true,
            ),
            (Some(_), _) => {
                gossipers += 1;
                (
                    SetSource::Gossiped {
                        at: at.saturating_sub(40),
                        refused: gossipers == 1,
                    },
                    false,
                )
            }
        };
        let gossiped = matches!(source, SetSource::Gossiped { .. });
        let listed = full || gossiped || matches!(source, SetSource::Connected { .. });
        // The state picked, if any: `state` is `Some(None)` for every book entry.
        let picked = state.flatten();
        let set: Vec<usize> = (0..POOL)
            .filter(|&k| listed && holds(n, k, state.is_none()))
            .filter(|&k| !gossiped || (!entry(k).inbound && picked.is_none()))
            .filter(|&k| !full || picked.is_none_or(|picked| entry(k).state == picked))
            .collect();
        for &k in &set {
            *masks.entry(k).or_default() |= 1 << n;
        }
        let (counts, labels, agents) = count(&set, !gossiped);
        let whole = (0..POOL).filter(|&k| holds(n, k, false));
        let size = |inbound| {
            let peers = (0..60).filter(|&k| holds(n, k, true) && entry(k).inbound == inbound);
            u16::try_from(peers.count()).expect("a node is connected to 60 peers at most")
        };
        report.nodes.push(NodePeers {
            node: info.id.clone(),
            source,
            dropped: 0,
            truncated: false,
            counts,
            connected: (!failing).then(|| [size(true), size(false)]),
            book: full.then(|| book_counts(whole, at.saturating_sub(40))),
            problem: failing.then_some(RpcProblemKind::Cookie),
        });
        report.detail.group_labels.push(labels);
        report.detail.agents.push(agents);
    }
    let each: Vec<(u8, u32)> = masks.into_values().map(|mask| (mask, 1)).collect();
    report.masks = project(&each, u8::MAX);
    report
}

/// A full book's entries by state and direction.
fn book_counts(entries: impl Iterator<Item = usize>, at: u64) -> BookCounts {
    let mut states = [[0u32; 2]; 6];
    for k in entries {
        let entry = entry(k);
        let row = STATES_ORDER
            .iter()
            .position(|state| *state == entry.state)
            .unwrap_or(5);
        states[row][usize::from(entry.inbound)] += 1;
    }
    BookCounts { at, states }
}

/// [`BookCounts::states`]' order.
const STATES_ORDER: [BookState; 6] = [
    BookState::Live,
    BookState::Stale,
    BookState::Pending,
    BookState::New,
    BookState::Failed,
    BookState::Other,
];

/// A set's counts, its largest groups' prefixes and its 5 most common agents.
fn count(set: &[usize], directions: bool) -> (PeerCounts, Vec<String>, Vec<(String, u32)>) {
    let entries: Vec<Entry> = set.iter().map(|&k| entry(k)).collect();
    let small = |n: usize| u32::try_from(n).expect("a set holds at most POOL = 600 entries");
    let tally =
        |pick: &dyn Fn(&Entry) -> bool| small(entries.iter().filter(|entry| pick(entry)).count());
    let mut groups: BTreeMap<&str, u32> = BTreeMap::new();
    let mut implementations = [0u32; 4];
    for entry in &entries {
        *groups.entry(&entry.group).or_default() += 1;
        implementations[entry.agent] += 1;
    }
    let mut ranked: Vec<(&str, u32)> = groups.into_iter().collect();
    ranked.sort_by_key(|&(group, count)| (std::cmp::Reverse(count), group));
    let top: Vec<(&str, u32)> = ranked.iter().take(10).copied().collect();
    // In implementation order, as the core orders a node's top agents.
    let agents: Vec<(String, u32)> = (AGENTS.iter().zip(implementations))
        .filter(|(_, count)| *count > 0)
        .map(|(agent, count)| ((*agent).to_owned(), count))
        .collect();
    let counts = PeerCounts {
        total: tally(&|_| true),
        family: [
            tally(&|entry| entry.ip.is_ipv4()),
            tally(&|entry| entry.ip.is_ipv6()),
        ],
        inbound: directions.then(|| tally(&|entry| entry.inbound)),
        canonical_port: tally(&|entry| !entry.inbound),
        groups: Groups {
            distinct: small(ranked.len()),
            top: top.iter().map(|(_, count)| *count).collect(),
            other: ranked.iter().skip(10).map(|(_, count)| count).sum(),
        },
        implementations,
    };
    (
        counts,
        top.iter().map(|(group, _)| (*group).to_owned()).collect(),
        agents,
    )
}

/// A node's book gauges for its metrics: about `peers` live, and the rest as a synced zebrad's.
pub(super) fn gauges(peers: u32, tick: u64) -> PeerGauges {
    let wobble = u16::try_from(tick % 7).expect("below 7");
    let live = u16::try_from(peers).unwrap_or(u16::MAX);
    PeerGauges {
        book: [live, 300 + wobble, 2, 2_900 - wobble * 3, 1_600 + wobble],
        v2: None,
    }
}

/// The history `get_peer_history` gives over `range_secs` back from now, or since each node's
/// run started without: a column a minute (4 minutes over 4 h), from each node's run start.
/// A run's first column has no churn: there is no row before it to count from. With
/// `since`, only the columns from the one holding it, as the Recorder answers.
pub async fn get_peer_history(
    network: Network,
    range_secs: Option<u64>,
    since: Option<u64>,
) -> PeerHistory {
    sleep(50).await;
    let at = unix(clock::now());
    let since = since.filter(|since| *since <= at);
    let starts: Vec<(NodeInfo, u64)> = (running(network).into_iter())
        .map(|(info, status)| (info, status.started_at.map_or(at, unix)))
        .collect();
    let first = starts.iter().map(|(_, start)| *start).min().unwrap_or(at);
    let span = range_secs.unwrap_or(at.saturating_sub(first));
    let width = match range_secs {
        Some(range) => (range / 60).max(60),
        None => (span / 60).div_ceil(600).max(1) * 600,
    };
    let from = at.saturating_sub(span);
    let nodes = (starts.into_iter())
        .map(|(info, start)| {
            let first = from.max(start) - from.max(start) % width;
            let mut t = first;
            let mut columns = Vec::new();
            while t <= at && columns.len() < 60 {
                let swing = u32::try_from((t / width) % 9).expect("below 9");
                let churn = [swing % 3, 1 + swing % 2, swing % 2, swing % 3];
                columns.push(PeerColumn {
                    t,
                    book: Some(gauges(8 + swing, t / width).book),
                    churn: (t > first || start < from).then_some(churn),
                });
                t += width;
            }
            columns
                .retain(|column| since.is_none_or(|since| column.t.saturating_add(width) > since));
            (info.id, columns)
        })
        .collect();
    PeerHistory {
        at,
        since,
        width,
        nodes,
    }
}
