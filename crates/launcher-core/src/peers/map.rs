//! The map's layer of a peer report ([PEERS.md](../../../../docs/PEERS.md#the-map)): each IP of
//! the compared sets once, at the 1° cell and country PeerWatch found for it in the GeoIP table
//! on this computer, by the nodes whose sets hold it and by when it was last seen. Counts only.

use std::{cmp::Reverse, collections::HashMap, net::IpAddr};

use launcher_types::{
    map::{MapCount, MapLayer, Place, Seen},
    peers::PeerSetKind,
};

use super::book::FUTURE;
use crate::geo::GeoView;

/// The most counts a layer carries.
const MAX_COUNTS: usize = 2_048;

/// When an entry of `set` was last seen, at `at` (Unix seconds): a connected peer now; a book
/// entry within 24 h of its `last_response`, else older, as with no time or one in the future.
pub(super) fn seen(set: PeerSetKind, last_response: u64, at: u64) -> Seen {
    let known = last_response != 0 && last_response != u64::from(FUTURE);
    match set {
        PeerSetKind::Connected => Seen::Now,
        _ if known && at.saturating_sub(last_response) <= 24 * 3_600 => Seen::Day,
        _ => Seen::Older,
    }
}

/// The layer of a report's IPs, each with the mask of the nodes whose sets hold it, the newest of
/// their [`seen`] and its place: counts by all three, the 2,048 largest first, the IPs of the rest
/// `trimmed` and those with no place `unplaced`. The crawl stays `None`.
pub(super) fn layer(ips: HashMap<IpAddr, (u8, Seen, Option<Place>)>, geo: &GeoView) -> MapLayer {
    let (mut counts, mut unplaced) = (HashMap::<_, u32>::new(), 0u32);
    for (mask, seen, place) in ips.into_values() {
        let count = match place {
            Some(place) => counts.entry((place, mask, seen)).or_default(),
            None => &mut unplaced,
        };
        *count = count.saturating_add(1);
    }
    let mut peers: Vec<MapCount> = (counts.into_iter())
        .map(|((place, mask, seen), count)| MapCount {
            place,
            mask,
            seen,
            count,
        })
        .collect();
    peers.sort_unstable_by_key(|at| (Reverse(at.count), at.place, at.mask, at.seen));
    let left = peers.split_off(MAX_COUNTS.min(peers.len()));
    let trimmed = (left.iter()).fold(0u32, |sum, left| sum.saturating_add(left.count));
    MapLayer {
        geo: geo.state.clone(),
        month: geo.table.as_ref().map(|table| table.month().to_owned()),
        peers,
        unplaced,
        trimmed,
        crawl: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    use launcher_types::{
        Network, NodeId,
        map::Country,
        peers::{BookState, PeersQuery},
    };
    use serde_json::json;
    use tokio::time::Instant;

    use super::*;
    use crate::geo::GeoTable;
    use crate::peers::tests::{absent, table};
    use crate::peers::{Placed, RunPeers, report::report, validate};
    use crate::rpc::Bounded;

    /// A report's time, in Unix seconds.
    const AT: u64 = 1_800_000_000;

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

        fn pick<T: Copy>(&mut self, of: &[T]) -> T {
            let len = u64::try_from(of.len()).expect("a short list");
            of[usize::try_from(self.below(len)).expect("a short list")]
        }
    }

    /// The IPv4 and IPv6 literals in `text`: 4 numbers joined by dots, or hex digits with 2
    /// colons or more.
    fn ip_literals(text: &str) -> Vec<&str> {
        let v4 = text.split(|c: char| !(c.is_ascii_digit() || c == '.'));
        let v4 = v4.filter(|run| run.split('.').filter(|part| !part.is_empty()).count() >= 4);
        let v6 = text.split(|c: char| !(c.is_ascii_hexdigit() || c == ':'));
        v4.chain(v6.filter(|run| run.matches(':').count() >= 2))
            .collect()
    }

    /// One entry a test gives a node: its address, and in a book its state and last message.
    type Entry = (IpAddr, u16, &'static str, u64);

    /// A run whose list (`book` false) or full book holds `entries`, placed with `table`.
    fn run(entries: &[Entry], book: bool, table: &Arc<GeoTable>) -> RunPeers {
        let mut run = RunPeers::new(1, 1);
        if book {
            let entry = |&(ip, port, state, last): &Entry| {
                let entry = json!({"address": ip.to_string(), "port": port,
                                   "connection_state": state, "last_response": last});
                serde_json::from_value(entry).expect("a getnodeaddresses entry")
            };
            let items = entries.iter().map(entry).collect();
            let answer = Bounded {
                items,
                truncated: false,
            };
            run.took_book(Ok(answer), AT, Instant::now());
        } else {
            let peer = |&(ip, port, ..): &Entry| {
                let addr = std::net::SocketAddr::new(ip, port).to_string();
                serde_json::from_value(json!({"addr": addr, "inbound": port != 8233}))
                    .expect("a getpeerinfo entry")
            };
            run.good(
                validate(entries.iter().map(peer).collect()).0,
                std::time::UNIX_EPOCH,
            );
        }
        let set = usize::from(book);
        let pairs = run.ips(set).into_iter().map(|ip| table.pair(ip)).collect();
        let table = Some(Arc::clone(table));
        run.places[set] = Placed { table, pairs };
        run
    }

    /// When a book entry with `last` was seen, as the map's legend says: within 24 h of the
    /// report, else older, also with no time or more than 10 minutes after it.
    fn age(last: u64) -> Seen {
        match last {
            0 => Seen::Older,
            last if last > AT + 600 => Seen::Older,
            last if AT.saturating_sub(last) <= 24 * 3_600 => Seen::Day,
            _ => Seen::Older,
        }
    }

    /// Random nodes' lists or books over documentation IPs, a third of them with no place: the
    /// map counts each IP once, under the mask of the nodes whose sets hold it, its newest age,
    /// and its place, as a brute-force count does. Its JSON holds no IP literal.
    #[test]
    fn cells_masks_and_ages_match_a_brute_force_count() {
        let (_dir, table) = table("2026-12", "FR");
        let mut rng = SplitMix64(0x5EED_0046);
        let mut pool: Vec<IpAddr> = (0..=255u8).map(|i| IpAddr::from([192, 0, 2, i])).collect();
        pool.extend((0..64u8).map(|i| IpAddr::from([198, 51, 100, i])));
        pool.extend((0..32u8).map(|i| IpAddr::from([203, 0, 113, i])));
        pool.extend((1..32u16).map(|i| IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, i])));
        pool.extend((1..32u16).map(|i| IpAddr::from([0x2001, 0xdb8, 1, 0, 0, 0, 0, i])));
        let lasts = [
            0,
            AT - 10,
            AT - 3_600,
            AT - 86_400,
            AT - 86_401,
            AT - 900_000,
            AT + 300,
        ];
        let lasts = [&lasts[..], &[AT + 700]].concat();
        for trial in 0..60 {
            let sets = [
                PeerSetKind::Connected,
                PeerSetKind::Book { state: None },
                PeerSetKind::Book {
                    state: Some(BookState::Failed),
                },
            ];
            let set = sets[trial % 3];
            let book = set != PeerSetKind::Connected;
            let nodes = 1 + rng.below(8);
            let mut runs = Vec::new();
            let mut want_ips: BTreeMap<IpAddr, (u8, Seen)> = BTreeMap::new();
            for bit in 0..nodes {
                let share = 1 + rng.below(4);
                let mut entries: Vec<Entry> = Vec::new();
                for &ip in &pool {
                    if rng.below(4) >= share {
                        continue;
                    }
                    // One entry or two, on ports of their own.
                    for port in [8233, 40_000].into_iter().take(rng.pick(&[1, 2])) {
                        let state = rng.pick(&["failed", "never_connected"]);
                        entries.push((ip, port, state, rng.pick(&lasts)));
                    }
                }
                for &(ip, _, state, last) in &entries {
                    let kept = match set {
                        PeerSetKind::Book { state: Some(_) } => state == "failed",
                        _ => true,
                    };
                    let seen = if book { age(last) } else { Seen::Now };
                    if kept {
                        let mask = u8::try_from(1u64 << bit).expect("8 nodes at most");
                        let ip = want_ips.entry(ip).or_insert((0, seen));
                        *ip = (ip.0 | mask, ip.1.min(seen));
                    }
                }
                runs.push(run(&entries, book, &table));
            }
            let (mut want, mut unplaced) = (BTreeMap::<_, u32>::new(), 0);
            for (ip, (mask, seen)) in want_ips {
                match table.lookup(ip) {
                    Some(place) => *want.entry((place, mask, seen)).or_default() += 1,
                    None => unplaced += 1,
                }
            }

            let ids: Vec<(NodeId, Option<&RunPeers>)> = (runs.iter().enumerate())
                .map(|(i, run)| (NodeId::new(format!("n{i}")).expect("an id"), Some(run)))
                .collect();
            let geo = GeoView {
                table: Some(Arc::clone(&table)),
                ..absent()
            };
            let query = PeersQuery {
                network: Network::Mainnet,
                set,
                map: true,
            };
            let built = report(AT, Instant::now(), query, &ids, &geo);
            let map = built.map.as_ref().expect("asked for");
            let found: BTreeMap<_, u32> = (map.peers.iter())
                .map(|count| ((count.place, count.mask, count.seen), count.count))
                .collect();
            assert_eq!(found.len(), map.peers.len(), "each count once");
            assert_eq!((&found, map.unplaced, map.trimmed), (&want, unplaced, 0));
            assert!(map.peers.windows(2).all(|two| two[0].count >= two[1].count));
            assert_eq!(map.month.as_deref(), Some("2026-12"));
            let json = serde_json::to_string(&built.map).expect("serializes");
            assert_eq!(ip_literals(&json), Vec::<&str>::new(), "{json}");

            // Without the map, the report is the same.
            let plain = PeersQuery {
                map: false,
                ..query
            };
            let without = report(AT, Instant::now(), plain, &ids, &geo);
            assert_eq!((without.masks, without.map), (built.masks.clone(), None));
        }
    }

    /// The 2,048 largest counts stay, largest first, and the IPs of the rest are trimmed; IPs
    /// with no place are counted apart.
    #[test]
    fn the_2_048_largest_counts_stay_and_the_rest_are_trimmed() {
        let place = |cell| {
            Some(Place {
                cell,
                country: Country(*b"US"),
            })
        };
        // 3,000 places of one IP, 100 of which hold a second; and 7 IPs with no place.
        let mut ips: Vec<_> = (0..3_000)
            .map(|cell| (1u8, Seen::Older, place(cell)))
            .collect();
        ips.extend((0..100).map(|i| (1u8, Seen::Older, place(i * 30))));
        ips.extend((0..7).map(|_| (3u8, Seen::Day, None)));
        let ips = (0u32..)
            .map(|ip| IpAddr::from(Ipv4Addr::from_bits(ip)))
            .zip(ips)
            .collect();
        let map = layer(ips, &absent());
        assert_eq!(map.peers.len(), MAX_COUNTS);
        assert!(map.peers[..100].iter().all(|count| count.count == 2));
        assert!(map.peers[100..].iter().all(|count| count.count == 1));
        // 3,100 placed IPs: 200 in the counts of 2, and 1,948 of 2,900 counts of 1 kept.
        assert_eq!((map.trimmed, map.unplaced), (952, 7));
        assert_eq!(
            (map.geo, map.month, map.crawl),
            (absent().state, None, None)
        );
    }
}
