//! A peer report (docs/PEERS.md): the connected sets or the address books of a network's
//! Running nodes compared by IP, each set in numbers, the strings behind them, and on request
//! its [`map`]. The website serves all of it to viewers too (docs/WEB.md). A pure function
//! over PeerWatch's memory, which asks no node.

use std::{
    cmp::Reverse,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use launcher_types::{
    Network, NodeId, PeerInfo,
    map::Place,
    peers::{
        BOOK_EVERY, BookState, Groups, MAX_COMPARED, NodePeers, PeerCounts, PeerSetKind,
        PeersQuery, PeersReport, SetSource, project,
    },
    unix_secs,
};
use tokio::time::Instant;

use super::{RunPeers, Support, book::Book, map};
use crate::geo::GeoView;

/// The report at `at` (Unix seconds) and `now` (monotonic) on `nodes`, the network's Running
/// nodes in the list's order, each with its run's peers when PeerWatch watches it; `geo` for
/// the map. Only the first [`MAX_COMPARED`] are compared: node `i` is bit `i` of a mask.
pub(super) fn report(
    at: u64,
    now: Instant,
    query: PeersQuery,
    nodes: &[(NodeId, Option<&RunPeers>)],
    geo: &GeoView,
) -> PeersReport {
    // Each IP's mask, the newest time a set saw it, and its place.
    let mut ips = HashMap::new();
    let mut report = PeersReport {
        at,
        ..PeersReport::default()
    };
    for (bit, (node, peers)) in nodes.iter().take(MAX_COMPARED).enumerate() {
        let listed = peers
            .filter(|peers| peers.list.is_some())
            .and_then(|peers| peers.last);
        let mut out = NodePeers {
            node: node.clone(),
            source: SetSource::Waiting,
            dropped: 0,
            truncated: false,
            counts: PeerCounts::default(),
            connected: listed.map(|(_, inbound, outbound)| [inbound, outbound]),
            book: None,
            problem: None,
        };
        let set = match (query.set, peers) {
            (_, None) => Vec::new(),
            (PeerSetKind::Connected, Some(peers)) => connected(&mut out, peers),
            (PeerSetKind::Book { state }, Some(peers)) => booked(&mut out, peers, state, now),
        };
        for entry in &set {
            let seen = map::seen(query.set, entry.newest, at);
            let ip = ips.entry(entry.addr.ip()).or_insert((0u8, seen, None));
            *ip = (ip.0 | 1 << bit, ip.1.min(seen), ip.2.or(entry.place));
        }
        let (counts, labels, agents) = match out.source {
            SetSource::Waiting | SetSource::NoBook => Tally::default(),
            _ => count(&set, query.network),
        };
        let gossiped = matches!(out.source, SetSource::Gossiped { .. });
        out.counts = PeerCounts {
            inbound: counts.inbound.filter(|_| !gossiped),
            ..counts
        };
        report.nodes.push(out);
        report.detail.group_labels.push(labels);
        report.detail.agents.push(agents);
    }
    let each: Vec<(u8, u32)> = ips.values().map(|&(mask, ..)| (mask, 1)).collect();
    report.masks = project(&each, u8::MAX);
    report.map = query.map.then(|| map::layer(ips, geo));
    report
}

/// The run's connected set, with its source, failure and the list's drops in `out`.
fn connected<'a>(out: &mut NodePeers, peers: &'a RunPeers) -> Vec<Seen<'a>> {
    out.problem = peers.problem;
    let (Some(list), Some((taken, ..))) = (&peers.list, peers.last) else {
        return Vec::new();
    };
    (out.dropped, out.truncated) = (peers.dropped, peers.truncated);
    out.source = SetSource::Connected {
        at: unix_secs(taken),
    };
    (list.iter().enumerate())
        .map(|(i, peer)| Seen::of(peer, peers.places[0].at(i)))
        .collect()
}

/// The run's book entries in `state`, or all, with its source, drops, failure and the full
/// book's counts at `now` in `out`. A book stays shown until it is 2 [`BOOK_EVERY`] old on the
/// monotonic clock, which times its next fetch, so a sleep that stops that clock (Linux, macOS)
/// does not hide a book with no fetch due; the gossiped set takes part with every entry only.
fn booked<'a>(
    out: &mut NodePeers,
    peers: &'a RunPeers,
    state: Option<BookState>,
    now: Instant,
) -> Vec<Seen<'a>> {
    out.problem = peers.book_problem;
    if peers.support == Support::NoMethod {
        out.source = SetSource::NoBook;
        return Vec::new();
    }
    let shown = |book: &&Book| now.saturating_duration_since(book.mono) <= 2 * BOOK_EVERY;
    let Some(book) = peers.book.as_ref().filter(shown) else {
        return Vec::new();
    };
    (out.dropped, out.truncated, out.book) = (book.dropped, book.truncated, book.counts());
    let at = book.at;
    let refused = peers.support == Support::Gossiped { refused: true };
    out.source = match book.full {
        true => SetSource::Book { at },
        false => SetSource::Gossiped { at, refused },
    };
    if !book.full && state.is_some() {
        return Vec::new();
    }
    (book.entries.iter().enumerate())
        .filter(|(_, entry)| state.is_none_or(|state| entry.state == state))
        .map(|(i, entry)| Seen {
            addr: entry.addr,
            inbound: entry.inbound,
            newest: u64::from(entry.last_response),
            agent: (entry.agent)
                .and_then(|slot| book.agents.get(usize::from(slot)))
                .map(|agent| &**agent),
            implementation: entry.implementation.map(usize::from),
            place: peers.places[1].at(i),
        })
        .collect()
}

/// One entry of a set as a report counts it: its last message (Unix seconds), its agent's
/// [`implementation`], kept by a book entry without its agent, and its place once found.
struct Seen<'a> {
    addr: SocketAddr,
    inbound: bool,
    newest: u64,
    agent: Option<&'a str>,
    implementation: Option<usize>,
    place: Option<Place>,
}

impl<'a> Seen<'a> {
    /// A connected peer, at `place`.
    fn of((addr, peer): &'a (SocketAddr, PeerInfo), place: Option<Place>) -> Self {
        let agent = peer.user_agent.as_deref();
        Seen {
            addr: *addr,
            inbound: peer.inbound,
            newest: peer.last_seen.map_or(0, unix_secs),
            agent,
            implementation: agent.map(implementation),
            place,
        }
    }
}

/// A set's counts, with its largest groups' prefixes and its 5 most common user agents in
/// [`rank`] order.
type Tally = (PeerCounts, Vec<String>, Vec<(String, u32)>);

/// A connected list's [`Tally`].
pub(super) fn tally(list: &[(SocketAddr, PeerInfo)], network: Network) -> Tally {
    let set: Vec<Seen> = list.iter().map(|peer| Seen::of(peer, None)).collect();
    count(&set, network)
}

/// The outbound peers of a connected list in its largest group, as [`count`] tallies them.
pub(super) fn out_top_group(list: &[(SocketAddr, PeerInfo)], network: Network) -> u16 {
    let outbound = list.iter().filter(|(_, peer)| !peer.inbound);
    let set: Vec<Seen> = outbound.map(|peer| Seen::of(peer, None)).collect();
    let tally = count(&set, network).0;
    let top = tally.groups.top.first().copied().unwrap_or(0);
    u16::try_from(top).unwrap_or(u16::MAX)
}

/// A set's [`Tally`]. The set is sorted by address, so an IP's entries are adjacent: its
/// implementation and agent count once, from its newest entry that has one.
fn count(set: &[Seen], network: Network) -> Tally {
    let port = match network {
        Network::Mainnet => 8233,
        Network::Testnet => 18233,
    };
    let add = |count: &mut u32| *count = count.saturating_add(1);
    let (mut counts, mut inbound) = (PeerCounts::default(), 0);
    let (mut groups, mut agents) = (HashMap::new(), HashMap::new());
    for seen in set {
        add(&mut counts.total);
        add(&mut counts.family[usize::from(seen.addr.is_ipv6())]);
        if seen.inbound {
            add(&mut inbound);
        } else if seen.addr.port() == port {
            add(&mut counts.canonical_port);
        }
        add(groups.entry(group(seen.addr.ip())).or_default());
    }
    counts.inbound = Some(inbound);
    for same in set.chunk_by(|one, other| one.addr.ip() == other.addr.ip()) {
        let agent = (same.iter())
            .filter(|seen| seen.implementation.is_some())
            .max_by_key(|seen| seen.newest);
        if let Some(seen) = agent {
            let slot = seen
                .implementation
                .and_then(|i| counts.implementations.get_mut(i));
            slot.into_iter().for_each(add);
            seen.agent
                .into_iter()
                .for_each(|agent| add(agents.entry(agent).or_default()));
        }
    }
    let distinct = u32::try_from(groups.len()).unwrap_or(u32::MAX);
    let (top, other) = largest(groups, 10);
    let labels = (top.iter())
        .map(|(prefix, _)| format!("{prefix}/{}", if prefix.is_ipv4() { 16 } else { 32 }))
        .collect();
    let top = top.into_iter().map(|(_, count)| count).collect();
    counts.groups = Groups {
        distinct,
        top,
        other,
    };
    let mut agents = largest(agents, 5).0;
    agents.sort_by_cached_key(|(agent, _)| rank(agent));
    let agents = (agents.into_iter())
        .map(|(agent, count)| (agent.to_owned(), count))
        .collect();
    (counts, labels, agents)
}

/// A user agent's version as [`rank`] orders it: its numbers, then whether it is a release
/// (a pre-release sorts below its release).
type AgentVersion = (Vec<u32>, bool);

/// Where `agent`'s bar goes among its node's top agents: by [`implementation`], then by the
/// `x.y.z` after its first `:`, newest first, with a pre-release below its release, and an
/// agent without one last.
fn rank(agent: &str) -> (usize, Reverse<Option<AgentVersion>>) {
    let after = agent.split_once(':').map_or("", |(_, after)| after);
    let end = after.find(|c: char| !c.is_ascii_digit() && c != '.');
    let (number, rest) = after.split_at(end.unwrap_or(after.len()));
    let parts: Option<Vec<u32>> = number.split('.').map(|part| part.parse().ok()).collect();
    let version = parts.map(|parts| (parts, !rest.starts_with('-')));
    (implementation(agent), Reverse(version))
}

/// The group of `ip`: the first address of its /16 for IPv4, of its /32 for IPv6. An
/// IPv4-mapped IPv6 address is the IPv4 one.
pub(crate) fn group(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from_bits(v4.to_bits() & 0xFFFF_0000)),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & !(u128::MAX >> 32))),
    }
}

/// Which of [`PeerCounts::implementations`] a user agent counts toward, as zebrad's own
/// connection metrics tell them apart.
pub(crate) fn implementation(agent: &str) -> usize {
    let prefixes = ["/Zebra:", "/Zakura:", "/MagicBean:"];
    (prefixes.iter())
        .position(|prefix| agent.starts_with(prefix))
        .unwrap_or(prefixes.len())
}

/// The `n` largest of `counts`, largest first then by key, and the sum of the rest.
fn largest<K: Ord>(counts: HashMap<K, u32>, n: usize) -> (Vec<(K, u32)>, u32) {
    let mut all: Vec<(K, u32)> = counts.into_iter().collect();
    all.sort_by(|(one, a), (other, b)| b.cmp(a).then_with(|| one.cmp(other)));
    let rest = all.split_off(n.min(all.len()));
    let other = (rest.iter()).fold(0u32, |sum, (_, count)| sum.saturating_add(*count));
    (all, other)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use super::*;
    use crate::peers::List;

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

    /// A connected peer at `addr`, last seen `seen` seconds after the epoch.
    fn peer(addr: &str, inbound: bool, agent: Option<&str>, seen: u64) -> (SocketAddr, PeerInfo) {
        let addr: SocketAddr = addr.parse().expect("a test address");
        let info = PeerInfo {
            addr: addr.to_string(),
            inbound,
            user_agent: agent.map(str::to_owned),
            protocol_version: None,
            state: None,
            last_seen: Some(UNIX_EPOCH + Duration::from_secs(seen)),
            ping_secs: None,
        };
        (addr, info)
    }

    /// A run whose good list holds `peers`, sorted as PeerWatch keeps it.
    fn run(peers: impl IntoIterator<Item = (SocketAddr, PeerInfo)>) -> RunPeers {
        let mut list: List = peers.into_iter().collect();
        list.sort_by_key(|(addr, _)| *addr);
        let mut run = RunPeers::new(1, 1);
        run.good(list, SystemTime::now());
        run
    }

    fn query() -> PeersQuery {
        PeersQuery {
            network: Network::Mainnet,
            set: PeerSetKind::Connected,
            map: false,
        }
    }

    /// [`report`] with no GeoIP table.
    fn report(
        at: u64,
        now: Instant,
        query: PeersQuery,
        nodes: &[(NodeId, Option<&RunPeers>)],
    ) -> PeersReport {
        super::report(at, now, query, nodes, &crate::peers::tests::absent())
    }

    #[test]
    fn the_masks_and_the_top_15_patterns_with_the_rest_sum_to_the_union() {
        let mut rng = SplitMix64(0x5EED_0012);
        // 5,001 IPs, every third IPv6, of which each node holds a random share.
        let pool: Vec<String> = (0..5_001u32)
            .map(|i| match i % 3 {
                0 => format!("[2001:db8::{i:x}]:8233"),
                _ => format!("198.51.{}.{}:8233", i / 256, i % 256),
            })
            .collect();
        for nodes in 2..=MAX_COMPARED {
            let mut runs = Vec::new();
            for _ in 0..nodes {
                let share = 1 + rng.below(4);
                let held = pool.iter().filter(|_| rng.below(4) < share);
                runs.push(run(held.map(|addr| peer(addr, false, None, 0))));
            }
            let sets: Vec<BTreeSet<IpAddr>> = (runs.iter())
                .map(|run| {
                    run.list
                        .iter()
                        .flatten()
                        .map(|(addr, _)| addr.ip())
                        .collect()
                })
                .collect();
            let union: BTreeSet<IpAddr> = sets.iter().flatten().copied().collect();
            let ids: Vec<(NodeId, Option<&RunPeers>)> = (runs.iter().enumerate())
                .map(|(i, run)| (NodeId::new(format!("n{i}")).expect("an id"), Some(run)))
                .collect();
            let report = report(0, Instant::now(), query(), &ids);

            let sum = |masks: &[(u8, u32)]| masks.iter().map(|&(_, count)| count).sum::<u32>();
            let union_size = u32::try_from(union.len()).expect("5,001 at most");
            assert_eq!(sum(&report.masks), union_size);
            assert!(report.masks.windows(2).all(|pair| pair[0].1 >= pair[1].1));
            let top = report.masks.get(..15).unwrap_or(&report.masks);
            let other = report.masks.get(15..).unwrap_or_default();
            assert_eq!(sum(top) + sum(other), union_size);
            // Each node's set is the sum of the masks it is in.
            for (bit, set) in sets.iter().enumerate() {
                let within: Vec<_> = (report.masks.iter())
                    .filter(|(mask, _)| mask & (1 << bit) != 0)
                    .copied()
                    .collect();
                let size = u32::try_from(set.len()).expect("5,001 at most");
                assert_eq!((sum(&within), report.nodes[bit].counts.total), (size, size));
            }
        }
    }

    #[test]
    fn a_set_counts_by_family_direction_port_and_group() {
        let mut peers = vec![
            peer("198.51.100.9:8233", false, None, 0),
            peer("198.51.7.1:18233", false, None, 0),
            peer("203.0.113.5:8233", true, None, 0),
            peer("[2001:db8:1::1]:8233", false, None, 0),
            peer("[2001:db8:ffff::2]:8233", true, None, 0),
            peer("[2001:db9::1]:18233", false, None, 0),
        ];
        peers.extend((0..10).map(|i| peer(&format!("10.{i}.0.1:8233"), false, None, 0)));
        let run = run(peers);
        let list = run.list.as_deref().expect("a good list");
        let (counts, labels, _) = tally(list, Network::Mainnet);
        assert_eq!(
            (
                counts.total,
                counts.family,
                counts.inbound,
                counts.canonical_port
            ),
            (16, [13, 3], Some(2), 12),
            "an inbound entry's port is not counted"
        );
        // 198.51/16 and 2001:db8::/32 hold two each; 203.0/16, 2001:db9::/32 and the ten
        // 10.x/16 one each.
        let groups = Groups {
            distinct: 14,
            top: vec![2, 2, 1, 1, 1, 1, 1, 1, 1, 1],
            other: 4,
        };
        assert_eq!(counts.groups, groups);
        assert_eq!(
            labels[..3],
            ["198.51.0.0/16", "2001:db8::/32", "10.0.0.0/16"]
        );
        assert_eq!(tally(list, Network::Testnet).0.canonical_port, 2);
    }

    /// A sample's outbound top group: IPv4 by /16, IPv6 by /32, an IPv4-mapped address as the
    /// IPv4 one, and inbound peers left out.
    #[test]
    fn the_outbound_top_group_counts_outbound_peers_by_16_and_32() {
        let top = |peers: &[(&str, bool)]| {
            let peers = peers
                .iter()
                .map(|&(addr, inbound)| peer(addr, inbound, None, 0));
            run(peers).sample().expect("a good list").out_top_group
        };
        let v4 = [
            ("198.51.1.1:8233", false),
            ("198.51.200.2:8233", false),
            ("198.52.1.1:8233", false),
        ];
        assert_eq!(top(&v4), 2);
        let v6 = [
            ("[2001:db8:1::1]:8233", false),
            ("[2001:db8:ffff::2]:8233", false),
            ("[2001:db9::1]:8233", false),
        ];
        assert_eq!(top(&v6), 2);
        // Left IPv6, the three mapped addresses would share ::/32.
        let mapped = [
            ("[::ffff:198.51.1.1]:8233", false),
            ("198.51.2.2:8233", false),
            ("[::ffff:203.0.113.1]:8233", false),
            ("[::ffff:192.0.2.1]:8233", false),
        ];
        assert_eq!(top(&mapped), 2);
        let inbound = [
            ("198.51.1.1:8233", true),
            ("198.51.1.2:8233", true),
            ("198.51.1.3:8233", true),
            ("203.0.113.1:8233", false),
        ];
        assert_eq!(top(&inbound), 1);
        assert_eq!(top(&inbound[..1]), 0);
    }

    #[test]
    fn an_ip_counts_once_in_implementations_and_agents() {
        // One IP with three connections, as zcashd peers may have: its newest entry with an
        // agent counts.
        let peers = vec![
            peer("192.0.2.1:8233", false, Some("/MagicBean:6.2.0/"), 30),
            peer("192.0.2.1:40001", true, Some("/Zebra:7.3.0/"), 50),
            peer("192.0.2.1:40002", true, None, 60),
            peer("192.0.2.2:8233", false, Some("/Zakura:1.9.1/"), 10),
            peer("192.0.2.3:8233", false, Some("/Other:1/"), 10),
        ];
        let run = run(peers);
        let (counts, _, agents) = tally(run.list.as_deref().expect("a list"), Network::Mainnet);
        assert_eq!(counts.total, 5);
        assert_eq!(counts.implementations, [1, 1, 0, 1]);
        let agent = |name: &str| (name.to_owned(), 1);
        assert_eq!(
            agents,
            [
                agent("/Zebra:7.3.0/"),
                agent("/Zakura:1.9.1/"),
                agent("/Other:1/")
            ]
        );
    }

    #[test]
    fn top_agents_come_by_implementation_then_newest_version() {
        // Agent `i` on `counts[i]` IPs of its own, so the counts alone would order them
        // otherwise.
        let order = |agents: &[&str], counts: &[usize]| {
            let each = (agents.iter().zip(counts)).flat_map(|(agent, &n)| vec![*agent; n]);
            let peers = (each.enumerate())
                .map(|(host, agent)| peer(&format!("192.0.2.{host}:8233"), false, Some(agent), 0));
            let run = run(peers);
            let (_, _, top) = tally(run.list.as_deref().expect("a list"), Network::Mainnet);
            top.into_iter().map(|(agent, _)| agent).collect::<Vec<_>>()
        };
        let want = [
            "/Zebra:7.3.0/",
            "/Zebra:7.3.0-rc.1/",
            "/Zebra:6.4.1/",
            "/Zakura:1.9.1/",
            "/MagicBean:6.2.0/",
        ];
        assert_eq!(order(&want, &[1, 2, 3, 4, 5]), want);
        assert_eq!(order(&want, &[5, 1, 4, 2, 3]), want);
        let unversioned = ["/Zakura:1.9.1/", "/Zebra:dev/", "/Zebra:6.4.1/"];
        assert_eq!(
            order(&unversioned, &[3, 2, 1]),
            ["/Zebra:6.4.1/", "/Zebra:dev/", "/Zakura:1.9.1/"],
            "an agent with no version comes last in its implementation"
        );
    }

    #[test]
    fn a_node_with_no_set_has_no_counts_and_no_drops() {
        use launcher_types::RpcProblemKind;

        // A list that left 2 entries out and was cut, then went stale; and a node not watched.
        let mut stale = run([peer("192.0.2.1:8233", true, None, 0)]);
        (stale.dropped, stale.truncated) = (2, true);
        (0..crate::peers::STALE_AFTER).for_each(|_| stale.failed(RpcProblemKind::Timeout));
        let id = |name: &str| NodeId::new(name).expect("an id");
        let report = report(
            0,
            Instant::now(),
            query(),
            &[(id("a"), Some(&stale)), (id("b"), None)],
        );
        let waiting = |node: &str, problem| NodePeers {
            node: id(node),
            source: SetSource::Waiting,
            dropped: 0,
            truncated: false,
            counts: PeerCounts::default(),
            connected: None,
            book: None,
            problem,
        };
        let want = [
            waiting("a", Some(RpcProblemKind::Timeout)),
            waiting("b", None),
        ];
        assert_eq!(report.nodes, want, "inbound is unknown, not 0");
        assert!(report.masks.is_empty() && report.detail.agents.iter().all(Vec::is_empty));
    }

    #[test]
    fn a_book_report_filters_by_state_and_counts_each_ip_once() {
        use launcher_types::peers::{BookCounts, BookState};
        use serde_json::json;

        use crate::peers::{RpcProblemKind, Support};

        const AT: u64 = 1_800_000_000;
        let (time, mono) = (u32::try_from(AT).expect("a 32-bit time"), Instant::now());
        let answer = |entries: Vec<serde_json::Value>| {
            let items = entries
                .into_iter()
                .map(|entry| serde_json::from_value(entry).expect("a getnodeaddresses entry"));
            Ok(crate::rpc::Bounded {
                items: items.collect(),
                truncated: false,
            })
        };
        // A full book: one IP live outbound and failed inbound, one never connected, and one
        // IP with 1,000 failed inbound entries of distinct agents.
        let mut entries = vec![
            json!({"address": "192.0.2.1", "port": 8233, "connection_state": "connected",
                   "last_response": time - 5, "subver": "/Zebra:7.3.0/"}),
            json!({"address": "192.0.2.1", "port": 40_001, "connection_state": "failed",
                   "inbound": true, "last_response": time - 900, "subver": "/MagicBean:6.10.0/"}),
            json!({"address": "192.0.2.2", "port": 8233, "connection_state": "never_connected"}),
        ];
        entries.extend((1..=1_000u32).map(|port| {
            json!({"address": "198.51.100.9", "port": port, "connection_state": "failed",
                   "inbound": true, "last_response": time - 10_000 + port,
                   "subver": format!("/Zakura:{port}/")})
        }));
        // Its node is connected to one peer in and two out, which a book report still gives.
        let connected = |port| peer(&format!("203.0.113.5:{port}"), port == 40_000, None, 0);
        let mut full = run([40_000, 8233, 8234].map(connected));
        full.took_book(answer(entries), AT, mono);
        // The gossiped set of a node that refused verbose, a node without the method, and one
        // with no book yet.
        let mut gossiped = RunPeers::new(1, 1);
        let bare = |host: u8| json!({"address": format!("192.0.2.{host}"), "port": 8233});
        gossiped.support = Support::Gossiped { refused: true };
        gossiped.took_book(answer(vec![bare(1), bare(3)]), AT, mono);
        let mut missing = RunPeers::new(1, 1);
        missing.took_book(Err(RpcProblemKind::Rpc(-32601)), AT, mono);
        let waiting = RunPeers::new(1, 1);
        let runs = [&full, &gossiped, &missing, &waiting];
        let ids: Vec<(NodeId, Option<&RunPeers>)> = (runs.iter().enumerate())
            .map(|(i, run)| (NodeId::new(format!("n{i}")).expect("an id"), Some(*run)))
            .collect();
        let book = |state: Option<BookState>| PeersQuery {
            network: Network::Mainnet,
            set: PeerSetKind::Book { state },
            map: false,
        };

        let all = report(AT + 10, mono, book(None), &ids);
        let sources: Vec<SetSource> = all.nodes.iter().map(|node| node.source).collect();
        let fetched = SetSource::Gossiped {
            at: AT,
            refused: true,
        };
        let want = [
            SetSource::Book { at: AT },
            fetched,
            SetSource::NoBook,
            SetSource::Waiting,
        ];
        assert_eq!(sources, want);
        assert!(
            all.nodes[2..]
                .iter()
                .all(|node| node.counts == PeerCounts::default())
        );
        assert_eq!(all.masks, [(1, 2), (2, 1), (3, 1)]);
        let mut states = [[0; 2]; 6];
        states[BookState::Live as usize] = [1, 0];
        states[BookState::New as usize] = [1, 0];
        states[BookState::Failed as usize] = [0, 1_001];
        assert_eq!(all.nodes[0].book, Some(BookCounts { at: AT, states }));
        assert_eq!(all.nodes[1].book, None, "the gossiped set has no states");
        let connected: Vec<_> = all.nodes.iter().map(|node| node.connected).collect();
        assert_eq!(
            connected,
            [Some([1, 2]), None, None, None],
            "only n0 has a list"
        );
        // Each IP counts once, by its newest entry with an agent.
        let counts = &all.nodes[0].counts;
        assert_eq!((counts.total, counts.inbound), (1_003, Some(1_001)));
        assert_eq!(counts.implementations, [1, 1, 0, 0]);
        let agent = |name: &str| (name.to_owned(), 1);
        let agents = [agent("/Zebra:7.3.0/"), agent("/Zakura:1000/")];
        assert_eq!(all.detail.agents[0], agents);
        assert_eq!(
            all.nodes[1].counts.inbound, None,
            "the gossiped set does not tell"
        );

        // An IP is in a state's set when any of its entries is in it; the gossiped set takes
        // part under every state only.
        let failed = report(AT + 10, mono, book(Some(BookState::Failed)), &ids);
        assert_eq!(failed.nodes[1].source, fetched);
        assert_eq!(failed.masks, [(1, 2)]);
        // Its failed entry carries the IP's one agent and implementation, those of its newest
        // entry.
        assert_eq!(failed.nodes[0].counts.implementations, [1, 1, 0, 0]);
        assert_eq!(failed.detail.agents[0], agents);
        let live = report(AT + 10, mono, book(Some(BookState::Live)), &ids);
        assert_eq!((live.masks, live.nodes[0].counts.total), (vec![(1, 1)], 1));

        // A book 2 BOOK_EVERY old on the monotonic clock is no longer shown.
        let late = 2 * BOOK_EVERY + Duration::from_secs(1);
        let stale = report(AT + late.as_secs(), mono + late, book(None), &ids);
        assert_eq!(
            (stale.nodes[0].source, stale.masks),
            (SetSource::Waiting, vec![])
        );
    }

    #[test]
    fn under_a_state_an_ips_implementation_and_agent_come_from_one_entry() {
        use launcher_types::peers::BookState;
        use serde_json::json;

        const AT: u64 = 1_800_000_000;
        let (time, mono) = (u32::try_from(AT).expect("a 32-bit time"), Instant::now());
        // Two IPs live outbound as Zebra and Zakura, each with an older failed inbound entry:
        // the first's from a zcashd behind the same NAT, the second's with no agent.
        let entries = [
            json!({"address": "192.0.2.1", "port": 8233, "connection_state": "connected",
                   "last_response": time - 5, "subver": "/Zebra:7.3.0/"}),
            json!({"address": "192.0.2.1", "port": 40_001, "connection_state": "failed",
                   "inbound": true, "last_response": time - 900, "subver": "/MagicBean:6.10.0/"}),
            json!({"address": "192.0.2.2", "port": 8233, "connection_state": "connected",
                   "last_response": time - 5, "subver": "/Zakura:1.9.1/"}),
            json!({"address": "192.0.2.2", "port": 40_002, "connection_state": "failed",
                   "inbound": true, "last_response": time - 900}),
        ];
        let items = entries
            .into_iter()
            .map(|entry| serde_json::from_value(entry).expect("a getnodeaddresses entry"));
        let answer = crate::rpc::Bounded {
            items: items.collect(),
            truncated: false,
        };
        let mut run = RunPeers::new(1, 1);
        run.took_book(Ok(answer), AT, mono);
        let ids = [(NodeId::new("n0").expect("an id"), Some(&run))];
        let agent = |name: &str| (name.to_owned(), 1);
        let want = vec![agent("/Zebra:7.3.0/"), agent("/Zakura:1.9.1/")];
        for state in [None, Some(BookState::Failed)] {
            let query = PeersQuery {
                network: Network::Mainnet,
                set: PeerSetKind::Book { state },
                map: false,
            };
            let report = report(AT + 10, mono, query, &ids);
            let kinds = report.nodes[0].counts.implementations;
            assert_eq!(
                (kinds, &report.detail.agents[0]),
                ([1, 1, 0, 0], &want),
                "{state:?}: both bars name the agent of each IP's newest entry with one"
            );
        }
    }
}
