//! A P2P connection of Network crawling ([MAP.md](../../../../docs/MAP.md#what-zeal-sends)): each
//! wait has a limit, each byte counts, Zeal sends only what [`Out`] holds and no `Debug` an IP.

use std::io::{self, ErrorKind};
use std::pin::Pin;
use std::sync::atomic::Ordering::Relaxed;
use std::task::{Context, Poll, ready};
use std::time::Duration;
use std::{fmt, mem};

use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{self, error::SendError};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout, timeout_at};

use super::P2pCounters;
use super::codec::{self, CodecError, Message, Out};
use crate::net::PeerAddr;
use crate::peers::{printable, report::implementation};

/// A connection's limits, which tests shorten: `shake` to connect and for the whole handshake;
/// `addr` for a probe's `getaddr` and dump (16 s a probe in all); `idle` for a listener's next
/// message, which must then complete within `message`; `write`; `bytes` in and out an hour.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub shake: Duration,
    pub addr: Duration,
    pub idle: Duration,
    pub message: Duration,
    pub write: Duration,
    pub bytes: u64,
}

pub const LIMITS: Limits = Limits {
    shake: Duration::from_secs(3),
    addr: Duration::from_secs(10),
    idle: Duration::from_secs(180),
    message: Duration::from_secs(30),
    write: Duration::from_secs(10),
    bytes: 4 << 20,
};

/// What Zeal's `version` says, Mainnet's highest own protocol version and tip, and the limits.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub version: u32,
    pub start_height: u32,
    pub limits: Limits,
}

/// A probe, which sends `getaddr` if it is due, or listener connection `id` for `age`.
#[derive(Clone, Copy, Debug)]
pub enum Mode {
    Probe { getaddr: bool },
    Listen { id: u64, age: Duration },
}

/// Where a probe that got in sends its handshake, with a sender for the crawl's answer: stay
/// open as listener connection `id` for `age`, or close.
pub type Keep = mpsc::Sender<(PeerAddr, Probe, oneshot::Sender<Option<(u64, Duration)>>)>;

/// A probe's handshake: the remote's implementation (from its cleaned agent), start height and
/// `addr_recv`; its first real `addr` dump if asked for and in time.
pub struct Probe {
    pub implementation: usize,
    pub start_height: u32,
    pub addr_recv: Option<PeerAddr>,
    pub addrs: Vec<(u32, Option<PeerAddr>)>,
}

impl fmt::Debug for Probe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (h, n) = (self.start_height, self.addrs.len());
        write!(f, "Probe {{ start_height: {h}, addrs: {n} }}")
    }
}

/// Why a connection ended: past a limit (`Slow` for a late handshake, [`BUDGET`] for the bytes), a
/// frame the codec refused ([`Close::dropped`] when the remote closed or reset it after the
/// handshake), `Busy`: the remote closed or reset it before its first byte, as Zebra and Zakura
/// turn an IP away at accept while their inbound slots are full or within 119 s of its last
/// connection, or `Handshake`: another message in place of their `version` or `verack`, or the
/// remote closing or resetting it after its first byte and before both came. A listener
/// connection always ends with one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Close {
    Connect,
    Busy,
    Handshake,
    Codec(CodecError),
    Slow,
    Idle,
    Write,
    Age,
}

pub const BUDGET: Close = Close::Codec(CodecError::Io(ErrorKind::QuotaExceeded));

impl Close {
    /// Whether the remote closed or reset the connection, rather than misbehaved or spent the
    /// budget.
    pub fn dropped(self) -> bool {
        use CodecError::{Incomplete, Io};
        matches!(self, Self::Codec(Incomplete | Io(_))) && self != BUDGET
    }
}

/// Connects to `addr`, sends `version` at once (naming `addr` as its `addr_recv`), completes the
/// handshake, then probes or listens. A listener connection sends each block announcement to
/// `events` as (`id`, hash, when read); a full channel drops it rather than stall the connection.
/// A probe that got in, and read the whole `addr` dump if it asked, goes to `keep` if given, and
/// then ends as the listener connection the crawl makes it, or with `Age` once it is closed.
pub async fn run(
    addr: PeerAddr,
    mode: Mode,
    params: &Params,
    counters: &P2pCounters,
    events: &mpsc::Sender<(u64, [u8; 32], Instant)>,
    keep: Option<&Keep>,
) -> Result<Probe, Close> {
    let (limits, since, me) = (params.limits, Instant::now(), Some(addr));
    counters.dials.fetch_add(1, Relaxed);
    let stream = timeout(limits.shake, TcpStream::connect(addr.to_connect())).await;
    let stream = stream.ok().and_then(Result::ok).ok_or(Close::Connect)?;
    counters.open.fetch_add(1, Relaxed);
    let mut conn = Conn {
        stream,
        params,
        counters,
        since,
        used: 0,
        heard: false,
    };
    let hello = Out::Version(params.version, addr, params.start_height);
    let by = Instant::now() + limits.shake;
    let Message::Version {
        addr_recv,
        agent,
        start_height,
        ..
    } = conn.shake(hello, by).await?
    else {
        return Err(Close::Handshake);
    };
    let Message::Verack = conn.shake(Out::Verack, by).await? else {
        return Err(Close::Handshake);
    };
    let mut probe = Probe {
        implementation: implementation(&printable(&String::from_utf8_lossy(&agent.0))),
        start_height,
        addr_recv,
        addrs: Vec::new(),
    };
    // A real dump: more than 1 entry, or 1 that is not the peer itself.
    let dump = |message: &mut Message| match message {
        Message::Addr(a) if a.len() > 1 || a.iter().any(|e| e.1 != me) => Some(mem::take(a)),
        _ => None,
    };
    let heard = |id, message: &mut Message| {
        if let Message::Inv(blocks) = message {
            for hash in blocks {
                let _ = events.try_send((id, *hash, Instant::now()));
            }
        }
        None::<()>
    };
    let (id, age) = match mode {
        Mode::Probe { getaddr } => {
            if getaddr {
                let asked = async {
                    conn.send(Out::GetAddr).await?;
                    conn.serve(dump).await
                };
                // No dump in time, or the remote closing or resetting the connection, keeps the
                // probe, and closes: a read cut short leaves no frame boundary to listen on.
                match timeout(limits.addr, asked).await {
                    Ok(Ok(addrs)) => probe.addrs = addrs,
                    Ok(Err(close)) if !close.dropped() => return Err(close),
                    _ => return Ok(probe),
                }
            }
            let Some(keep) = keep else { return Ok(probe) };
            let (answer, kept) = oneshot::channel();
            if let Err(SendError((_, probe, _))) = keep.send((addr, probe, answer)).await {
                return Ok(probe);
            }
            let Ok(Some(listen)) = kept.await else {
                return Err(Close::Age);
            };
            listen
        }
        Mode::Listen { id, age } => (id, age),
    };
    match timeout(age, conn.serve(|m| heard(id, m))).await {
        Ok(Err(close)) => Err(close),
        _ => Err(Close::Age),
    }
}

/// A connection's stream, which counts the bytes it reads and writes into the counters and the
/// hour's budget, past which a read fails with `QuotaExceeded`, and whether the remote sent any.
struct Conn<'a> {
    stream: TcpStream,
    params: &'a Params,
    counters: &'a P2pCounters,
    since: Instant,
    used: u64,
    heard: bool,
}

impl fmt::Debug for Conn<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Conn {{ used: {} }}", self.used)
    }
}

impl Drop for Conn<'_> {
    fn drop(&mut self) {
        self.counters.open.fetch_sub(1, Relaxed);
    }
}

impl AsyncRead for Conn<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.stream).poll_read(cx, buf))?;
        let n = (buf.filled().len() - before) as u64; // lossless: a usize fits in a u64
        self.counters.bytes_in.fetch_add(n, Relaxed);
        self.heard |= n > 0;
        Poll::Ready(self.spend(n))
    }
}

impl Conn<'_> {
    fn spend(&mut self, n: u64) -> io::Result<()> {
        if self.since.elapsed() >= Duration::from_secs(3_600) {
            (self.since, self.used) = (Instant::now(), 0);
        }
        self.used = self.used.saturating_add(n);
        let ok = self.used <= self.params.limits.bytes;
        ok.then_some(()).ok_or(ErrorKind::QuotaExceeded.into())
    }

    async fn send(&mut self, out: Out<'_>) -> Result<(), Close> {
        let frame = out.frame();
        let n = frame.len() as u64; // lossless: a usize fits in a u64
        self.counters.bytes_out.fetch_add(n, Relaxed);
        self.spend(n).map_err(|_| BUDGET)?;
        let wrote = timeout(self.params.limits.write, self.stream.write_all(&frame)).await;
        wrote.ok().and_then(Result::ok).ok_or(Close::Write)
    }

    /// Sends `out`, then reads the remote's next message, whole by `by`, the handshake's end,
    /// else it is `Slow`, as a busy Zebra accepting one connection a second can be. A remote that
    /// closes or resets the connection here refuses the handshake, as Zebra does, or, before its
    /// first byte, was busy.
    async fn shake(&mut self, out: Out<'_>, by: Instant) -> Result<Message, Close> {
        let conn = &mut *self;
        let read = async move {
            conn.send(out).await?;
            Ok::<_, Close>(codec::read(conn, false).await)
        };
        let read = timeout_at(by, read).await.map_err(|_| Close::Slow)??;
        read.map_err(|c| match Close::Codec(c) {
            c if !c.dropped() => c,
            _ if self.heard => Close::Handshake,
            _ => Close::Busy,
        })
    }

    /// The next message: its first byte within the idle limit, the rest within the message limit.
    async fn next(&mut self) -> Result<Message, Close> {
        let limits = self.params.limits;
        let first = timeout(limits.idle, self.stream.peek(&mut [0])).await;
        let _ = first.map_err(|_| Close::Idle)?; // a failed peek fails the read
        let read = timeout(limits.message, codec::read(self, true)).await;
        read.map_err(|_| Close::Slow)?.map_err(Close::Codec)
    }

    /// Answers each message until `f` takes one: `pong`; an empty `addr`, `inv` or `headers` for
    /// `getaddr`, `mempool` or `getheaders`; `notfound` for `getdata`; nothing for `getblocks`
    /// (no empty answer satisfies it) or the rest. A second `version` closes.
    async fn serve<T>(&mut self, mut f: impl FnMut(&mut Message) -> Option<T>) -> Result<T, Close> {
        use Message::{GetBlocks, GetData, GetHeaders};
        loop {
            let mut message = self.next().await?;
            if let Some(taken) = f(&mut message) {
                return Ok(taken);
            }
            let asked = matches!(message, GetHeaders | GetBlocks | GetData(_));
            self.counters.asked.fetch_add(u64::from(asked), Relaxed);
            let out = match &message {
                Message::Version { .. } => return Err(Close::Handshake),
                Message::Ping(nonce) => Out::Pong(*nonce),
                Message::GetAddr => Out::NoAddr,
                Message::Mempool => Out::NoInv,
                GetHeaders => Out::NoHeaders,
                GetData(answer) => Out::NotFound(answer),
                _ => continue,
            };
            self.send(out).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_connection_prints_no_address() {
        let listener = TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.expect("a loopback port");
        let at = listener.local_addr().expect("a bound address");
        let stream = TcpStream::connect(at).await.expect("a loopback connect");
        let params = Params {
            version: 170_200,
            start_height: 1,
            limits: LIMITS,
        };
        let (counters, since) = (P2pCounters::default(), Instant::now());
        counters.open.fetch_add(1, Relaxed);
        let conn = Conn {
            stream,
            params: &params,
            counters: &counters,
            since,
            used: 0,
            heard: false,
        };
        assert_eq!(format!("{conn:?}"), "Conn { used: 0 }");
        drop(conn);
        assert_eq!(counters.open.load(Relaxed), 0, "dropping it closes it");
    }
}
