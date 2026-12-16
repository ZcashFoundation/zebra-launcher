//! PeerWatch (docs/PEERS.md): one task asks each Running node for its connected peers
//! (`getpeerinfo`) every `every`, once a minute in the app, through the run's shared
//! [`RpcClient`], which counts the call on the node's counter. It keeps each node's latest list,
//! checked and sorted by address, counts the run's joins and departures in each direction, and
//! publishes a [`PeerSample`] per node. `get_node_peers` answers from the list, and `get_peers`
//! compares a network's lists or books ([`report`]): neither waits on a node, and only a book
//! report starts the book fetches that are due.
//!
//! The task sleeps until the earliest poll due, and wakes when the registry's list or a node's
//! phase changes. A node's first poll comes a share of `every` after it turns Running, from a
//! hash of its id, and each later one `every` after the last; at most one call per node is in
//! flight. Peer addresses and agents stay in this task's memory and never reach a log: errors are
//! logged by kind, and the task runs under [`panics::catch_expected`], so no panic message is
//! logged either. After a panic a new actor starts, `every` later, as the herd's does, and the
//! restart is added to Zeal's restart counter, which raises ZEAL ERROR.
//!
//! A book report fetches each of its network's address books that is [`BOOK_EVERY`] old, one
//! at a time, and answers at once ([`book`]). Books stay in this task's memory, never in a
//! sample, and go [`BOOK_KEEP`] after a view last asked for them.
//! With a GeoIP table, a blocking job places each new list and book, and all again when the table
//! changes: 2 bytes per entry, which a report's [`map`] counts. Mainnet's [`OwnNet`] goes to the
//! crawler.

use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    net::{IpAddr, SocketAddr},
    panic::AssertUnwindSafe,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    Network, NodeId, PeerInfo, RpcProblemKind,
    map::Place,
    peers::{
        BOOK_EVERY, BOOK_KEEP, MAX_COMPARED, PeerCounts, PeerSetKind, PeersQuery, PeersReport,
    },
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::Instant,
};

use crate::{
    geo::{GeoTable, GeoView},
    herd::{MemberInput, members_of},
    net::PeerAddr,
    p2p::OwnNet,
    panics,
    registry::{NodeSummary, RegistryHandle},
    rpc::{Bounded, NodeAddress, Peer, RpcClient},
};

mod book;
mod map;
pub(crate) mod report;

use book::Book;

/// How long a caller waits for PeerWatch's answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// Failed polls in a row after which a node's counts are stale and its list is dropped.
const STALE_AFTER: u32 = 3;
/// The longest user agent kept, in bytes: zebrad's own limit.
const MAX_AGENT: usize = 256;
/// A peer whose last ping has waited longer than this, in seconds, counts as stalled. zebrad's
/// heartbeat waits up to 59 s for the pong.
pub const PING_STALLED_SECS: f64 = 10.0;
/// The connection states Zeal knows: zebrad's four, and two of its states' own names.
const STATES: [&str; 6] = [
    "connected",
    "never_connected",
    "failed",
    "connecting",
    "responded",
    "attempt_pending",
];

/// A Running node's peers in counts only, as of its last good poll: what PeerWatch publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerSample {
    /// The node's registry serial, which tells apart a node removed and added again.
    pub serial: u64,
    /// The run the counts are of ([`launcher_types::Status::run`]).
    pub run: u64,
    /// When the last good list came.
    pub at: SystemTime,
    /// The list's inbound peers.
    pub inbound: u16,
    /// The list's outbound peers.
    pub outbound: u16,
    /// The list's outbound peers in their largest group, an IPv4 /16 or an IPv6 /32, for the
    /// CONCENTRATED alert (docs/ALERTS.md).
    pub out_top_group: u16,
    /// This run's peers that joined, in a list and not in the one before, and that left, in a
    /// list and not in the next: `[joined in, joined out, left in, left out]`, as
    /// [`launcher_types::history::Row::churn`] stores them. The run's first list, and the first
    /// after a stale one, count none.
    pub churn: [u32; 4],
    /// The last [`STALE_AFTER`] polls failed: the counts are old, and the list is dropped.
    pub stale: bool,
    /// The last good list in numbers, which the website may serve.
    pub counts: PeerCounts,
    /// The p50 and p90 of the last good list's ping times, in ms; `None` when no peer has one.
    pub rtt_ms: Option<[u16; 2]>,
    /// The last good list's peers whose ping has waited over [`PING_STALLED_SECS`].
    pub ping_stalled: u16,
}

/// Every Running node's sample.
pub type Samples = Arc<BTreeMap<NodeId, PeerSample>>;

/// What PeerWatch is asked.
enum PeersCmd {
    /// The node's latest list, or once it is stale the last poll's failure.
    NodePeers(NodeId, oneshot::Sender<Answer>),
    /// The query's network compared ([`report::report`]).
    Report(PeersQuery, oneshot::Sender<PeersReport>),
}

type Answer = Result<Option<Vec<PeerInfo>>, RpcProblemKind>;

/// Why PeerWatch gives no list.
#[derive(Debug, thiserror::Error)]
pub enum PeersError {
    /// PeerWatch did not answer in time.
    #[error("the peer watch did not answer within 5 s")]
    NoAnswer,
    /// The node's last [`STALE_AFTER`] polls failed, the newest of them this way.
    #[error("getpeerinfo failed 3 times in a row ({0:?})")]
    Failing(RpcProblemKind),
}

/// PeerWatch's samples and commands. Cheap to clone; the task stops when every receiver of the
/// samples is gone.
#[derive(Clone, Debug)]
pub struct PeerWatchHandle {
    /// Every Running node's sample, following its changes.
    pub samples: watch::Receiver<Samples>,
    /// The Running Mainnet nodes, as the crawler follows them.
    pub own: watch::Receiver<Arc<OwnNet>>,
    cmds: mpsc::Sender<PeersCmd>,
}

impl PeerWatchHandle {
    /// `node`'s latest list of connected peers, sorted by address, without asking the node:
    /// `None` while it is not Running and before its run's first good poll, and
    /// [`PeersError::Failing`] once it is stale.
    pub async fn node_peers(&self, node: &NodeId) -> Result<Option<Vec<PeerInfo>>, PeersError> {
        let answer = self.ask(|reply| PeersCmd::NodePeers(node.clone(), reply));
        answer.await?.map_err(PeersError::Failing)
    }

    /// The connected sets or address books of `query.network`'s first 8 Running nodes compared
    /// by IP, from what PeerWatch holds; a book report starts the fetches that are due.
    pub async fn report(&self, query: PeersQuery) -> Result<PeersReport, PeersError> {
        self.ask(|reply| PeersCmd::Report(query, reply)).await
    }

    /// Sends the command `cmd` builds and waits up to [`ANSWER_WITHIN`] for its answer.
    async fn ask<T>(
        &self,
        cmd: impl FnOnce(oneshot::Sender<T>) -> PeersCmd,
    ) -> Result<T, PeersError> {
        let (reply, answer) = oneshot::channel();
        let ask = async {
            self.cmds.send(cmd(reply)).await.ok()?;
            answer.await.ok()
        };
        let answered = tokio::time::timeout(ANSWER_WITHIN, ask).await;
        answered.ok().flatten().ok_or(PeersError::NoAnswer)
    }
}

/// Starts PeerWatch, inside a Tokio runtime, over the registry's nodes: it asks each Running node
/// every `every` (`PEERS_EVERY` in the app) and places their peers with `geo`'s table. Each
/// restart after a panic is added to `restarts`, Zeal's count.
pub fn spawn(
    registry: &RegistryHandle,
    every: Duration,
    geo: watch::Receiver<GeoView>,
    restarts: Arc<AtomicU64>,
) -> PeerWatchHandle {
    let (out, samples) = watch::channel(Samples::default());
    let (own_out, own) = watch::channel(Arc::default());
    let (cmds, rx) = mpsc::channel(16);
    let (members, phases) = (members_of(registry), registry.watch_summaries());
    let outs = (out, own_out);
    tokio::spawn(supervise(members, phases, geo, every, outs, rx, restarts));
    PeerWatchHandle { samples, own, cmds }
}

/// Runs the actor, and a new one `every` after a panic, so a panic at each poll does not spin.
async fn supervise(
    members: watch::Receiver<Vec<MemberInput>>,
    phases: watch::Receiver<Vec<NodeSummary>>,
    geo: watch::Receiver<GeoView>,
    every: Duration,
    (out, own): (watch::Sender<Samples>, watch::Sender<Arc<OwnNet>>),
    mut cmds: mpsc::Receiver<PeersCmd>,
    restarts: Arc<AtomicU64>,
) {
    loop {
        let actor = Actor {
            members: members.clone(),
            phases: phases.clone(),
            geo: geo.clone(),
            every,
            out: &out,
            own: &own,
            cmds: &mut cmds,
            nodes: BTreeMap::new(),
            busy: BTreeSet::new(),
            calls: JoinSet::new(),
            books: JoinSet::new(),
            placing: JoinSet::new(),
            book_for: Vec::new(),
        };
        if expected(actor.run()).await.is_some() {
            return;
        }
        restarts.fetch_add(1, Ordering::Relaxed);
        tracing::error!("the peer watch panicked; it starts again");
        tokio::select! {
            () = tokio::time::sleep(every) => {}
            () = out.closed() => return,
        }
    }
}

/// A poll's or a book fetch's answer for the node's `(serial, run)`: `None` if it panicked. A
/// failure carries its kind only, since an error's text can quote the answer.
struct Polled<T = Result<Bounded<Peer, 1_000>, RpcProblemKind>> {
    node: NodeId,
    run: (u64, u64),
    answer: Option<T>,
}

/// A `getnodeaddresses` answer, or its failure's kind.
type BookAnswer = Result<Bounded<NodeAddress, 5_001>, RpcProblemKind>;

/// A placing job's table, and each node's list (0) or book (1) with its IPs and their pairs.
type Placing = (Arc<GeoTable>, Vec<(NodeId, usize, Vec<IpAddr>, Vec<u16>)>);

struct Actor<'a> {
    members: watch::Receiver<Vec<MemberInput>>,
    /// Changes when the list or a node's phase does.
    phases: watch::Receiver<Vec<NodeSummary>>,
    geo: watch::Receiver<GeoView>,
    /// How often each Running node is asked for its peers.
    every: Duration,
    out: &'a watch::Sender<Samples>,
    own: &'a watch::Sender<Arc<OwnNet>>,
    cmds: &'a mut mpsc::Receiver<PeersCmd>,
    /// Each Running node's client, when its next poll is due, and its run's peers.
    nodes: BTreeMap<NodeId, (RpcClient, Instant, RunPeers)>,
    /// The nodes with a call in flight, whichever run it is of.
    busy: BTreeSet<NodeId>,
    calls: JoinSet<Polled>,
    /// The book fetch in flight, one at most.
    books: JoinSet<Polled<BookAnswer>>,
    /// The placing job in flight, one at most.
    placing: JoinSet<Placing>,
    /// The nodes the latest book report compared: the only ones a fetch starts for.
    book_for: Vec<NodeId>,
}

impl Actor<'_> {
    async fn run(mut self) {
        loop {
            self.reconcile();
            self.publish();
            self.place();
            let due = self.due();
            tokio::select! {
                changed = self.members.changed() => if changed.is_err() { return },
                changed = self.phases.changed() => if changed.is_err() { return },
                Some(polled) = self.calls.join_next() => self.take(
                    polled.expect("a poll catches its panics, and the set aborts none while it lives"),
                ),
                Some(fetched) = self.books.join_next() => {
                    self.take_book(
                        fetched.expect("a fetch catches its panics, and the set aborts none while it lives"),
                    );
                    self.fetch_book();
                }
                () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    self.poll_due();
                }
                Ok(()) = self.geo.changed() => {}
                Some(placed) = self.placing.join_next() => self.placed(
                    placed.expect("a job catches its panics, and the set aborts none while it lives"),
                ),
                Some(cmd) = self.cmds.recv() => self.answer(cmd),
                () = self.out.closed() => return,
            }
        }
    }

    /// Follows each member's run: a Running node with a client is watched, first polled a share
    /// of `every` from now, and a new run starts over. A node that stopped or left loses its
    /// list, and no departures are counted.
    fn reconcile(&mut self) {
        let members = self.members.borrow();
        let mut running = BTreeSet::new();
        for member in members.iter().filter(|member| member.runs()) {
            let Some(client) = member.rpc.borrow().clone() else {
                continue;
            };
            let (serial, run) = (member.serial, member.status.borrow().run);
            let first = Instant::now() + first_poll(&member.id, self.every);
            let (current, next, peers) = self
                .nodes
                .entry(member.id.clone())
                .or_insert_with(|| (client.clone(), first, RunPeers::new(serial, run)));
            if peers.follow(serial, run) {
                *next = first;
            }
            peers.network = member.network();
            *current = client;
            running.insert(member.id.clone());
        }
        drop(members);
        let now = Instant::now();
        self.nodes.retain(|id, (_, _, peers)| {
            peers.keep_book(now);
            running.contains(id)
        });
    }

    /// When the next poll is due: `None` while no node without a call in flight is watched.
    fn due(&self) -> Option<Instant> {
        let idle = self.nodes.iter().filter(|(id, _)| !self.busy.contains(*id));
        idle.map(|(_, (_, next, _))| *next).min()
    }

    /// Polls each node that is due and has no call in flight.
    fn poll_due(&mut self) {
        let now = Instant::now();
        for (node, (client, next, peers)) in &mut self.nodes {
            if *next > now || !self.busy.insert(node.clone()) {
                continue;
            }
            *next = now + self.every;
            let (node, client, run) = (node.clone(), client.clone(), (peers.serial, peers.run));
            self.calls.spawn(async move {
                let answer = expected(client.get_peer_info()).await;
                let answer = answer.map(|answer| answer.map_err(|err| err.kind()));
                Polled { node, run, answer }
            });
        }
    }

    /// Takes a poll's answer if it is of the node's current run. Its checks and diff run under
    /// [`panics::catch_expected`], so a panic fails that poll alone.
    fn take(&mut self, Polled { node, run, answer }: Polled) {
        self.busy.remove(&node);
        let Some((_, _, peers)) = self.nodes.get_mut(&node) else {
            return;
        };
        if (peers.serial, peers.run) != run {
            return;
        }
        let read = match answer {
            Some(Ok(list)) => panics::catch_expected(AssertUnwindSafe(|| {
                peers.pings = pings(&list.items);
                let (items, dropped) = validate(list.items);
                peers.good(items, SystemTime::now());
                (peers.dropped, peers.truncated) = (dropped, list.truncated);
                dropped
            })),
            Some(Err(kind)) => {
                tracing::debug!(%node, ?kind, "asking a node for its peers failed");
                peers.failed(kind);
                return;
            }
            None => Err(String::new()),
        };
        match read {
            Ok(0) => {}
            Ok(dropped) => tracing::debug!(%node, dropped, "left out peers with no usable address"),
            Err(_) => {
                tracing::warn!(%node, "reading a node's peers panicked");
                peers.failed(RpcProblemKind::Invalid);
            }
        }
    }

    /// Starts the next book fetch the latest book report asked for, unless one is in flight.
    fn fetch_book(&mut self) {
        let now = Instant::now();
        let shown = &self.book_for;
        let due = (self.nodes.iter_mut())
            .find(|(id, (_, _, peers))| shown.contains(id) && peers.wants_book(now));
        let Some((node, (client, _, peers))) = due.filter(|_| self.books.is_empty()) else {
            return;
        };
        peers.book_tried = Some(now);
        let (node, client, run) = (node.clone(), client.clone(), (peers.serial, peers.run));
        let verbose = peers.support.verbose();
        self.books.spawn(async move {
            let answer = expected(client.get_node_addresses(verbose)).await;
            let answer = answer.map(|answer| answer.map_err(|err| err.kind()));
            Polled { node, run, answer }
        });
    }

    /// Takes a book fetch's answer if it is of the node's current run, reading it under
    /// [`panics::catch_expected`].
    fn take_book(&mut self, Polled { node, run, answer }: Polled<BookAnswer>) {
        let Some((_, _, peers)) = self.nodes.get_mut(&node) else {
            return;
        };
        if (peers.serial, peers.run) != run {
            return;
        }
        let (at, mono) = (unix(SystemTime::now()), Instant::now());
        let read = answer.map(|answer| {
            if let Err(kind) = &answer {
                tracing::debug!(%node, ?kind, "asking a node for its address book failed");
            }
            panics::catch_expected(AssertUnwindSafe(|| peers.took_book(answer, at, mono)))
        });
        if !matches!(read, Some(Ok(()))) {
            tracing::warn!(%node, "reading a node's address book panicked");
            peers.book_problem = Some(RpcProblemKind::Invalid);
        }
    }

    /// Answers `cmd` from the members' current runs. A report is built under
    /// [`panics::catch_expected`]; one that panics is not answered.
    fn answer(&mut self, cmd: PeersCmd) {
        self.reconcile();
        // In both, the caller may have stopped waiting.
        match cmd {
            PeersCmd::NodePeers(node, reply) => {
                let peers = self.nodes.get(&node).map(|(_, _, peers)| peers);
                let _ = reply.send(peers.map_or(Ok(None), RunPeers::list));
            }
            PeersCmd::Report(query, reply) => {
                let ids: Vec<NodeId> = (self.members.borrow().iter())
                    .filter(|member| member.runs() && member.network() == query.network)
                    .map(|member| member.id.clone())
                    .take(MAX_COMPARED)
                    .collect();
                if let PeerSetKind::Book { .. } = query.set {
                    let now = Instant::now();
                    for id in &ids {
                        if let Some((_, _, peers)) = self.nodes.get_mut(id) {
                            peers.book_asked = Some(now);
                        }
                    }
                    self.book_for.clone_from(&ids);
                    self.fetch_book();
                }
                let compared: Vec<(NodeId, Option<&RunPeers>)> = (ids.into_iter())
                    .map(|id| {
                        let peers = self.nodes.get(&id).map(|(_, _, peers)| peers);
                        (id, peers)
                    })
                    .collect();
                let (at, now) = (unix(SystemTime::now()), Instant::now());
                let geo = self.geo.borrow().clone();
                let built = AssertUnwindSafe(|| report::report(at, now, query, &compared, &geo));
                match panics::catch_expected(built) {
                    Ok(report) => {
                        let _ = reply.send(report);
                    }
                    Err(_) => tracing::warn!("building a peer report panicked"),
                }
            }
        }
    }

    /// Publishes the watched nodes' samples and Mainnet's own nodes, when either changed.
    fn publish(&self) {
        let samples: BTreeMap<NodeId, PeerSample> = self
            .nodes
            .iter()
            .filter_map(|(id, (_, _, peers))| Some((id.clone(), peers.sample()?)))
            .collect();
        send_new(self.out, samples);
        send_new(self.own, self.own_net());
    }

    /// The Running Mainnet nodes, the one network crawled, as the crawler follows them: their
    /// highest protocol version, `None` until each of them has a list (the crawler waits, as it
    /// knows no peer of the others), and tip, the IPs their lists hold, their outbound peers
    /// with each one's implementation, and the fewest outbound peers one of them lists.
    fn own_net(&self) -> OwnNet {
        let (members, mainnet) = (self.members.borrow(), Network::Mainnet);
        let (mut net, mut listed, mut fewest) = (OwnNet::default(), true, None);
        for member in (members.iter()).filter(|m| m.runs() && m.network() == mainnet) {
            let (details, stats) = (member.details.borrow(), member.stats.borrow());
            let version = details.as_ref().and_then(|d| d.protocol_version);
            let tip = u32::try_from(stats.as_ref().map_or(0, |s| s.height));
            net.version = net.version.max(version);
            net.tip = net.tip.max(tip.unwrap_or(u32::MAX));
            let list = (self.nodes.get(&member.id)).and_then(|(.., run)| run.list.as_ref());
            listed &= list.is_some();
            let outbound = list.map_or(0, |list| list.iter().filter(|(_, p)| !p.inbound).count());
            fewest = Some(fewest.map_or(outbound, |fewest: usize| fewest.min(outbound)));
        }
        (net.version, net.fewest) = (net.version.filter(|_| listed), fewest.unwrap_or(0));
        for (.., run) in (self.nodes.values()).filter(|(.., run)| run.network == mainnet) {
            for (addr, peer) in run.list.iter().flatten() {
                net.connected.push(addr.ip());
                let kind = report::implementation(peer.user_agent.as_deref().unwrap_or(""));
                let out = PeerAddr::new(addr.ip(), addr.port()).filter(|_| !peer.inbound);
                net.outbound.extend(out.map(|out| (out, kind)));
            }
        }
        net
    }

    /// Starts a job on a blocking thread, one at a time, that places each list and book whose
    /// places are not of the GeoIP table in use: a new one, or every one once the table changed.
    fn place(&mut self) {
        let table = self.geo.borrow_and_update().table.clone();
        let Some(table) = table.filter(|_| self.placing.is_empty()) else {
            return;
        };
        let placed = |of: &Placed| (of.table.as_ref()).is_some_and(|of| Arc::ptr_eq(of, &table));
        let mut sets: Vec<_> = (self.nodes.iter())
            .flat_map(|(node, (_, _, peers))| [0, 1].map(|set| (node, set, peers)))
            .filter(|(_, set, peers)| !placed(&peers.places[*set]))
            .map(|(node, set, peers)| (node.clone(), set, peers.ips(set), Vec::new()))
            .collect();
        if sets.is_empty() {
            return;
        }
        self.placing.spawn_blocking(move || {
            // A lookup that panics leaves its set unplaced, and placed: no job tries it again.
            for (.., ips, pairs) in &mut sets {
                let found = AssertUnwindSafe(|| ips.iter().map(|&ip| table.pair(ip)).collect());
                *pairs = panics::catch_expected(found).unwrap_or_default();
            }
            (table, sets)
        });
    }

    /// Keeps a job's places of each set that still holds the IPs they were found for.
    fn placed(&mut self, (table, sets): Placing) {
        for (node, set, ips, pairs) in sets {
            let peers = self.nodes.get_mut(&node).map(|(_, _, peers)| peers);
            if let Some(peers) = peers.filter(|peers| peers.ips(set) == ips) {
                let table = Some(Arc::clone(&table));
                peers.places[set] = Placed { table, pairs };
            }
        }
    }
}

/// Sends `value` to `out`'s receivers when it differs from the one they hold.
fn send_new<T: PartialEq>(out: &watch::Sender<Arc<T>>, value: T) {
    out.send_if_modified(|current| {
        let changed = **current != value;
        changed.then(|| *current = Arc::new(value)).is_some()
    });
}

/// Runs `call` under [`panics::catch_expected`] at each poll: `None` if it panicked, a message
/// that could quote a peer and that the panic hook therefore does not log.
pub(crate) async fn expected<T>(call: impl Future<Output = T>) -> Option<T> {
    let mut call = pin!(call);
    std::future::poll_fn(move |cx| {
        match panics::catch_expected(AssertUnwindSafe(|| call.as_mut().poll(cx))) {
            Ok(Poll::Ready(value)) => Poll::Ready(Some(value)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(_) => Poll::Ready(None),
        }
    })
    .await
}

/// Unix seconds of `at`; 0 before the epoch.
fn unix(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// How long after PeerWatch sees `node` Running it polls it first: a share of `every` from a
/// hash of its id, so the nodes' polls spread out.
fn first_poll(node: &NodeId, every: Duration) -> Duration {
    let mut hasher = DefaultHasher::new();
    node.hash(&mut hasher);
    let every = u64::try_from(every.as_nanos()).unwrap_or(u64::MAX);
    Duration::from_nanos(hasher.finish().checked_rem(every).unwrap_or(0))
}

/// Peers sorted by address, each once.
type List = Vec<(SocketAddr, PeerInfo)>;

/// Where a list's or a book's entries are, in its order: each one's pair in `table`, once a job
/// placed it. Empty `pairs` with a table leave every entry unplaced.
#[derive(Default)]
struct Placed {
    table: Option<Arc<GeoTable>>,
    pairs: Vec<u16>,
}

impl Placed {
    /// The place of the entry `i`.
    fn at(&self, i: usize) -> Option<Place> {
        self.table.as_ref()?.place(*self.pairs.get(i)?)
    }
}

/// Whether a run's node lists its whole address book (`Verbose`), the set it gossips only
/// (it refused or ignored `verbose`), or has no `getnodeaddresses`, as its answers showed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Support {
    #[default]
    Unknown,
    Verbose,
    Gossiped {
        refused: bool,
    },
    NoMethod,
}

impl Support {
    /// Whether to ask with `verbose`.
    fn verbose(self) -> bool {
        matches!(self, Support::Unknown | Support::Verbose)
    }
}

/// One run's latest list and what changed in it, and its address book.
#[derive(Default)]
struct RunPeers {
    serial: u64,
    run: u64,
    /// The network the node runs on, which names its peers' own port.
    network: Network,
    /// The last good list; `None` before the run's first and once it is stale.
    list: Option<List>,
    /// Failed polls since the last good one.
    failures: u32,
    /// When the last good list came, with its inbound and outbound sizes.
    last: Option<(SystemTime, u16, u16)>,
    /// [`PeerSample::out_top_group`].
    out_top_group: u16,
    churn: [u32; 4],
    /// The last good list's entries left out for an unusable address, and whether the node
    /// listed more than the 1,000 kept.
    dropped: u32,
    truncated: bool,
    /// The last poll's failure, `None` once one succeeds; a panic while reading counts as
    /// [`RpcProblemKind::Invalid`].
    problem: Option<RpcProblemKind>,
    /// [`PeerSample::counts`].
    counts: PeerCounts,
    /// [`PeerSample::rtt_ms`] and [`PeerSample::ping_stalled`].
    pings: (Option<[u16; 2]>, u16),
    /// The latest book; when a book view last asked, and when the last fetch started; and its
    /// failure, `None` once one succeeds.
    book: Option<Book>,
    support: Support,
    book_asked: Option<Instant>,
    book_tried: Option<Instant>,
    book_problem: Option<RpcProblemKind>,
    /// Where the list's and the book's entries are.
    places: [Placed; 2],
}

impl RunPeers {
    fn new(serial: u64, run: u64) -> Self {
        RunPeers {
            serial,
            run,
            ..RunPeers::default()
        }
    }

    /// Starts over, counting no departures, when `serial` and `run` name another run; whether it
    /// did.
    fn follow(&mut self, serial: u64, run: u64) -> bool {
        let other = (self.serial, self.run) != (serial, run);
        if other {
            *self = RunPeers::new(serial, run);
        }
        other
    }

    /// Takes a good list: its peers that the last list lacked joined, and the last list's that it
    /// lacks left. With no last list, nothing is counted.
    fn good(&mut self, list: List, at: SystemTime) {
        if let Some(last) = &self.list {
            let more = [missing(&list, last), missing(last, &list)].concat();
            for (total, more) in self.churn.iter_mut().zip(more) {
                *total = total.saturating_add(more);
            }
        }
        let inbound = list.iter().filter(|(_, peer)| peer.inbound).count();
        let outbound = list.len().saturating_sub(inbound);
        let size = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
        self.last = Some((at, size(inbound), size(outbound)));
        self.counts = report::tally(&list, self.network).0;
        self.out_top_group = report::out_top_group(&list, self.network);
        (self.list, self.places[0]) = (Some(list), Placed::default());
        self.failures = 0;
        self.problem = None;
    }

    /// Takes a poll that failed with `kind`: after [`STALE_AFTER`] in a row the counts are stale,
    /// and the list is dropped, with its places, without counting departures.
    fn failed(&mut self, kind: RpcProblemKind) {
        self.failures = self.failures.saturating_add(1);
        self.problem = Some(kind);
        if self.failures >= STALE_AFTER {
            (self.list, self.places[0].pairs) = (None, Vec::new());
        }
    }

    /// The last good list, or once it is stale the last failure.
    fn list(&self) -> Answer {
        match self.problem.filter(|_| self.failures >= STALE_AFTER) {
            Some(kind) => Err(kind),
            None => Ok(self
                .list
                .as_ref()
                .map(|list| list.iter().map(|(_, peer)| peer.clone()).collect())),
        }
    }

    /// Whether a view asked for the book since the last fetch, [`BOOK_EVERY`] ago or more.
    fn wants_book(&self, now: Instant) -> bool {
        let due = |tried| now.saturating_duration_since(tried) >= BOOK_EVERY;
        let since = |asked| (self.book_tried).is_none_or(|tried| asked >= tried && due(tried));
        self.support != Support::NoMethod && self.book_asked.is_some_and(since)
    }

    /// Takes a fetch's answer at `at` (Unix seconds) and `mono` (monotonic). A refused `verbose`
    /// (`-8`) is asked again at once without it, and `-32601` marks the method missing. A book's
    /// shape decides the support: the whole book when every entry has a state, else the gossiped
    /// set. An empty one has no shape: while the support is unknown it decides nothing and is
    /// not kept, so the node stays waiting.
    fn took_book(&mut self, answer: BookAnswer, at: u64, mono: Instant) {
        let verbose = self.support.verbose();
        match answer {
            Err(RpcProblemKind::Rpc(-8)) if verbose => {
                (self.support, self.book_tried) = (Support::Gossiped { refused: true }, None);
            }
            Err(RpcProblemKind::Rpc(-32601)) => self.support = Support::NoMethod,
            Err(kind) => self.book_problem = Some(kind),
            Ok(answer) if answer.items.is_empty() && self.support == Support::Unknown => {
                self.book_problem = None;
            }
            Ok(answer) => {
                #[cfg(test)]
                tests::read_panics(&answer);
                let states = (answer.items.iter()).all(|entry| entry.connection_state.is_some());
                let full = verbose && states;
                self.support = match (full, self.support) {
                    (true, _) => Support::Verbose,
                    (false, Support::Gossiped { .. }) => self.support,
                    (false, _) => Support::Gossiped { refused: false },
                };
                let book = Some(Book::read(answer, at, mono, full));
                (self.book, self.book_problem, self.places[1]) = (book, None, Placed::default());
            }
        }
    }

    /// Drops the book, its places, and a failure that came before, once no view asked for it
    /// during [`BOOK_KEEP`].
    fn keep_book(&mut self, now: Instant) {
        let kept = |asked| now.saturating_duration_since(asked) < BOOK_KEEP;
        if !self.book_asked.is_some_and(kept) {
            (self.book, self.book_asked, self.book_problem) = (None, None, None);
            self.places[1].pairs = Vec::new();
        }
    }

    /// The IPs of its list (`set` 0) or its book (1), in their order.
    fn ips(&self, set: usize) -> Vec<IpAddr> {
        let list = self.list.iter().flatten().map(|(addr, _)| addr.ip());
        let book = self.book.iter().flat_map(|book| &book.entries);
        match set {
            0 => list.collect(),
            _ => book.map(|entry| entry.addr.ip()).collect(),
        }
    }

    /// The sample: `None` before the run's first good list.
    fn sample(&self) -> Option<PeerSample> {
        let (at, inbound, outbound) = self.last?;
        Some(PeerSample {
            serial: self.serial,
            run: self.run,
            at,
            inbound,
            outbound,
            out_top_group: self.out_top_group,
            churn: self.churn,
            stale: self.failures >= STALE_AFTER,
            counts: self.counts.clone(),
            rtt_ms: self.pings.0,
            ping_stalled: self.pings.1,
        })
    }
}

/// The p50 and p90 (nearest rank) of `peers`' ping times in ms, each saturating to `u16`, with a
/// time that is missing, negative or not a number skipped; and how many peers' last ping has
/// waited over [`PING_STALLED_SECS`].
fn pings(peers: &[Peer]) -> (Option<[u16; 2]>, u16) {
    let ms = |secs: f64| {
        let ms = (secs * 1_000.0).round();
        // Rounded and below u16::MAX, so the cast is exact.
        if ms < f64::from(u16::MAX) {
            ms as u16
        } else {
            u16::MAX
        }
    };
    let mut rtts: Vec<u16> = (peers.iter())
        .filter_map(|peer| peer.pingtime.filter(|secs| *secs >= 0.0).map(ms))
        .collect();
    rtts.sort_unstable();
    let rank = |percent: usize| rtts[(rtts.len() * percent).div_ceil(100).saturating_sub(1)];
    let rtt = (!rtts.is_empty()).then(|| [rank(50), rank(90)]);
    let stalled = peers
        .iter()
        .filter(|peer| (peer.pingwait).is_some_and(|secs| secs > PING_STALLED_SECS));
    (rtt, u16::try_from(stalled.count()).unwrap_or(u16::MAX))
}

/// The peers of `from` that `within` lacks, `[inbound, outbound]`.
fn missing(from: &List, within: &List) -> [u32; 2] {
    let mut counts = [0u32; 2];
    for (addr, peer) in from {
        if within
            .binary_search_by_key(addr, |(other, _)| *other)
            .is_err()
        {
            let slot = &mut counts[usize::from(!peer.inbound)];
            *slot = slot.saturating_add(1);
        }
    }
    counts
}

/// The peers of an answer with a usable address, sorted by it, each once, the address canonical,
/// the user agent [`printable`] and the state [`known_state`]; and how many were left out: an
/// address that does not parse as `ip:port` or `[ip]:port`, is unspecified, or has port 0. An
/// IPv4-mapped IPv6 address becomes the IPv4 one.
fn validate(peers: Vec<Peer>) -> (List, u32) {
    let mut dropped = 0u32;
    let mut list: List = peers
        .into_iter()
        .filter_map(|peer| {
            let addr: Option<SocketAddr> = peer.addr.parse().ok();
            let addr = addr.and_then(|addr| usable(addr.ip(), addr.port()));
            let Some(addr) = addr else {
                dropped = dropped.saturating_add(1);
                return None;
            };
            let mut info = PeerInfo::from(peer);
            info.addr = addr.to_string();
            info.user_agent = info.user_agent.as_deref().map(printable);
            info.state = info.state.as_deref().map(known_state);
            Some((addr, info))
        })
        .collect();
    list.sort_by_key(|(addr, _)| *addr);
    list.dedup_by_key(|(addr, _)| *addr);
    (list, dropped)
}

/// `ip` and `port` as Zeal keeps a peer's address, an IPv4-mapped IPv6 address as the IPv4 one;
/// `None` when the address is unspecified or the port 0.
pub(crate) fn usable(ip: IpAddr, port: u16) -> Option<SocketAddr> {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        ip => ip,
    };
    (!ip.is_unspecified() && port != 0).then(|| SocketAddr::new(ip, port))
}

/// A peer-written user agent as printable ASCII, anything else as `?`, then cut to
/// [`MAX_AGENT`] bytes: bidi and zero-width characters cannot disguise it, and the cut cannot
/// split a character.
pub(crate) fn printable(agent: &str) -> String {
    let ascii = |c: char| if (' '..='~').contains(&c) { c } else { '?' };
    agent.chars().map(ascii).take(MAX_AGENT).collect()
}

/// A node-written connection state as one of [`STATES`], whatever its case, or `other`: the
/// field is bounded, and the Dashboard's `responded` check still works.
fn known_state(state: &str) -> String {
    let known = STATES
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(state));
    known.unwrap_or("other").to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tracing::{
        Event, Subscriber,
        field::{Field, Visit},
    };
    use tracing_subscriber::{Layer, layer::Context, layer::SubscriberExt};

    use launcher_types::{
        NodeDetails, Phase, Status,
        map::GeoState,
        peers::{PEERS_EVERY, PeerSetKind, SetSource},
    };

    use super::*;
    use crate::nodes::NodeSpec;

    /// Sends each event of this thread as one line of its fields, `name=value`.
    struct Lines(std::sync::mpsc::Sender<String>);

    struct Line(String);

    impl Visit for Line {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0 += &format!(" {}={value:?}", field.name());
        }
    }

    impl<S: Subscriber> Layer<S> for Lines {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut line = Line(String::new());
            event.record(&mut line);
            let _ = self.0.send(line.0);
        }
    }

    /// A `getpeerinfo` entry.
    fn peer(addr: &str, inbound: bool, agent: &str) -> Peer {
        serde_json::from_value(json!({ "addr": addr, "inbound": inbound, "subver": agent }))
            .expect("a getpeerinfo entry")
    }

    /// The ping times' p50 and p90 skip a missing, negative or NaN time and saturate a huge one;
    /// a ping that waited 10.0 s is not stalled, 10.1 s is.
    #[test]
    fn ping_times_and_stalled_pings() {
        let ping = |time: Option<f64>, wait: Option<f64>| Peer {
            pingtime: time,
            pingwait: wait,
            ..peer("192.0.2.1:8233", false, "")
        };
        assert_eq!(pings(&[]), (None, 0));
        let none = [ping(None, None), ping(Some(f64::NAN), Some(f64::NAN))];
        assert_eq!(pings(&none), (None, 0));
        let times = [
            0.001, 0.002, 0.003, 0.004, 0.005, 0.006, 0.007, 0.008, 0.009, 0.0104,
        ];
        let mut list: Vec<Peer> = times.iter().map(|t| ping(Some(*t), None)).collect();
        assert_eq!(pings(&list), (Some([5, 9]), 0));
        list.extend([ping(Some(-1.0), Some(10.0)), ping(None, Some(10.1))]);
        assert_eq!(pings(&list), (Some([5, 9]), 1));
        let huge = [
            ping(Some(1e300), Some(1e300)),
            ping(Some(f64::INFINITY), None),
        ];
        assert_eq!(pings(&huge), (Some([u16::MAX, u16::MAX]), 1));
        // From JSON, as a node answers.
        let answer: Peer = serde_json::from_value(
            json!({ "addr": "192.0.2.1:8233", "pingtime": 0.25, "pingwait": 12.5 }),
        )
        .expect("a getpeerinfo entry");
        assert_eq!(pings(&[answer]), (Some([250, 250]), 1));
    }

    /// The samples and the own nodes an actor publishes.
    type Outs = (watch::Sender<Samples>, watch::Sender<Arc<OwnNet>>);

    fn outs() -> Outs {
        (
            watch::channel(Samples::default()).0,
            watch::channel(Arc::default()).0,
        )
    }

    /// The view of no GeoIP table.
    pub(super) fn absent() -> GeoView {
        GeoView {
            state: GeoState::Absent,
            table: None,
        }
    }

    /// A GeoIP table of `month` that places 192.0.2.0/25 in `country`, 198.51.100.0/24 in the US
    /// and 2001:db8::/64 in Brazil, and no other IP; and the folder of its file.
    pub(super) fn table(month: &str, country: &str) -> (tempfile::TempDir, Arc<GeoTable>) {
        let csv = format!(
            "192.0.2.0,192.0.2.127,EU,{country},a,b,48.85,2.35\n\
             198.51.100.0,198.51.100.255,NA,US,a,b,40.7,-74.0\n\
             2001:db8::,2001:db8::ffff:ffff:ffff:ffff,SA,BR,a,b,-23.5,-46.6\n"
        );
        let dir = tempfile::tempdir().expect("a temporary folder");
        let path = dir.path().join("table.zgeo");
        let mut file = std::fs::File::create(&path).expect("a file");
        let limits = crate::geo::Limits {
            rows: 10,
            bytes: 1 << 12,
            countries: 1,
        };
        let csv = csv.as_bytes();
        crate::geo::table::build(csv, &mut file, month, &limits, |_| true).expect("a CSV");
        let table = GeoTable::open(&path, |_| true).expect("the table just built");
        (dir, Arc::new(table))
    }

    /// Runs the actor's placing job to its end, if it starts one.
    async fn job(actor: &mut Actor<'_>) {
        actor.place();
        if let Some(done) = actor.placing.join_next().await {
            actor.placed(done.expect("a job catches its panics"));
        }
    }

    /// Places follow the GeoIP table: none without one, a list's and a book's once it comes, and
    /// all again when it changes. A job's places of a list that changed meanwhile are not kept.
    #[tokio::test]
    async fn places_follow_the_table_and_without_one_every_entry_is_unplaced() {
        let outs = outs();
        let (_cmds, mut cmds) = mpsc::channel(1);
        let node = NodeId::new("a").expect("a valid id");
        let mut actor = actor(&outs, &mut cmds, &node);
        let (geo, view) = watch::channel(absent());
        actor.geo = view;
        let polled = |hosts: &[&str]| {
            let items = hosts.iter().map(|host| peer(host, false, "")).collect();
            let answer = Some(Ok(Bounded {
                items,
                truncated: false,
            }));
            let (node, run) = (node.clone(), (1, 1));
            Polled { node, run, answer }
        };
        // The countries a report's map places, with their counts; the IPs it does not place; and
        // the month of the table in use.
        let map = |actor: &Actor, set| {
            let query = PeersQuery {
                network: Network::Mainnet,
                set,
                map: true,
            };
            let (at, geo) = (unix(SystemTime::now()), actor.geo.borrow().clone());
            let nodes = [(node.clone(), Some(&actor.nodes[&node].2))];
            let map = report::report(at, Instant::now(), query, &nodes, &geo)
                .map
                .expect("asked for");
            let mut placed: Vec<(String, u32)> = (map.peers.iter())
                .map(|count| (count.place.country.into(), count.count))
                .collect();
            placed.sort();
            (placed, map.unplaced, map.month)
        };
        let connected = PeerSetKind::Connected;
        let placed = |found: &[(&str, u32)], unplaced, month: &str| {
            let found = found.iter().map(|&(country, n)| (country.to_owned(), n));
            (found.collect::<Vec<_>>(), unplaced, Some(month.to_owned()))
        };
        actor.take(polled(&[
            "192.0.2.1:8233",
            "198.51.100.7:8233",
            "203.0.113.9:8233",
        ]));
        job(&mut actor).await;
        assert!(actor.placing.is_empty(), "no table, no job");
        assert_eq!(map(&actor, connected), (vec![], 3, None));

        let ready = GeoState::Ready { newer: false };
        let (_first, table_1) = table("2026-11", "FR");
        geo.send_replace(GeoView {
            state: ready.clone(),
            table: Some(table_1),
        });
        job(&mut actor).await;
        let want = placed(&[("FR", 1), ("US", 1)], 1, "2026-11");
        assert_eq!(map(&actor, connected), want);
        actor.place();
        assert!(actor.placing.is_empty(), "every set is placed");

        // A book, then a table of another month, which places both again.
        let entries = [("192.0.2.3", "failed"), ("2001:db8::5", "never_connected")].map(
            |(address, state)| json!({"address": address, "port": 8233, "connection_state": state}),
        );
        let (node, run) = (node.clone(), (1, 1));
        let answer = Some(book_answer(&entries));
        actor.take_book(Polled { node, run, answer });
        let (_second, table_2) = table("2026-12", "DE");
        geo.send_replace(GeoView {
            state: ready,
            table: Some(table_2),
        });
        job(&mut actor).await;
        let want = placed(&[("DE", 1), ("US", 1)], 1, "2026-12");
        assert_eq!(map(&actor, connected), want);
        let book = PeerSetKind::Book { state: None };
        assert_eq!(
            map(&actor, book),
            placed(&[("BR", 1), ("DE", 1)], 0, "2026-12")
        );

        // The list changes while a job places the one before: the job's places are not kept,
        // and the next job places the new list.
        actor.take(polled(&["192.0.2.2:8233"]));
        actor.place();
        actor.take(polled(&["198.51.100.8:8233", "198.51.100.9:8233"]));
        let done = actor.placing.join_next().await.expect("a job");
        actor.placed(done.expect("a job catches its panics"));
        assert_eq!(map(&actor, connected), placed(&[], 2, "2026-12"));
        job(&mut actor).await;
        assert_eq!(map(&actor, connected), placed(&[("US", 2)], 0, "2026-12"));
    }

    /// An actor watching `node`'s run 1 of serial 1, publishing on `out`.
    fn actor<'a>(
        (out, own): &'a Outs,
        cmds: &'a mut mpsc::Receiver<PeersCmd>,
        node: &NodeId,
    ) -> Actor<'a> {
        let client = RpcClient::new(SocketAddr::from(([127, 0, 0, 1], 1)), Default::default());
        let peers = (client, Instant::now(), RunPeers::new(1, 1));
        Actor {
            members: watch::channel(Vec::new()).1,
            phases: watch::channel(Vec::new()).1,
            geo: watch::channel(absent()).1,
            every: PEERS_EVERY,
            out,
            own,
            cmds,
            nodes: [(node.clone(), peers)].into(),
            busy: BTreeSet::new(),
            calls: JoinSet::new(),
            books: JoinSet::new(),
            placing: JoinSet::new(),
            book_for: vec![node.clone()],
        }
    }

    #[test]
    fn answers_keep_usable_addresses_printable_agents_and_known_states() {
        let wide = format!("{}\u{1F600}tail", "a".repeat(254));
        let (list, dropped) = validate(vec![
            peer("[2001:db8::1]:8233", false, "/Zebra\u{202E}:7.3.0\u{200B}/"),
            peer("[::ffff:192.0.2.9]:8233", true, &wide),
            peer("0.0.0.0:8233", false, ""),
            peer("[::]:8233", false, ""),
            peer("192.0.2.1:0", false, ""),
            peer("192.0.2.1", false, ""),
            peer("192.0.2.9:8233", false, ""),
        ]);
        assert_eq!(dropped, 4, "unspecified, port 0 and no port");
        let addrs: Vec<&str> = list.iter().map(|(_, peer)| peer.addr.as_str()).collect();
        // The mapped address is the IPv4 one, listed once, and IPv4 sorts first.
        assert_eq!(addrs, ["192.0.2.9:8233", "[2001:db8::1]:8233"]);
        let agents: Vec<Option<&str>> = list
            .iter()
            .map(|(_, peer)| peer.user_agent.as_deref())
            .collect();
        // The 4-byte character across byte 256 is one `?`, and the cut keeps 256 bytes.
        let cut = format!("{}?t", "a".repeat(254));
        assert_eq!(agents, [Some(cut.as_str()), Some("/Zebra?:7.3.0?/")]);

        // A connection state is one Zeal knows, whatever its case, or `other`.
        let stated = |host: u8, state: &str| -> Peer {
            let addr = format!("192.0.2.{host}:8233");
            serde_json::from_value(json!({ "addr": addr, "connection_state": state }))
                .expect("a getpeerinfo entry")
        };
        let long = "\u{202E}connected".repeat(100_000);
        let (list, _) = validate(vec![
            stated(1, "Responded"),
            stated(2, "connecting"),
            stated(3, &long),
            stated(4, ""),
        ]);
        let states: Vec<Option<&str>> =
            list.iter().map(|(_, peer)| peer.state.as_deref()).collect();
        assert_eq!(
            states,
            [Some("responded"), Some("connecting"), Some("other"), None]
        );
    }

    /// The address whose book entry makes the book read panic, quoting it and its agent.
    const PANICS_AT: &str = "198.51.100.66";

    /// The forced panic inside [`RunPeers::took_book`] of the log test.
    pub(super) fn read_panics(answer: &Bounded<NodeAddress, 5_001>) {
        if let Some(entry) = answer.items.iter().find(|entry| entry.address == PANICS_AT) {
            panic!(
                "bad entry {}:{}, agent {}",
                entry.address, entry.port, entry.subver
            );
        }
    }

    /// No peer address or agent reaches the log: a poll whose decode panics with one in its
    /// message, and a book read that panics so, are caught before the panic hook logs them,
    /// and a list, a book, failed calls and those panics are logged with fixed texts and kinds.
    /// The run keeps what a poll left out and how one failed, a panic as an unreadable answer.
    #[tokio::test]
    async fn no_peer_address_or_agent_reaches_the_log() {
        panics::install_hook();
        let (tx, rx) = std::sync::mpsc::channel();
        let guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(Lines(tx)));
        // With one dispatcher registered, tracing-core asks only the default of the thread that
        // first reaches a callsite whether it is interested, and keeps the answer. Another test
        // reaches this test's book line on a thread without a subscriber, which would leave it
        // out. With a second dispatcher, idle, it asks every one registered.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        // Two still leave a window: a callsite that another test's thread registers while these
        // two register can keep the interest that thread's default alone gave it, and this
        // test's line from it is lost. So, as the resource hub's log test does, a run that misses
        // a line has the interest cache rebuilt and runs again, up to 3 times: a line the actor
        // does not log is missing from all 3, and a line that quotes an address fails any.
        // Another test can register a callsite of these lines while this subscriber is being
        // set, which leaves it cached as unwanted; asking again before each call hears it.
        let listen = tracing::callsite::rebuild_interest_cache;
        let texts = [
            "left out peers with no usable address",
            "asking a node for its peers failed",
            "reading a node's peers panicked",
            "asking a node for its address book failed",
            "reading a node's address book panicked",
        ];
        let mut runs: Vec<Vec<String>> = Vec::new();
        for _ in 0..3 {
            tracing::callsite::rebuild_interest_cache();
            let outs = outs();
            let (_cmds, mut cmds) = mpsc::channel(1);
            let node = NodeId::new("a").expect("a valid id");
            let mut actor = actor(&outs, &mut cmds, &node);
            let polled = |answer| Polled {
                node: node.clone(),
                run: (1, 1),
                answer,
            };
            let agent = "/Zebra:198.51.100.9/";
            let items = vec![
                peer("198.51.100.9:8233", true, agent),
                peer("198.51.100.10:0", false, agent),
            ];
            listen();
            actor.take(polled(Some(Ok(Bounded {
                items,
                truncated: true,
            }))));
            // The sample, which the alert rules read, holds counts only.
            let sample = actor.nodes[&node].2.sample().expect("a good list");
            assert!(!format!("{sample:?}").contains("198.51."), "{sample:?}");
            listen();
            actor.take(polled(Some(Err(RpcProblemKind::Timeout))));
            let kept = |actor: &Actor| {
                let peers = &actor.nodes[&node].2;
                (peers.dropped, peers.truncated, peers.problem)
            };
            assert_eq!(kept(&actor), (1, true, Some(RpcProblemKind::Timeout)));
            let decode = async { panic!("invalid type at 198.51.100.9:8233, agent {agent}") };
            let answer = expected(decode).await;
            assert!(answer.is_none(), "the panic is caught");
            listen();
            actor.take(polled(answer));
            assert_eq!(kept(&actor).2, Some(RpcProblemKind::Invalid));

            // A book; then the actor fetches a body whose decode error quotes an address and an
            // agent; then a book read that panics.
            let entry = json!({"address": "198.51.100.9", "port": 8233, "inbound": true,
                               "connection_state": "failed", "subver": agent});
            let fetched = |answer| Polled {
                node: node.clone(),
                run: (1, 1),
                answer,
            };
            actor.take_book(fetched(Some(book_answer(std::slice::from_ref(&entry)))));
            assert!(actor.nodes[&node].2.book.is_some(), "the book is kept");
            let body = format!(
                r#"[{{"address":"198.51.100.9","port":"198.51.100.9:8233","subver":"{agent}"}}]"#
            );
            let body = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{body}}}"#).into_bytes();
            let (addr, _requests) = crate::rpc::tests::answering_server(body, true).await;
            let (client, _dir) = crate::rpc::tests::client_of(addr);
            let quoted = client.get_node_addresses(true).await;
            assert!(
                format!("{quoted:?}").contains("198.51.100.9"),
                "serde quotes it"
            );
            let (current, _, peers) = actor.nodes.get_mut(&node).expect("watched");
            (*current, peers.book_asked) = (client, Some(Instant::now()));
            actor.fetch_book();
            let fetch = actor.books.join_next().await.expect("a fetch started");
            listen();
            actor.take_book(fetch.expect("it does not panic"));
            assert_eq!(
                actor.nodes[&node].2.book_problem,
                Some(RpcProblemKind::Invalid)
            );
            // The book read itself panics, in the actor, after a good book.
            actor.take_book(fetched(Some(book_answer(std::slice::from_ref(&entry)))));
            let panics = json!({"address": PANICS_AT, "port": 8233, "connection_state": "failed",
                                "subver": agent});
            listen();
            actor.take_book(fetched(Some(book_answer(&[entry, panics]))));
            let peers = &actor.nodes[&node].2;
            assert_eq!(peers.book_problem, Some(RpcProblemKind::Invalid));
            assert_eq!(peers.book.as_ref().map(|book| book.entries.len()), Some(1));
            let lines: Vec<String> = rx.try_iter().collect();
            let all = (texts.iter()).all(|text| lines.iter().any(|line| line.contains(text)));
            runs.push(lines);
            if all {
                break;
            }
        }
        drop(guard);

        let lines = runs.last().expect("a run");
        for text in texts {
            assert!(
                lines.iter().any(|line| line.contains(text)),
                "{text}: {runs:?}"
            );
        }
        let quoted = |line: &&String| line.contains("198.51.") || line.contains("Zebra");
        assert_eq!(runs.iter().flatten().find(quoted), None, "{runs:?}");
    }

    /// A report compares the Running nodes of its network, and a map book view asks for their
    /// books as a book view does. PeerWatch publishes each network's own nodes, which print no
    /// address.
    #[tokio::test]
    async fn a_report_compares_the_running_nodes_of_its_network_from_memory() {
        let client = RpcClient::new(SocketAddr::from(([127, 0, 0, 1], 1)), Default::default());
        let details = json!({"protocol_version": 170_140,
                             "updated_at": {"secs_since_epoch": 0, "nanos_since_epoch": 0}});
        let details: NodeDetails = serde_json::from_value(details).expect("details");
        let member = |id: &str, network: Network, phase: Phase| {
            let id = NodeId::new(id).expect("a valid id");
            let spec = NodeSpec {
                id: id.clone(),
                ..NodeSpec::first(network)
            };
            let status = Status {
                phase,
                run: 1,
                ..Status::default()
            };
            let details = (id.as_str() == "c").then(|| details.clone());
            MemberInput {
                id,
                serial: 1,
                spec: watch::channel(spec).1,
                status: watch::channel(status).1,
                stats: watch::channel(None).1,
                details: watch::channel(details).1,
                rpc: watch::channel(Some(client.clone())).1,
            }
        };
        let members = vec![
            member("c", Network::Mainnet, Phase::Running),
            member("t", Network::Testnet, Phase::Running),
            member("s", Network::Mainnet, Phase::Stopped),
            member("a", Network::Mainnet, Phase::Running),
        ];
        let (out, own) = outs();
        let (_cmds, mut cmds) = mpsc::channel(1);
        let mut actor = Actor {
            members: watch::channel(members).1,
            phases: watch::channel(Vec::new()).1,
            geo: watch::channel(absent()).1,
            every: PEERS_EVERY,
            out: &out,
            own: &own,
            cmds: &mut cmds,
            nodes: BTreeMap::new(),
            busy: BTreeSet::new(),
            calls: JoinSet::new(),
            books: JoinSet::new(),
            placing: JoinSet::new(),
            book_for: Vec::new(),
        };
        actor.reconcile();
        let node = NodeId::new("c").expect("a valid id");
        let items = vec![
            peer("192.0.2.1:8233", false, "/Zebra:7.3.0/"),
            peer("192.0.2.2:8233", true, ""),
        ];
        let list = Bounded {
            items,
            truncated: false,
        };
        actor.take(Polled {
            node: node.clone(),
            run: (1, 1),
            answer: Some(Ok(list)),
        });
        let counts = actor.nodes[&node].2.sample().expect("a good list").counts;
        let found = (counts.total, counts.canonical_port, counts.implementations);
        assert_eq!(found, (2, 1, [1, 0, 0, 0]), "the sample counts its list");

        // Mainnet has no version while `a` has no list yet, so the crawler, which knows none of
        // `a`'s peers, dials none of them. Once `a` has one (empty), the version is `c`'s, its
        // IPs both of `c`'s peers, and its outbound one the Zebra; Testnet's node `t` is left out.
        actor.publish();
        assert_eq!(own.borrow().version, None, "{:?}", own.borrow());
        let empty = Bounded {
            items: Vec::new(),
            truncated: false,
        };
        let a = NodeId::new("a").expect("a valid id");
        actor.take(Polled {
            node: a,
            run: (1, 1),
            answer: Some(Ok(empty)),
        });
        actor.publish();
        let main = own.borrow().clone();
        let ip = |ip: &str| ip.parse::<IpAddr>().expect("an IP");
        assert_eq!(main.connected, [ip("192.0.2.1"), ip("192.0.2.2")]);
        let zebra = PeerAddr::new(ip("192.0.2.1"), 8233).expect("usable");
        assert_eq!(
            (main.version, &main.outbound[..]),
            (Some(170_140), &[(zebra, 0)][..])
        );
        assert_eq!(main.fewest, 0, "`a` lists no outbound peer");
        let printed = format!("{main:?} {main:#?}");
        assert!(!printed.contains("192.0.") && printed.contains("connected: 2, outbound: 1"));

        // Mainnet's Running nodes in the list's order.
        let (reply, mut answer) = oneshot::channel();
        let query = PeersQuery {
            network: Network::Mainnet,
            set: PeerSetKind::Connected,
            map: false,
        };
        actor.answer(PeersCmd::Report(query, reply));
        let report = answer.try_recv().expect("answered from memory");
        let nodes: Vec<(&str, bool)> = (report.nodes.iter())
            .map(|node| {
                let connected = matches!(node.source, SetSource::Connected { .. });
                (node.node.as_str(), connected)
            })
            .collect();
        assert_eq!(nodes, [("c", true), ("a", true)]);
        assert_eq!(report.masks, [(1, 2)]);

        // A book report, the map's too, answers at once, waiting, and starts one fetch for both
        // nodes.
        let (reply, mut answer) = oneshot::channel();
        let book = PeerSetKind::Book { state: None };
        let map = PeersQuery {
            set: book,
            map: true,
            ..query
        };
        actor.answer(PeersCmd::Report(map, reply));
        let report = answer.try_recv().expect("answered at once");
        assert!(
            report
                .nodes
                .iter()
                .all(|node| node.source == SetSource::Waiting)
        );
        assert_eq!(actor.books.len(), 1, "one fetch in flight");
        let run = |actor: &Actor, id: &str| {
            let peers = &actor.nodes[&NodeId::new(id).expect("an id")].2;
            (peers.book_asked.is_some(), peers.book_tried.is_some())
        };
        assert_eq!(run(&actor, "a"), (true, true), "fetched first");
        assert_eq!(run(&actor, "c"), (true, false), "next");
        assert_eq!(run(&actor, "t"), (false, false));

        // A Testnet book view then fetches Testnet's book only: `c`, asked and never fetched,
        // waits for a Mainnet view, even when a fetch ends.
        actor.books.abort_all();
        while actor.books.join_next().await.is_some() {}
        let (reply, _answer) = oneshot::channel();
        let testnet = PeersQuery {
            network: Network::Testnet,
            set: book,
            map: false,
        };
        actor.answer(PeersCmd::Report(testnet, reply));
        assert_eq!(run(&actor, "t"), (true, true));
        let fetched = actor.books.join_next().await.expect("a fetch started");
        actor.take_book(fetched.expect("it does not panic"));
        actor.fetch_book();
        assert!(actor.books.is_empty());
        assert_eq!(
            run(&actor, "c"),
            (true, false),
            "not fetched for another network"
        );

        // `a` lists 2 outbound peers and an inbound one: `c`'s 1 outbound peer is the fewest.
        let items = vec![
            peer("192.0.2.3:8233", false, ""),
            peer("192.0.2.4:8233", false, ""),
            peer("192.0.2.5:8233", true, ""),
        ];
        actor.take(Polled {
            node: NodeId::new("a").expect("a valid id"),
            run: (1, 1),
            answer: Some(Ok(Bounded {
                items,
                truncated: false,
            })),
        });
        actor.publish();
        assert_eq!(own.borrow().fewest, 1);
    }

    #[test]
    fn a_run_counts_joins_and_departures_by_direction_after_its_first_list() {
        let at = SystemTime::UNIX_EPOCH;
        let list = |peers: &[(u8, bool)]| {
            let peers = peers.iter().map(|&(host, inbound)| {
                peer(&format!("192.0.2.{host}:8233"), inbound, "/Zebra:7.3.0/")
            });
            validate(peers.collect()).0
        };
        let counts = |run: &RunPeers| {
            let sample = run.sample().expect("a good list came");
            (sample.churn, sample.stale)
        };
        let mut run = RunPeers::new(1, 1);
        run.good(list(&[(1, true), (2, false)]), at);
        assert_eq!(counts(&run), ([0; 4], false), "the first list joins none");
        run.good(list(&[(2, false), (3, true), (4, false)]), at);
        assert_eq!(counts(&run), ([1, 1, 1, 0], false));
        let sample = run.sample().expect("a good list came");
        assert_eq!((sample.inbound, sample.outbound), (1, 2));

        // Two failures keep the list; the third drops it, with its places, and answers the
        // failure instead, and the next list counts nothing and clears it.
        run.places[0].pairs = vec![1, 2, 3];
        run.failed(RpcProblemKind::Timeout);
        run.failed(RpcProblemKind::Rpc(-32601));
        assert!(matches!(run.list(), Ok(Some(_))));
        assert_eq!(run.places[0].pairs.len(), 3);
        run.failed(RpcProblemKind::TooLarge);
        assert_eq!(run.list(), Err(RpcProblemKind::TooLarge));
        assert!(run.places[0].pairs.is_empty());
        assert_eq!(counts(&run), ([1, 1, 1, 0], true));
        run.good(list(&[(5, true)]), at);
        assert_eq!((counts(&run), run.problem), (([1, 1, 1, 0], false), None));

        // A new run, or the node added again, starts over without departures.
        assert!(!run.follow(1, 1));
        assert!(run.follow(1, 2));
        assert_eq!(run.sample(), None);
        run.good(list(&[(6, false)]), at);
        assert_eq!(counts(&run), ([0; 4], false));
        assert!(run.follow(2, 2));
        assert_eq!(run.list(), Ok(None));
    }

    /// An answer of `entries`, each a `getnodeaddresses` entry.
    fn book_answer(entries: &[serde_json::Value]) -> BookAnswer {
        let items = entries
            .iter()
            .map(|entry| serde_json::from_value(entry.clone()).expect("a getnodeaddresses entry"));
        Ok(Bounded {
            items: items.collect(),
            truncated: false,
        })
    }

    #[test]
    fn a_refused_verbose_is_asked_once_more_without_and_no_method_is_asked_no_more() {
        let now = Instant::now();
        let mut run = RunPeers::new(1, 1);
        (run.book_asked, run.book_tried) = (Some(now), Some(now));
        assert!(run.support.verbose(), "first asked as [0, null, true]");
        run.took_book(Err(RpcProblemKind::Rpc(-8)), 0, now);
        assert_eq!(run.support, Support::Gossiped { refused: true });
        assert!(run.wants_book(now), "asked again at once");
        assert!(!run.support.verbose(), "as [0]");
        run.book_tried = Some(now);
        run.took_book(Err(RpcProblemKind::Rpc(-8)), 0, now);
        assert_eq!(run.book_problem, Some(RpcProblemKind::Rpc(-8)));
        assert!(!run.wants_book(now), "once only");
        assert_eq!(run.support, Support::Gossiped { refused: true });

        let mut run = RunPeers::new(1, 1);
        run.took_book(Err(RpcProblemKind::Rpc(-32601)), 0, now);
        assert_eq!(run.support, Support::NoMethod);
        run.book_asked = Some(now);
        assert!(
            !run.wants_book(now),
            "a node without the method is not asked"
        );
    }

    #[test]
    fn an_answer_s_shape_decides_whether_the_run_lists_its_whole_book() {
        let full = json!({"address": "192.0.2.1", "port": 8233, "connection_state": "connected"});
        let bare = json!({"address": "192.0.2.2", "port": 8233});
        let (mut run, now) = (RunPeers::new(1, 1), Instant::now());
        // An empty answer decides nothing and shows no book, so neither a full book's source
        // nor its counts: the next fetch asks with verbose again.
        run.took_book(book_answer(&[]), 7, now);
        assert_eq!(run.support, Support::Unknown);
        assert!(run.book.is_none());
        run.took_book(book_answer(std::slice::from_ref(&full)), 8, now);
        assert_eq!(run.support, Support::Verbose);
        assert!(run.book.as_ref().is_some_and(|book| book.full));
        // Once the node lists its whole book, an empty one is its whole book.
        run.took_book(book_answer(&[]), 8, now);
        let counts = run.book.as_ref().and_then(Book::counts);
        assert_eq!(counts.map(|counts| counts.states), Some([[0; 2]; 6]));
        // One entry without a state: the gossiped set, and verbose was ignored.
        run.took_book(book_answer(&[full, bare]), 9, now);
        assert_eq!(run.support, Support::Gossiped { refused: false });
        let book = run.book.as_ref().expect("a book");
        assert_eq!((book.full, book.entries.len()), (false, 2));
        // A failure keeps the last book and the support.
        run.took_book(Err(RpcProblemKind::TooLarge), 10, now);
        assert_eq!(run.book.as_ref().map(|book| book.at), Some(9));
        assert_eq!(run.book_problem, Some(RpcProblemKind::TooLarge));
        assert!(
            !run.support.verbose(),
            "the next fetch asks without verbose"
        );
    }

    #[test]
    fn a_book_is_fetched_once_per_ask_and_interval_and_dropped_when_unasked() {
        let start = Instant::now();
        let mut run = RunPeers::new(1, 1);
        assert!(!run.wants_book(start), "no view asked");
        run.book_asked = Some(start);
        assert!(run.wants_book(start));
        run.book_tried = Some(start);
        run.took_book(Err(RpcProblemKind::Timeout), 0, start);
        // A failed fetch waits as a good one does, and then only for a new ask.
        run.book_asked = Some(start + BOOK_EVERY / 2);
        assert!(!run.wants_book(start + BOOK_EVERY / 2));
        assert!(run.wants_book(start + BOOK_EVERY));
        run.book_tried = Some(start + BOOK_EVERY);
        assert!(
            !run.wants_book(start + 3 * BOOK_EVERY),
            "asked before the fetch"
        );

        let entry = json!({"address": "192.0.2.1", "port": 8233, "connection_state": "failed"});
        run.took_book(book_answer(&[entry]), 0, start);
        run.places[1].pairs = vec![1];
        run.took_book(Err(RpcProblemKind::Timeout), 0, start);
        let asked = start + BOOK_EVERY / 2;
        run.keep_book(asked + BOOK_KEEP - Duration::from_secs(1));
        assert!(run.book.is_some(), "asked within BOOK_KEEP");
        assert_eq!(run.places[1].pairs, [1]);
        // The failure and the places go with the book, so a view that comes back waits for a
        // new fetch without an old warning, and no place of the old book stays in memory.
        run.keep_book(asked + BOOK_KEEP);
        assert!(run.book.is_none() && run.book_asked.is_none() && run.book_problem.is_none());
        assert!(run.places[1].pairs.is_empty());
    }

    /// A sleep stops the monotonic clock on Linux and macOS, which times the next fetch: it does
    /// not age the book either, so a view that wakes shows it, with no fetch due.
    #[test]
    fn a_book_stays_shown_after_a_sleep_until_its_next_fetch_is_due() {
        const AT: u64 = 1_800_000_000;
        let fetched = Instant::now();
        let entry = json!({"address": "192.0.2.1", "port": 8233, "connection_state": "connected"});
        let mut run = RunPeers::new(1, 1);
        run.book_tried = Some(fetched);
        run.took_book(book_answer(&[entry]), AT, fetched);
        // The computer sleeps an hour 2 min after the fetch; the view asks again on waking.
        let woke = fetched + Duration::from_secs(120);
        run.book_asked = Some(woke);
        assert!(!run.wants_book(woke), "no fetch is due");
        let query = PeersQuery {
            network: Network::Mainnet,
            set: PeerSetKind::Book { state: None },
            map: false,
        };
        let node = NodeId::new("a").expect("an id");
        let nodes = [(node, Some(&run))];
        let report = report::report(AT + 3_720, woke, query, &nodes, &absent());
        assert_eq!(report.nodes[0].source, SetSource::Book { at: AT });
    }
}
