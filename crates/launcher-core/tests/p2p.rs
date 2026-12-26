//! Zeal's P2P connections ([`conn::run`]) against fake nodes (`support/p2p.rs`): a probe's
//! handshake and its first real `addr` dump; the listener's answers, its block announcements and
//! its age; each misbehaviour's own close; the counters; and, in every fake's log, that Zeal
//! never sent a forbidden command. No `Debug` of the connection's types prints an address. Then
//! the crawler on its thread (`mod crawler`), and privacy end to end: with Geo, PeerWatch, the
//! crawler and Origins running together, no log, `Debug`, map payload or file holds a peer's IP.

#[path = "../src/bin/fake/chain.rs"]
mod chain;
#[path = "support/p2p.rs"]
mod fake;
#[path = "support/helpers.rs"]
mod support;

use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use fake::{Fault, Script, Sent};
use launcher_core::net::PeerAddr;
use launcher_core::p2p::P2pCounters;
use launcher_core::p2p::codec::CodecError;
use launcher_core::p2p::conn::{self, BUDGET, Close, LIMITS, Limits, Mode, Params, Probe};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};

/// The limit on each connection and fake in these tests.
const LIMIT: Duration = Duration::from_secs(20);
const ZEBRA: &str = "/Zebra:7.3.0/";
const LISTEN: Mode = Mode::Listen {
    id: 7,
    age: Duration::from_secs(60),
};
const PROBE: Mode = Mode::Probe { getaddr: true };

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn peer(at: SocketAddr) -> PeerAddr {
    PeerAddr::new(at.ip(), at.port()).expect("a usable test address")
}

/// A documentation address.
fn doc(n: u8) -> SocketAddr {
    ([198, 51, 100, n], 8233).into()
}

fn params(limits: Limits) -> Params {
    Params {
        version: 170_200,
        start_height: 3_676_800,
        limits,
    }
}

/// A well-behaved Zebra that sends `frames` at once after the handshake.
fn sends(frames: impl IntoIterator<Item = Vec<u8>>) -> Script {
    Script {
        agent: ZEBRA,
        cues: fake::now(frames),
        ..Script::default()
    }
}

fn commands(log: &[Sent]) -> Vec<&str> {
    log.iter().map(|(command, _)| command.as_str()).collect()
}

/// Zeal sent one `version`, first, and otherwise only `verack`, `pong`, `getaddr`, `notfound`,
/// and `addr`, `inv` or `headers` with no entries: never `getdata`, `getblocks`, `getheaders`,
/// `tx`, `block`, `sendcmpct` or anything it would relay.
fn polite(log: &[Sent]) {
    for (i, (command, body)) in log.iter().enumerate() {
        let allowed = match command.as_str() {
            "version" => i == 0,
            "verack" | "pong" | "getaddr" | "notfound" => true,
            "addr" | "inv" | "headers" => body[..] == [0],
            _ => false,
        };
        assert!(
            allowed,
            "Zeal sent {command} ({} B) as frame {i}",
            body.len()
        );
    }
}

/// A connection in `mode` to a fake following `script`: its end, the fake's log (which
/// [`polite`] checks), the block announcements and the counters, which hold no open connection.
async fn connect(
    script: Script,
    mode: Mode,
    limits: Limits,
) -> (
    Result<Probe, Close>,
    Vec<Sent>,
    Vec<(u64, [u8; 32], Instant)>,
    P2pCounters,
) {
    let (at, fake) = fake::spawn(script).await;
    let (counters, (events, mut heard)) = (P2pCounters::default(), mpsc::channel(256));
    let params = params(limits);
    let run = conn::run(peer(at), mode, &params, &counters, &events, None);
    let end = timeout(LIMIT, run)
        .await
        .expect("a connection ends within its limits");
    let log = timeout(LIMIT, fake)
        .await
        .expect("the fake ends once Zeal closes");
    let log = log.expect("the fake does not panic");
    polite(&log);
    assert_eq!(counters.open.load(Relaxed), 0, "nothing is left open");
    assert_eq!(counters.dials.load(Relaxed), 1);
    let mut announced = Vec::new();
    while let Ok(event) = heard.try_recv() {
        announced.push(event);
    }
    (end, log, announced, counters)
}

#[tokio::test]
async fn a_probe_gets_the_handshake_and_the_first_real_addr_dump() {
    let dump = vec![(1_765_000_000, doc(1)), (1_765_000_100, doc(2))];
    let alone = vec![(1_765_000_000, fake::ME)];
    let script = Script {
        agent: ZEBRA,
        addrs: vec![alone.clone(), dump.clone()],
        ..Script::default()
    };
    let (end, log, announced, counters) = connect(script, PROBE, LIMITS).await;
    let probe = end.expect("the probe succeeds");
    let height = probe.start_height;
    assert_eq!((probe.implementation, height), (0, fake::HEIGHT));
    assert_eq!(probe.addr_recv, Some(peer(fake::ZEAL)));
    let want: Vec<_> = dump
        .iter()
        .map(|&(time, at)| (time, Some(peer(at))))
        .collect();
    assert_eq!(probe.addrs, want, "the fake's own address alone is no dump");
    assert_eq!(commands(&log), ["version", "verack", "getaddr"]);
    assert!(announced.is_empty());

    // Each byte counts once, in each direction.
    let frames = |frames: &[Vec<u8>]| frames.iter().map(Vec::len).sum::<usize>() as u64; // lossless: a usize fits in a u64
    let theirs = [
        fake::version(),
        fake::msg("verack", &[]),
        fake::addr(&alone),
        fake::addr(&dump),
    ];
    let ours: Vec<_> = log
        .iter()
        .map(|(command, body)| fake::msg(command, body))
        .collect();
    assert_eq!(counters.bytes_in.load(Relaxed), frames(&theirs));
    assert_eq!(counters.bytes_out.load(Relaxed), frames(&ours));

    let printed = format!(
        "{probe:?} {:?} {PROBE:?} {LISTEN:?} {:?}",
        params(LIMITS),
        Close::Codec(CodecError::Magic)
    );
    for ip in ["127.0.0.1", "198.51.100", "203.0.113"] {
        assert!(!printed.contains(ip), "{printed}");
    }
    assert!(printed.contains("addrs: 2"), "{printed}");
}

#[tokio::test]
async fn one_entry_is_a_dump_unless_it_is_the_peer_and_no_getaddr_ends_at_the_handshake() {
    let limits = Limits {
        addr: ms(300),
        ..LIMITS
    };
    let one = |at| Script {
        agent: "/Zakura:1.9.1/",
        addrs: vec![vec![(1, at)]],
        ..Script::default()
    };
    let (end, log, ..) = connect(one(fake::ME), PROBE, limits).await;
    let probe = end.expect("a handshake is a probe's success");
    assert!(probe.addrs.is_empty(), "no dump came within 300 ms");
    assert_eq!(commands(&log), ["version", "verack", "getaddr"]);

    let (end, ..) = connect(one(doc(1)), PROBE, limits).await;
    let probe = end.expect("a handshake is a probe's success");
    assert_eq!(probe.addrs, [(1, Some(peer(doc(1))))]);
    assert_eq!(probe.implementation, 1, "Zakura");

    let no_getaddr = Mode::Probe { getaddr: false };
    let (end, log, ..) = connect(one(doc(1)), no_getaddr, LIMITS).await;
    assert_eq!(end.map(|probe| probe.addrs.len()), Ok(0));
    assert_eq!(commands(&log), ["version", "verack"]);
}

#[tokio::test]
async fn a_probe_keeps_its_handshake_when_the_remote_closes_at_getaddr() {
    let script = Script {
        fault: Fault::HangupAtGetaddr,
        ..sends([])
    };
    let start = Instant::now();
    let (end, log, ..) = connect(script, PROBE, LIMITS).await;
    let probe = end.expect("the remote completed the handshake");
    assert_eq!(probe.start_height, fake::HEIGHT);
    assert_eq!(probe.addr_recv, Some(peer(fake::ZEAL)));
    assert!(probe.addrs.is_empty());
    assert!(start.elapsed() < LIMITS.addr, "the close ends the wait");
    assert_eq!(commands(&log), ["version", "verack", "getaddr"]);
}

/// A remote that resets or closes the connection before its first byte turned this IP away at
/// accept, as a Zebra or Zakura with its inbound slots full, or that heard from this IP within
/// 119 s, does: `Busy`. One that closes it after its `version` refused Zeal's handshake.
#[tokio::test]
async fn a_close_before_the_remotes_first_byte_is_busy_and_after_it_a_refused_handshake() {
    let cases = [
        (Fault::Reset, Close::Busy),
        (Fault::Refuse, Close::Busy),
        (Fault::Hangup, Close::Handshake),
    ];
    for (fault, want) in cases {
        let script = Script { fault, ..sends([]) };
        let (end, log, ..) = connect(script, PROBE, LIMITS).await;
        assert_eq!(end.err(), Some(want), "{fault:?}");
        assert!(commands(&log).len() <= 1, "{fault:?}: only Zeal's version");
    }
}

#[tokio::test]
async fn each_misbehaviour_closes_with_its_own_kind() {
    let short = Limits {
        shake: ms(300),
        idle: ms(300),
        message: ms(300),
        write: ms(300),
        ..LIMITS
    };
    let fault = |fault| Script {
        agent: ZEBRA,
        fault,
        ..Script::default()
    };
    let flood = || (0..20).map(|_| fake::msg("flood", &[0; 60_000]));
    let getdata = fake::msg("getdata", &fake::inventory(&[(1, [1; 32]); 1_000]));
    let not_reading = Script {
        fault: Fault::NotReading,
        ..sends(vec![getdata; 400])
    };
    let trickle = Script {
        cues: fake::trickle(&fake::ping(1, 8), ms(100)),
        ..sends([])
    };
    let budget = Limits {
        bytes: 1 << 20,
        ..short
    };
    let unbounded = Limits {
        bytes: u64::MAX,
        ..short
    };
    let cases = [
        // A remote too slow to complete the handshake, not one that refused it; also when each
        // message is in time but both are not (a probe lasts 16 s at most).
        (fault(Fault::NoVerack), LISTEN, short, Close::Slow),
        (fault(Fault::Late), PROBE, short, Close::Slow),
        // A remote that closes after its `version`, as a Zebra refusing Zeal's does.
        (fault(Fault::Hangup), PROBE, short, Close::Handshake),
        (
            fault(Fault::HugeAgent),
            LISTEN,
            short,
            Close::Codec(CodecError::TooLong),
        ),
        (
            fault(Fault::BadChecksum),
            LISTEN,
            short,
            Close::Codec(CodecError::Checksum),
        ),
        (
            fault(Fault::WrongMagic),
            LISTEN,
            short,
            Close::Codec(CodecError::Magic),
        ),
        (trickle, LISTEN, short, Close::Slow),
        (sends(flood()), LISTEN, budget, BUDGET),
        (sends(flood()), PROBE, budget, BUDGET),
        (not_reading, LISTEN, unbounded, Close::Write),
        (sends([]), LISTEN, short, Close::Idle),
        // Not a misbehaviour of its own: a `version` out of place, as a missing `verack` is.
        (sends([fake::version()]), LISTEN, short, Close::Handshake),
    ];
    for (script, mode, limits, want) in cases {
        let (end, ..) = connect(script, mode, limits).await;
        assert_eq!(end.err(), Some(want), "{mode:?}");
    }
    // After the handshake, a remote that closed or reset the connection dropped it.
    let reset = CodecError::Io(std::io::ErrorKind::ConnectionReset);
    assert!(Close::Codec(CodecError::Incomplete).dropped() && Close::Codec(reset).dropped());
    let kept = [BUDGET, Close::Codec(CodecError::Checksum), Close::Handshake];
    assert!(kept.iter().all(|close| !close.dropped()));

    // Port 1, which no test can bind without root, so the dial is refused at once. A port bound
    // and freed again could go to another test's listener meanwhile, which answered the dial.
    let at = "127.0.0.1:1".parse().expect("an address");
    let (counters, (events, _)) = (P2pCounters::default(), mpsc::channel(1));
    let end = conn::run(peer(at), LISTEN, &params(LIMITS), &counters, &events, None).await;
    assert_eq!(end.err(), Some(Close::Connect));
    assert_eq!(counters.dials.load(Relaxed), 1);
}

#[tokio::test]
async fn a_padded_ping_gets_a_pong_with_its_nonce_and_unknown_commands_are_skipped() {
    let nonce = 0x0123_4567_89ab_cdef_u64;
    let frames = [
        fake::msg("abcdefghijkl", &[1; 100]),
        fake::msg("tx", &[2; 1_000]),
        fake::msg("block", &[3; 100_000]),
        fake::ping(nonce, 2 << 20),
        fake::version(),
    ];
    let (end, log, ..) = connect(sends(frames), LISTEN, LIMITS).await;
    assert_eq!(end.err(), Some(Close::Handshake));
    let pong = ("pong".to_owned(), nonce.to_le_bytes().to_vec());
    assert_eq!(log[2..], [pong]);
}

#[tokio::test]
async fn requests_get_empty_answers_and_getheaders_getblocks_and_getdata_count_in_asked() {
    let wanted = fake::inventory(&[(2, [0xbb; 32]), (1, [0x11; 32])]);
    let frames = [
        fake::msg("getheaders", &[0; 69]),
        fake::msg("getblocks", &[0; 69]),
        fake::msg("getdata", &wanted),
        fake::msg("mempool", &[]),
        fake::msg("getaddr", &[]),
        fake::version(),
    ];
    let (end, log, _, counters) = connect(sends(frames), LISTEN, LIMITS).await;
    assert_eq!(end.err(), Some(Close::Handshake));
    let answers = [
        ("headers", vec![0]),
        ("notfound", wanted),
        ("inv", vec![0]),
        ("addr", vec![0]),
    ];
    let answers = answers.map(|(command, body)| (command.to_owned(), body));
    assert_eq!(log[2..], answers, "nothing answers getblocks");
    assert_eq!(counters.asked.load(Relaxed), 3);
}

#[tokio::test]
async fn each_block_announcement_goes_out_with_its_connection() {
    let inv = |entries: &[(u32, [u8; 32])]| fake::msg("inv", &fake::inventory(entries));
    let start = Instant::now();
    let cues = vec![
        (ms(0), inv(&[(2, [1; 32])])),
        (ms(50), inv(&[(1, [9; 32])])),
        (ms(50), inv(&[(1, [9; 32]), (2, [2; 32]), (2, [3; 32])])),
        (ms(0), inv(&[(2, [4; 32]), (2, [5; 32]), (2, [6; 32])])),
        (ms(0), fake::version()),
    ];
    let script = Script { cues, ..sends([]) };
    let (end, _, announced, _) = connect(script, LISTEN, LIMITS).await;
    assert_eq!(end.err(), Some(Close::Handshake));
    let heard: Vec<_> = announced.iter().map(|&(id, hash, _)| (id, hash)).collect();
    let want = [(7, [1; 32]), (7, [2; 32]), (7, [3; 32])];
    assert_eq!(
        heard, want,
        "transactions and an inv of 3 blocks are no announcement"
    );
    let at: Vec<_> = announced.iter().map(|&(.., at)| at).collect();
    assert!(start <= at[0] && at[0] <= at[1] && at[1] <= at[2]);
}

/// A probe that got in goes to the crawl, and stays open on the same connection as the listener
/// connection the crawl makes it, timing the remote's announcements until its age; one the crawl
/// does not keep closes with `Age`.
#[tokio::test]
async fn a_probe_that_got_in_listens_on_when_the_crawl_keeps_it() {
    let inv = fake::msg("inv", &fake::inventory(&[(2, [1; 32])]));
    for (kept, heard) in [(Some((9, ms(500))), vec![(9, [1; 32])]), (None, vec![])] {
        let cues = vec![(ms(100), inv.clone())];
        let (at, fake) = fake::spawn(Script { cues, ..sends([]) }).await;
        let (counters, (events, mut announced)) = (P2pCounters::default(), mpsc::channel(256));
        let (keep, mut handed): (conn::Keep, _) = mpsc::channel(1);
        let crawl = async {
            let (addr, probe, answer) = handed.recv().await.expect("the probe got in");
            assert_eq!((addr, probe.start_height), (peer(at), fake::HEIGHT));
            answer.send(kept).expect("the probe waits for its answer");
        };
        let params = params(LIMITS);
        let probe = Mode::Probe { getaddr: false };
        let run = conn::run(peer(at), probe, &params, &counters, &events, Some(&keep));
        let (end, ()) = timeout(LIMIT, async { tokio::join!(run, crawl) })
            .await
            .expect("a connection ends within its limits");
        assert_eq!(end.err(), Some(Close::Age));
        let log = timeout(LIMIT, fake).await.expect("the fake ends");
        let log = log.expect("the fake does not panic");
        polite(&log);
        assert_eq!(commands(&log), ["version", "verack"]);
        let mut got = Vec::new();
        while let Ok((id, hash, _)) = announced.try_recv() {
            got.push((id, hash));
        }
        assert_eq!(got, heard, "kept: {kept:?}");
        let [dials, open] = [&counters.dials, &counters.open].map(|n| n.load(Relaxed));
        assert_eq!((dials, open), (1, 0), "one dial, closed");
    }
}

#[tokio::test]
async fn a_listener_connection_closes_at_its_age_and_answers_until_then() {
    let script = Script {
        cues: vec![(ms(100), fake::ping(5, 8))],
        ..sends([])
    };
    let mode = Mode::Listen {
        id: 1,
        age: ms(500),
    };
    let (end, log, ..) = connect(script, mode, LIMITS).await;
    assert_eq!(end.err(), Some(Close::Age));
    assert_eq!(commands(&log), ["version", "verack", "pong"]);
}

/// The crawler on its thread ([`launcher_core::p2p::spawn`]) against fake nodes, each at its own
/// loopback IP in its own /16 (127.x.0.1) on one port, which these tests make canonical. Linux
/// only: macOS routes only 127.0.0.1. The crawl's clock is moved ahead instead of waited for.
#[cfg(target_os = "linux")]
mod crawler {
    use std::fmt::{self, Write as _};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
    use std::time::{SystemTime, UNIX_EPOCH};

    use std::hash::RandomState;
    use std::net::IpAddr;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use launcher_core::geo::{
        self, GeoConfig, GeoTable, GeoView, Limits as GeoLimits, table::build,
    };
    use launcher_core::monitor::Cadence;
    use launcher_core::net::PeerAddr;
    use launcher_core::nodes::{NodeLayout, NodeSpec};
    use launcher_core::origins;
    use launcher_core::p2p::conn::Probe;
    use launcher_core::p2p::crawl::{BUILT, Crawl};
    use launcher_core::p2p::{self, OwnNet, P2pConfig, P2pCounters, P2pHandle, P2pInputs};
    use launcher_core::paths::Paths;
    use launcher_core::peers;
    use launcher_core::recorder::{self, RecorderConfig, Sources};
    use launcher_core::registry::{self, RegistryConfig, RegistryHandle};
    use launcher_core::resources::MachineSampler;
    use launcher_core::settings::SettingsStore;
    use launcher_core::supervisor::StartOptions;
    use launcher_types::map::{Country, CrawlLayer, CrawlWait, GeoState, Place, cell};
    use launcher_types::peers::{PeerSetKind, PeersQuery};
    use launcher_types::{Network, NodeKind, NodePort, Phase};
    use serde_json::json;
    use tokio::sync::{mpsc, watch};
    use tokio::time::{sleep, timeout};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    use super::fake::{self, Fault, Script};
    use super::support::{fake_zebrad, free_ports, ip_literals, within};
    use super::{LIMIT, LIMITS, Limits, ZEBRA, chain, ms, peer};

    const ZAKURA: &str = "/Zakura:1.9.1/";
    const HOUR: u64 = 3_600_000;
    /// The time between two nodes' announcements of a block: B's lead is at least this.
    const SPACING: Duration = Duration::from_millis(50);

    /// The least lead [`SPACING`] gives: each sighting's time is whole ms, read from two whole
    /// ms clocks, so each may be 1 ms off.
    fn least_lead() -> u32 {
        u32::try_from(SPACING.as_millis()).expect("a short spacing") - 2
    }

    /// The lead every check stays under: a sighting settles 10 s after its first announcement, and
    /// B's counts only within that. A lead in the wrong unit or from the wrong clock lands past it.
    const MOST_LEAD: u32 = 10_000;

    /// 127.`x`.0.1:`port`.
    fn at(x: u8, port: u16) -> SocketAddr {
        ([127, x, 0, 1], port).into()
    }

    fn zebra() -> Script {
        Script {
            agent: ZEBRA,
            ..Script::default()
        }
    }

    /// The place of every loopback IP in [`table`].
    fn place() -> Place {
        Place {
            cell: cell(52.52, 13.4),
            country: Country(*b"DE"),
        }
    }

    /// A GeoIP table that places 127.0.0.0/8 at [`place`], ready.
    fn table() -> GeoView {
        let csv = "127.0.0.0,127.255.255.255,EU,DE,Berlin,Berlin,52.52,13.4\n\
                   2001:db8::,2001:db8::ffff,EU,DE,Berlin,Berlin,52.52,13.4\n";
        let mut file = tempfile::NamedTempFile::new().expect("a temporary file");
        let limits = GeoLimits {
            rows: 10,
            bytes: 1 << 10,
            countries: 1,
        };
        build(
            csv.as_bytes(),
            file.as_file_mut(),
            "2026-12",
            &limits,
            |_| true,
        )
        .expect("a CSV");
        let table = GeoTable::open(file.path(), |_| true).expect("the table just built");
        GeoView {
            state: GeoState::Ready { newer: false },
            table: Some(Arc::new(table)),
        }
    }

    /// Own nodes on Mainnet at `tip`, connected to `peers` as outbound Zakuras, whose peer sets
    /// are built, so that the first pass does not wait.
    fn mainnet(tip: u32, peers: &[SocketAddr]) -> OwnNet {
        OwnNet {
            version: Some(170_200),
            tip,
            connected: peers.iter().map(SocketAddr::ip).collect(),
            outbound: peers.iter().map(|at| (peer(*at), 1)).collect(),
            fewest: BUILT,
        }
    }

    struct Crawler {
        on: watch::Sender<bool>,
        own: watch::Sender<Arc<OwnNet>>,
        _geo: Option<watch::Sender<GeoView>>,
        counters: Arc<P2pCounters>,
        ahead: Arc<AtomicU64>,
        handle: P2pHandle,
    }

    /// Crawling, on, with `seeds` as the DNS seeders, short handshake and `addr` limits, and
    /// [`table`].
    fn start(seeds: &[SocketAddr], port: u16, own: OwnNet) -> Crawler {
        let (geo, geo_rx) = watch::channel(table());
        let crawler = crawl(seeds, port, own, geo_rx);
        Crawler {
            _geo: Some(geo),
            ..crawler
        }
    }

    /// [`start`] with the GeoIP view `geo`.
    fn crawl(
        seeds: &[SocketAddr],
        port: u16,
        own: OwnNet,
        geo_rx: watch::Receiver<GeoView>,
    ) -> Crawler {
        let ((on, on_rx), (own, own_rx)) = (watch::channel(true), watch::channel(Arc::new(own)));
        let (counters, ahead) = (
            Arc::new(P2pCounters::default()),
            Arc::new(AtomicU64::new(0)),
        );
        let inputs = P2pInputs {
            on: on_rx,
            own: own_rx,
            geo: geo_rx,
            counters: Arc::clone(&counters),
            restarts: Arc::default(),
        };
        let config = P2pConfig {
            seeders: seeds.iter().map(ToString::to_string).collect(),
            port,
            allow_loopback: true,
            limits: Limits {
                shake: ms(500),
                addr: ms(500),
                ..LIMITS
            },
            tick: ms(50),
            ahead: Arc::clone(&ahead),
            ..P2pConfig::default()
        };
        let handle = p2p::spawn(inputs, config);
        Crawler {
            on,
            own,
            _geo: None,
            counters,
            ahead,
            handle,
        }
    }

    impl Crawler {
        /// The published view once `holds` it, moving the crawl's clock 10 s every 100 ms.
        async fn view(&mut self, holds: impl Fn(&CrawlLayer) -> bool) -> CrawlLayer {
            for _ in 0..200 {
                self.ahead.fetch_add(10_000, Relaxed);
                sleep(ms(100)).await;
                if let Some(layer) = &**self.handle.view.borrow()
                    && holds(layer)
                {
                    return layer.clone();
                }
            }
            panic!("never published: {:?}", self.handle.view.borrow());
        }

        /// Turns crawling off; the view clears once the thread is joined. The counters stay.
        /// The view last published.
        fn published(&self) -> CrawlLayer {
            let view = self.handle.view.borrow();
            (**view).clone().expect("the crawl published a view")
        }

        /// Once the crawl has taken in `n` connection ends: a failure is timed at the crawl's
        /// clock as it was then, not as a later move puts it.
        async fn ended(&self, n: u64) {
            let ended = || self.counters.ended.load(Relaxed) >= n;
            until("the crawl takes in the connection's end", ended).await;
        }

        /// Once the crawl has taken in `n` block announcements.
        async fn taken_in(&self, n: u64) {
            let taken = || self.counters.announced.load(Relaxed) >= n;
            until("the crawl takes in the announcement", taken).await;
        }

        async fn off(mut self) -> Arc<P2pCounters> {
            self.on.send_replace(false);
            let cleared = self.handle.view.wait_for(|view| view.is_none());
            let cleared = timeout(LIMIT, cleared).await.expect("off joins the thread");
            drop(cleared.expect("the supervisor runs"));
            self.counters
        }
    }

    async fn until(what: &str, holds: impl Fn() -> bool) {
        let wait = async {
            while !holds() {
                sleep(ms(20)).await;
            }
        };
        timeout(LIMIT, wait)
            .await
            .unwrap_or_else(|_| panic!("{what}"));
    }

    fn unix_s() -> u32 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        let since = since.expect("after 1970").as_secs();
        u32::try_from(since).expect("before 2106")
    }

    #[tokio::test]
    async fn getaddr_grows_the_table_a_misbehaving_node_rests_and_an_own_peer_is_never_dialed() {
        let c = fake::node(at(21, 0), zebra).await;
        let port = c.at.port();
        let d = fake::node(at(22, port), || Script {
            fault: Fault::BadChecksum,
            ..zebra()
        })
        .await;
        // An own node's outbound peer, which Zeal must never dial.
        let f = fake::node(at(23, port), zebra).await;
        let gossip = vec![(unix_s(), c.at), (unix_s(), d.at)];
        let a = fake::node(at(20, port), move || Script {
            addrs: vec![gossip.clone()],
            ..zebra()
        })
        .await;
        // The fakes are 2,000 blocks behind the own tip, so none is listened to.
        let mut crawler = start(&[a.at], port, mainnet(fake::HEIGHT + 2_000, &[f.at]));
        crawler.view(|layer| layer.behind == 1).await;
        assert_eq!(
            a.accepted(),
            1,
            "the DNS seed is probed, with no getaddr yet"
        );

        // 150 s after the probe, a getaddr: C and D join and are probed; D's checksum is wrong.
        let layer = crawler
            .view(|layer| layer.known == 4 && layer.behind == 2)
            .await;
        assert_eq!((a.accepted(), d.accepted(), f.accepted()), (2, 1, 0));
        assert!(c.accepted() >= 1);
        assert_eq!(layer.current, 1, "the own node's peer, reachable");
        assert_eq!(
            layer.implementations,
            [2, 1, 0, 0],
            "A and C, and the own Zakura"
        );
        assert_eq!(layer.reachable, [(place(), 3)]);
        assert_eq!(layer.sample, [0, 0, 0], "behind nodes are not eligible");

        // Past a failed dial's first retry, within D's day of rest.
        crawler.ahead.fetch_add(2 * HOUR, Relaxed);
        crawler.view(|layer| layer.known == 4).await;
        assert_eq!((d.accepted(), f.accepted()), (1, 0));

        let counters = crawler.off().await;
        assert!(counters.dials.load(Relaxed) >= 4);
        assert!(counters.bytes_in.load(Relaxed) > 0 && counters.bytes_out.load(Relaxed) > 0);
        assert_eq!(counters.open.load(Relaxed), 0);
    }

    #[tokio::test]
    async fn heard_has_the_first_announcers_place_and_implementation_and_the_lead() {
        let a = fake::node(at(30, 0), || Script {
            agent: ZAKURA,
            ..Script::default()
        })
        .await;
        let port = a.at.port();
        let b = fake::node(at(31, port), zebra).await;
        // With 7 own nodes' peers, 9 nodes are reachable: the listener's target is 2. Each seed's
        // probe gets in while the sample is short, so it stays open as a listener connection,
        // with no second dial.
        let peers: Vec<SocketAddr> = (40..47).map(|x| at(x, port)).collect();
        let mut crawler = start(&[a.at, b.at], port, mainnet(fake::HEIGHT, &peers));
        crawler.view(|layer| layer.sample[0] == 2).await;
        let listening = || [&a, &b].iter().all(|n| n.accepted() == 1 && n.open() == 1);
        until(
            "the probes to A and B kept as listener connections",
            listening,
        )
        .await;

        // Each announcement is taken in before the next is sent and before the crawl's clock
        // moves, so A's comes first and B's lands within the 10 s the sighting settles after.
        let inv = fake::msg("inv", &fake::inventory(&[(2, [9; 32])]));
        a.announce.send_replace(inv.clone());
        crawler.taken_in(1).await;
        sleep(SPACING).await;
        b.announce.send_replace(inv);
        crawler.taken_in(2).await;
        crawler.ahead.fetch_add(10_000, Relaxed);
        let heard = timeout(LIMIT, crawler.handle.heard.recv()).await;
        let heard = heard.expect("settled 10 s later").expect("the crawl runs");
        assert_eq!((heard.hash, heard.place), ([9; 32], Some(place())));
        assert_eq!(heard.implementation, 1, "A, a Zakura, announced it first");
        assert_eq!((heard.heard, heard.sampled), (2, 2));
        let lead = heard.lead_ms.expect("B announced it too");
        assert!((least_lead()..MOST_LEAD).contains(&lead), "{lead} ms");
        crawler.off().await;
    }

    /// An own node restarting leaves no Mainnet version for a poll or so. The crawl pauses,
    /// but its listener connections stay open: closing them rested each sampled IP for 6 h
    /// (review wave R49). Only the daily budget closes them.
    #[tokio::test]
    async fn a_short_gap_in_the_own_nodes_keeps_the_listener_connections() {
        let a = fake::node(at(32, 0), zebra).await;
        let port = a.at.port();
        let b = fake::node(at(33, port), zebra).await;
        let peers: Vec<SocketAddr> = (40..47).map(|x| at(x, port)).collect();
        let mut crawler = start(&[a.at, b.at], port, mainnet(fake::HEIGHT, &peers));
        crawler.view(|layer| layer.sample[0] == 2).await;
        let listening = || [&a, &b].iter().all(|n| n.accepted() == 1 && n.open() == 1);
        until("the probes kept as listener connections", listening).await;

        crawler.own.send_replace(Arc::new(OwnNet::default()));
        sleep(ms(500)).await;
        crawler
            .own
            .send_replace(Arc::new(mainnet(fake::HEIGHT, &peers)));
        sleep(ms(300)).await;
        assert!(
            listening(),
            "open: A {}, B {}; accepted: A {}, B {}",
            a.open(),
            b.open(),
            a.accepted(),
            b.accepted()
        );
        crawler.off().await;
    }

    #[tokio::test]
    async fn mainnet_is_crawled_only_while_an_own_node_runs_there() {
        let a = fake::node(at(50, 0), zebra).await;
        let mut crawler = start(&[a.at], a.at.port(), OwnNet::default());
        let layer = crawler.view(|_| true).await;
        assert_eq!(layer.known, 0, "not even the seeders are asked");
        assert_eq!(
            layer.waiting,
            Some(CrawlWait::NoOwnPeers),
            "and the map says why"
        );
        sleep(ms(300)).await;
        assert_eq!(a.accepted(), 0);

        crawler
            .own
            .send_replace(Arc::new(mainnet(fake::HEIGHT, &[])));
        until("a Running Mainnet node starts the crawl", || {
            a.accepted() == 1
        })
        .await;
        crawler.off().await;
    }

    /// A remote too slow to complete the handshake, as a busy Zebra that accepts one inbound
    /// connection a second can be, is tried again an hour later, not rested a day as a refusal.
    #[tokio::test]
    async fn a_slow_handshake_is_tried_again_an_hour_later() {
        let a = fake::node(at(72, 0), || Script {
            fault: Fault::NoVerack,
            ..zebra()
        })
        .await;
        let crawler = start(&[a.at], a.at.port(), mainnet(fake::HEIGHT, &[]));
        until("the seed is probed", || a.accepted() == 1).await;
        crawler.ended(1).await;
        crawler.ahead.fetch_add(HOUR + 2 * 60_000, Relaxed);
        until("it is probed again", || a.accepted() == 2).await;
        crawler.off().await;
    }

    /// A remote that turns Zeal away before its first byte, as a node with its inbound slots full
    /// or that heard from this IP within 119 s does, is tried again 10 minutes later, not rested
    /// a day as one that refused Zeal's handshake.
    #[tokio::test]
    async fn a_remote_that_turns_zeal_away_is_tried_again_10_minutes_later() {
        let busy = Arc::new(AtomicBool::new(true));
        let a = fake::node(at(74, 0), move || Script {
            fault: if busy.swap(false, SeqCst) {
                Fault::Reset
            } else {
                Fault::None
            },
            ..zebra()
        })
        .await;
        let mut crawler = start(&[a.at], a.at.port(), mainnet(fake::HEIGHT, &[]));
        until("the seed is probed", || a.accepted() == 1).await;
        crawler.ended(1).await;
        let before = crawler.published().at;
        crawler.ahead.fetch_add(9 * 60_000, Relaxed);
        // A view timed after the move comes from a tick that offered the next dial at the moved
        // clock; the one after it counts what that tick dialed. 20 s more keeps it within 10
        // minutes.
        let moved = crawler.view(|layer| layer.at >= before + 9 * 60).await;
        let next = crawler.view(|layer| layer.at > moved.at).await;
        assert_eq!(next.cost.dials, 1, "not within 10 minutes");
        assert_eq!(a.accepted(), 1, "not within 10 minutes");
        crawler.ahead.fetch_add(60_000, Relaxed);
        until("it is probed again", || a.accepted() == 2).await;
        crawler.view(|layer| layer.current == 1).await;
        crawler.off().await;
    }

    /// The first pass waits while an own node builds its peer set, since its dials and Zeal's from
    /// this IP would turn each other away from remotes: until each lists 25 outbound peers (or
    /// for 30 minutes, which the crawl's unit tests check).
    #[tokio::test]
    async fn the_first_pass_waits_for_the_own_nodes_peer_sets() {
        let a = fake::node(at(75, 0), zebra).await;
        let building = OwnNet {
            fewest: BUILT - 1,
            ..mainnet(fake::HEIGHT, &[])
        };
        let mut crawler = start(&[a.at], a.at.port(), building);
        let layer = crawler.view(|_| true).await;
        assert_eq!(a.accepted(), 0, "the seed waits");
        assert_eq!(
            layer.waiting,
            Some(CrawlWait::PeerSetsBuilding),
            "and the map says why"
        );
        crawler
            .own
            .send_replace(Arc::new(mainnet(fake::HEIGHT, &[])));
        until("each own node's set is built", || a.accepted() == 1).await;
        crawler.off().await;
    }

    /// Crawling turned off and on again starts a fresh crawl, which probes the seed again: when
    /// it turns on while the thread is being joined, and when the supervisor sees only the on.
    #[tokio::test]
    async fn crawling_off_and_on_again_starts_a_fresh_crawl() {
        let a = fake::node(at(73, 0), zebra).await;
        let crawler = start(&[a.at], a.at.port(), mainnet(fake::HEIGHT, &[]));
        until("the seed is probed", || a.accepted() == 1).await;
        crawler.on.send_replace(false);
        tokio::task::yield_now().await;
        crawler.on.send_replace(true);
        until("a fresh crawl probes it again", || a.accepted() == 2).await;
        crawler.on.send_replace(false);
        crawler.on.send_replace(true);
        until("and again", || a.accepted() == 3).await;
        crawler.off().await;
    }

    /// The setting's sender gone while crawling is on, as when the settings actor ends at
    /// shutdown: the supervisor stops the thread and ends, rather than starting a fresh crawl in
    /// a loop, and no node is dialed again.
    #[tokio::test]
    async fn the_supervisor_ends_when_the_setting_is_gone() {
        let a = fake::node(at(70, 0), zebra).await;
        let crawler = start(&[a.at], a.at.port(), mainnet(fake::HEIGHT, &[]));
        until("the seed is probed", || a.accepted() == 1).await;
        let Crawler { on, mut handle, .. } = crawler;
        drop(on);
        let ended = timeout(LIMIT, handle.view.wait_for(|_| false)).await;
        assert!(ended.expect("the supervisor ends").is_err());
        assert!(handle.view.borrow().is_none(), "the view is cleared");
        assert!(handle.heard.recv().await.is_none(), "the thread is gone");
        let accepted = a.accepted();
        sleep(ms(500)).await;
        assert_eq!(a.accepted(), accepted, "no dial after the end");
    }

    /// A panic on the crawl's thread (here a zero tick, which `tokio::time::interval` refuses)
    /// is counted in Zeal's restarts, which ZEAL ERROR reads, and the crawl starts again after
    /// a wait, rather than stopping silently until the setting is toggled (review wave R50).
    #[tokio::test]
    async fn a_panic_on_the_crawls_thread_is_counted_and_the_crawl_starts_again() {
        let (on, on_rx) = watch::channel(true);
        let (_own, own) = watch::channel(Arc::new(OwnNet::default()));
        let (_geo, geo) = watch::channel(table());
        let restarts = Arc::new(AtomicU64::new(0));
        let inputs = P2pInputs {
            on: on_rx,
            own,
            geo,
            counters: Arc::default(),
            restarts: Arc::clone(&restarts),
        };
        let config = P2pConfig {
            seeders: Vec::new(),
            tick: Duration::ZERO,
            restart_after: ms(100),
            ..P2pConfig::default()
        };
        let _handle = p2p::spawn(inputs, config);
        until("two panics, the second after a restart", || {
            restarts.load(Relaxed) >= 2
        })
        .await;
        on.send_replace(false);
    }

    /// Every event and span, with every field, as text.
    struct Capture(std::sync::mpsc::Sender<String>);

    struct Fields(String);

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            let mut fields = Fields(event.metadata().target().to_owned());
            event.record(&mut fields);
            let _ = self.0.send(fields.0);
        }

        fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
            let mut fields = Fields(attrs.metadata().name().to_owned());
            attrs.record(&mut fields);
            let _ = self.0.send(fields.0);
        }
    }

    /// The addresses fake-zebrad lists as its peers: public, so Geo's table places them, with
    /// octets that no other run of bytes in the data folder is likely to hold.
    const LISTED: [&str; 3] = [
        "185.199.108.153:8233",
        "140.82.112.3:8233",
        "[2a00:1450:4001:80b::200e]:8233",
    ];
    /// Hostile text, which no log line may hold: an agent with an IP in it, and the pool tags of
    /// fake-zebrad's blocks.
    const AGENT: &str = "/Hostile:6.6.6 127.66.0.1/";
    const TAGS: [&str; 2] = ["Foundry", "Evil"];

    /// Every IP the test's peers have: the crawled fakes', the listed peers', the one the hostile
    /// agent and panic name, and the one the fakes name as Zeal's.
    fn fixtures(crawled: &[SocketAddr]) -> Vec<IpAddr> {
        let listed = LISTED.map(|at| at.parse::<SocketAddr>().expect("an address").ip());
        let named = ["127.66.0.1", "127.66.0.2"].map(|ip| ip.parse().expect("an IP"));
        let crawled = crawled.iter().map(SocketAddr::ip);
        crawled
            .chain(listed)
            .chain(named)
            .chain([fake::ZEAL.ip()])
            .collect()
    }

    /// Geo's table, from a fixture over [`LISTED`]'s ranges, where Geo looks for it at start.
    fn install_table(paths: &Paths) {
        let csv = "140.82.112.0,140.82.112.255,EU,DE,Berlin,Berlin,52.52,13.4\n\
                   185.199.108.0,185.199.108.255,NA,US,California,San Francisco,37.77,-122.42\n\
                   2a00:1450::,2a00:1450:ffff:ffff:ffff:ffff:ffff:ffff,EU,IE,Leinster,Dublin,53.35,-6.26\n";
        let dir = paths.geoip_dir();
        std::fs::create_dir_all(&dir).expect("the GeoIP folder");
        let mut file = std::fs::File::create(dir.join("dbip-city-lite-2026-12.zgeo"))
            .expect("the table's file");
        let limits = GeoLimits {
            rows: 10,
            bytes: 1 << 10,
            countries: 3,
        };
        build(csv.as_bytes(), &mut file, "2026-12", &limits, |_| true).expect("a CSV");
    }

    /// A synced fake-zebrad on Mainnet whose peers are [`LISTED`], with a hostile agent, from a
    /// file in `outside`; its blocks carry the hostile and benign tags. It records to `history`.
    async fn listing_node(
        paths: &Paths,
        outside: &Path,
        history: recorder::RecorderSender,
    ) -> RegistryHandle {
        let settings = SettingsStore::open(paths).expect("settings");
        let ports = NodeKind::Zebrad.default_ports(Network::Mainnet);
        let free = free_ports(ports.len()).into_iter();
        let ports =
            (ports.into_iter().zip(free)).map(|(port, free)| NodePort { port: free, ..port });
        let spec = NodeSpec {
            ports: ports.collect(),
            layout: NodeLayout::Folder,
            ..NodeSpec::first(Network::Mainnet)
        };
        within(settings.save_nodes(vec![spec]))
            .await
            .expect("the node");
        within(settings.update(|settings| settings.first_run_done = true))
            .await
            .expect("first run done");
        let listed = LISTED.iter().enumerate().map(|(i, at)| {
            json!({"addr": at, "inbound": i == 1, "subver": AGENT, "version": 170_140,
                   "connection_state": "connected"})
        });
        let file = outside.join("peers.json");
        let peers = json!({ "peers": listed.collect::<Vec<_>>() }).to_string();
        std::fs::write(&file, peers).expect("the peers file");
        let mut config = RegistryConfig::new(paths.clone(), fake_zebrad());
        config.customize = Some(Arc::new(move |_, supervisor| {
            supervisor.command.env = vec![
                ("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "60000".into()),
                ("FAKE_ZEBRAD_SYNCED".into(), "1".into()),
                ("FAKE_ZEBRAD_PEERS".into(), file.clone().into_os_string()),
            ];
            supervisor.stop_grace = Duration::from_secs(3);
        }));
        config.monitor_cadence = Cadence::uniform(ms(200));
        config.recorder = Some(history);
        let registry = registry::spawn(config, settings.clone()).expect("the registry");
        let node = &registry.nodes()[0];
        within(node.start(&settings.current(), StartOptions::default()))
            .await
            .expect("fake-zebrad starts");
        within(
            node.supervisor
                .wait_until(|status| status.phase == Phase::Running),
        )
        .await
        .expect("the supervisor runs");
        let mut stats = node.stats.clone();
        within(stats.wait_for(Option::is_some))
            .await
            .expect("stats");
        registry
    }

    /// Every file under `dir`.
    fn files(dir: &Path) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir).expect("a folder of the test's");
        let mut found = Vec::new();
        for entry in entries.map(|entry| entry.expect("an entry").path()) {
            if entry.is_dir() {
                found.extend(files(&entry));
            } else {
                found.push(entry);
            }
        }
        found
    }

    /// Privacy end to end ([MAP.md](../../../docs/MAP.md#memory-only)), in one data folder with
    /// Geo, PeerWatch, the crawler, Origins and the history recorder running together: hostile
    /// nodes to crawl, one of each misbehaviour and one listened to, all with [`AGENT`]; a synced
    /// fake-zebrad that lists [`LISTED`] peers with that agent and gives hostile and benign pool
    /// tags; and a forced panic on a `zeal-p2p` thread. Then:
    /// - no log line at any level (TRACE included: the capture has no filter), from any test of
    ///   this binary meanwhile, holds a fixture IP, the agent or a tag;
    /// - no `Debug` of `PeerAddr`, the crawl table, `OwnNet`, `Probe`, `GeoTable` or the actors'
    ///   views prints an address;
    /// - the map's payloads hold no IP literal: `get_peers`' map with the crawl, as the app
    ///   attaches it, the crawl's layer and `get_origins`' answer;
    /// - once crawling is off and the node stopped, no file in the data folder holds a fixture
    ///   IP, as text or as bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn privacy_end_to_end() {
        let (tx, logged) = std::sync::mpsc::channel();
        let capture = tracing_subscriber::registry().with(Capture(tx));
        tracing::subscriber::set_global_default(capture).expect("this binary's only subscriber");
        launcher_core::panics::install_hook();

        // The data folder, with a GeoIP table, and the node's peers file outside it.
        let (dir, outside) = (tempfile::tempdir(), tempfile::tempdir());
        let (dir, outside) = (dir.expect("a folder"), outside.expect("a folder"));
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("the launcher's folders");
        install_table(&paths);
        let geo = geo::spawn(GeoConfig::new(&paths));
        let mut view = geo.view.clone();
        let ready = view.wait_for(|view| matches!(view.state, GeoState::Ready { .. }));
        drop(within(ready).await.expect("Geo runs"));
        let (history, history_rx) = recorder::channel();
        let registry = listing_node(&paths, outside.path(), history.clone()).await;
        let peers = peers::spawn(&registry, ms(500), geo.view.clone(), Arc::default());

        // Hostile nodes to crawl, placed by Geo's table (which places no loopback IP), with
        // Origins asking the node for the blocks the one listened to announces.
        let hostile = |fault| {
            move || Script {
                agent: AGENT,
                fault,
                ..Script::default()
            }
        };
        let first = fake::node(at(60, 0), hostile(Fault::None)).await;
        let port = first.at.port();
        let mut nodes = vec![first];
        let faults = [
            Fault::WrongMagic,
            Fault::NoVerack,
            Fault::HugeAgent,
            Fault::BadChecksum,
        ];
        for (x, fault) in (61..).zip(faults) {
            nodes.push(fake::node(at(x, port), hostile(fault)).await);
        }
        let seeds: Vec<SocketAddr> = nodes.iter().map(|node| node.at).collect();
        let mut crawler = crawl(&seeds, port, mainnet(fake::HEIGHT, &[]), geo.view.clone());
        let heard = std::mem::replace(&mut crawler.handle.heard, mpsc::channel(1).1);
        let origins = origins::spawn(&registry, crawler.on.subscribe(), heard);
        // Zeal's history, with the crawler's counts of its P2P bytes in Zeal's row.
        let machine = MachineSampler::spawn(registry.watch_data_dirs());
        let counters = Arc::clone(&crawler.counters);
        let sources = Sources::of(&registry, machine, peers.samples.clone(), counters);
        let config = RecorderConfig::new(paths.clone());
        let recorder = recorder::spawn(config, (history, history_rx), sources).expect("a thread");
        let probed = || {
            nodes
                .iter()
                .all(|node| node.accepted() >= 1 && node.open() <= 1)
        };
        until("each node is probed", probed).await;
        let ahead = Arc::clone(&crawler.ahead);
        // The crawl's clock moves 10 s every 100 ms until `holds`.
        let moving = async |holds: &dyn Fn() -> bool| {
            while !holds() {
                ahead.fetch_add(10_000, Relaxed);
                sleep(ms(100)).await;
            }
        };
        // Its probe stays open as the listener connection.
        let listened = || nodes[0].accepted() == 1 && nodes[0].open() == 1;
        within(moving(&listened)).await;
        sleep(ms(200)).await;
        let block = |first: u8| {
            let mut hash = [0x11; 32];
            (hash[0], hash[31]) = (0x07, first);
            (2, hash)
        };
        let [benign, hostile] = [chain::BLOCKS[0].0, chain::BLOCKS[1].0].map(block);
        let inv = fake::msg("inv", &fake::inventory(&[benign, hostile]));
        nodes[0].announce.send_replace(inv);
        let kept = || {
            origins
                .view
                .borrow()
                .origins(Network::Mainnet, 0)
                .blocks
                .len()
                == 2
        };
        within(moving(&kept)).await;
        let thread = std::thread::Builder::new().name("zeal-p2p-test".into());
        let panicked = thread.spawn(|| panic!("{AGENT} at 127.66.0.2:8233"));
        assert!(panicked.expect("a thread").join().is_err());

        // The map's payloads: `get_peers`' map, with the crawl as the app attaches it on
        // Mainnet, once Geo placed the listed peers; the crawl's layer; `get_origins`' answer.
        let query = PeersQuery {
            network: Network::Mainnet,
            set: PeerSetKind::Connected,
            map: true,
        };
        let placed = async {
            loop {
                let report = peers.report(query).await;
                let map = report
                    .expect("PeerWatch answers")
                    .map
                    .expect("the map asked for");
                if map.peers.len() == LISTED.len() {
                    break map;
                }
                sleep(ms(200)).await;
            }
        };
        let mut map = within(placed).await;
        let crawl = crawler.handle.view.borrow().clone();
        map.crawl = Option::clone(&crawl);
        let crawl = Option::clone(&crawl).expect("crawling is on");
        let origins_now = origins.view.borrow().origins(Network::Mainnet, 0);
        let tags: Vec<_> = (origins_now.blocks.iter()).map(|o| o.tag.clone()).collect();
        assert!(tags.contains(&Some("Evil Pool [31m".into())), "{tags:?}");
        let payloads = [
            serde_json::to_string(&map),
            serde_json::to_string(&crawl),
            serde_json::to_string(&origins_now),
        ];
        for payload in payloads {
            let payload = payload.expect("JSON");
            assert_eq!(ip_literals(&payload), Vec::<&str>::new(), "{payload}");
        }

        // `Debug` of what holds addresses: a crawl table and a probe with one of each family,
        // the own nodes from PeerWatch, Geo's table and every actor's view.
        let fixtures = fixtures(&seeds);
        let now = 1_765_000_000_000;
        let addrs: Vec<PeerAddr> = (fixtures.iter())
            .map(|ip| PeerAddr::new(*ip, 8233).expect("a usable address"))
            .collect();
        let mut table = Crawl::<RandomState>::default();
        table.loopback = true;
        table.add(addrs.iter().map(|addr| (now, Some(*addr))), true, now);
        let ips = fixtures.iter().copied();
        table.own(fake::HEIGHT, ips, [(addrs[0], 1)], BUILT, now);
        let probe = Probe {
            implementation: 3,
            start_height: fake::HEIGHT,
            addr_recv: Some(addrs[1]),
            addrs: addrs.iter().map(|addr| (1, Some(*addr))).collect(),
        };
        let own = Arc::clone(&peers.own.borrow());
        assert_eq!(own.connected.len(), LISTED.len());
        let printed = format!(
            "{addrs:?} {table:?} {own:?} {probe:?} {:?} {:?} {:?} {peers:?}",
            *geo.view.borrow(),
            *crawler.handle.view.borrow(),
            *origins.view.borrow(),
        );
        assert!(printed.contains("known: ") && printed.contains("GeoTable(2026-12"));
        for ip in &fixtures {
            assert!(!printed.contains(&ip.to_string()), "{ip}: {printed}");
        }

        // Crawling off; the node stops and the history is written.
        crawler.off().await;
        within(registry.shutdown()).await;
        assert!(recorder.flush().await, "the recorder writes its files");
        drop(peers);

        let logged: Vec<String> = logged.try_iter().collect();
        let location =
            |line: &String| line.contains("P2P thread panicked") && line.contains("p2p.rs");
        assert!(logged.iter().any(location), "{logged:#?}");
        let mut quoted: Vec<String> = fixtures.iter().map(IpAddr::to_string).collect();
        // Every fake of this binary's tests is at 127.x.0.1, x from 20 to 79.
        quoted.extend((2..8).map(|x| format!("127.{x}")));
        quoted.extend(["Hostile", "aaaa"].map(String::from));
        quoted.extend(TAGS.map(String::from));
        for line in &logged {
            let leak = quoted.iter().find(|text| line.contains(text.as_str()));
            assert!(leak.is_none(), "{leak:?} in {line}");
        }

        // No fixture IP in any file of the data folder, as text or as bytes.
        let forms = |ip: &IpAddr| -> Vec<Vec<u8>> {
            let text = ip.to_string().into_bytes();
            match ip {
                IpAddr::V4(v4) => vec![
                    text,
                    v4.octets().to_vec(),
                    v4.to_ipv6_mapped().octets().to_vec(),
                ],
                IpAddr::V6(v6) => vec![text, v6.octets().to_vec()],
            }
        };
        let forms: Vec<Vec<u8>> = fixtures.iter().flat_map(forms).collect();
        let files = files(dir.path());
        assert!(
            files
                .iter()
                .any(|file| file.extension() == Some("zgeo".as_ref()))
        );
        for file in &files {
            let bytes = std::fs::read(file).expect("a file of the test's");
            for form in &forms {
                let found = bytes.windows(form.len()).any(|run| run == &form[..]);
                assert!(!found, "{form:?} in {}", file.display());
            }
        }
    }
}
