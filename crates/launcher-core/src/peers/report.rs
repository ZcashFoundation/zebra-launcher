//! A peer report (docs/PEERS.md): the connected sets of a network's Running nodes compared by
//! IP, each set in numbers, and the strings behind them for the desktop. A pure function over
//! PeerWatch's lists, which asks no node.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use launcher_types::{
    Network, NodeId, PeerInfo,
    peers::{
        Groups, MAX_COMPARED, MAX_MEMBERS, NodePeers, PeerCounts, PeerSetKind, PeersQuery,
        PeersReport, SetSource, project,
    },
};

use super::{RunPeers, unix};

/// The report at `at` (Unix seconds) on `nodes`, the network's Running nodes in the list's
/// order, each with its run's peers when PeerWatch watches it. Only the first
/// [`MAX_COMPARED`] are compared: node `i` is bit `i` of a mask.
pub(super) fn report(
    at: u64,
    query: PeersQuery,
    nodes: &[(NodeId, Option<&RunPeers>)],
) -> PeersReport {
    let PeerSetKind::Connected = query.set;
    let mut masks: HashMap<IpAddr, u8> = HashMap::new();
    let mut report = PeersReport {
        at,
        ..PeersReport::default()
    };
    for (bit, (node, peers)) in nodes.iter().take(MAX_COMPARED).enumerate() {
        let list = peers.and_then(|peers| peers.list.as_deref());
        for (addr, _) in list.into_iter().flatten() {
            *masks.entry(addr.ip()).or_default() |= 1 << bit;
        }
        let (counts, labels, agents) = tally(list.unwrap_or_default(), query.network);
        let taken = peers.and_then(|peers| peers.last.filter(|_| list.is_some()));
        report.nodes.push(NodePeers {
            node: node.clone(),
            source: taken.map_or(SetSource::Waiting, |(taken, ..)| SetSource::Connected {
                at: unix(taken),
            }),
            dropped: peers.map_or(0, |peers| peers.dropped),
            truncated: peers.is_some_and(|peers| peers.truncated),
            counts,
            problem: peers.and_then(|peers| peers.problem),
        });
        report.detail.group_labels.push(labels);
        report.detail.agents.push(agents);
    }
    let each: Vec<(u8, u32)> = masks.values().map(|&mask| (mask, 1)).collect();
    report.masks = project(&each, u8::MAX);
    report.detail.members = query.members.map(|(chosen, pattern)| {
        let mut ips: Vec<IpAddr> = (masks.into_iter())
            .filter(|&(_, mask)| pattern != 0 && mask & chosen == pattern)
            .map(|(ip, _)| ip)
            .collect();
        ips.sort_unstable();
        ips.truncate(MAX_MEMBERS);
        ips.iter().map(IpAddr::to_string).collect()
    });
    report
}

/// A list's counts, with its largest groups' prefixes and its 5 most common user agents. The
/// list is sorted by address, so an IP's entries are adjacent: its implementation, version and
/// agent count once, each from its newest entry that has one.
pub(super) fn tally(
    list: &[(SocketAddr, PeerInfo)],
    network: Network,
) -> (PeerCounts, Vec<String>, Vec<(String, u32)>) {
    let port = match network {
        Network::Mainnet => 8233,
        Network::Testnet => 18233,
    };
    let add = |count: &mut u32| *count = count.saturating_add(1);
    let (mut counts, mut inbound) = (PeerCounts::default(), 0);
    let (mut groups, mut versions, mut agents) = (HashMap::new(), HashMap::new(), HashMap::new());
    for (addr, peer) in list {
        add(&mut counts.total);
        add(&mut counts.family[usize::from(addr.is_ipv6())]);
        if peer.inbound {
            add(&mut inbound);
        } else if addr.port() == port {
            add(&mut counts.canonical_port);
        }
        add(groups.entry(group(addr.ip())).or_default());
    }
    counts.inbound = Some(inbound);
    for same in list.chunk_by(|(one, _), (other, _)| one.ip() == other.ip()) {
        let peers = same.iter().map(|(_, peer)| peer);
        let agent = (peers.clone())
            .filter_map(|peer| Some((peer.last_seen, peer.user_agent.as_deref()?)))
            .max();
        if let Some((_, agent)) = agent {
            add(&mut counts.implementations[implementation(agent)]);
            add(agents.entry(agent).or_default());
        }
        let version = peers
            .filter_map(|peer| Some((peer.last_seen, peer.protocol_version.filter(|&v| v != 0)?)))
            .max();
        if let Some((_, version)) = version {
            add(versions.entry(version).or_default());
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
    let (top, other) = largest(versions, 5);
    counts.versions = top;
    if other > 0 {
        counts.versions.push((0, other));
    }
    let agents = (largest(agents, 5).0.into_iter())
        .map(|(agent, count)| (agent.to_owned(), count))
        .collect();
    (counts, labels, agents)
}

/// The group of `ip`: the first address of its /16 for IPv4, of its /32 for IPv6.
fn group(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from_bits(v4.to_bits() & 0xFFFF_0000)),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & !(u128::MAX >> 32))),
    }
}

/// Which of [`PeerCounts::implementations`] a user agent counts toward, as zebrad's own
/// connection metrics tell them apart.
fn implementation(agent: &str) -> usize {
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
    fn peer(
        addr: &str,
        inbound: bool,
        agent: Option<&str>,
        version: u32,
        seen: u64,
    ) -> (SocketAddr, PeerInfo) {
        let addr: SocketAddr = addr.parse().expect("a test address");
        let info = PeerInfo {
            addr: addr.to_string(),
            inbound,
            user_agent: agent.map(str::to_owned),
            protocol_version: Some(version),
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

    fn query(members: Option<(u8, u8)>) -> PeersQuery {
        PeersQuery {
            network: Network::Mainnet,
            set: PeerSetKind::Connected,
            members,
        }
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
        let mut capped = false;
        for nodes in 2..=MAX_COMPARED {
            let mut runs = Vec::new();
            for _ in 0..nodes {
                let share = 1 + rng.below(4);
                let held = pool.iter().filter(|_| rng.below(4) < share);
                runs.push(run(held.map(|addr| peer(addr, false, None, 0, 0))));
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
            let full = u8::MAX >> (8 - nodes);
            let biggest = report(0, query(None), &ids).masks[0];
            let report = report(0, query(Some((full, biggest.0))), &ids);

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

            // The largest pattern's IPs: in exactly its sets, sorted, at most 200.
            let members = report.detail.members.expect("members were asked");
            let want = usize::try_from(biggest.1).expect("small").min(MAX_MEMBERS);
            assert_eq!(members.len(), want);
            capped |= biggest.1 > 200;
            let ips: Vec<IpAddr> = members
                .iter()
                .map(|ip| ip.parse().expect("an IP"))
                .collect();
            assert!(ips.is_sorted());
            for ip in ips {
                let mask = (sets.iter().enumerate())
                    .filter(|(_, set)| set.contains(&ip))
                    .fold(0u8, |mask, (bit, _)| mask | (1 << bit));
                assert_eq!(mask, biggest.0);
            }
        }
        assert!(capped, "a pattern held more than 200 IPs");
    }

    #[test]
    fn a_set_counts_by_family_direction_port_and_group() {
        let mut peers = vec![
            peer("198.51.100.9:8233", false, None, 0, 0),
            peer("198.51.7.1:18233", false, None, 0, 0),
            peer("203.0.113.5:8233", true, None, 0, 0),
            peer("[2001:db8:1::1]:8233", false, None, 0, 0),
            peer("[2001:db8:ffff::2]:8233", true, None, 0, 0),
            peer("[2001:db9::1]:18233", false, None, 0, 0),
        ];
        peers.extend((0..10).map(|i| peer(&format!("10.{i}.0.1:8233"), false, None, 0, 0)));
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

    #[test]
    fn an_ip_counts_once_in_implementations_versions_and_agents() {
        // One IP with three connections, as zcashd peers may have: its newest entry with an
        // agent, and its newest with a version, count.
        let mut peers = vec![
            peer(
                "192.0.2.1:8233",
                false,
                Some("/MagicBean:6.2.0/"),
                170_100,
                30,
            ),
            peer("192.0.2.1:40001", true, Some("/Zebra:7.3.0/"), 170_140, 50),
            peer("192.0.2.1:40002", true, None, 170_120, 60),
            peer("192.0.2.2:8233", false, Some("/Zakura:1.9.1/"), 170_140, 10),
            peer("192.0.2.3:8233", false, Some("/Other:1/"), 0, 10),
        ];
        let run_of = |peers: &Vec<_>| run(peers.clone());
        let (counts, _, agents) = tally(
            run_of(&peers).list.as_deref().expect("a list"),
            Network::Mainnet,
        );
        assert_eq!(counts.total, 5);
        assert_eq!(counts.implementations, [1, 1, 0, 1]);
        assert_eq!(counts.versions, [(170_120, 1), (170_140, 1)]);
        let agent = |name: &str| (name.to_owned(), 1);
        assert_eq!(
            agents,
            [
                agent("/Other:1/"),
                agent("/Zakura:1.9.1/"),
                agent("/Zebra:7.3.0/")
            ]
        );

        // Five versions at most, the rest as version 0.
        peers.extend(
            (0..6).map(|i| peer(&format!("192.0.2.{}:8233", 10 + i), false, None, 1 + i, 0)),
        );
        let counts = tally(
            run_of(&peers).list.as_deref().expect("a list"),
            Network::Mainnet,
        )
        .0;
        assert_eq!(
            counts.versions,
            [(1, 1), (2, 1), (3, 1), (4, 1), (5, 1), (0, 3)]
        );
    }
}
