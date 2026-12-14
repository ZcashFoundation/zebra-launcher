//! Zeal's P2P connections ([`conn::run`]) against fake nodes (`support/p2p.rs`): a probe's
//! handshake and its first real `addr` dump; the listener's answers, its block announcements and
//! its age; each misbehaviour's own close; the counters; and, in every fake's log, that Zeal
//! never sent a forbidden command. No `Debug` of the connection's types prints an address.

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
