//! A node's address book as `getnodeaddresses` lists it (docs/PEERS.md): with `verbose`, every
//! entry with its state, direction, last message and agent; without, the addresses it
//! gossips. Read once per fetch into compact entries sorted by address, with one agent per IP,
//! and kept in PeerWatch's memory only. `Debug` prints counts only.

use std::{collections::HashMap, fmt, net::SocketAddr};

use launcher_types::peers::{BookCounts, BookState};
use tokio::time::Instant;

use super::{printable, report::implementation, usable};
use crate::rpc::{Bounded, NodeAddress};

/// The most distinct user agents a book keeps.
const MAX_AGENTS: usize = 256;
/// The most seconds from a connected entry's last message to the fetch for it to be live, as
/// zebrad counts it.
const LIVE_WITHIN: u64 = 119;
/// A time more than 10 min after the fetch, which no age or live/stale split uses.
pub(super) const FUTURE: u32 = u32::MAX;

/// One entry of a book, in 44 bytes.
#[derive(Clone, Copy)]
pub(super) struct BookEntry {
    pub(super) addr: SocketAddr,
    pub(super) state: BookState,
    /// An inbound connection created it, so its port is the remote's.
    pub(super) inbound: bool,
    /// The node's own time of the peer's last message, in Unix seconds: 0 for none, and
    /// [`FUTURE`] more than 10 min after the fetch.
    pub(super) last_response: u32,
    /// Its IP's implementation (`PeerCounts::implementations`), that of the agent below, kept
    /// when the agent is not.
    pub(super) implementation: Option<u8>,
    /// Its IP's one agent in [`Book::agents`], that of the IP's newest entry with one, on each
    /// of the IP's entries, so a state that keeps any of them keeps the agent and its
    /// implementation together.
    pub(super) agent: Option<u16>,
}

const _: () = assert!(std::mem::size_of::<BookEntry>() <= 44);

impl fmt::Debug for BookEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BookEntry")
            .field("state", &self.state)
            .field("inbound", &self.inbound)
            .finish_non_exhaustive()
    }
}

/// A node's address book, fetched at `at` (Unix seconds): the `full` book, or the gossiped
/// set, whose entries have an address only.
pub(super) struct Book {
    pub(super) at: u64,
    /// When it was fetched, on the monotonic clock, which ages it as it times the next fetch.
    pub(super) mono: Instant,
    pub(super) full: bool,
    /// Sorted by address, each once.
    pub(super) entries: Vec<BookEntry>,
    /// [`printable`], at most [`MAX_AGENTS`].
    pub(super) agents: Vec<Box<str>>,
    /// Entries left out for an unusable address, and IPs whose agent was not kept.
    pub(super) dropped: u32,
    /// The node listed more than the 5,000 entries kept.
    pub(super) truncated: bool,
}

impl fmt::Debug for Book {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Book")
            .field("entries", &self.entries.len())
            .field("agents", &self.agents.len())
            .finish_non_exhaustive()
    }
}

impl Book {
    /// Reads an answer: each entry with a usable address and its agent [`printable`]; then each
    /// IP keeps the agent of its newest entry with one, while there is room, and that agent's
    /// implementation, on all its entries.
    pub(super) fn read(
        answer: Bounded<NodeAddress, 5_001>,
        at: u64,
        mono: Instant,
        full: bool,
    ) -> Book {
        let mut dropped = 0u32;
        let mut read = Vec::with_capacity(answer.items.len());
        for entry in answer.items {
            let ip = entry.address.parse().ok();
            let Some(addr) = ip.and_then(|ip| usable(ip, entry.port)) else {
                dropped = dropped.saturating_add(1);
                continue;
            };
            let late = u64::from(entry.last_response) > at.saturating_add(600);
            let last_response = if late { FUTURE } else { entry.last_response };
            let agent = (!entry.subver.is_empty()).then(|| printable(&entry.subver));
            // One of the four implementations, so below 4.
            let implementation = agent.as_deref().map(|agent| implementation(agent) as u8);
            let book_entry = BookEntry {
                addr,
                state: state(entry.connection_state.as_deref(), last_response, at),
                inbound: entry.inbound,
                last_response,
                implementation,
                agent: None,
            };
            read.push((book_entry, agent));
        }
        read.sort_by_key(|(entry, _)| entry.addr);
        read.dedup_by_key(|(entry, _)| entry.addr);
        let mut slots: HashMap<String, u16> = HashMap::new();
        for same in read.chunk_by_mut(|(one, _), (other, _)| one.addr.ip() == other.addr.ip()) {
            let newest = (same.iter_mut())
                .filter(|(_, agent)| agent.is_some())
                .max_by_key(|(entry, _)| entry.last_response);
            let Some((newest, Some(agent))) = newest else {
                continue;
            };
            let implementation = newest.implementation;
            let room = slots.len() < MAX_AGENTS || slots.contains_key(agent.as_str());
            let slot = room.then(|| {
                let next = u16::try_from(slots.len()).expect("at most 256 agents, which fit a u16");
                *slots.entry(std::mem::take(agent)).or_insert(next)
            });
            dropped = dropped.saturating_add(u32::from(!room));
            same.iter_mut().for_each(|(entry, _)| {
                (entry.implementation, entry.agent) = (implementation, slot)
            });
        }
        let mut agents: Vec<(u16, String)> = slots.into_iter().map(|(a, s)| (s, a)).collect();
        agents.sort_unstable();
        let agents = agents.into_iter().map(|(_, agent)| agent.into_boxed_str());
        Book {
            at,
            mono,
            full,
            entries: read.into_iter().map(|(entry, _)| entry).collect(),
            agents: agents.collect(),
            dropped,
            truncated: answer.truncated,
        }
    }

    /// A full book's entries by state and direction; `None` for the gossiped set.
    pub(super) fn counts(&self) -> Option<BookCounts> {
        let mut states = [[0u32; 2]; 6];
        for entry in &self.entries {
            // A fieldless enum's discriminant: 0 to 5, in BookState's order.
            let count = &mut states[entry.state as usize][usize::from(entry.inbound)];
            *count = count.saturating_add(1);
        }
        let at = self.at;
        self.full.then_some(BookCounts { at, states })
    }
}

/// The state of an entry the node calls `state`, whose last message came at `last`: a
/// connected one is live within [`LIVE_WITHIN`] of the fetch at `at`, else stale, and `Other`
/// when the message is in the [`FUTURE`]; any other name is `Other`.
fn state(state: Option<&str>, last: u32, at: u64) -> BookState {
    let live = last != 0 && at.saturating_sub(u64::from(last)) <= LIVE_WITHIN;
    match state {
        Some("connected") if last == FUTURE => BookState::Other,
        Some("connected") if live => BookState::Live,
        Some("connected") => BookState::Stale,
        Some("connecting") => BookState::Pending,
        Some("never_connected") => BookState::New,
        Some("failed") => BookState::Failed,
        _ => BookState::Other,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// A fetch's time, in Unix seconds.
    const AT: u64 = 1_800_000_000;

    /// An answer of `entries`, each a `getnodeaddresses` entry.
    fn answer(entries: Vec<Value>) -> Bounded<NodeAddress, 5_001> {
        let items = entries
            .into_iter()
            .map(|entry| serde_json::from_value(entry).expect("a getnodeaddresses entry"));
        Bounded {
            items: items.collect(),
            truncated: false,
        }
    }

    /// The time `seconds_before` the fetch.
    fn at(seconds_before: i64) -> u32 {
        u32::try_from(i64::try_from(AT).expect("small") - seconds_before).expect("a 32-bit time")
    }

    #[test]
    fn a_verbose_answer_gives_states_directions_and_last_messages() {
        let book = Book::read(
            answer(vec![
                json!({"address": "192.0.2.1", "port": 8233, "connection_state": "connected",
                       "last_response": at(119), "untrusted_last_seen": at(500),
                       "last_attempt": at(-3_600), "last_failure": at(7)}),
                json!({"address": "192.0.2.2", "port": 8233, "connection_state": "connected",
                       "last_response": at(120)}),
                json!({"address": "192.0.2.3", "port": 51_734, "connection_state": "failed",
                       "inbound": true}),
                json!({"address": "192.0.2.4", "port": 8233, "connection_state": "connecting"}),
                json!({"address": "2001:db8::5", "port": 8233, "connection_state": "never_connected"}),
                json!({"address": "192.0.2.6", "port": 8233, "connection_state": "banned"}),
                json!({"address": "192.0.2.7", "port": 8233, "connection_state": "connected",
                       "last_response": at(-3_600)}),
                json!({"address": "192.0.2.8", "port": 8233, "connection_state": "connected",
                       "last_response": at(-599)}),
                json!({"address": "::ffff:192.0.2.9", "port": 8233, "connection_state": "connected"}),
                json!({"address": "0.0.0.0", "port": 8233, "connection_state": "connected"}),
                json!({"address": "192.0.2.10", "port": 0, "connection_state": "connected"}),
            ]),
            AT,
            Instant::now(),
            true,
        );
        assert_eq!(book.dropped, 2, "unspecified and port 0");
        let found: Vec<(String, BookState, bool)> = (book.entries.iter())
            .map(|entry| (entry.addr.to_string(), entry.state, entry.inbound))
            .collect();
        let want = [
            ("192.0.2.1:8233", BookState::Live, false),
            ("192.0.2.2:8233", BookState::Stale, false),
            ("192.0.2.3:51734", BookState::Failed, true),
            ("192.0.2.4:8233", BookState::Pending, false),
            // An unknown state.
            ("192.0.2.6:8233", BookState::Other, false),
            // A last message an hour after the fetch tells neither live nor stale.
            ("192.0.2.7:8233", BookState::Other, false),
            // Up to 10 min after the fetch it is the node's own time: live.
            ("192.0.2.8:8233", BookState::Live, false),
            // An IPv4-mapped address is the IPv4 one, and no message is not live.
            ("192.0.2.9:8233", BookState::Stale, false),
            ("[2001:db8::5]:8233", BookState::New, false),
        ];
        let want = want.map(|(addr, state, inbound)| (addr.to_owned(), state, inbound));
        assert_eq!(found, want);
        assert_eq!(book.entries[0].last_response, at(119));
        assert_eq!(book.entries[5].last_response, FUTURE);
        assert_eq!(book.entries[6].last_response, at(-599));

        let counts = book.counts().expect("a full book");
        assert_eq!(counts.at, AT);
        let live = counts.states[BookState::Live as usize];
        let failed = counts.states[BookState::Failed as usize];
        assert_eq!((live, failed), ([2, 0], [0, 1]), "[not inbound, inbound]");
        assert_eq!(
            Book::read(answer(Vec::new()), AT, Instant::now(), false).counts(),
            None
        );
    }

    #[test]
    fn an_ip_keeps_one_agent_and_the_book_256() {
        // 1,000 entries of one IP, each with its own agent, the newest a Zakura's; then 256
        // IPs of one agent each, the last a zcashd's.
        let mut entries: Vec<Value> = (1..=1_000u32)
            .map(|port| {
                json!({"address": "198.51.100.9", "port": port, "connection_state": "failed",
                       "inbound": true, "last_response": at(i64::from(10_000 - port)),
                       "subver": format!("/Zakura:{port}/")})
            })
            .collect();
        entries.extend((0..256u32).map(|i| {
            let agent = if i == 255 {
                "/MagicBean:6.10.0/"
            } else {
                "/Zebra:7.3.0/"
            };
            let agent = format!("{agent}{i}\u{202E}");
            json!({"address": format!("203.0.{}.{}", i / 256, i % 256), "port": 8233,
                   "connection_state": "connected", "subver": agent})
        }));
        let book = Book::read(answer(entries), AT, Instant::now(), true);

        assert_eq!(book.entries.len(), 1_256);
        assert_eq!(book.agents.len(), 256);
        assert_eq!(&*book.agents[0], "/Zakura:1000/", "the IP's newest agent");
        assert_eq!(
            &*book.agents[1], "/Zebra:7.3.0/0?",
            "mapped before interning"
        );
        // One slot for the IP, on each of its entries.
        let one_ip = &book.entries[..1_000];
        assert!(one_ip.iter().all(|entry| entry.agent == Some(0)));
        assert!(one_ip.iter().all(|entry| entry.implementation == Some(1)));

        // The 257th distinct agent is not kept but counted; its entry keeps its
        // implementation.
        assert_eq!(book.dropped, 1);
        let last = book.entries.last().expect("entries");
        assert_eq!((last.agent, last.implementation), (None, Some(2)));
    }

    #[test]
    fn a_book_prints_no_address_and_no_agent() {
        let book = Book::read(
            answer(vec![json!({"address": "198.51.100.9", "port": 8233,
                               "connection_state": "connected",
                               "subver": "/Zebra:198.51.100.9/"})]),
            AT,
            Instant::now(),
            true,
        );
        let printed = format!("{book:?} {book:#?} {:?}", book.entries[0]);
        for quoted in ["198.51.", "Zebra", "8233"] {
            assert!(!printed.contains(quoted), "{printed}");
        }
        assert!(printed.contains("entries: 1"), "{printed}");
    }
}
