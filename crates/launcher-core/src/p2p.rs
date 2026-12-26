//! Network crawling ([MAP.md](../../../docs/MAP.md#network-crawling)): Zeal's own Zcash P2P
//! client ([`codec`], [`conn`], [`crawl`]), which [`spawn`]'s supervisor runs on the `zeal-p2p`
//! thread while crawling is on. Only Mainnet is crawled, while an own node runs there. Results
//! stay in the thread's memory, and nothing it logs holds an IP or an agent. [`start`] starts
//! the map's actors: Geo, PeerWatch, the crawler and Origins.

use std::collections::HashMap;
use std::hash::RandomState;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, SystemTime};
use std::{fmt, thread};

use launcher_types::map::{CrawlLayer, CrawlWait, P2pCost};
use launcher_types::{Settings, peers::PEERS_EVERY};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{self, JoinSet};
use tokio::time::Instant;

use crate::geo::{self, GeoConfig, GeoHandle, GeoView};
use crate::origins::{self, OriginsHandle};
use crate::peers::{self, PeerWatchHandle};
use crate::{net::PeerAddr, paths::Paths, registry::RegistryHandle};
use codec::CodecError;
use conn::{Close, Mode, Params};
use crawl::{Crawl, Dial, Fault, Heard};

pub mod codec;
pub mod conn;
pub mod crawl;

/// Mainnet's DNS seeders, as Zebra's default config lists them (zebra-network's `config.rs`,
/// `DEFAULT_MAINNET_PEERS`), asked when crawling starts and every 6 h.
pub const SEEDERS: [&str; 5] = [
    "dnsseed.str4d.xyz:8233",
    "dnsseed.z.cash:8233",
    "mainnet.seeder.shieldedinfra.net:8233",
    "mainnet.seeder.zfnd.org:8233",
    "seeder.zec.rocks:8233",
];
const RESEED: u64 = 6 * 3_600_000;
/// The view is published every 10 s (ms).
const PUBLISH: u64 = 10_000;

/// How long after a panic on the crawl's thread the crawl starts again: a bug that panics at
/// once spins no faster, and each restart is counted for ZEAL ERROR.
const RESTART_AFTER: Duration = Duration::from_secs(300);

/// Zeal's P2P counts since it started, which outlive the crawler: bytes, dials, connections open
/// now, and the `getheaders`, `getblocks` and `getdata` requests that remotes sent; and the day
/// the daily budget counts, so a crawl started again that day takes it up.
#[derive(Debug, Default)]
pub struct P2pCounters {
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub dials: AtomicU64,
    pub open: AtomicU64,
    pub asked: AtomicU64,
    /// The connection ends and the block announcements the crawl has taken in: a test waits on
    /// them before it moves the crawl's clock, so the crawl times each at the clock it means.
    pub ended: AtomicU64,
    pub announced: AtomicU64,
    /// The UTC day of the daily budget and the bytes in and out at its start
    /// ([`Crawl::budget_day`]). Only the one crawl thread running writes them.
    budget_day: AtomicU64,
    budget_base: [AtomicU64; 2],
}

impl P2pCounters {
    /// The day of the daily budget the last crawl counted, and its starting bytes.
    fn budget_day(&self) -> (u64, [u64; 2]) {
        let base = [0, 1].map(|i| self.budget_base[i].load(Relaxed));
        (self.budget_day.load(Relaxed), base)
    }

    /// Keeps the crawl's budget day for the next crawl.
    fn keep_budget_day(&self, (day, base): (u64, [u64; 2])) {
        self.budget_day.store(day, Relaxed);
        for (kept, bytes) in self.budget_base.iter().zip(base) {
            kept.store(bytes, Relaxed);
        }
    }
}

/// The crawl as the map shows it: `None` while crawling is off.
pub type CrawlView = Option<CrawlLayer>;

/// The Running Mainnet own nodes as the crawler needs them, which PeerWatch publishes after each
/// poll: their highest protocol version (`None`: Mainnet is not crawled, as while one has no peer
/// list) and tip, the IPs they are connected to, their outbound peers with each one's
/// implementation, and the fewest outbound peers that one of them lists. Its `Debug` prints
/// counts only.
#[derive(Default, PartialEq)]
pub struct OwnNet {
    pub version: Option<u32>,
    pub tip: u32,
    pub connected: Vec<IpAddr>,
    pub outbound: Vec<(PeerAddr, usize)>,
    pub fewest: usize,
}

impl fmt::Debug for OwnNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (version, tip, out) = (self.version, self.tip, self.outbound.len());
        let (connected, fewest) = (self.connected.len(), self.fewest);
        write!(f, "OwnNet {{ version: {version:?}, tip: {tip}, ")?;
        write!(f, "connected: {connected}, outbound: {out}, ")?;
        write!(f, "fewest: {fewest} }}")
    }
}

/// What the crawl follows: the Network crawling setting, the own nodes and the GeoIP table; and
/// the counters, which outlive it, and Zeal's count of its tasks' restarts after a panic.
#[derive(Clone)]
pub struct P2pInputs {
    pub on: watch::Receiver<bool>,
    pub own: watch::Receiver<Arc<OwnNet>>,
    pub geo: watch::Receiver<GeoView>,
    pub counters: Arc<P2pCounters>,
    pub restarts: Arc<AtomicU64>,
}

/// The crawl's settings: the DNS seeders ("host:port"); a port canonical beside 8233 and 18233
/// (0: none); whether loopback IPs are dialable; each connection's limits; the loop's period; and
/// how many ms the crawl's clocks run ahead of the system's; and how long after a panic on its
/// thread the crawl starts again. Tests change all but the limits.
pub struct P2pConfig {
    pub seeders: Vec<String>,
    pub port: u16,
    pub allow_loopback: bool,
    pub limits: conn::Limits,
    pub tick: Duration,
    pub ahead: Arc<AtomicU64>,
    pub restart_after: Duration,
}

impl Default for P2pConfig {
    fn default() -> Self {
        P2pConfig {
            seeders: SEEDERS.map(String::from).to_vec(),
            port: 0,
            allow_loopback: false,
            limits: conn::LIMITS,
            tick: Duration::from_secs(1),
            ahead: Arc::default(),
            restart_after: RESTART_AFTER,
        }
    }
}

/// The crawl's view, and each block's first sighting 10 s after it.
pub struct P2pHandle {
    pub view: watch::Receiver<Arc<CrawlView>>,
    pub heard: mpsc::Receiver<Heard>,
}

/// The settings, and where the view and the sightings go.
type Out = (
    Arc<P2pConfig>,
    watch::Sender<Arc<CrawlView>>,
    mpsc::Sender<Heard>,
);

/// The map's actors, from the one function that Zeal's startup calls and a headless startup can
/// alike: GeoIP, idle until the map asks for its download; PeerWatch, which asks each Running
/// node for its peers every [`PEERS_EVERY`] and places them with Geo's table; and the crawler
/// and Origins, which follow the Network crawling setting in `settings`, PeerWatch's own nodes
/// and Geo's table. `counters` outlive the crawl; PeerWatch and the crawler add each of their
/// restarts after a panic to `restarts`, Zeal's count. Gives Geo, PeerWatch, and the crawl's view and Origins'.
/// Must run inside a runtime.
pub fn start(
    paths: &Paths,
    settings: watch::Receiver<Settings>,
    registry: &RegistryHandle,
    counters: Arc<P2pCounters>,
    restarts: Arc<AtomicU64>,
) -> (
    GeoHandle,
    PeerWatchHandle,
    (watch::Receiver<Arc<CrawlView>>, OriginsHandle),
) {
    let geo = geo::spawn(GeoConfig::new(paths));
    let peers = peers::spawn(
        registry,
        PEERS_EVERY,
        geo.view.clone(),
        Arc::clone(&restarts),
    );
    let (on_tx, on) = watch::channel(false);
    tokio::spawn(follow(settings, on_tx));
    let inputs = P2pInputs {
        on: on.clone(),
        own: peers.own.clone(),
        geo: geo.view.clone(),
        counters,
        restarts,
    };
    let P2pHandle { view, heard } = spawn(inputs, P2pConfig::default());
    (geo, peers, (view, origins::spawn(registry, on, heard)))
}

/// Gives `on` the setting, then each change of it, until the settings' sender is gone; `on`'s
/// end then ends the crawler's supervisor.
async fn follow(mut settings: watch::Receiver<Settings>, on: watch::Sender<bool>) {
    let mut open = Ok(());
    while open.is_ok() {
        let crawl = settings.borrow_and_update().crawl_network;
        on.send_if_modified(|on| std::mem::replace(on, crawl) != crawl);
        open = settings.changed().await;
    }
}

/// Starts the supervisor, which follows `inputs.on`. Must run inside a runtime.
pub fn spawn(inputs: P2pInputs, config: P2pConfig) -> P2pHandle {
    let ((view_tx, view), (heard_tx, heard)) = (watch::channel(Arc::new(None)), mpsc::channel(32));
    tokio::spawn(supervise(inputs, (Arc::new(config), view_tx, heard_tx)));
    P2pHandle { view, heard }
}

/// Waits until `on` is `want`; false once its sender is gone, whatever its last value.
async fn until(on: &mut watch::Receiver<bool>, want: bool) -> bool {
    // `wait_for` answers from the last value before it looks for the sender.
    on.wait_for(|on| *on == want).await.is_ok() && on.has_changed().is_ok()
}

/// While crawling is on, runs the crawl on the `zeal-p2p` thread, with the process not dumpable
/// from then on. When the setting changes (off, or off and on again) or the thread ends (a
/// panic), stops and joins the thread and clears the view, keeping the counters. A thread that
/// ended by itself is counted in `inputs.restarts`, logged as an error, and started again
/// `restart_after` later, or at the next on if crawling is turned off meanwhile. Ends once the
/// setting's sender is gone.
async fn supervise(mut inputs: P2pInputs, out: Out) {
    while until(&mut inputs.on, true).await {
        undumpable();
        let ((stop, stopped), (alive, ended)) = (oneshot::channel::<()>(), oneshot::channel());
        let (io, to) = (inputs.clone(), out.clone());
        let run = move || run(io, to, stopped, alive);
        let ended = match thread::Builder::new().name("zeal-p2p".into()).spawn(run) {
            Ok(thread) => {
                let ended = tokio::select! {
                    _ = inputs.on.changed() => false,
                    _ = ended => true,
                };
                drop(stop);
                if !matches!(task::spawn_blocking(|| thread.join()).await, Ok(Ok(()))) {
                    tracing::warn!("the P2P thread panicked");
                }
                ended
            }
            Err(error) => {
                tracing::warn!(kind = ?error.kind(), "the P2P thread did not start");
                true
            }
        };
        out.1.send_replace(Arc::new(None));
        if ended {
            let (wait, restarts) = (out.0.restart_after, Arc::clone(&inputs.restarts));
            let off = async {
                until(&mut inputs.on, false).await;
            };
            let message = "the P2P thread stopped after an error; crawling starts again";
            crate::panics::after_panic(message, &restarts, wait, off).await;
        }
    }
}

/// Stops Linux dumping the process's core until it exits, so no core file holds the crawl: not
/// while it runs, nor the memory it freed after it stops. `execve` resets the flag, so the nodes
/// Zeal starts can still dump theirs.
#[cfg(target_os = "linux")]
fn undumpable() {
    let set = nix::sys::prctl::set_dumpable(false);
    set.unwrap_or_else(|error| tracing::warn!(%error, "the dumpable flag did not change"));
}

#[cfg(not(target_os = "linux"))]
fn undumpable() {}

/// The `zeal-p2p` thread: the crawl on a current-thread runtime, whose one blocking thread,
/// `zeal-p2p-dns`, resolves the seeders. `_alive` drops when the thread ends, whatever ends it.
fn run(io: P2pInputs, out: Out, stop: oneshot::Receiver<()>, _alive: oneshot::Sender<()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .thread_name("zeal-p2p-dns")
        .build();
    match runtime {
        Ok(runtime) => {
            runtime.block_on(crawl(io, out, stop));
            // A lookup still running holds no result: the thread does not wait for it.
            runtime.shutdown_background();
        }
        Err(error) => tracing::warn!(kind = ?error.kind(), "the P2P thread has no runtime"),
    }
}

/// The crawl until `stop`. Each tick it follows the own nodes, counts the daily budget, closes the
/// listener connections due, asks the seeders, starts the next connection and sends the first
/// sightings due; it feeds back each connection's end, each probe that got in (which it may keep
/// as a listener connection) and each announcement as they come, and publishes the view, placing
/// new entries, every 10 s and when the GeoIP table changes.
async fn crawl(mut io: P2pInputs, (config, view, heard): Out, mut stop: oneshot::Receiver<()>) {
    let start = (crate::tick::unix_ms(SystemTime::now()), Instant::now());
    let clock = || clocks(start, config.ahead.load(Relaxed));
    let mut crawl = Crawl::<RandomState>::default();
    (crawl.loopback, crawl.port) = (config.allow_loopback, config.port);
    crawl.resume_budget(io.counters.budget_day());
    let (events_tx, mut events) = mpsc::channel::<(u64, [u8; 32], Instant)>(256);
    let (seeds_tx, mut seeds) = mpsc::channel::<Vec<SocketAddr>>(1);
    let (keep_tx, mut keep): (conn::Keep, _) = mpsc::channel(4);
    let mut tasks = JoinSet::new();
    let mut dials = HashMap::<_, (Dial, task::AbortHandle)>::new();
    let mut tick = tokio::time::interval(config.tick);
    let (since, base) = (clock()[0] / 1_000, totals(&io.counters));
    let (mut mainnet, mut seeded, mut published, mut located) = (None, None, 0u64, None);
    io.own.mark_changed();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            Some((id, hash, at)) = events.recv() => {
                let ago = u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
                crawl.announced(id, hash, clock()[0].saturating_sub(ago));
                io.counters.announced.fetch_add(1, Relaxed);
            }
            Some(found) = seeds.recv() => {
                let ([now, wall], found) = (clock(), found.into_iter());
                crawl.add(found.map(|at| (wall, PeerAddr::new(at.ip(), at.port()))), true, now);
            }
            Some((addr, probe, answer)) = keep.recv() => {
                let now = clock()[0];
                crawl.done(addr, Ok(probe), now);
                // The probe's task now ends as the listener connection it becomes, or unread.
                let probing = |dial: &Dial| matches!(dial, Dial::Probe { addr: at, .. } if *at == addr);
                let task = dials.iter().find_map(|(task, (dial, _))| probing(dial).then_some(*task));
                let Some(task) = task else { continue };
                match crawl.adopt(addr, now) {
                    Some((id, until)) => {
                        let age = Duration::from_millis(until.saturating_sub(now));
                        let _ = answer.send(Some((id, age)));
                        let kept = Dial::Listen { id, addr, until };
                        dials.entry(task).and_modify(|(dial, _)| *dial = kept);
                    }
                    None => _ = dials.remove(&task),
                }
            }
            Some(joined) = tasks.join_next_with_id() => {
                // A task that panicked met a frame that broke the parser.
                let broke = Err(Close::Codec(CodecError::Malformed));
                let (id, end) = joined.unwrap_or_else(|error| (error.id(), broke));
                let now = clock()[0];
                match dials.remove(&id).map(|(dial, _)| dial) {
                    Some(Dial::Probe { addr, .. }) => crawl.done(addr, end.map_err(fault), now),
                    Some(Dial::Listen { id, .. }) => crawl.closed(id, lasted(end), now),
                    None => {}
                }
                io.counters.ended.fetch_add(1, Relaxed);
            }
            _ = tick.tick() => {
                let [now, wall] = clock();
                crawl.wall = Some(wall);
                if io.own.has_changed().unwrap_or(false) {
                    let own = Arc::clone(&io.own.borrow_and_update());
                    mainnet = own.version.map(|version| (version, own.tip));
                    if mainnet.is_some() {
                        let (connected, outbound) = (own.connected.iter(), own.outbound.iter());
                        crawl.own(own.tip, connected.copied(), outbound.copied(), own.fewest, now);
                    }
                }
                let total = totals(&io.counters);
                let [bytes_in, bytes_out] = crawl.budget([total[0], total[1]], wall);
                io.counters.keep_budget_day(crawl.budget_day());
                let paused = crawl.paused;
                // Before the pause below: only the budget closes the listener connections, as a
                // closed one rests its IP 6 h, and an own node restarting leaves a short gap.
                let gone = crawl.close(now);
                dials.retain(|_, (dial, task)| match dial {
                    Dial::Listen { id, .. } if gone.contains(id) => { task.abort(); false }
                    _ => true,
                });
                // Mainnet with no version (no Running own node, or one with no list) is paused too.
                crawl.paused |= mainnet.is_none();
                if let Some((version, start_height)) = mainnet {
                    if seeded.is_none_or(|at: u64| now >= at.saturating_add(RESEED)) {
                        seeded = Some(now);
                        tokio::spawn(resolve(config.seeders.clone(), seeds_tx.clone()));
                    }
                    if let Some(dial) = crawl.next(now) {
                        let params = Params { version, start_height, limits: config.limits };
                        let (addr, mode) = match dial {
                            Dial::Probe { addr, getaddr } => (addr, Mode::Probe { getaddr }),
                            Dial::Listen { id, addr, until } => {
                                let age = Duration::from_millis(until.saturating_sub(now));
                                (addr, Mode::Listen { id, age })
                            }
                        };
                        let (counters, events) = (Arc::clone(&io.counters), events_tx.clone());
                        let keep = keep_tx.clone();
                        let task = tasks.spawn(async move {
                            conn::run(addr, mode, &params, &counters, &events, Some(&keep)).await
                        });
                        dials.insert(task.id(), (dial, task));
                    }
                }
                // A full channel drops a sighting rather than stall the crawl.
                crawl.settled(now).into_iter().for_each(|first| _ = heard.try_send(first));
                let table = io.geo.borrow().table.clone();
                let new = table.as_ref().map(Arc::as_ptr) != located.as_ref().map(Arc::as_ptr);
                if new || now >= published.saturating_add(PUBLISH) {
                    crawl.locate(new, |ip| table.as_ref()?.lookup(ip));
                    (located, published) = (table, now);
                    // The counters as this tick read them: no connection task ran since.
                    let [dials, asked] = [2, 3].map(|i| total[i].saturating_sub(base[i]));
                    let cpu = crate::clock::thread_cpu_time().unwrap_or_default();
                    let cpu_ms = u64::try_from(cpu.as_millis()).unwrap_or(u64::MAX);
                    let open = u16::try_from(io.counters.open.load(Relaxed)).unwrap_or(u16::MAX);
                    let cost =
                        P2pCost { since, cpu_ms, bytes_in, bytes_out, dials, open, asked, paused };
                    let mut layer = crawl.view(now, cost);
                    if mainnet.is_none() {
                        layer.waiting = Some(CrawlWait::NoOwnPeers);
                    }
                    view.send_replace(Arc::new(Some(layer)));
                }
            }
        }
    }
}

/// The crawl's clocks in ms, both `ahead` (tests move them): its schedule's, monotonic from
/// `start` (the Unix ms and instant it started), which no step of the system clock moves; and
/// the system's, for the UTC day, the times that answers claim and the times shown.
fn clocks((unix, start): (u64, Instant), ahead: u64) -> [u64; 2] {
    let since = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let system = crate::tick::unix_ms(SystemTime::now());
    [unix.saturating_add(since), system].map(|ms| ms.saturating_add(ahead))
}

/// The counters' bytes in and out, dials, and requests that remotes asked.
fn totals(c: &P2pCounters) -> [u64; 4] {
    [&c.bytes_in, &c.bytes_out, &c.dials, &c.asked].map(|n| n.load(Relaxed))
}

/// Resolves each seeder on the blocking thread, waiting 30 s at most for each and keeping 64
/// addresses of each, then sends what it found.
async fn resolve(seeders: Vec<String>, found: mpsc::Sender<Vec<SocketAddr>>) {
    let mut addrs = Vec::new();
    for seeder in seeders {
        let answer = tokio::time::timeout(Duration::from_secs(30), tokio::net::lookup_host(seeder));
        if let Ok(Ok(answer)) = answer.await {
            addrs.extend(answer.take(64));
        }
    }
    let _ = found.send(addrs).await;
}

/// How a close counts against its IP: a refused or dropped handshake (the remote closing or
/// resetting it after its first byte, too), a frame the codec refused or a byte budget passed
/// rests it a day; a busy remote, a failed connect, a slow remote or one that closes or resets
/// the connection after the handshake is retried.
fn fault(close: Close) -> Fault {
    match close {
        Close::Busy => Fault::Busy,
        Close::Connect | Close::Slow | Close::Idle | Close::Write | Close::Age => Fault::Failed,
        close if close.dropped() => Fault::Failed,
        Close::Handshake | Close::Codec(_) => Fault::Misbehaved,
    }
}

/// A listener connection's end: it lasted its age, or the [`fault`] of its close.
fn lasted(end: Result<conn::Probe, Close>) -> Result<(), Fault> {
    match end {
        Ok(_) | Err(Close::Age) => Ok(()),
        Err(close) => Err(fault(close)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use launcher_types::{Settings, Theme};
    use tokio::sync::watch;

    use super::{SystemTime, clocks, follow};

    /// The schedule's clock runs on from the crawl's start when the system clock steps back:
    /// here the crawl started 5 s ago, when the system clock read an hour more than now.
    #[test]
    fn the_schedule_runs_on_when_the_system_clock_steps_back() {
        let unix = crate::tick::unix_ms(SystemTime::now());
        let start = tokio::time::Instant::now().checked_sub(Duration::from_secs(5));
        let start = start.expect("a machine up for 5 s");
        let [now, wall] = clocks((unix + 3_600_000, start), 7);
        assert!(now >= unix + 3_605_007, "{now} from {unix}");
        assert!(
            (unix + 7..unix + 1_007).contains(&wall),
            "{wall} from {unix}"
        );
    }

    #[tokio::test]
    async fn crawling_follows_the_setting_until_the_settings_end() {
        let (settings, from) = watch::channel(Settings::default());
        let (on_tx, mut on) = watch::channel(true);
        let task = tokio::spawn(follow(from, on_tx));
        let steps = async {
            on.wait_for(|on| !*on).await.expect("off, as set");
            settings.send_modify(|s| s.crawl_network = true);
            on.wait_for(|on| *on).await.expect("turned on");
            settings.send_modify(|s| s.theme = Theme::Dark);
            settings.send_modify(|s| s.crawl_network = false);
            on.wait_for(|on| !*on).await.expect("turned off");
            drop(settings);
            task.await.expect("it ends with the settings");
            assert!(on.changed().await.is_err(), "and the crawler sees its end");
        };
        tokio::time::timeout(Duration::from_secs(10), steps)
            .await
            .expect("in time");
    }
}
