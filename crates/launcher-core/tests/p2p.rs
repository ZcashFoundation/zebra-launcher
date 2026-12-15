//! Zeal's P2P connections ([`conn::run`]) against fake nodes (`support/p2p.rs`): a probe's
//! handshake and its first real `addr` dump; the listener's answers, its block announcements and
//! its age; each misbehaviour's own close; the counters; and, in every fake's log, that Zeal
//! never sent a forbidden command. No `Debug` of the connection's types prints an address. Then
//! the crawler on its thread (`mod crawler`), and that no log holds an IP or an agent.

#[path = "support/p2p.rs"]
mod fake;

use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use fake::{Fault, Script, Sent};
use launcher_core::net::PeerAddr;
use launcher_core::p2p::P2pCounters;
use launcher_core::p2p::codec::CodecError;
use launcher_core::p2p::conn::{self, BUDGET, Close, LIMITS, Limits, Mode, Params, Probe};
use launcher_types::Network;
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
        network: Network::Mainnet,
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
    let run = conn::run(peer(at), mode, &params, &counters, &events);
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
    let (version, height) = (probe.version, probe.start_height);
    assert_eq!(
        (version, probe.implementation, height),
        (fake::VERSION, 0, fake::HEIGHT)
    );
    assert_eq!(probe.addr_recv, Some(peer(fake::ZEAL)));
    let want: Vec<_> = dump
        .iter()
        .map(|&(time, at)| (time, Some(peer(at))))
        .collect();
    assert_eq!(probe.addrs, want, "the fake's own address alone is no dump");
    assert!(probe.rtt < LIMITS.shake);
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
    assert_eq!(
        (probe.version, probe.start_height),
        (fake::VERSION, fake::HEIGHT)
    );
    assert_eq!(probe.addr_recv, Some(peer(fake::ZEAL)));
    assert!(probe.addrs.is_empty());
    assert!(start.elapsed() < LIMITS.addr, "the close ends the wait");
    assert_eq!(commands(&log), ["version", "verack", "getaddr"]);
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
        (fault(Fault::NoVerack), LISTEN, short, Close::Handshake),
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

    // A port nobody listens on.
    let gone = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let at = gone.local_addr().expect("a bound address");
    drop(gone);
    let (counters, (events, _)) = (P2pCounters::default(), mpsc::channel(1));
    let end = conn::run(peer(at), LISTEN, &params(LIMITS), &counters, &events).await;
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
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::{SystemTime, UNIX_EPOCH};

    use launcher_core::geo::{GeoTable, GeoView, Limits as GeoLimits, table::build};
    use launcher_core::p2p::{self, OwnNet, OwnNets, P2pConfig, P2pCounters, P2pHandle, P2pInputs};
    use launcher_types::Network;
    use launcher_types::map::{Country, CrawlLayer, GeoState, Place, cell};
    use tokio::sync::watch;
    use tokio::time::{sleep, timeout};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    use super::fake::{self, Fault, Script};
    use super::{LIMIT, LIMITS, Limits, ZEBRA, ms, peer};

    const ZAKURA: &str = "/Zakura:1.9.1/";
    const HOUR: u64 = 3_600_000;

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

    /// Own nodes on Mainnet at `tip`, connected to `peers` as outbound Zakuras.
    fn mainnet(tip: u32, peers: &[SocketAddr]) -> OwnNets {
        let net = OwnNet {
            version: Some(170_200),
            tip,
            connected: peers.iter().map(SocketAddr::ip).collect(),
            outbound: peers.iter().map(|at| (peer(*at), 1)).collect(),
        };
        OwnNets(vec![(Network::Mainnet, net)])
    }

    struct Crawler {
        on: watch::Sender<bool>,
        own: watch::Sender<Arc<OwnNets>>,
        _geo: watch::Sender<GeoView>,
        counters: Arc<P2pCounters>,
        ahead: Arc<AtomicU64>,
        handle: P2pHandle,
    }

    /// Crawling, on, with `seeds` as the DNS seeders and short handshake and `addr` limits.
    fn start(seeds: &[SocketAddr], port: u16, own: OwnNets) -> Crawler {
        let ((on, on_rx), (own, own_rx)) = (watch::channel(true), watch::channel(Arc::new(own)));
        let (geo, geo_rx) = watch::channel(table());
        let (counters, ahead) = (
            Arc::new(P2pCounters::default()),
            Arc::new(AtomicU64::new(0)),
        );
        let inputs = P2pInputs {
            on: on_rx,
            own: own_rx,
            geo: geo_rx,
            counters: Arc::clone(&counters),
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
        };
        let handle = p2p::spawn(inputs, config);
        Crawler {
            on,
            own,
            _geo: geo,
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

        // 120 s after the probe, a getaddr: C and D join and are probed; D's checksum is wrong.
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
        // With 7 own nodes' peers, 9 nodes are reachable: the listener's target is 2.
        let peers: Vec<SocketAddr> = (40..47).map(|x| at(x, port)).collect();
        let mut crawler = start(&[a.at, b.at], port, mainnet(fake::HEIGHT, &peers));
        crawler.view(|layer| layer.sample[0] == 2).await;
        let listening = || [&a, &b].iter().all(|n| n.accepted() == 2 && n.open() == 1);
        until("a listener connection to A and one to B", listening).await;
        sleep(ms(200)).await;

        let inv = fake::msg("inv", &fake::inventory(&[(2, [9; 32])]));
        a.announce.send_replace(inv.clone());
        sleep(ms(300)).await;
        b.announce.send_replace(inv);
        sleep(ms(300)).await;
        crawler.ahead.fetch_add(10_000, Relaxed);
        let heard = timeout(LIMIT, crawler.handle.heard.recv()).await;
        let heard = heard.expect("settled 10 s later").expect("the crawl runs");
        assert_eq!(heard.network, Network::Mainnet);
        assert_eq!((heard.hash, heard.place), ([9; 32], Some(place())));
        assert_eq!(heard.implementation, 1, "A, a Zakura, announced it first");
        assert_eq!((heard.heard, heard.sampled), (2, 2));
        let lead = heard.lead_ms.expect("B announced it too");
        assert!((250..2_000).contains(&lead), "{lead} ms");
        crawler.off().await;
    }

    #[tokio::test]
    async fn mainnet_is_crawled_only_while_an_own_node_runs_there() {
        let a = fake::node(at(50, 0), zebra).await;
        let testnet = OwnNet {
            version: Some(170_200),
            ..OwnNet::default()
        };
        let mainnet_off = OwnNet::default();
        let own = OwnNets(vec![
            (Network::Testnet, testnet),
            (Network::Mainnet, mainnet_off),
        ]);
        let mut crawler = start(&[a.at], a.at.port(), own);
        let layer = crawler.view(|_| true).await;
        assert_eq!(layer.known, 0, "not even the seeders are asked");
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

    /// Hostile nodes, one of each misbehaviour, and a forced panic on a `zeal-p2p` thread: no log
    /// line at any level, from any test of this binary meanwhile, holds an IP or an agent.
    #[tokio::test]
    async fn no_log_holds_an_ip_or_an_agent() {
        let (tx, logged) = std::sync::mpsc::channel();
        let capture = tracing_subscriber::registry().with(Capture(tx));
        tracing::subscriber::set_global_default(capture).expect("this binary's only subscriber");
        launcher_core::panics::install_hook();
        const AGENT: &str = "/Hostile:6.6.6 127.66.0.1/";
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
        let crawler = start(&seeds, port, mainnet(fake::HEIGHT, &[]));
        let probed = || {
            nodes
                .iter()
                .all(|node| node.accepted() == 1 && node.open() == 0)
        };
        until("each node is probed", probed).await;
        let thread = std::thread::Builder::new().name("zeal-p2p-test".into());
        let panicked = thread.spawn(|| panic!("{AGENT} at 127.66.0.2:8233"));
        assert!(panicked.expect("a thread").join().is_err());
        crawler.off().await;

        let logged: Vec<String> = logged.try_iter().collect();
        let location =
            |line: &String| line.contains("P2P thread panicked") && line.contains("p2p.rs");
        assert!(logged.iter().any(location), "{logged:#?}");
        for line in &logged {
            let leaks = ["127.", "Hostile", "aaaa"]
                .iter()
                .any(|text| line.contains(text));
            assert!(!leaks, "{line}");
        }
    }
}
