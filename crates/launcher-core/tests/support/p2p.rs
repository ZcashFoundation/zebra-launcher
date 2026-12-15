//! A fake Zcash node for the P2P tests, included with `#[path = "support/p2p.rs"] mod fake;`.
//! It has its own encoder, written from the wire layout and not from Zeal's codec, so a bug there
//! cannot hide behind a shared one. Each fake serves one connection on a loopback port, or each
//! connection Zeal opens for a [`node`]: it answers Zeal's `version` with its own and a `verack`,
//! answers `getaddr` from its script, sends its cues once the handshake is done, misbehaves on
//! demand, and logs every frame Zeal sent.

#![allow(dead_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, tcp::OwnedReadHalf};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;

pub const MAINNET: [u8; 4] = [0x24, 0xe9, 0x27, 0x64];
pub const TESTNET: [u8; 4] = [0xfa, 0x1a, 0xf9, 0xbf];
/// The fake's `version`: its protocol version, start height and the address it names as Zeal's.
pub const VERSION: u32 = 170_200;
pub const HEIGHT: u32 = 3_676_768;
pub const ZEAL: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 8233);
/// In an `addr` entry, the fake's own address.
pub const ME: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

/// How the fake breaks the handshake, or stops reading after it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fault {
    #[default]
    None,
    NoVerack,
    /// Sends its `version` and its `verack` each 200 ms late.
    Late,
    /// A 2,000 B user agent.
    HugeAgent,
    BadChecksum,
    WrongMagic,
    NotReading,
    /// Closes after its `version`, as a Zebra refusing Zeal's does.
    Hangup,
    /// Closes at Zeal's `getaddr`, as a node that restarts, or drops this IP's newer connection,
    /// may.
    HangupAtGetaddr,
    /// Sends nothing and drops the connection with Zeal's `version` unread, which resets it, as a
    /// Zebra with its inbound slots full, or that heard from this IP within 119 s, does.
    Reset,
    /// Reads Zeal's `version`, then closes without sending a byte.
    Refuse,
}

/// What the fake says and does.
#[derive(Default)]
pub struct Script {
    pub agent: &'static str,
    pub fault: Fault,
    /// The `addr` messages that answer a `getaddr`, in order, each of (claimed time, address).
    pub addrs: Vec<Vec<(u32, SocketAddr)>>,
    /// Bytes sent after the handshake, each after its delay.
    pub cues: Vec<(Duration, Vec<u8>)>,
    /// Bytes sent after the handshake, each time the test sets them.
    pub announce: Option<watch::Receiver<Vec<u8>>>,
}

/// A frame Zeal sent: its command and body.
pub type Sent = (String, Vec<u8>);

/// Starts a fake for one connection: its address, and its task, which ends with what Zeal sent
/// once Zeal closes. Its receive buffer is small, so a fake that stops reading soon stalls Zeal.
pub async fn spawn(script: Script) -> (SocketAddr, JoinHandle<Vec<Sent>>) {
    let socket = TcpSocket::new_v4().expect("a socket");
    socket.set_recv_buffer_size(4096).expect("a small buffer");
    socket
        .bind(([127, 0, 0, 1], 0).into())
        .expect("a loopback port");
    let listener = socket.listen(1).expect("a listener");
    let addr = listener.local_addr().expect("a bound address");
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("Zeal connects");
        serve(stream, script).await
    });
    (addr, task)
}

async fn serve(stream: TcpStream, script: Script) -> Vec<Sent> {
    if script.fault == Fault::Reset {
        let _ = stream.readable().await;
        return Vec::new();
    }
    let me = stream.local_addr().expect("a connected stream's address");
    let (mut rd, mut wr) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let writer = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let mut log = Vec::new();
    let Some(first) = read(&mut rd).await else {
        return log;
    };
    log.push(first);
    if script.fault == Fault::Refuse {
        return log;
    }
    let magic = if script.fault == Fault::WrongMagic {
        TESTNET
    } else {
        MAINNET
    };
    let agent = match script.fault {
        Fault::HugeAgent => vec![b'a'; 2_000],
        _ => script.agent.as_bytes().to_vec(),
    };
    let mut version = frame(magic, "version", &version_body(&agent));
    if script.fault == Fault::BadChecksum {
        version[20] ^= 1;
    }
    let late = script.fault == Fault::Late;
    if late {
        sleep(Duration::from_millis(200)).await;
    }
    let _ = tx.send(version);
    if script.fault == Fault::Hangup {
        drop(tx);
        let _ = writer.await;
        return log;
    }
    if script.fault != Fault::NoVerack {
        if late {
            sleep(Duration::from_millis(200)).await;
        }
        let _ = tx.send(frame(magic, "verack", &[]));
    }
    let (mut cues, mut addrs) = (Some(script.cues), script.addrs.into_iter());
    let mut announce = script.announce;
    while let Some((command, body)) = read(&mut rd).await {
        if command == "verack"
            && let Some(cues) = cues.take()
        {
            if let Some(mut announce) = announce.take() {
                // A weak sender, so the writer still ends with the connection.
                let tx = tx.downgrade();
                tokio::spawn(async move {
                    while announce.changed().await.is_ok() {
                        let bytes = announce.borrow_and_update().clone();
                        let Some(tx) = tx.upgrade() else { break };
                        let _ = tx.send(bytes);
                    }
                });
            }
            let tx = tx.clone();
            tokio::spawn(async move {
                for (delay, bytes) in cues {
                    sleep(delay).await;
                    let _ = tx.send(bytes);
                }
            });
            if script.fault == Fault::NotReading {
                log.push((command, body));
                break;
            }
        }
        if command == "getaddr" && script.fault == Fault::HangupAtGetaddr {
            log.push((command, body));
            break;
        }
        if command == "getaddr" {
            for entries in addrs.by_ref() {
                let mine = |(time, at)| (time, if at == ME { me } else { at });
                let _ = tx.send(addr(&entries.into_iter().map(mine).collect::<Vec<_>>()));
            }
        }
        log.push((command, body));
    }
    // Zeal's end ends the writer: at once if the fake read it, else at the first failed write.
    drop(tx);
    let _ = writer.await;
    log
}

/// A fake that serves each connection Zeal opens to `at`: how many it accepted and how many are
/// open, and the bytes each sends after its handshake whenever `announce` is set.
pub struct Node {
    pub at: SocketAddr,
    pub accepted: Arc<AtomicUsize>,
    pub open: Arc<AtomicUsize>,
    pub announce: watch::Sender<Vec<u8>>,
}

impl Node {
    pub fn accepted(&self) -> usize {
        self.accepted.load(SeqCst)
    }

    pub fn open(&self) -> usize {
        self.open.load(SeqCst)
    }
}

/// Starts a [`Node`] at `at`, port 0 for any, serving each connection with `script()`.
pub async fn node(at: SocketAddr, script: impl Fn() -> Script + Send + 'static) -> Node {
    let listener = TcpListener::bind(at)
        .await
        .expect("a free loopback address");
    let at = listener.local_addr().expect("a bound address");
    let (announce, _) = watch::channel(Vec::new());
    let (accepted, open) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let node = Node {
        at,
        accepted: Arc::clone(&accepted),
        open: Arc::clone(&open),
        announce: announce.clone(),
    };
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepted.fetch_add(1, SeqCst);
            open.fetch_add(1, SeqCst);
            let script = Script {
                announce: Some(announce.subscribe()),
                ..script()
            };
            let open = Arc::clone(&open);
            tokio::spawn(async move {
                serve(stream, script).await;
                open.fetch_sub(1, SeqCst);
            });
        }
    });
    node
}

/// The next frame Zeal sends, or `None` once it closes.
async fn read(rd: &mut OwnedReadHalf) -> Option<Sent> {
    let mut header = [0; 24];
    rd.read_exact(&mut header).await.ok()?;
    let len = u32::from_le_bytes(header[16..20].try_into().expect("4 B"));
    let mut body = vec![0; usize::try_from(len).expect("Zeal's frames are small")];
    rd.read_exact(&mut body).await.ok()?;
    let command = String::from_utf8_lossy(&header[4..16]);
    Some((command.trim_end_matches('\0').to_owned(), body))
}

/// A frame: the magic, the command padded with NUL, the body's length and SHA256d's first 4 B.
pub fn frame(magic: [u8; 4], command: &str, body: &[u8]) -> Vec<u8> {
    let mut name = [0; 12];
    name[..command.len()].copy_from_slice(command.as_bytes());
    let len = u32::try_from(body.len()).expect("a test body under 4 GiB");
    let sum = Sha256::digest(Sha256::digest(body));
    [&magic[..], &name, &len.to_le_bytes(), &sum[..4], body].concat()
}

/// A Mainnet frame.
pub fn msg(command: &str, body: &[u8]) -> Vec<u8> {
    frame(MAINNET, command, body)
}

/// A count in its shortest CompactSize form, up to 65,535.
pub fn compact(n: usize) -> Vec<u8> {
    let n = u16::try_from(n).expect("test counts fit in 2 B");
    match n {
        0..0xfd => vec![n.to_le_bytes()[0]],
        _ => [&[0xfd][..], &n.to_le_bytes()].concat(),
    }
}

/// A 16 B IPv6 or IPv4-mapped address and a big-endian port, after 8 B of services.
fn net_addr(services: u64, at: SocketAddr) -> Vec<u8> {
    let ip = match at.ip() {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    };
    [
        &services.to_le_bytes()[..],
        &ip.octets(),
        &at.port().to_be_bytes(),
    ]
    .concat()
}

fn version_body(agent: &[u8]) -> Vec<u8> {
    [
        &VERSION.to_le_bytes()[..],
        &1_u64.to_le_bytes(),             // services
        &1_765_000_000_u64.to_le_bytes(), // time
        &net_addr(0, ZEAL),               // addr_recv
        &net_addr(1, ([0; 4], 0).into()), // addr_from
        &[7; 8],                          // nonce
        &compact(agent.len()),
        agent,
        &HEIGHT.to_le_bytes(),
        &[1], // relay
    ]
    .concat()
}

/// An `addr` of (claimed time, address) entries.
pub fn addr(entries: &[(u32, SocketAddr)]) -> Vec<u8> {
    let entry =
        |(time, at): &(u32, SocketAddr)| [&time.to_le_bytes()[..], &net_addr(1, *at)].concat();
    let body: Vec<u8> = entries.iter().flat_map(entry).collect();
    msg("addr", &[compact(entries.len()), body].concat())
}

/// An inventory body: a count and (type, 32 B hash) entries.
pub fn inventory(entries: &[(u32, [u8; 32])]) -> Vec<u8> {
    let entry = |(kind, hash): &(u32, [u8; 32])| [&kind.to_le_bytes()[..], hash].concat();
    let body: Vec<u8> = entries.iter().flat_map(entry).collect();
    [compact(entries.len()), body].concat()
}

/// A `ping` with its nonce, padded to `len` bytes.
pub fn ping(nonce: u64, len: usize) -> Vec<u8> {
    let mut body = nonce.to_le_bytes().to_vec();
    body.resize(len.max(8), 0xaa);
    msg("ping", &body)
}

/// `bytes` one at a time, each `every` after the last.
pub fn trickle(bytes: &[u8], every: Duration) -> Vec<(Duration, Vec<u8>)> {
    bytes.iter().map(|byte| (every, vec![*byte])).collect()
}

/// `frames`, all at once.
pub fn now(frames: impl IntoIterator<Item = Vec<u8>>) -> Vec<(Duration, Vec<u8>)> {
    frames
        .into_iter()
        .map(|frame| (Duration::ZERO, frame))
        .collect()
}

/// The fake's `version` frame: as a cue, a second one, after which Zeal closes having answered
/// everything before it.
pub fn version() -> Vec<u8> {
    msg("version", &version_body(b"/Zebra:7.3.0/"))
}
