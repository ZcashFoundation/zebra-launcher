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
//!
//! With the map, an entry gets one of [`PLACES`] as a GeoIP table would place it, or none, once
//! the table is "installed": with `?map` from the start, else 10 s after the map asks for it
//! ([`geoip`]). With `?crawl`, Mainnet's map has the crawl's reachable nodes and cost too, and
//! [`get_origins`] a block every 25 s, one of them tagged with markup the list must show as text.

use std::{
    cell::Cell,
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    Network, NodeInfo, NodeKind, Phase, RpcProblemKind, Status,
    map::{
        Country, CrawlLayer, GeoCmd, GeoState, MapCount, MapLayer, Origin, Origins, P2pCost, Place,
        Seen, cell,
    },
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

/// Where the pool's entries are placed: a city's latitude, longitude and country.
const PLACES: [(f64, f64, &[u8; 2]); 12] = [
    (52.37, 4.9, b"NL"),
    (50.11, 8.68, b"DE"),
    (48.86, 2.35, b"FR"),
    (51.51, -0.13, b"GB"),
    (39.04, -77.49, b"US"),
    (37.34, -121.89, b"US"),
    (43.65, -79.38, b"CA"),
    (1.35, 103.82, b"SG"),
    (35.68, 139.69, b"JP"),
    (-33.87, 151.21, b"AU"),
    (-23.55, -46.63, b"BR"),
    (60.17, 24.94, b"FI"),
];
/// The mock's GeoIP download, as large as December 2026's, which takes 8 s, then 2 s to build.
const GEOIP_BYTES: u64 = 84_542_583;

thread_local! {
    /// When the first book view asked, which starts every book's fetch.
    static BOOK_ASKED: Cell<Option<SystemTime>> = const { Cell::new(None) };
    /// When the map asked for the GeoIP table; a Cancel during the download clears it.
    static GEO_ASKED: Cell<Option<SystemTime>> = const { Cell::new(None) };
}

/// `geoip`: Fetch starts the download unless it runs or is done; Cancel stops it while it runs.
pub fn geoip(action: GeoCmd) {
    let now = clock::now();
    match action {
        GeoCmd::Fetch => GEO_ASKED.set(Some(GEO_ASKED.get().unwrap_or(now))),
        GeoCmd::Cancel if matches!(geo(now), GeoState::Fetching { .. }) => GEO_ASKED.set(None),
        GeoCmd::Cancel => {}
    }
}

/// The GeoIP job at `now`: ready with `?map`, else absent until asked, then downloading for
/// 8 s and building for 2.
fn geo(now: SystemTime) -> GeoState {
    if mock().flags.map {
        return GeoState::Ready { newer: false };
    }
    let Some(asked) = GEO_ASKED.get() else {
        return GeoState::Absent;
    };
    let ms = now
        .duration_since(asked)
        .map_or(0, |since| since.as_millis());
    match u64::try_from(ms).unwrap_or(u64::MAX) {
        ms @ 0..8_000 => GeoState::Fetching {
            done: GEOIP_BYTES / 8_000 * ms,
            total: Some(GEOIP_BYTES),
        },
        8_000..10_000 => GeoState::Building,
        _ => GeoState::Ready { newer: false },
    }
}

/// The `n`th of [`PLACES`], cycling.
fn city(n: usize) -> Place {
    let (lat, lon, country) = PLACES[n % PLACES.len()];
    Place {
        cell: cell(lat, lon),
        country: Country(*country),
    }
}

/// Entry `k`'s place, which every 17th lacks, as an address the table has no row for.
fn place(k: usize) -> Option<Place> {
    (!k.is_multiple_of(17)).then(|| city(k * 7))
}

/// The map of the entries in `masks` (each with its nodes' mask), connected or from books, by
/// place, as PeerWatch counts them once a table is in use; with the `crawl`'s layer.
fn map_layer(
    masks: &BTreeMap<usize, u8>,
    connected: bool,
    geo: GeoState,
    crawl: Option<CrawlLayer>,
) -> MapLayer {
    let ready = matches!(geo, GeoState::Ready { .. });
    let seen = |k: usize| match entry(k).state {
        _ if connected => Seen::Now,
        BookState::Live | BookState::Stale | BookState::Pending => Seen::Day,
        _ => Seen::Older,
    };
    let mut counts: BTreeMap<(Place, u8, Seen), u32> = BTreeMap::new();
    let mut unplaced = 0;
    for (&k, &mask) in masks {
        match place(k).filter(|_| ready) {
            Some(place) => *counts.entry((place, mask, seen(k))).or_default() += 1,
            None => unplaced += 1,
        }
    }
    let mut peers: Vec<MapCount> = (counts.into_iter())
        .map(|((place, mask, seen), count)| MapCount {
            place,
            mask,
            seen,
            count,
        })
        .collect();
    peers.sort_by_key(|count| std::cmp::Reverse(count.count));
    MapLayer {
        geo,
        month: ready.then(|| "2026-12".to_owned()),
        peers,
        unplaced,
        trimmed: 0,
        crawl,
    }
}

/// The crawl 2 h after it started at `at`: 114 reachable nodes, placed when a table is.
fn crawl_layer(at: u64, placed: bool) -> CrawlLayer {
    let count = |n: usize| u32::try_from(n + 4).expect("12 places, so at most 15 nodes");
    let reachable = (0..PLACES.len()).map(|n| (city(n), count(n)));
    CrawlLayer {
        at,
        reachable: reachable.filter(|_| placed).collect(),
        known: 1_840,
        current: 102,
        behind: 12,
        implementations: [62, 46, 5, 1],
        sample: [6, 8, 31],
        cost: P2pCost {
            since: at.saturating_sub(7_200),
            cpu_ms: 410,
            bytes_in: 1_900_000,
            bytes_out: 640_000,
            dials: 260,
            open: 9,
            asked: 12,
            paused: false,
        },
    }
}

/// A block every 25 s, as on Mainnet since NU7; each is added 10 s after its announcement.
const BLOCK_EVERY: u64 = 25_000;
const SETTLE: u64 = 10_000;
/// The blocks' pool tags: one is markup, which the block list shows as text.
const TAGS: [&str; 5] = [
    "Foundry USA Pool",
    "Mined by 2Miners",
    "Luxor",
    "untagged",
    "<b>Sluicey</b><script>alert(1)</script>",
];

/// `get_origins`: with `?crawl`, Mainnet's blocks of the last 2 h, else none.
pub async fn get_origins(network: Network, since: u64) -> Origins {
    sleep(50).await;
    let now = clock::now().duration_since(UNIX_EPOCH);
    let now = now.map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX));
    let crawling = mock().settings.with_untracked(|s| s.crawl_network);
    match crawling && network == Network::Mainnet {
        true => origins(now, since),
        false => Origins {
            at: now,
            ..Origins::default()
        },
    }
}

/// The blocks of the 2 h before `now` (Unix ms) added after `since`, newest first.
fn origins(now: u64, since: u64) -> Origins {
    let (first, last) = (now.saturating_sub(7_200_000), now.saturating_sub(SETTLE));
    let added = |k: u64| k * BLOCK_EVERY + SETTLE;
    let blocks = (first / BLOCK_EVERY..=last / BLOCK_EVERY).rev();
    Origins {
        at: now,
        blocks: blocks.filter(|&k| added(k) > since).map(block).collect(),
        skipped: 3,
        stale: 0,
        first_by: [31, 70, 2, 0],
    }
}

/// The `k`th block since the epoch: every 9th not placed, every 5th heard by one node only.
fn block(k: u64) -> Origin {
    let n = usize::try_from(k % 900).expect("below 900");
    let lone = n.is_multiple_of(5);
    let small = |n: usize| u32::try_from(n).expect("below 900");
    Origin {
        height: 3_700_000 + small(n),
        at: k * BLOCK_EVERY + u64::from(small(n)),
        place: (n % 9 != 4).then(|| city(n)),
        lead_ms: (!lone).then(|| small(n * 7 % 900)),
        heard: if lone {
            1
        } else {
            2 + u8::try_from(n % 5).expect("below 5")
        },
        sampled: 6,
        tag: Some(TAGS[n % 5].to_owned()),
        template: [Some(NodeKind::Zakura), Some(NodeKind::Zebrad), None][n % 3],
    }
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
    if query.map {
        let crawling = main
            .settings
            .with_untracked(|settings| settings.crawl_network);
        let geo = geo(now);
        let placed = matches!(geo, GeoState::Ready { .. });
        let crawl =
            (crawling && query.network == Network::Mainnet).then(|| crawl_layer(at, placed));
        report.map = Some(map_layer(&masks, state.is_none(), geo, crawl));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The map's fixtures: every entry once, by place, mask and age, or not placed, and the
    /// crawl's reachable nodes; nothing placed before the table is in use.
    #[test]
    fn the_map_fixtures_place_every_entry_once() {
        let masks: BTreeMap<usize, u8> = (0..POOL).map(|k| (k, 1 << (k % 3))).collect();
        let ready = GeoState::Ready { newer: false };
        let layer = map_layer(&masks, false, ready, Some(crawl_layer(10_000, true)));
        let placed: u32 = layer.peers.iter().map(|count| count.count).sum();
        assert_eq!(
            (placed, layer.unplaced),
            (564, 36),
            "every 17th is not placed"
        );
        let seen = |seen| layer.peers.iter().any(|count| count.seen == seen);
        assert!(seen(Seen::Day) && seen(Seen::Older) && !seen(Seen::Now));
        assert_eq!(layer.month.as_deref(), Some("2026-12"));
        let crawl = layer.crawl.as_ref().expect("crawling");
        let reachable: u32 = crawl.reachable.iter().map(|(_, count)| count).sum();
        assert_eq!(
            reachable,
            crawl.current + crawl.behind,
            "each reachable node placed"
        );
        assert_eq!(crawl.implementations.iter().sum::<u32>(), reachable);

        let connected = map_layer(
            &masks,
            true,
            GeoState::Absent,
            Some(crawl_layer(10_000, false)),
        );
        assert!(connected.peers.is_empty() && connected.month.is_none());
        assert_eq!(connected.unplaced, 600);
        assert!(
            connected
                .crawl
                .is_some_and(|crawl| crawl.reachable.is_empty())
        );
    }

    /// The origin fixtures: a block every 25 s over 2 h, newest first, each once across asks
    /// that follow `since`.
    #[test]
    fn the_origin_fixtures_follow_since() {
        let now = 1_800_000_000_000;
        let all = origins(now, 0);
        assert_eq!(all.blocks.len(), 288);
        assert!(all.blocks.windows(2).all(|pair| pair[0].at > pair[1].at));
        assert!(all.blocks.iter().any(|block| block.place.is_none()));
        assert!(all.blocks.iter().any(|block| block.heard == 1));
        assert!(all.blocks.iter().any(|b| b.tag.as_deref() == Some(TAGS[4])));
        let later = origins(now + 60_000, all.at);
        assert_eq!(
            later.blocks.len(),
            3,
            "added 10, 35 and 60 s after the first answer"
        );
        assert!(later.blocks[1].at > all.blocks[0].at);
    }
}
