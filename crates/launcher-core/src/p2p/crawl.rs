//! The crawl's state ([MAP.md](../../../../docs/MAP.md#network-crawling)): Mainnet's table of IPv4
//! nodes, the dial scheduler with its limits and budgets, the listener sample and each block's
//! first sighting. Pure: the caller passes the time (ms; see [`Crawl::wall`]) and the randomness
//! (`S`, std's `RandomState` outside tests), and does the I/O. No `Debug` prints an address.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, Ipv4Addr};

use launcher_types::map::{CrawlLayer, CrawlWait, P2pCost, Place};

use super::conn::Probe;
use crate::net::{PeerAddr, public};
use crate::peers::report::group;

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
const MAX_ENTRIES: usize = 10_000;
/// The least time from the end of a contact with one IP to the next: Zebra and Zakura refuse a
/// second one within 119 s of the first's accept, and a monotonic clock may run a few % fast.
const GAP: u64 = 150_000;
/// A node is probed again 6 h after its last handshake, and counts as reachable for 12 h.
const REPROBE: u64 = 6 * HOUR;
/// The waits after a 1st and a 2nd failed dial in a row; a 3rd rests the entry for a day.
const RETRY: [u64; 2] = [HOUR, 6 * HOUR];
/// The waits after the 1st to 5th dial in a row that a busy remote turned away; a 6th rests the
/// entry for a day. A Zebra frees an inbound slot as a peer leaves, and this IP's 119 s pass.
/// Busy dials are counted apart from the other failed ones: neither moves the other's schedule.
const BUSY: [u64; 5] = [10 * MINUTE, 30 * MINUTE, HOUR, 3 * HOUR, 6 * HOUR];
/// Dials an hour to entries that never completed a handshake.
const UNTRIED_PER_HOUR: usize = 300;
/// The first pass waits until each own node lists this many outbound peers, Zebra's initial peer
/// set, or for [`HOLD`] after the own nodes are first seen: while one builds its set, its dials and
/// Zeal's from the same IP turn each other away from remotes' few free slots and 119 s windows.
pub const BUILT: usize = 25;
const HOLD: u64 = 30 * MINUTE;
/// Bytes in and out a UTC day.
pub const DAILY: u64 = 100_000_000;
/// The most distinct block hashes a listener connection times in any minute.
const TIMED: usize = 6;
/// The ports a gossiped address may have; ZClassic and Flux share Zcash's magic on the others.
const CANONICAL: [u16; 2] = [8233, 18233];
const OTHER_COINS: [u16; 4] = [8033, 18033, 16125, 26125];

fn ipv4(ip: IpAddr) -> Option<Ipv4Addr> {
    match ip.to_canonical() {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    }
}

/// The address of a table entry, whose IP is dialable and port not 0.
fn addr(ip: Ipv4Addr, port: u16) -> PeerAddr {
    PeerAddr::new(ip.into(), port).expect("a table entry's IP is dialable and its port not 0")
}

/// A reachable node completed a handshake at `at` (ms), and is `current` within 1,000 blocks
/// of the own tip. An untried entry with failures is a failed one. A resting entry is dropped, and
/// kept until its `due` only so that no answer adds it again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Untried,
    Reachable {
        at: u64,
        current: bool,
    },
    Resting,
}

/// A table entry, its times in ms (0 for never): `probed` once it completed a handshake with
/// Zeal, not only with an own node; `busy` and `failures` its busy and other failed dials in a
/// row since its last handshake; no probe before `due`, no listener connection before `rest`;
/// `claimed` (Unix ms) is the last contact an answer claimed, which orders untried dials and
/// eviction; `implementation` is set by each handshake that makes it reachable.
#[derive(Default)]
struct Entry {
    port: u16,
    seed: bool,
    state: State,
    probed: bool,
    busy: u8,
    failures: u8,
    due: u64,
    rest: u64,
    claimed: u64,
    contacted: u64,
    asked: u64,
    implementation: usize,
    place: Option<Place>,
}

impl Entry {
    fn new(port: u16, seed: bool, claimed: u64) -> Self {
        Entry {
            port,
            seed,
            claimed,
            ..Entry::default()
        }
    }

    /// `Some(current)` while the node counts as reachable.
    fn reachable(&self, now: u64) -> Option<bool> {
        let State::Reachable { at, current } = self.state else {
            return None;
        };
        (at.saturating_add(2 * REPROBE) > now).then_some(current)
    }

    fn reached(&mut self, current: bool, now: u64) {
        self.state = State::Reachable { at: now, current };
        (self.busy, self.failures) = (0, 0);
        self.due = now.saturating_add(REPROBE);
    }

    /// Whether its last dial failed, busy or not.
    fn failing(&self) -> bool {
        self.busy > 0 || self.failures > 0
    }

    /// A failed dial: retried after [`BUSY`] by the busy dials in a row when the remote was busy,
    /// else after [`RETRY`] by the other failed dials in a row; resting a day once that schedule
    /// runs out, or at once after misbehaving.
    fn failed(&mut self, fault: Fault, now: u64) {
        let (count, waits): (&mut u8, &[u64]) = match fault {
            Fault::Busy => (&mut self.busy, &BUSY),
            Fault::Failed => (&mut self.failures, &RETRY),
            Fault::Misbehaved => (&mut self.failures, &[]),
        };
        *count = count.saturating_add(1);
        let wait = waits.get(usize::from(*count) - 1);
        if wait.is_none() {
            self.state = State::Resting;
        }
        self.due = now.saturating_add(*wait.unwrap_or(&DAY));
    }

    /// Whether the listener may take it: current, probed by Zeal, not failing or resting, and
    /// contacted over `gap` ago.
    fn eligible(&self, gap: u64, now: u64) -> bool {
        let idle = self.contacted.saturating_add(gap) <= now && self.rest <= now;
        self.reachable(now) == Some(true) && self.probed && !self.failing() && idle
    }
}

/// Why a dial or a connection failed: `Busy` (turned away before the remote's first byte) is
/// retried within minutes, `Failed` (refused, timed out, dropped) within hours; `Misbehaved` (a
/// malformed frame, a byte budget passed, a refused handshake) rests the IP a day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Busy,
    Failed,
    Misbehaved,
}

/// A connection to open: a probe, which sends `getaddr` if `getaddr`, or a listener connection,
/// which closes by `until` (ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dial {
    Probe { addr: PeerAddr, getaddr: bool },
    Listen { id: u64, addr: PeerAddr, until: u64 },
}

/// A Mainnet block's first sighting, 10 s after it: when (Unix ms) and where it was first
/// announced, by which implementation, how long before a second connection announced it, and by
/// how many of the open listener connections. No IP.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Heard {
    pub hash: [u8; 32],
    pub at: u64,
    pub place: Option<Place>,
    pub implementation: usize,
    pub lead_ms: Option<u32>,
    pub heard: u8,
    pub sampled: u8,
}

/// An open listener connection, and the times of the hashes it timed in the last minute.
struct Conn {
    id: u64,
    ip: Ipv4Addr,
    until: u64,
    timed: VecDeque<u64>,
}

/// The crawl; see the module's doc.
#[derive(Default)]
pub struct Crawl<S = RandomState> {
    table: HashMap<Ipv4Addr, Entry>,
    /// The own tip, and the IPs that the own nodes are connected to or the last 2 remotes named as
    /// this computer's (`addr_recv`), which Zeal leaves alone.
    tip: u32,
    own: HashSet<Ipv4Addr>,
    me: VecDeque<Ipv4Addr>,
    /// Until when (ms) the first pass waits for the own nodes' peer sets: set when they are first
    /// seen, and 0 once each lists [`BUILT`] outbound peers.
    hold: Option<u64>,
    /// The last dial, the probes in flight, and the last hour's untried dials and `getaddr`s.
    last: u64,
    flight: u8,
    untried: VecDeque<u64>,
    asked: VecDeque<u64>,
    open: Vec<Conn>,
    ids: u64,
    /// Each first sighting, the connections that announced it, and whether it settled.
    seen: VecDeque<(Heard, Vec<u64>, bool)>,
    /// The UTC day, the bytes in and out at its start, and whether the day's budget is spent (or
    /// the thread pauses Mainnet, which no own node runs).
    day: u64,
    base: [u64; 2],
    pub(super) paused: bool,
    /// Tests only: loopback IPs are dialable, and `port` is canonical too.
    pub loopback: bool,
    pub port: u16,
    /// The system clock (Unix ms) when `now` is a monotonic clock, which no step of the system's
    /// moves: answers' claimed times are set against it, and sightings timed in it.
    pub wall: Option<u64>,
    rand: S,
    draws: u64,
}

impl<S> fmt::Debug for Crawl<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (known, open) = (self.table.len(), self.open.len());
        write!(f, "Crawl {{ known: {known}, open: {open} }}")
    }
}

impl<S: BuildHasher> Crawl<S> {
    fn random(&mut self) -> u64 {
        self.draws += 1;
        self.rand.hash_one(self.draws)
    }

    fn dialable(&self, ip: IpAddr) -> bool {
        public(ip) || self.loopback && ip.is_loopback()
    }

    fn excluded(&self, ip: &Ipv4Addr) -> bool {
        self.own.contains(ip) || self.me.contains(ip)
    }

    /// The own nodes' highest tip, the IPs they are connected to, which Zeal leaves alone, their
    /// outbound peers with each one's implementation, reachable without a probe on any port but
    /// the other coins' (one resting keeps its rest), and the fewest outbound peers one of them
    /// lists, for the first pass.
    pub fn own(
        &mut self,
        tip: u32,
        connected: impl IntoIterator<Item = IpAddr>,
        outbound: impl IntoIterator<Item = (PeerAddr, usize)>,
        fewest: usize,
        now: u64,
    ) {
        self.tip = tip;
        let hold = self.hold.unwrap_or(now.saturating_add(HOLD));
        self.hold = Some(if fewest >= BUILT { 0 } else { hold });
        self.own = connected.into_iter().filter_map(ipv4).collect();
        for (addr, kind) in outbound {
            let (at, port) = (addr.to_connect().ip(), addr.to_connect().port());
            self.own.extend(ipv4(at));
            let ip = ipv4(at).filter(|_| self.dialable(at) && !OTHER_COINS.contains(&port));
            let entry = ip.and_then(|ip| self.insert(ip, Entry::new(port, false, now)));
            // A resting entry keeps its rest: a remote that misbehaved with Zeal rests its day.
            if let Some(entry) = entry.filter(|entry| entry.state != State::Resting) {
                entry.reached(entry.reachable(now).unwrap_or(true), now);
                entry.implementation = kind;
            }
        }
    }

    /// Adds the new entries, (claimed time in Unix ms, address), of a `getaddr` answer or of the
    /// DNS `seeds`: dialable IPv4, on a canonical port, claimed within 3 h, not excluded, and at
    /// most 32 per /16.
    pub fn add<A>(&mut self, found: A, seeds: bool, now: u64)
    where
        A: IntoIterator<Item = (u64, Option<PeerAddr>)>,
    {
        let (mut groups, wall) = (HashMap::<IpAddr, u8>::new(), self.wall.unwrap_or(now));
        for (claimed, addr) in found.into_iter().filter_map(|(at, addr)| Some((at, addr?))) {
            let (Some(ip), port) = (ipv4(addr.to_connect().ip()), addr.to_connect().port()) else {
                continue;
            };
            let canonical = CANONICAL.contains(&port) || port == self.port;
            let fresh = claimed.saturating_add(3 * HOUR) >= wall && canonical;
            let new = self.dialable(ip.into()) && !self.table.contains_key(&ip);
            let new = new && !self.excluded(&ip);
            let count = groups.entry(group(ip.into())).or_default();
            if fresh && new && *count < 32 {
                *count += 1;
                self.insert(ip, Entry::new(port, seeds, claimed.min(wall)));
            }
        }
    }

    /// The entry at `ip`, inserted if new. When the table is full, a new entry replaces the untried
    /// one with the oldest claimed time that never failed, else it is not added: a reachable,
    /// failed or resting entry stays, so a full table keeps every failure count and rest.
    fn insert(&mut self, ip: Ipv4Addr, entry: Entry) -> Option<&mut Entry> {
        if self.table.len() >= MAX_ENTRIES && !self.table.contains_key(&ip) {
            let victim = (self.table.iter())
                .filter(|(_, old)| old.state == State::Untried && !old.failing())
                .min_by_key(|(ip, old)| (old.claimed, **ip))
                .map(|(ip, _)| *ip)?;
            self.table.remove(&victim);
        }
        Some(self.table.entry(ip).or_insert(entry))
    }

    /// Places each entry with no place yet, or every entry once the GeoIP table changed (`all`).
    pub fn locate(&mut self, all: bool, lookup: impl Fn(IpAddr) -> Option<Place>) {
        for (ip, entry) in self.table.iter_mut() {
            if all || entry.place.is_none() {
                entry.place = lookup((*ip).into());
            }
        }
    }

    /// The next connection to open, at most one a second, none while the daily budget is spent
    /// or the first pass waits: a listener connection while the sample is short, else a probe.
    pub fn next(&mut self, now: u64) -> Option<Dial> {
        let held = now < self.hold.unwrap_or(0);
        if self.paused || held || now < self.last.saturating_add(1_000) {
            return None;
        }
        let dial = self.listen(None, now).or_else(|| self.probe(now))?;
        self.last = now;
        Some(dial)
    }

    /// Whether a probe that completed its handshake at `at` (and was [`done`](Self::done)) keeps
    /// its connection as a listener connection, `Some((id, until))`: while the sample is short and
    /// the node is eligible but for the gap, which this same contact fills. The listener's own
    /// dial 150 s later would need a free slot again, which a nearly full remote seldom has.
    /// None while the daily budget is spent or the first pass waits, as for [`next`](Self::next).
    pub fn adopt(&mut self, at: PeerAddr, now: u64) -> Option<(u64, u64)> {
        if self.paused || now < self.hold.unwrap_or(0) {
            return None;
        }
        let kept = ipv4(at.to_connect().ip())?;
        match self.listen(Some(kept), now)? {
            Dial::Listen { id, until, .. } => Some((id, until)),
            Dial::Probe { .. } => None,
        }
    }

    /// The listener's target k = min(8, ⌈N/8⌉, E) for N reachable nodes and E the /16s sampled or
    /// eligible, and the eligible nodes outside the sampled /16s, in order; `kept` is eligible
    /// with no gap since its last contact.
    fn pool(&self, kept: Option<Ipv4Addr>, now: u64) -> (usize, usize, Vec<Ipv4Addr>) {
        let sampled: HashSet<IpAddr> = self.open.iter().map(|conn| group(conn.ip.into())).collect();
        let reachable = self.table.values().filter_map(|e| e.reachable(now)).count();
        let gap = |ip: &Ipv4Addr| if kept == Some(*ip) { 0 } else { GAP };
        let eligible = (self.table.iter())
            .filter(|(ip, entry)| entry.eligible(gap(ip), now) && !self.excluded(ip));
        let mut free: Vec<Ipv4Addr> = eligible.map(|(ip, _)| *ip).collect();
        let mut groups = sampled.clone();
        groups.extend(free.iter().map(|ip| group((*ip).into())));
        free.retain(|ip| !sampled.contains(&group((*ip).into())));
        free.sort_unstable();
        let k = 8.min(reachable.div_ceil(8)).min(groups.len());
        (k, groups.len(), free)
    }

    /// A listener connection, for a random 60 to 110 minutes, to a node picked uniformly among the
    /// free ones while the sample is under its target, or to `kept` alone.
    fn listen(&mut self, kept: Option<Ipv4Addr>, now: u64) -> Option<Dial> {
        let (k, _, mut free) = (self.open.len() < 8).then(|| self.pool(kept, now))?;
        free.retain(|ip| kept.is_none_or(|kept| kept == *ip));
        if self.open.len() >= k || free.is_empty() {
            return None;
        }
        // A u64 cut to a 32-bit usize stays uniform enough to pick one of at most 10,000.
        let ip = free[self.random() as usize % free.len()];
        let until = now.saturating_add(60 * MINUTE + self.random() % (50 * MINUTE + 1));
        let (id, timed) = (self.ids + 1, VecDeque::new());
        self.ids = id;
        self.open.push(Conn {
            id,
            ip,
            until,
            timed,
        });
        let entry = self.table.get_mut(&ip);
        let entry = entry.expect("the free nodes are keys of the table");
        entry.contacted = now;
        let addr = addr(ip, entry.port);
        Some(Dial::Listen { id, addr, until })
    }

    /// The best probe while fewer than 4 run: a due reprobe, then the reachable node asked for
    /// `addr` longest ago while 2 an hour allow, then a DNS seed, then an untried or failed entry
    /// with the newest claimed time while the hour's [`UNTRIED_PER_HOUR`] last. Never an excluded
    /// IP, one a listener holds, or one contacted in the last [`GAP`].
    fn probe(&mut self, now: u64) -> Option<Dial> {
        if self.flight >= 4 {
            return None;
        }
        let hour_ago = now.saturating_sub(HOUR);
        self.untried.retain(|&at| at > hour_ago);
        self.asked.retain(|&at| at > hour_ago);
        self.table
            .retain(|_, entry| entry.state != State::Resting || entry.due > now);
        let (spare, asking) = (self.untried.len() < UNTRIED_PER_HOUR, self.asked.len() < 2);
        let (mut best, mut ask) = (None, None);
        for (ip, entry) in &self.table {
            let held = self.open.iter().any(|conn| conn.ip == *ip);
            if held || entry.contacted.saturating_add(GAP) > now || self.excluded(ip) {
                continue;
            }
            let reachable = matches!(entry.state, State::Reachable { .. });
            let fresh = !entry.failing() && entry.asked.saturating_add(DAY) <= now;
            let askable = reachable && asking && fresh;
            if askable && ask.is_none_or(|old| (entry.asked, *ip) < old) {
                ask = Some((entry.asked, *ip));
            }
            let (rank, by) = match entry.state {
                State::Reachable { .. } if entry.due <= now => (0, entry.due),
                State::Reachable { .. } if askable => (1, entry.asked),
                State::Untried if spare && entry.due <= now => {
                    (2 + u8::from(!entry.seed), u64::MAX - entry.claimed)
                }
                _ => continue,
            };
            if best.is_none_or(|old| (rank, by, *ip) < old) {
                best = Some((rank, by, *ip));
            }
        }
        let (rank, _, ip) = best?;
        let getaddr = ask.is_some_and(|(_, ask)| ask == ip);
        let entry = self.table.get_mut(&ip);
        let entry = entry.expect("the best is a key of the table");
        entry.contacted = now;
        if getaddr {
            entry.asked = now;
        }
        let addr = addr(ip, entry.port);
        self.asked.extend(getaddr.then_some(now));
        self.untried.extend((rank >= 2).then_some(now));
        self.flight += 1;
        Some(Dial::Probe { addr, getaddr })
    }

    /// A probe's end: the remote's handshake, with its `addr` answer if asked, or the [`Fault`].
    pub fn done(&mut self, at: PeerAddr, end: Result<Probe, Fault>, now: u64) {
        self.flight = self.flight.saturating_sub(1);
        let tip = self.tip;
        if let Some(entry) = ipv4(at.to_connect().ip()).and_then(|ip| self.table.get_mut(&ip)) {
            entry.contacted = now;
            match &end {
                Err(fault) => entry.failed(*fault, now),
                Ok(probe) => {
                    entry.reached(probe.start_height.saturating_add(1_000) >= tip, now);
                    (entry.probed, entry.implementation) = (true, probe.implementation);
                }
            }
        }
        let Ok(probe) = end else { return };
        self.me
            .extend(probe.addr_recv.and_then(|me| ipv4(me.to_connect().ip())));
        self.me.drain(..self.me.len().saturating_sub(2));
        let found = probe.addrs.into_iter();
        let found = found.map(|(claimed, at)| (u64::from(claimed).saturating_mul(1_000), at));
        self.add(found, false, now);
    }

    /// The listener connections to close now, gone from the sample: past their age, to a newly
    /// excluded IP, or all while the daily budget is spent.
    pub fn close(&mut self, now: u64) -> Vec<u64> {
        let gone = |conn: &&Conn| self.paused || conn.until <= now || self.excluded(&conn.ip);
        let ids: Vec<u64> = self.open.iter().filter(gone).map(|conn| conn.id).collect();
        ids.iter().for_each(|&id| self.closed(id, Ok(()), now));
        ids
    }

    /// A listener connection's end, which counts as a probe unless it failed. However it ended,
    /// its IP then rests 6 h from the sample, so the listener dials an IP at most once in 6 h: a
    /// nearly full remote that turned it away may let a probe in minutes later, and be full again
    /// by the listener's next dial.
    pub fn closed(&mut self, id: u64, end: Result<(), Fault>, now: u64) {
        let Some(i) = self.open.iter().position(|conn| conn.id == id) else {
            return;
        };
        let ip = self.open.swap_remove(i).ip;
        let Some(entry) = self.table.get_mut(&ip) else {
            return;
        };
        (entry.contacted, entry.rest) = (now, now.saturating_add(REPROBE));
        match (end, entry.state) {
            (Err(fault), _) => entry.failed(fault, now),
            (Ok(()), State::Reachable { current, .. }) => entry.reached(current, now),
            (Ok(()), _) => {}
        }
    }

    /// The UTC day [`budget`](Self::budget) counts and the bytes in and out at its start, which
    /// the next crawl takes up ([`resume_budget`](Self::resume_budget)).
    pub fn budget_day(&self) -> (u64, [u64; 2]) {
        (self.day, self.base)
    }

    /// Counts the budget from a day an earlier crawl started ([`budget_day`](Self::budget_day)):
    /// turning crawling off and on the same day gives no new budget.
    pub fn resume_budget(&mut self, (day, base): (u64, [u64; 2])) {
        (self.day, self.base) = (day, base);
    }

    /// Counts `total`, Zeal's P2P bytes in and out so far, against the [`DAILY`] budget from 00:00
    /// UTC, or from the crawl's start on its first day, and gives the day's bytes in and out. While
    /// their sum is spent, it pauses every dial and closes the sample until the next 00:00 UTC.
    pub fn budget(&mut self, total: [u64; 2], now: u64) -> [u64; 2] {
        if now / DAY != self.day {
            (self.day, self.base) = (now / DAY, total);
        }
        let today = [0, 1].map(|i| total[i].saturating_sub(self.base[i]));
        self.paused = today[0].saturating_add(today[1]) >= DAILY;
        today
    }

    /// Block `hash`, which listener connection `id` announced at `now`. A connection times at
    /// most [`TIMED`] distinct hashes in any minute and ignores later ones, staying open, and each
    /// hash once. The 256 newest hashes of the last 10 minutes are kept.
    pub fn announced(&mut self, id: u64, hash: [u8; 32], now: u64) {
        let Some(conn) = self.open.iter_mut().find(|conn| conn.id == id) else {
            return;
        };
        let old = now.saturating_sub(10 * MINUTE);
        self.seen.retain(|(heard, ..)| heard.at > old);
        let seen = self.seen.iter_mut().find(|(heard, ..)| heard.hash == hash);
        if let Some((_, conns, _)) = &seen
            && conns.contains(&id)
        {
            return;
        }
        conn.timed.retain(|&at| at.saturating_add(MINUTE) > now);
        if conn.timed.len() >= TIMED {
            return;
        }
        conn.timed.push_back(now);
        if let Some((heard, conns, _)) = seen {
            let lead = u32::try_from(now.saturating_sub(heard.at)).unwrap_or(u32::MAX);
            heard.lead_ms.get_or_insert(lead);
            conns.push(id);
            return;
        }
        let entry = self.table.get(&conn.ip);
        let (place, implementation) = entry.map_or((None, 3), |e| (e.place, e.implementation));
        let heard = Heard {
            hash,
            at: now,
            place,
            implementation,
            ..Heard::default()
        };
        self.seen.drain(..self.seen.len().saturating_sub(255));
        self.seen.push_back((heard, vec![id], false));
    }

    /// The first sightings 10 s old, each once, timed by the system clock.
    pub fn settled(&mut self, now: u64) -> Vec<Heard> {
        let sampled = u8::try_from(self.open.len()).unwrap_or(u8::MAX);
        let wall = self.wall.unwrap_or(now);
        let due = self.seen.iter_mut();
        let due = due.filter(|(heard, _, sent)| !sent && heard.at.saturating_add(10_000) <= now);
        let settle = |(heard, conns, sent): &mut (Heard, Vec<u64>, bool)| {
            *sent = true;
            let count = u8::try_from(conns.len()).unwrap_or(u8::MAX);
            Heard {
                at: heard.at.saturating_add(wall).saturating_sub(now),
                heard: count,
                sampled,
                ..heard.clone()
            }
        };
        due.map(settle).collect()
    }

    /// The crawl as the map shows it, in cells and counts: the reachable nodes by place, as
    /// current or behind and by implementation; the table's size; the sample's connections, target
    /// and eligible /16s; and `cost`, the P2P thread's.
    pub fn view(&self, now: u64, cost: P2pCost) -> CrawlLayer {
        let (k, eligible, _) = self.pool(None, now);
        let (mut places, mut kinds, mut current, mut behind) = (BTreeMap::new(), [0; 4], 0, 0);
        for entry in self.table.values().filter(|e| e.reachable(now).is_some()) {
            let is_current = entry.reachable(now) == Some(true);
            current += u32::from(is_current);
            behind += u32::from(!is_current);
            kinds[entry.implementation.min(3)] += 1;
            *places.entry(entry.place).or_insert(0) += 1;
        }
        let count = |len: usize| u16::try_from(len).unwrap_or(u16::MAX);
        let reachable = places.into_iter().filter_map(|(at, n)| Some((at?, n)));
        CrawlLayer {
            at: now / 1_000,
            reachable: reachable.collect(),
            known: u32::try_from(self.table.len()).unwrap_or(u32::MAX),
            current,
            behind,
            implementations: kinds,
            sample: [self.open.len(), k, eligible].map(count),
            cost,
            waiting: (now < self.hold.unwrap_or(0)).then_some(CrawlWait::PeerSetsBuilding),
        }
    }
}
#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::hash::{BuildHasherDefault, DefaultHasher};
    use std::net::SocketAddr;

    use launcher_types::map::Country;

    use super::*;

    /// SipHash with zero keys: the same draws in every run.
    type Test = Crawl<BuildHasherDefault<DefaultHasher>>;

    const SECOND: u64 = 1_000;
    /// 01:00 UTC on a day, so its end is 23 h away.
    const T0: u64 = 20_833 * DAY + HOUR;

    fn addr(at: &str) -> PeerAddr {
        let at: SocketAddr = at.parse().expect("a test address");
        PeerAddr::new(at.ip(), at.port()).expect("a usable test address")
    }

    fn ip(at: &str) -> Ipv4Addr {
        at.parse().expect("a test IPv4 address")
    }

    /// The i-th node: 11.(i % 256).(i / 256).1, each in its own /16 below 256.
    fn nth(i: u32) -> PeerAddr {
        let [b, c] = [i % 256, i / 256].map(|byte| u8::try_from(byte).expect("i < 65,536"));
        PeerAddr::new(Ipv4Addr::new(11, b, c, 1).into(), 8233).expect("a usable test address")
    }

    /// A Zebra's handshake at `height`.
    fn reached(height: u32) -> Probe {
        Probe {
            implementation: 0,
            start_height: height,
            addr_recv: None,
            addrs: Vec::new(),
        }
    }

    /// An answer to Zeal's `getaddr` from `addrs`, each claimed at `claimed` (Unix ms).
    fn answer(addrs: &[&str], claimed: u64) -> Probe {
        let claimed = u32::try_from(claimed / SECOND).expect("a 2027 time");
        let addrs = addrs.iter().map(|at| (claimed, Some(addr(at)))).collect();
        Probe {
            addrs,
            ..reached(0)
        }
    }

    fn seed(crawl: &mut Test, addrs: impl IntoIterator<Item = PeerAddr>, now: u64) {
        crawl.add(addrs.into_iter().map(|at| (now, Some(at))), true, now);
    }

    fn keys(crawl: &Test) -> BTreeSet<Ipv4Addr> {
        crawl.table.keys().copied().collect()
    }

    /// Probes each of `addrs` as DNS seeds, one a second from `now`, and answers each as reached
    /// at `height`; returns the time of the last.
    fn reach(crawl: &mut Test, addrs: &[PeerAddr], height: u32, now: u64) -> u64 {
        addrs.iter().for_each(|&at| seed(crawl, [at], now));
        let mut at = now;
        for _ in addrs {
            let Some(Dial::Probe {
                addr,
                getaddr: false,
            }) = crawl.next(at)
            else {
                panic!("a seed is due");
            };
            crawl.done(addr, Ok(reached(height)), at);
            at += SECOND;
        }
        at - SECOND
    }

    /// Marks every entry as asked for `addr` at `now`, so none is asked for a day.
    fn quiet(crawl: &mut Test, now: u64) {
        crawl.table.values_mut().for_each(|entry| entry.asked = now);
    }

    /// A current node on the table, as Zeal probed it at `now`.
    fn probed(crawl: &mut Test, at: PeerAddr, now: u64) {
        let SocketAddr::V4(at) = at.to_connect() else {
            panic!("IPv4")
        };
        let mut entry = Entry {
            probed: true,
            asked: now,
            ..Entry::new(at.port(), false, now)
        };
        entry.reached(true, now);
        crawl.table.insert(*at.ip(), entry);
    }

    /// Opens listener connections, one a second from `now`, until none is due: (id, address,
    /// until).
    fn listen_all(crawl: &mut Test, mut now: u64) -> Vec<(u64, PeerAddr, u64)> {
        let mut open = Vec::new();
        while let Some(Dial::Listen { id, addr, until }) = crawl.next(now) {
            open.push((id, addr, until));
            now += SECOND;
        }
        open
    }

    // Address policy.

    #[test]
    fn an_answer_adds_canonical_ports_and_an_own_node_any_but_the_other_coins() {
        let mut crawl = Test::default();
        let ports = [
            "11.1.0.1:8233",
            "11.2.0.1:18233",
            "11.3.0.1:8033",
            "11.4.0.1:18033",
        ];
        let mut found = answer(&ports, T0);
        let others = [
            "11.5.0.1:16125",
            "11.6.0.1:26125",
            "11.7.0.1:9999",
            "10.0.0.1:8233",
        ];
        found.addrs.extend(answer(&others, T0).addrs);
        found.addrs.push((0, None)); // port 0, as the codec reads it
        seed(&mut crawl, [addr("11.0.0.1:8233")], T0);
        crawl.done(addr("11.0.0.1:8233"), Ok(found), T0);
        assert_eq!(
            keys(&crawl),
            BTreeSet::from(["11.0.0.1", "11.1.0.1", "11.2.0.1"].map(ip))
        );

        let outbound = [(addr("11.7.0.1:9999"), 1), (addr("11.3.0.1:8033"), 3)];
        crawl.own(0, [], outbound, BUILT, T0);
        assert!(keys(&crawl).contains(&ip("11.7.0.1")) && !keys(&crawl).contains(&ip("11.3.0.1")));
        let own = &crawl.table[&ip("11.7.0.1")];
        assert_eq!(
            (own.reachable(T0), own.probed),
            (Some(true), false),
            "reachable, no probe"
        );
        assert_eq!(own.implementation, 1, "Zakura");
    }

    #[test]
    fn own_connected_ips_and_the_last_2_addr_recv_ips_are_neither_added_nor_dialed() {
        let mut crawl = Test::default();
        crawl.own(100_000, [ip("11.1.0.1").into()], [], BUILT, T0);
        let mut first = answer(&["11.1.0.1:8233", "11.9.0.1:8233", "11.2.0.1:8233"], T0);
        first.addr_recv = Some(addr("11.9.0.1:8233"));
        seed(&mut crawl, [addr("11.0.0.1:8233")], T0);
        crawl.done(addr("11.0.0.1:8233"), Ok(first), T0);
        assert_eq!(
            keys(&crawl),
            BTreeSet::from([ip("11.0.0.1"), ip("11.2.0.1")])
        );

        crawl.own(100_000, [ip("11.2.0.1").into()], [], BUILT, T0);
        quiet(&mut crawl, T0);
        assert_eq!(
            crawl.next(T0 + HOUR),
            None,
            "11.2.0.1 is now an own node's peer"
        );

        // Two more remotes name two other addresses: the first one is no longer excluded.
        for me in ["11.8.0.1:8233", "11.7.0.1:8233"] {
            let named = Probe {
                addr_recv: Some(addr(me)),
                ..reached(0)
            };
            crawl.done(addr("11.0.0.1:8233"), Ok(named), T0);
        }
        crawl.done(
            addr("11.0.0.1:8233"),
            Ok(answer(&["11.9.0.1:8233", "11.8.0.1:8233"], T0)),
            T0,
        );
        assert!(keys(&crawl).contains(&ip("11.9.0.1")) && !keys(&crawl).contains(&ip("11.8.0.1")));
    }

    #[test]
    fn one_entry_per_ipv4_address_and_no_ipv6_entry() {
        let mut crawl = Test::default();
        let found = [
            "11.0.0.1:8233",
            "11.0.0.1:18233",
            "[::ffff:11.2.0.1]:8233",
            "[2a00:1::1]:8233",
        ];
        seed(&mut crawl, found.map(addr), T0);
        assert_eq!(
            keys(&crawl),
            BTreeSet::from([ip("11.0.0.1"), ip("11.2.0.1")])
        );
        assert_eq!(crawl.table[&ip("11.0.0.1")].port, 8233, "the first port");
        crawl.own(0, [], [(addr("[2a00:1::2]:8233"), 3)], BUILT, T0);
        assert_eq!(keys(&crawl).len(), 2, "IPv6 dials are cut");
    }

    #[test]
    fn one_answer_adds_at_most_32_new_entries_per_16() {
        let mut crawl = Test::default();
        seed(&mut crawl, [addr("12.0.0.1:8233")], T0);
        let mut many: Vec<String> = (0..40).map(|i| format!("11.1.{i}.1:8233")).collect();
        many.extend((0..5).map(|i| format!("11.2.{i}.1:8233")));
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        crawl.done(addr("12.0.0.1:8233"), Ok(answer(&many, T0)), T0);
        assert_eq!(keys(&crawl).len(), 1 + 32 + 5);
        crawl.done(addr("12.0.0.1:8233"), Ok(answer(&many, T0)), T0);
        assert_eq!(
            keys(&crawl).len(),
            1 + 40 + 5,
            "the next answer adds the rest"
        );
    }

    #[test]
    fn an_entry_claimed_over_3_hours_ago_is_skipped() {
        let mut crawl = Test::default();
        seed(&mut crawl, [addr("11.0.0.1:8233")], T0);
        let now = T0 + DAY;
        let claims = [
            (1, now - 3 * HOUR - SECOND),
            (2, now - 3 * HOUR),
            (3, now + DAY),
        ];
        for (i, claimed) in claims {
            crawl.done(
                addr("11.0.0.1:8233"),
                Ok(answer(&[&format!("11.{i}.0.1:8233")], claimed)),
                now,
            );
        }
        assert_eq!(
            keys(&crawl),
            BTreeSet::from(["11.0.0.1", "11.2.0.1", "11.3.0.1"].map(ip))
        );
        assert_eq!(
            crawl.table[&ip("11.3.0.1")].claimed,
            now,
            "a future claim counts as now"
        );
    }

    /// Zebra and Zakura turn away an IP's connection within 119 s of its last one's accept, by
    /// their clocks; 150 s from the end of the last contact leaves room for a monotonic clock that
    /// runs a few % fast, as WSL2's did (2.9 %).
    #[test]
    fn an_ip_is_contacted_again_150_s_after_its_last_contact_ends() {
        let (mut crawl, gap) = (Test::default(), 150 * SECOND);
        let at = reach(&mut crawl, &[nth(1)], 0, T0);
        assert_eq!(crawl.next(at + gap - 1), None);
        let Some(Dial::Listen { id, .. }) = crawl.next(at + gap) else {
            panic!("a listener")
        };
        assert_eq!(
            crawl.next(at + gap + HOUR - 1),
            None,
            "a listener holds the IP"
        );
        crawl.closed(id, Ok(()), at + HOUR);
        assert_eq!(crawl.next(at + HOUR + gap - 1), None);
        let getaddr = Dial::Probe {
            addr: nth(1),
            getaddr: true,
        };
        assert_eq!(crawl.next(at + HOUR + gap), Some(getaddr));
    }

    // Schedule.

    #[test]
    fn a_reachable_node_is_probed_again_6_hours_after_its_last_handshake() {
        let mut crawl = Test::default();
        crawl.own(100_000, [], [], BUILT, T0);
        let at = reach(&mut crawl, &[nth(1)], 0, T0);
        quiet(&mut crawl, at);
        assert_eq!(
            crawl.table[&ip("11.1.0.1")].reachable(at),
            Some(false),
            "behind"
        );
        assert_eq!(crawl.next(at + REPROBE - 1), None);
        let reprobe = Dial::Probe {
            addr: nth(1),
            getaddr: false,
        };
        assert_eq!(crawl.next(at + REPROBE), Some(reprobe));
    }

    #[test]
    fn an_open_listener_connection_counts_as_a_fresh_probe() {
        let mut crawl = Test::default();
        let at = reach(&mut crawl, &[nth(1)], 0, T0);
        quiet(&mut crawl, at);
        let Some(Dial::Listen { until, .. }) = crawl.next(at + GAP) else {
            panic!("a listener")
        };
        assert!(until - at > HOUR);
        assert_eq!(
            crawl.next(until - 1),
            None,
            "no probe while a listener holds it"
        );
        assert_eq!(crawl.close(until).len(), 1);
        let node = &crawl.table[&ip("11.1.0.1")];
        assert_eq!(
            (node.reachable(until + 2 * REPROBE - 1), node.due),
            (Some(true), until + REPROBE)
        );
        assert_eq!(crawl.next(until + REPROBE - 1), None);
        assert!(
            crawl.next(until + REPROBE).is_some(),
            "probed or listened to again"
        );
    }

    #[test]
    fn a_node_stays_reachable_for_12_hours() {
        let mut crawl = Test::default();
        let at = reach(&mut crawl, &[nth(1)], 0, T0);
        let view = |now| crawl.view(now, P2pCost::default());
        assert_eq!(
            (
                view(at + 12 * HOUR - 1).current,
                view(at + 12 * HOUR - 1).known
            ),
            (1, 1)
        );
        assert_eq!(
            (view(at + 12 * HOUR).current, view(at + 12 * HOUR).known),
            (0, 1)
        );
    }

    #[test]
    fn three_failed_dials_in_a_row_rest_an_ip_for_a_day() {
        let mut crawl = Test::default();
        seed(&mut crawl, [nth(1)], T0);
        let mut now = T0;
        for wait in [HOUR, 6 * HOUR] {
            assert!(matches!(crawl.next(now), Some(Dial::Probe { .. })));
            crawl.done(nth(1), Err(Fault::Failed), now);
            assert_eq!(crawl.next(now + wait - 1), None);
            now += wait;
        }
        assert!(matches!(crawl.next(now), Some(Dial::Probe { .. })));
        crawl.done(nth(1), Err(Fault::Failed), now);
        seed(&mut crawl, [nth(1)], now + DAY - 1);
        assert_eq!(
            crawl.next(now + DAY - 1),
            None,
            "resting, and not added again"
        );
        assert_eq!(crawl.next(now + DAY), None, "dropped");
        assert!(keys(&crawl).is_empty());
        seed(&mut crawl, [nth(1)], now + DAY);
        assert!(crawl.next(now + DAY + SECOND).is_some(), "added again");

        crawl.done(nth(1), Err(Fault::Misbehaved), now + DAY + SECOND);
        let entry = &crawl.table[&ip("11.1.0.1")];
        assert_eq!(
            (entry.state, entry.due),
            (State::Resting, now + 2 * DAY + SECOND),
            "at once"
        );
    }

    /// A misbehaving remote rests its day even when an own node then connects out to it: before,
    /// the own node's connection wiped its failures and Zeal dialled it again within hours.
    #[test]
    fn an_own_nodes_connection_does_not_end_a_rest() {
        let mut crawl = Test::default();
        seed(&mut crawl, [nth(1)], T0);
        assert!(matches!(crawl.next(T0), Some(Dial::Probe { .. })));
        crawl.done(nth(1), Err(Fault::Misbehaved), T0);
        crawl.own(0, [], [(nth(1), 0)], BUILT, T0 + MINUTE);
        let entry = &crawl.table[&ip("11.1.0.1")];
        assert_eq!((entry.state, entry.due), (State::Resting, T0 + DAY));
    }

    /// A remote that turned Zeal away before its first byte (its inbound slots full, or this IP
    /// within its 119 s) is tried again after 10 and 30 minutes, then 1, 3 and 6 hours; the 6th
    /// in a row rests it a day. A listener connection turned away is probed again 10 minutes later.
    #[test]
    fn a_busy_remote_is_tried_again_within_minutes_then_less_often_then_rests_a_day() {
        let mut crawl = Test::default();
        seed(&mut crawl, [nth(1)], T0);
        let mut now = T0;
        for wait in [10 * MINUTE, 30 * MINUTE, HOUR, 3 * HOUR, 6 * HOUR] {
            assert!(matches!(crawl.next(now), Some(Dial::Probe { .. })));
            crawl.done(nth(1), Err(Fault::Busy), now);
            assert_eq!(crawl.next(now + wait - 1), None);
            now += wait;
        }
        assert!(matches!(crawl.next(now), Some(Dial::Probe { .. })));
        crawl.done(nth(1), Err(Fault::Busy), now);
        let entry = &crawl.table[&ip("11.1.0.1")];
        assert_eq!((entry.state, entry.due), (State::Resting, now + DAY));

        let mut crawl = Test::default();
        let at = reach(&mut crawl, &[nth(2)], 0, T0);
        quiet(&mut crawl, at);
        let Some(Dial::Listen { id, .. }) = crawl.next(at + HOUR) else {
            panic!("a listener")
        };
        crawl.closed(id, Err(Fault::Busy), at + HOUR);
        assert_eq!(crawl.next(at + HOUR + 10 * MINUTE - 1), None);
        let reprobe = Dial::Probe {
            addr: nth(2),
            getaddr: false,
        };
        assert_eq!(crawl.next(at + HOUR + 10 * MINUTE), Some(reprobe));
    }

    /// A node whose listener dials are turned away while its probes get in, as a nearly full
    /// remote's can be, gets at most 6 dials over the 10.7 h of [`BUSY`], as an always busy one
    /// does: a listener connection's end rests its IP 6 h from the sample however it ended, so here
    /// a listener dial and the busy retry 10 minutes later, twice, whose connection is not kept.
    #[test]
    fn listener_dials_turned_away_between_probes_that_get_in_are_bounded() {
        let mut crawl = Test::default();
        let at = reach(&mut crawl, &[nth(1)], 0, T0);
        quiet(&mut crawl, at);
        let start = at + GAP;
        let mut dials = Vec::new();
        for now in (start..start + BUSY.iter().sum::<u64>()).step_by(1_000) {
            match crawl.next(now) {
                Some(Dial::Listen { id, .. }) => crawl.closed(id, Err(Fault::Busy), now),
                Some(Dial::Probe { addr, .. }) => {
                    crawl.done(addr, Ok(reached(0)), now);
                    assert_eq!(crawl.adopt(addr, now), None, "resting from the sample");
                }
                None => continue,
            }
            dials.push((now - start) / MINUTE);
        }
        assert_eq!(dials, [0, 10, 360, 370], "minutes from the first");
    }

    /// Dials `faults` in turn to one seed, each as soon as it is due: the wait after each.
    fn waits(faults: &[Fault]) -> Vec<u64> {
        let (mut crawl, mut now) = (Test::default(), T0);
        seed(&mut crawl, [nth(1)], T0);
        let mut waits = Vec::new();
        for &fault in faults {
            assert!(matches!(crawl.next(now), Some(Dial::Probe { .. })));
            crawl.done(nth(1), Err(fault), now);
            let entry = &crawl.table[&ip("11.1.0.1")];
            assert_eq!(entry.state, State::Untried, "not resting");
            waits.push(entry.due - now);
            now = entry.due;
        }
        waits
    }

    /// Busy dials and the other failed ones count apart, so neither moves the other's schedule:
    /// a failed dial after 2 busy ones is the first failed one, and a busy dial after a failed one
    /// the first busy one.
    #[test]
    fn busy_and_failed_dials_each_keep_their_own_schedule() {
        let (busy, failed) = (Fault::Busy, Fault::Failed);
        assert_eq!(
            waits(&[busy, busy, failed, busy]),
            [10 * MINUTE, 30 * MINUTE, HOUR, HOUR]
        );
        assert_eq!(
            waits(&[failed, busy, failed, busy]),
            [HOUR, 10 * MINUTE, 6 * HOUR, 30 * MINUTE]
        );
        let mut many = vec![busy; 5];
        many.extend([failed, failed]);
        assert_eq!(
            waits(&many),
            [10, 30, 60, 180, 360, 60, 360].map(|m| m * MINUTE),
            "5 busy dials, then 2 failed ones, rest nothing yet"
        );
    }

    /// The first pass waits until each own node lists 25 outbound peers, or 30 minutes after the
    /// own nodes were first seen; an own node that builds its set again later holds nothing.
    #[test]
    fn the_first_pass_waits_for_the_own_nodes_peer_sets_or_30_minutes() {
        let mut crawl = Test::default();
        seed(&mut crawl, [nth(1)], T0);
        crawl.own(0, [], [], 0, T0);
        crawl.own(0, [], [], BUILT - 1, T0 + MINUTE);
        assert_eq!(crawl.next(T0 + 30 * MINUTE - 1), None);
        assert!(crawl.next(T0 + 30 * MINUTE).is_some(), "30 minutes at most");

        let mut crawl = Test::default();
        seed(&mut crawl, [nth(1), nth(2)], T0);
        crawl.own(0, [], [], BUILT - 1, T0);
        assert_eq!(crawl.next(T0 + MINUTE), None);
        crawl.own(0, [], [], BUILT, T0 + 2 * MINUTE);
        assert!(crawl.next(T0 + 2 * MINUTE).is_some(), "each lists 25");
        crawl.own(0, [], [], 0, T0 + 3 * MINUTE);
        assert!(crawl.next(T0 + 3 * MINUTE).is_some(), "the first pass only");
    }

    #[test]
    fn at_most_300_dials_an_hour_go_to_untried_or_failed_entries() {
        let mut crawl = Test::default();
        seed(&mut crawl, (0..400).map(nth), T0);
        let mut dials = Vec::new();
        for now in (T0..T0 + HOUR + 10 * SECOND).step_by(1_000) {
            if let Some(Dial::Probe { addr, .. }) = crawl.next(now) {
                crawl.done(addr, Err(Fault::Failed), now);
                dials.push(now);
            }
        }
        assert_eq!(dials.iter().filter(|&&at| at < T0 + HOUR).count(), 300);
        assert_eq!(
            dials[300],
            T0 + HOUR,
            "the first dial's slot frees an hour later"
        );
    }

    #[test]
    fn reprobes_come_before_seeds_and_seeds_before_the_newest_gossip() {
        let mut crawl = Test::default();
        crawl.own(100_000, [], [], BUILT, T0);
        let at = reach(&mut crawl, &[nth(9)], 0, T0);
        quiet(&mut crawl, at);
        let now = at + REPROBE;
        crawl.add(
            [(now - 2 * HOUR, Some(nth(1))), (now - HOUR, Some(nth(2)))],
            false,
            now,
        );
        seed(&mut crawl, [nth(3)], now);
        let order: Vec<PeerAddr> = (0..4)
            .filter_map(|i| match crawl.next(now + i * SECOND) {
                Some(Dial::Probe { addr, .. }) => Some(addr),
                _ => None,
            })
            .collect();
        assert_eq!(order, [nth(9), nth(3), nth(2), nth(1)]);
    }

    #[test]
    fn getaddr_goes_to_the_node_asked_longest_ago_twice_an_hour_and_once_a_day_each() {
        let mut crawl = Test::default();
        crawl.own(100_000, [], [], BUILT, T0);
        let nodes: Vec<PeerAddr> = (1..=5).map(nth).collect();
        let start = reach(&mut crawl, &nodes, 0, T0);
        let mut asked: Vec<(u64, PeerAddr)> = Vec::new();
        for now in (start..start + 50 * HOUR).step_by(60_000) {
            while let Some(Dial::Probe { addr, getaddr }) = crawl.next(now) {
                asked.extend(getaddr.then_some((now, addr)));
                crawl.done(addr, Ok(reached(0)), now);
                crawl.last = 0;
            }
        }
        let order: Vec<PeerAddr> = asked.iter().map(|&(_, at)| at).collect();
        assert_eq!(order[..10], [nodes.clone(), nodes.clone()].concat());
        for (i, &(at, _)) in asked.iter().enumerate() {
            let in_hour = asked[i..]
                .iter()
                .take_while(|&&(later, _)| later < at + HOUR)
                .count();
            assert!(in_hour <= 2, "{in_hour} asked in an hour");
        }
        for node in &nodes {
            let times: Vec<u64> = (asked.iter())
                .filter(|(_, at)| at == node)
                .map(|&(t, _)| t)
                .collect();
            assert!(
                times.windows(2).all(|pair| pair[1] - pair[0] >= DAY),
                "{times:?}"
            );
        }
    }

    #[test]
    fn the_scheduler_dials_once_a_second_and_4_at_a_time() {
        let mut crawl = Test::default();
        seed(&mut crawl, (1..=5).map(nth), T0);
        let times = [
            T0,
            T0,
            T0 + SECOND,
            T0 + 2 * SECOND,
            T0 + 3 * SECOND,
            T0 + 4 * SECOND,
        ];
        let dials: Vec<Dial> = times.iter().filter_map(|&now| crawl.next(now)).collect();
        assert_eq!(dials.len(), 4, "once a second, 4 in flight");
        crawl.done(nth(1), Err(Fault::Failed), T0 + 4 * SECOND);
        assert_eq!(
            crawl.next(T0 + 5 * SECOND),
            Some(Dial::Probe {
                addr: nth(5),
                getaddr: false
            })
        );
    }

    #[test]
    fn a_full_table_replaces_the_oldest_untried_entry_never_a_failed_resting_or_reachable_one() {
        let mut crawl = Test::default();
        seed(&mut crawl, [nth(1), nth(3)], T0);
        crawl.done(nth(1), Err(Fault::Misbehaved), T0);
        crawl.done(nth(3), Err(Fault::Failed), T0);
        reach(&mut crawl, &[nth(2)], 0, T0 + SECOND);
        // The resting, failed and reachable entries hold the oldest claims.
        crawl.table.values_mut().for_each(|entry| entry.claimed = 0);
        for i in 0..u32::try_from(MAX_ENTRIES).expect("10,000") - 3 {
            let old = Entry::new(8233, false, T0 - u64::from(i));
            crawl
                .table
                .insert(Ipv4Addr::from_bits(0x0C00_0000 + i), old);
        }
        let new = |crawl: &mut Test, at: &[&str]| crawl.done(nth(2), Ok(answer(at, T0)), T0);
        let kept = |crawl: &Test, at| {
            crawl
                .table
                .get(&ip(at))
                .map(|e| (e.state, e.failures, e.due))
        };
        new(&mut crawl, &["13.0.0.1:8233"]);
        assert!(
            !keys(&crawl).contains(&ip("12.0.39.12")),
            "12.0.0.0 + 9,996, the oldest untried"
        );
        // An answer that names the resting and the failed IPs adds neither again.
        new(
            &mut crawl,
            &["11.1.0.1:8233", "11.3.0.1:8233", "13.0.0.2:8233"],
        );
        assert!(
            !keys(&crawl).contains(&ip("12.0.39.11")),
            "the next oldest untried"
        );
        let resting = (State::Resting, 1, T0 + DAY);
        assert_eq!(kept(&crawl, "11.1.0.1"), Some(resting), "still resting");
        let failed = (State::Untried, 1, T0 + HOUR);
        assert_eq!(kept(&crawl, "11.3.0.1"), Some(failed), "1 failure kept");
        assert_eq!(keys(&crawl).len(), MAX_ENTRIES);

        crawl
            .table
            .values_mut()
            .filter(|entry| entry.state == State::Untried)
            .for_each(|entry| entry.failures = 1);
        new(&mut crawl, &["13.0.0.3:8233"]);
        assert!(
            !keys(&crawl).contains(&ip("13.0.0.3")),
            "no failed entry is evicted"
        );
        crawl
            .table
            .values_mut()
            .for_each(|entry| entry.reached(true, T0));
        new(&mut crawl, &["13.0.0.4:8233"]);
        assert!(
            !keys(&crawl).contains(&ip("13.0.0.4")),
            "no reachable entry is evicted"
        );
        assert_eq!(keys(&crawl).len(), MAX_ENTRIES);
    }

    #[test]
    fn the_daily_budget_pauses_everything_until_00_00_utc() {
        let mut crawl = Test::default();
        let at = reach(&mut crawl, &[nth(1)], 0, T0);
        seed(&mut crawl, [nth(2)], at);
        let today = crawl.budget([4_000, 1_000], at);
        assert_eq!((today, crawl.paused), ([0, 0], false), "day one");
        let Some(Dial::Listen { id, .. }) = crawl.next(at + GAP) else {
            panic!("a listener")
        };
        let today = crawl.budget([4_000 + DAILY - 2, 1_001], at + GAP);
        assert_eq!((today, crawl.paused), ([DAILY - 2, 1], false));
        crawl.budget([4_000 + DAILY - 1, 1_001], at + GAP + SECOND);
        assert!(crawl.paused, "in and out together");
        assert_eq!(crawl.close(at + GAP + SECOND), [id]);
        let midnight = T0 - HOUR + DAY;
        crawl.budget([4_000 + DAILY, 1_001], midnight - 1);
        assert!(crawl.paused);
        assert_eq!(crawl.next(midnight - 1), None, "paused");
        let today = crawl.budget([4_000 + DAILY, 1_001], midnight);
        assert_eq!((today, crawl.paused), ([0, 0], false), "a new day");
        assert!(crawl.next(midnight).is_some(), "resumed");
        let today = crawl.budget([4_500 + DAILY, 1_201], midnight + SECOND);
        assert_eq!(today, [500, 200], "the day's bytes");
    }

    /// A crawl started again the same day, as when crawling is turned off and on, counts
    /// against the day's budget its last one spent instead of a new one (review wave R8).
    #[test]
    fn a_crawl_started_again_the_same_day_keeps_the_spent_budget() {
        let counters = crate::p2p::P2pCounters::default();
        let mut first = Test::default();
        first.resume_budget(counters.budget_day());
        first.budget([4_000, 1_000], T0);
        first.budget([4_000 + DAILY, 1_000], T0 + HOUR);
        assert!(first.paused);
        counters.keep_budget_day(first.budget_day());

        let mut again = Test::default();
        again.resume_budget(counters.budget_day());
        let today = again.budget([4_000 + DAILY, 1_000], T0 + 2 * HOUR);
        assert_eq!((today, again.paused), ([DAILY, 0], true), "still spent");
        let midnight = T0 - HOUR + DAY;
        again.budget([4_000 + DAILY, 1_000], midnight);
        assert!(!again.paused, "until 00:00 UTC");
    }

    // Listener.

    #[test]
    fn the_sample_is_min_8_n_over_8_and_e() {
        for (n, k) in [(1, 1usize), (8, 1), (9, 2), (20, 3), (64, 8), (100, 8)] {
            let mut crawl = Test::default();
            (0..n).for_each(|i| probed(&mut crawl, nth(i), T0));
            assert_eq!(crawl.pool(None, T0 + GAP).0, k, "N = {n}");
        }
        // 100 reachable nodes, but 90 are behind, known from own nodes only, or own nodes' peers.
        let mut crawl = Test::default();
        (0..100).for_each(|i| probed(&mut crawl, nth(i), T0));
        for (ip, entry) in crawl.table.iter_mut().filter(|(ip, _)| ip.octets()[1] < 60) {
            entry.probed = ip.octets()[1] < 30;
            entry.reached(!entry.probed, T0);
        }
        crawl.own(0, (60..90).map(|i| nth(i).to_connect().ip()), [], BUILT, T0);
        let (k, eligible, free) = crawl.pool(None, T0 + GAP);
        assert_eq!((k, eligible, free.len()), (8, 10, 10));
        let view = crawl.view(T0 + GAP, P2pCost::default());
        assert_eq!(
            (view.current, view.behind, view.sample),
            (70, 30, [0, 8, 10])
        );
    }

    #[test]
    fn the_sample_takes_one_node_per_16() {
        let mut crawl = Test::default();
        (0..20u8).for_each(|i| probed(&mut crawl, addr(&format!("11.{}.{i}.1:8233", i % 2)), T0));
        let open = listen_all(&mut crawl, T0 + GAP);
        let groups: BTreeSet<[u8; 2]> = (open.iter())
            .map(|(_, at, _)| {
                ipv4(at.to_connect().ip()).expect("IPv4").octets()[..2]
                    .try_into()
                    .expect("2 B")
            })
            .collect();
        assert_eq!((open.len(), groups.len()), (2, 2), "k = min(8, 3, E = 2)");
    }

    #[test]
    fn each_connection_lasts_60_to_110_minutes_then_its_ip_rests_6_hours() {
        let mut crawl = Test::default();
        (0..64).for_each(|i| probed(&mut crawl, nth(i), T0));
        let start = T0 + GAP;
        let open = listen_all(&mut crawl, start);
        assert_eq!(open.len(), 8);
        let ages: BTreeSet<u64> = (open.iter().zip(0..))
            .map(|(&(.., until), i)| until - start - i * SECOND)
            .collect();
        assert!(
            ages.iter()
                .all(|age| (60 * MINUTE..=110 * MINUTE).contains(age)),
            "{ages:?}"
        );
        assert!(ages.len() > 1, "random ages");

        let (id, at, until) = *open
            .iter()
            .min_by_key(|(.., until)| *until)
            .expect("8 open");
        assert_eq!(crawl.close(until - 1), Vec::<u64>::new());
        assert_eq!(crawl.close(until), [id]);
        let at = ipv4(at.to_connect().ip()).expect("IPv4");
        assert!(!crawl.pool(None, until + REPROBE - 1).2.contains(&at));
        assert!(crawl.pool(None, until + REPROBE).2.contains(&at));
    }

    #[test]
    fn a_connection_to_a_newly_excluded_ip_closes() {
        let mut crawl = Test::default();
        (0..9).for_each(|i| probed(&mut crawl, nth(i), T0));
        let open = listen_all(&mut crawl, T0 + GAP);
        assert_eq!(open.len(), 2);
        let (id, at, _) = open[0];
        crawl.own(0, [at.to_connect().ip()], [], BUILT, T0 + HOUR);
        assert_eq!(crawl.close(T0 + HOUR), [id]);
        let at = ipv4(at.to_connect().ip()).expect("IPv4");
        assert!(!crawl.pool(None, T0 + 2 * HOUR).2.contains(&at));
    }

    /// A probe that gets in keeps its connection as a listener connection, with no dial of its
    /// own, while the sample is short of its target and the node is one the listener could take
    /// but for the 150 s since the probe's own contact: current, and not resting from the sample.
    #[test]
    fn a_probe_that_gets_in_keeps_its_connection_while_the_sample_is_short() {
        let mut crawl = Test::default();
        crawl.own(100_000, [], [], BUILT, T0);
        seed(&mut crawl, [nth(1), nth(2), nth(3)], T0);
        let dials: Vec<Dial> = (0..3).filter_map(|i| crawl.next(T0 + i * SECOND)).collect();
        assert_eq!(dials.len(), 3, "3 probes");
        let now = T0 + 3 * SECOND;
        crawl.done(nth(2), Ok(reached(0)), now);
        assert_eq!(crawl.adopt(nth(2), now), None, "behind");
        crawl.done(nth(1), Ok(reached(100_000)), now);
        let (id, until) = crawl.adopt(nth(1), now).expect("kept");
        assert!((60 * MINUTE..=110 * MINUTE).contains(&(until - now)));
        let view = crawl.view(now, P2pCost::default());
        assert_eq!(view.sample, [1, 1, 1], "N = 2 reachable nodes, so k = 1");
        crawl.done(nth(3), Ok(reached(100_000)), now);
        assert_eq!(crawl.adopt(nth(3), now), None, "the sample is full");

        assert_eq!(crawl.close(until), [id]);
        crawl.done(nth(1), Ok(reached(100_000)), until + REPROBE - 1);
        let rested = crawl.adopt(nth(1), until + REPROBE - 1);
        assert_eq!(rested, None, "resting 6 h from the sample");
        crawl.done(nth(1), Ok(reached(100_000)), until + REPROBE);
        assert!(crawl.adopt(nth(1), until + REPROBE).is_some());
    }

    /// A probe that gets in after the daily budget paused the crawl keeps no connection: the
    /// pause closes the sample, so the node would only rest 6 h from it.
    #[test]
    fn a_probe_that_gets_in_while_paused_keeps_no_connection() {
        let mut crawl = Test::default();
        crawl.own(100_000, [], [], BUILT, T0);
        seed(&mut crawl, [nth(1)], T0);
        crawl.budget([0, 0], T0);
        assert!(crawl.next(T0).is_some(), "a probe");
        let now = T0 + SECOND;
        crawl.budget([DAILY, 0], now);
        assert!(crawl.paused);
        crawl.done(nth(1), Ok(reached(100_000)), now);
        assert_eq!(crawl.adopt(nth(1), now), None, "paused");
        assert!(crawl.open.is_empty());
    }

    // First sightings.

    /// A test place for each /16.
    fn place(ip: IpAddr) -> Option<Place> {
        let ip = ipv4(ip)?;
        Some(Place {
            cell: u16::from(ip.octets()[1]),
            country: Country(*b"DE"),
        })
    }

    /// 64 current nodes, Zakura below 11.32/16, each placed by its /16, and 8 listener
    /// connections to them from `start`.
    fn sampled(start: u64) -> (Test, Vec<(u64, PeerAddr, u64)>) {
        let mut crawl = Test::default();
        (0..64).for_each(|i| probed(&mut crawl, nth(i), T0));
        let zakura = crawl.table.iter_mut().filter(|(ip, _)| ip.octets()[1] < 32);
        zakura.for_each(|(_, entry)| entry.implementation = 1);
        crawl.locate(true, place);
        let open = listen_all(&mut crawl, start);
        (crawl, open)
    }

    #[test]
    fn a_first_sighting_settles_10_s_later_with_its_place_and_lead() {
        let now = T0 + HOUR;
        let (mut crawl, open) = sampled(T0 + GAP);
        let [(a, at_a, _), (b, ..)] = [open[0], open[1]];
        crawl.announced(a, [7; 32], now);
        crawl.announced(b, [7; 32], now + 250);
        assert_eq!(crawl.settled(now + 10 * SECOND - 1), []);
        let first = place(at_a.to_connect().ip()).expect("placed");
        let heard = Heard {
            hash: [7; 32],
            at: now,
            place: Some(first),
            implementation: if first.cell < 32 { 1 } else { 0 },
            lead_ms: Some(250),
            heard: 2,
            sampled: 8,
        };
        assert_eq!(crawl.settled(now + 10 * SECOND), [heard]);
        assert_eq!(crawl.settled(now + 10 * SECOND + 1), [], "once");
    }

    /// With the schedule's clock an hour ahead of the system's, as after a step back of the
    /// system clock, answers' claims are set against the system clock, and a first sighting is
    /// timed in it.
    #[test]
    fn claims_and_sightings_follow_the_system_clock() {
        let (now, wall) = (T0 + 2 * HOUR, T0 + HOUR);
        let (mut crawl, open) = sampled(T0 + GAP);
        crawl.wall = Some(wall);
        let at = nth(0);
        crawl.done(at, Ok(answer(&["12.1.0.1:8233"], wall - 3 * HOUR)), now);
        crawl.done(at, Ok(answer(&["12.2.0.1:8233"], wall - 3 * HOUR - 1)), now);
        assert!(crawl.table.contains_key(&ip("12.1.0.1")));
        assert!(!crawl.table.contains_key(&ip("12.2.0.1")));
        crawl.announced(open[0].0, [7; 32], now);
        crawl.wall = Some(wall + 10 * SECOND);
        let heard = crawl.settled(now + 10 * SECOND);
        assert_eq!(heard.iter().map(|h| h.at).collect::<Vec<_>>(), [wall]);
    }

    #[test]
    fn seven_hashes_in_a_minute_time_6_and_keep_the_connection() {
        let now = T0 + HOUR;
        let (mut crawl, open) = sampled(T0 + GAP);
        let a = open[0].0;
        (0..7u8).for_each(|i| crawl.announced(a, [i; 32], now + u64::from(i) * SECOND));
        assert_eq!(
            crawl.close(now + 7 * SECOND),
            Vec::<u64>::new(),
            "still open"
        );
        crawl.announced(a, [8; 32], now + MINUTE);
        let heard = crawl.settled(now + 2 * MINUTE);
        let hashes: Vec<u8> = heard.iter().map(|heard| heard.hash[0]).collect();
        assert_eq!(
            hashes,
            [0, 1, 2, 3, 4, 5, 8],
            "a minute after the first, the next is timed"
        );
    }

    #[test]
    fn the_257th_hash_drops_the_oldest() {
        let now = T0 + HOUR;
        let (mut crawl, open) = sampled(T0 + GAP);
        for i in 0..257u64 {
            let hash = [i.to_le_bytes(), [0; 8], [0; 8], [0; 8]]
                .concat()
                .try_into()
                .expect("32 B");
            let conn = open[usize::try_from(i % 8).expect("below 8")].0;
            crawl.announced(conn, hash, now + i / 48 * MINUTE + i);
        }
        let heard = crawl.settled(now + 6 * MINUTE);
        assert_eq!(heard.len(), 256);
        assert_eq!(heard[0].hash[..2], [1, 0], "hash 0 dropped");
    }

    #[test]
    fn a_repeated_hash_is_ignored_and_not_timed() {
        let now = T0 + HOUR;
        let (mut crawl, open) = sampled(T0 + GAP);
        let [a, b] = [open[0].0, open[1].0];
        crawl.announced(a, [0; 32], now);
        crawl.announced(a, [0; 32], now + SECOND);
        (1..6u8).for_each(|i| crawl.announced(a, [i; 32], now + 2 * SECOND));
        crawl.announced(b, [0; 32], now + 3 * SECOND);
        let heard = crawl.settled(now + MINUTE);
        assert_eq!(heard.len(), 6);
        assert_eq!((heard[0].heard, heard[0].lead_ms), (2, Some(3_000)));
    }

    #[test]
    fn debug_prints_counts_and_no_address() {
        let (mut crawl, open) = sampled(T0 + GAP);
        crawl.announced(open[0].0, [0; 32], T0 + HOUR);
        crawl.own(
            0,
            [ip("11.200.0.1").into()],
            [(addr("11.201.0.1:8233"), 3)],
            BUILT,
            T0,
        );
        let shown = format!("{crawl:?} {crawl:#?}");
        assert_eq!(shown, ["Crawl { known: 65, open: 8 }"; 2].join(" "));
        let dial = crawl.next(T0 + DAY).expect("a reprobe");
        let reached = answer(&["11.1.0.1:8233"], T0);
        assert!(
            !format!("{dial:?} {reached:?}").contains("11."),
            "{dial:?} {reached:?}"
        );
    }
}
