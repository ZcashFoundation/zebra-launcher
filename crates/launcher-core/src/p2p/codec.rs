//! Zcash P2P frames: the network's magic, the command (ASCII padded with NUL), the body's length
//! (u32 LE) and the first 4 B of its SHA256d, then the body. [`read`] checks the length first, keeps
//! a bounded prefix of the body, and checks the checksum before parsing. No `Debug` prints an IP.

use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, io};

use launcher_types::Network;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::net::PeerAddr;

/// The most entries an `addr` holds, and the most of an `inv` or `getdata` parsed.
pub const MAX_ENTRIES: usize = 1_000;

type Result<T> = std::result::Result<T, CodecError>;

pub fn magic(network: Network) -> [u8; 4] {
    match network {
        Network::Mainnet => [0x24, 0xe9, 0x27, 0x64],
        Network::Testnet => [0xfa, 0x1a, 0xf9, 0xbf],
    }
}

/// Why a frame is refused, by kind only. A stream that ends inside a frame is `Incomplete`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    Magic,
    Command,
    TooLong,
    Checksum,
    Malformed,
    Incomplete,
    Io(io::ErrorKind),
}

impl From<io::Error> for CodecError {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::UnexpectedEof => Self::Incomplete,
            kind => Self::Io(kind),
        }
    }
}

/// A message as Zeal reads it.
#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// What Zeal reads of a `version`; `addr_recv` is `None` for an unspecified IP or port 0.
    Version {
        version: u32,
        addr_recv: Option<PeerAddr>,
        agent: Agent,
        start_height: u32,
    },
    Verack,
    Ping(u64),
    Pong(u64),
    GetAddr,
    /// (claimed time of the last contact, address); no address for an unspecified IP or port 0.
    Addr(Vec<(u32, Option<PeerAddr>)>),
    /// The block hashes among the first 1,000 entries if at most 2 (an announcement), else none.
    Inv(Vec<[u8; 32]>),
    GetData(NotFound),
    GetHeaders,
    GetBlocks,
    Mempool,
    Headers,
    /// Any other command, whose body was hashed and skipped.
    Other,
}

/// A user agent as sent, ≤ 256 B of a peer's text: its `Debug` prints the length only.
#[derive(PartialEq, Eq)]
pub struct Agent(pub Vec<u8>);

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Agent({} B)", self.0.len())
    }
}

/// The body of the `notfound` that answers a `getdata`: its first 1,000 entries, as sent.
#[derive(Debug, PartialEq, Eq)]
pub struct NotFound(Vec<u8>);

/// What Zeal sends, so it never relays: no non-empty `addr`, `inv` or `headers`.
pub enum Out<'a> {
    /// (protocol version, to, start height), with services 0, relay 0, `addr_from` `[::]:0` (Zebra
    /// never dials it), the time rounded down to 5 minutes, `/Zeal:x.y.z/` and a random nonce.
    Version(u32, PeerAddr, u32),
    Verack,
    Pong(u64),
    GetAddr,
    /// The answers to `getaddr`, `mempool`, `getheaders` and `getdata`.
    NoAddr,
    NoInv,
    NoHeaders,
    NotFound(&'a NotFound),
}

impl Out<'_> {
    pub fn frame(&self, network: Network) -> Vec<u8> {
        let (command, body) = match *self {
            Out::Version(version, to, height) => ("version", version_body(version, to, height)),
            Out::Verack => ("verack", Vec::new()),
            Out::Pong(nonce) => ("pong", nonce.to_le_bytes().to_vec()),
            Out::GetAddr => ("getaddr", Vec::new()),
            Out::NoAddr => ("addr", vec![0]),
            Out::NoInv => ("inv", vec![0]),
            Out::NoHeaders => ("headers", vec![0]),
            Out::NotFound(answer) => ("notfound", answer.0.clone()),
        };
        let len = u32::try_from(body.len()).expect("Zeal's bodies hold 1,000 entries at most");
        let sum = Sha256::digest(Sha256::digest(&body));
        let mut frame = magic(network).to_vec();
        frame.extend(command.bytes().chain([0; 12]).take(12));
        frame.extend(len.to_le_bytes().into_iter().chain(sum.into_iter().take(4)));
        frame.extend(body);
        frame
    }
}

fn version_body(version: u32, to: PeerAddr, start_height: u32) -> Vec<u8> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let agent = format!("/Zeal:{}/", env!("CARGO_PKG_VERSION"));
    let to = to.to_connect();
    let ip = match to.ip() {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    };
    let mut body = [&version.to_le_bytes()[..], &[0; 8]].concat(); // services 0
    body.extend((now.unwrap_or_default().as_secs() / 300 * 300).to_le_bytes());
    body.extend([0; 8].into_iter().chain(ip.octets())); // addr_recv, with services 0
    body.extend(to.port().to_be_bytes());
    body.extend([0; 26]); // addr_from
    body.extend(RandomState::new().hash_one(0u8).to_le_bytes()); // nonce
    body.push(u8::try_from(agent.len()).expect("Zeal's agent is under 253 B"));
    body.extend(agent.bytes().chain(start_height.to_le_bytes()).chain([0])); // relay 0
    body
}

fn ensure(ok: bool, error: CodecError) -> Result<()> {
    ok.then_some(()).ok_or(error)
}

/// Reads one message for `net`. Until `shaken` (the handshake's end) a body is ≤ 1 KiB.
pub async fn read<R: AsyncRead + Unpin>(r: &mut R, net: Network, shaken: bool) -> Result<Message> {
    let mut header = [0; 24];
    r.read_exact(&mut header).await?;
    let [m0, m1, m2, m3, command @ .., l0, l1, l2, l3, s0, s1, s2, s3] = header;
    ensure([m0, m1, m2, m3] == magic(net), CodecError::Magic)?;
    let (name, pad) = command.split_at(command.iter().position(|&b| b == 0).unwrap_or(12));
    let ascii = name.iter().all(u8::is_ascii_graphic) && pad.iter().all(|&b| b == 0);
    ensure(ascii, CodecError::Command)?;
    // A body's cap and the prefix of it kept: 1 KiB before the handshake, as Zebra's; `version` and
    // `addr` whole; an `inv` or `getdata`'s count and 1,000 entries of up to 68 B; a ping's nonce.
    let (cap, keep) = match name {
        _ if !shaken => (1 << 10, 1 << 10),
        b"version" | b"addr" => (64 << 10, 64 << 10),
        b"inv" | b"getdata" => (2 << 20, 9 + MAX_ENTRIES * 68),
        b"ping" | b"pong" => (2 << 20, 8),
        _ => (2 << 20, 0),
    };
    let len = usize::try_from(u32::from_le_bytes([l0, l1, l2, l3])).unwrap_or(usize::MAX);
    ensure(len <= cap, CodecError::TooLong)?;
    let mut kept = Vec::with_capacity(len.min(keep));
    let (mut sha, mut buf, mut left) = (Sha256::new(), [0; 8192], len);
    while left > 0 {
        let chunk = &mut buf[..left.min(8192)];
        r.read_exact(chunk).await?;
        sha.update(&*chunk);
        kept.extend(chunk.iter().take(keep.saturating_sub(kept.len())));
        left -= chunk.len(); // at most `left`
    }
    let sum = Sha256::digest(sha.finalize());
    ensure(sum[..4] == [s0, s1, s2, s3], CodecError::Checksum)?;
    let (kept, unkept) = (&kept[..], len.saturating_sub(kept.len()));
    // A body that breaks the parser is malformed, and the panic's message reaches no log.
    let parsed = crate::panics::catch_expected(|| {
        let mut b = Body { kept, unkept };
        Ok(match name {
            b"version" => b.version()?,
            b"verack" => Message::Verack,
            b"ping" => Message::Ping(u64::from_le_bytes(b.take()?)),
            b"pong" => Message::Pong(u64::from_le_bytes(b.take()?)),
            b"getaddr" => Message::GetAddr,
            b"addr" => Message::Addr(b.addrs()?),
            b"inv" => {
                let (blocks, _) = b.inventory()?;
                Message::Inv(if blocks.len() > 2 { Vec::new() } else { blocks })
            }
            b"getdata" => Message::GetData(b.inventory()?.1),
            b"getheaders" => Message::GetHeaders,
            b"getblocks" => Message::GetBlocks,
            b"mempool" => Message::Mempool,
            b"headers" => Message::Headers,
            _ => Message::Other,
        })
    });
    parsed.unwrap_or(Err(CodecError::Malformed))
}

/// A body's kept prefix, read from the front, and the length of the declared body past it.
struct Body<'a> {
    kept: &'a [u8],
    unkept: usize,
}

impl<'a> Body<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.kept.split_at_checked(n).ok_or(CodecError::Malformed)?;
        self.kept = rest;
        Ok(head)
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.bytes(N)?.try_into().expect("`bytes(N)` gives N bytes"))
    }

    /// A CompactSize, refused unless in its shortest form.
    fn compact(&mut self) -> Result<u64> {
        let (n, min) = match self.take::<1>()? {
            [0xfd] => (u64::from(u16::from_le_bytes(self.take()?)), 0xfd),
            [0xfe] => (u64::from(u32::from_le_bytes(self.take()?)), 1 << 16),
            [0xff] => (u64::from_le_bytes(self.take()?), 1 << 32),
            [n] => return Ok(u64::from(n)),
        };
        (n >= min).then_some(n).ok_or(CodecError::Malformed)
    }

    /// A count of at most `max` entries of at least `size` B each, which the bytes left in the
    /// declared body (not only in the kept prefix) must hold.
    fn count(&mut self, size: usize, max: usize) -> Result<usize> {
        let n = usize::try_from(self.compact()?).unwrap_or(usize::MAX);
        let left = self.kept.len().saturating_add(self.unkept);
        let fits = n <= max && n.checked_mul(size).is_some_and(|bytes| bytes <= left);
        fits.then_some(n).ok_or(CodecError::Malformed)
    }

    /// Services, which are not read, a 16 B IP (an IPv4-mapped one read as IPv4) and a BE port.
    fn addr(&mut self) -> Result<Option<PeerAddr>> {
        self.bytes(8)?;
        let ip = Ipv6Addr::from(self.take::<16>()?);
        Ok(PeerAddr::new(ip.into(), u16::from_be_bytes(self.take()?)))
    }

    fn addrs(&mut self) -> Result<Vec<(u32, Option<PeerAddr>)>> {
        let n = self.count(30, MAX_ENTRIES)?;
        let entry = |b: &mut Self| Ok((u32::from_le_bytes(b.take()?), b.addr()?));
        (0..n).map(|_| entry(self)).collect()
    }

    /// The first 1,000 entries: the block hashes among them (type 2), and their `notfound`. A ZIP
    /// 239 `MSG_WTX` (type 5) adds a 32 B digest; any other entry is 36 B, as every known one is.
    fn inventory(&mut self) -> Result<(Vec<[u8; 32]>, NotFound)> {
        let (n, from) = (self.count(36, usize::MAX)?.min(MAX_ENTRIES), self.kept);
        let mut blocks = Vec::new();
        for _ in 0..n {
            let (kind, hash) = (u32::from_le_bytes(self.take()?), self.take()?);
            self.bytes(if kind == 5 { 32 } else { 0 })?;
            blocks.extend((kind == 2).then_some(hash));
        }
        // The count's shortest CompactSize, then the entries as sent.
        let [a, b] = (n as u16).to_le_bytes(); // lossless: `n` is at most 1,000
        let mut body = if n < 0xfd { vec![a] } else { vec![0xfd, a, b] };
        body.extend(&from[..from.len() - self.kept.len()]);
        Ok((blocks, NotFound(body)))
    }

    /// An agent of ≤ 256 B, as Zebra's; services, time, `addr_from`, nonce and `relay` are not read.
    fn version(&mut self) -> Result<Message> {
        let (version, _services_time) = (u32::from_le_bytes(self.take()?), self.bytes(16)?);
        let (addr_recv, _from_nonce) = (self.addr()?, self.bytes(34)?);
        let n = self.count(1, 256)?;
        let agent = Agent(self.bytes(n)?.to_vec());
        let start_height = u32::from_le_bytes(self.take()?);
        Ok(Message::Version {
            version,
            addr_recv,
            agent,
            start_height,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::Ipv4Addr;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::pin::{Pin, pin};
    use std::task::{Context, Poll, Waker};

    use tokio::io::ReadBuf;

    use super::*;

    const MAINNET: Network = Network::Mainnet;
    /// A Mainnet `verack`, written out from the header's layout.
    const VERACK: &str = "24e92764 76657261636b000000000000 00000000 5df6e0e2";
    /// The inventory types of a block and of a ZIP 239 transaction (`MSG_WTX`, 68 B).
    const BLOCK: u32 = 2;
    const WTX: u32 = 5;

    /// Bytes from hex, whitespace ignored.
    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        let byte = |i| u8::from_str_radix(&s[i..i + 2], 16).expect("test hex");
        (0..s.len()).step_by(2).map(byte).collect()
    }

    /// A Mainnet frame put together here, not by `Out::frame`: `command` padded with NUL, then
    /// `body`'s length and the first 4 B of its SHA256d.
    fn frame(command: &[u8], body: &[u8]) -> Vec<u8> {
        let mut name = [0; 12];
        name[..command.len()].copy_from_slice(command);
        let len = u32::try_from(body.len()).expect("a test body under 4 GiB");
        let sum = Sha256::digest(Sha256::digest(body));
        [
            &hex("24e92764")[..],
            &name,
            &len.to_le_bytes(),
            &sum[..4],
            body,
        ]
        .concat()
    }

    /// A Mainnet header alone, with a zero checksum.
    fn header(command: &[u8], len: usize) -> Vec<u8> {
        let mut frame = frame(command, &[]);
        let len = u32::try_from(len).expect("a test length under 4 GiB");
        frame[16..].copy_from_slice(&[&len.to_le_bytes()[..], &[0; 4]].concat());
        frame
    }

    /// An inventory entry of `kind` whose hash, and digest for a `MSG_WTX`, repeat `byte`.
    fn entry(kind: u32, byte: u8) -> Vec<u8> {
        let digest = if kind == WTX { 32 } else { 0 };
        [&kind.to_le_bytes()[..], &[byte; 32], &vec![byte; digest]].concat()
    }

    /// A CompactSize in its shortest form, written here apart from the codec.
    fn compact(n: u64) -> Vec<u8> {
        let (marker, width) = match n {
            0..=0xfc => (vec![], 1),
            0xfd..=0xffff => (vec![0xfd], 2),
            0x1_0000..=0xffff_ffff => (vec![0xfe], 4),
            _ => (vec![0xff], 8),
        };
        [marker, n.to_le_bytes()[..width].to_vec()].concat()
    }

    /// Polls `f` once: a read from memory never waits.
    fn now<T>(f: impl Future<Output = T>) -> T {
        match pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("a read from memory never waits"),
        }
    }

    fn decode(bytes: &[u8], shaken: bool) -> Result<Message> {
        now(read(&mut &bytes[..], MAINNET, shaken))
    }

    fn peer(ip: &str, port: u16) -> PeerAddr {
        PeerAddr::new(ip.parse().expect("a test address"), port).expect("a usable test address")
    }

    /// The `notfound` that answers a `getdata` with `body`.
    fn answer(body: &[u8]) -> NotFound {
        match decode(&frame(b"getdata", body), true) {
            Ok(Message::GetData(answer)) => answer,
            other => panic!("{other:?}"),
        }
    }

    fn zeal_agent() -> Agent {
        Agent(format!("/Zeal:{}/", env!("CARGO_PKG_VERSION")).into_bytes())
    }

    #[test]
    fn headers_round_trip() {
        let verack = hex(VERACK);
        assert_eq!(Out::Verack.frame(MAINNET), verack);
        assert_eq!(decode(&verack, false), Ok(Message::Verack));

        let pong = hex("fa1af9bf 706f6e670000000000000000 08000000 33bc15e5 efcdab8967452301");
        let nonce = 0x0123_4567_89ab_cdef;
        assert_eq!(Out::Pong(nonce).frame(Network::Testnet), pong);
        let read_pong = now(read(&mut &pong[..], Network::Testnet, false));
        assert_eq!(read_pong, Ok(Message::Pong(nonce)));

        // An empty `addr`, `inv` and `headers` hold a count of 0: SHA256d(00) starts 1406e058.
        let empty = |name: &str| hex(&format!("24e92764 {name} 01000000 1406e058 00"));
        let addr = empty("616464720000000000000000");
        let inv = empty("696e76000000000000000000");
        let headers = empty("686561646572730000000000");
        assert_eq!(Out::NoAddr.frame(MAINNET), addr);
        assert_eq!(Out::NoInv.frame(MAINNET), inv);
        assert_eq!(Out::NoHeaders.frame(MAINNET), headers);
        assert_eq!(decode(&addr, true), Ok(Message::Addr(Vec::new())));
        assert_eq!(decode(&inv, true), Ok(Message::Inv(Vec::new())));
        assert_eq!(decode(&headers, true), Ok(Message::Headers));

        let getaddr = frame(b"getaddr", &[]);
        assert_eq!(Out::GetAddr.frame(MAINNET), getaddr);
        assert_eq!(decode(&getaddr, true), Ok(Message::GetAddr));

        // A `getdata` for one block is answered with a `notfound` for the same block.
        let body = [hex("01"), entry(BLOCK, 0xbb)].concat();
        assert_eq!(
            Out::NotFound(&answer(&body)).frame(MAINNET),
            frame(b"notfound", &body)
        );

        for (command, message) in [
            (&b"getheaders"[..], Message::GetHeaders),
            (b"getblocks", Message::GetBlocks),
            (b"mempool", Message::Mempool),
            (b"notfound", Message::Other),
            (b"tx", Message::Other),
            (b"abcdefghijkl", Message::Other),
            (b"", Message::Other),
        ] {
            assert_eq!(decode(&frame(command, &[1, 2, 3]), true), Ok(message));
        }
    }

    #[test]
    fn a_version_gives_what_zeal_reads_and_debug_prints_no_address_or_agent() {
        let body = hex(concat!(
            "d8980200",                                               // version 170,200
            "0100000000000000",                                       // services
            "08c4336900000000",                                       // timestamp
            "0000000000000000 00000000000000000000ffffcb007107 2029", // addr_recv 203.0.113.7:8233
            "0100000000000000 20010db8000000000000000000000008 2029", // addr_from
            "8877665544332211",                                       // nonce
            "0d 2f5a656272613a372e332e302f",                          // agent /Zebra:7.3.0/
            "601a3800",                                               // start height 3,676,768
            "01",                                                     // relay
        ));
        let version = || Message::Version {
            version: 170_200,
            addr_recv: Some(peer("203.0.113.7", 8233)),
            agent: Agent(b"/Zebra:7.3.0/".to_vec()),
            start_height: 3_676_768,
        };
        let framed = [
            hex("24e92764 76657273696f6e0000000000 63000000 ededf280"),
            body.clone(),
        ];
        let read = decode(&framed.concat(), false);
        let printed = format!("{read:?}");
        assert_eq!(read, Ok(version()));
        assert!(
            !printed.contains("203") && !printed.contains("Zebra"),
            "{printed}"
        );
        assert!(printed.contains("PeerAddr(IPv4)") && printed.contains("Agent(13 B)"));

        // `relay` may be left out.
        let no_relay = frame(b"version", &body[..body.len() - 1]);
        assert_eq!(decode(&no_relay, false), Ok(version()));
        let cut = frame(b"version", &body[..body.len() - 2]);
        assert_eq!(decode(&cut, false), Err(CodecError::Malformed));
    }

    #[test]
    fn zeals_version_says_no_more_than_it_must() {
        let to = peer("203.0.113.7", 8233);
        let secs = || {
            let since = SystemTime::now().duration_since(UNIX_EPOCH);
            since.expect("the test runs after 1970").as_secs()
        };
        let before = secs();
        let (a, b) = (Out::Version(170_200, to, 7), Out::Version(170_200, to, 7));
        let (a, b) = (a.frame(MAINNET), b.frame(MAINNET));
        let after = secs();
        let agent = zeal_agent().0;
        let body = |at: usize, n: usize| &a[24 + at..24 + at + n];
        assert_eq!(body(0, 4), 170_200_u32.to_le_bytes());
        assert_eq!(body(4, 8), [0; 8], "no services");
        let time = u64::from_le_bytes(body(12, 8).try_into().expect("8 B"));
        assert_eq!(time % 300, 0, "rounded down to 5 minutes");
        assert!(
            before < time + 300 && time <= after,
            "{before} {time} {after}"
        );
        assert_eq!(body(20, 8), [0; 8], "addr_recv with no services");
        assert_eq!(body(28, 18), hex("00000000000000000000ffffcb007107 2029"));
        assert_eq!(body(46, 26), [0; 26], "addr_from [::]:0 with no services");
        assert_ne!(body(72, 8), &b[24 + 72..24 + 80], "a fresh nonce");
        let agent_field = [
            &[u8::try_from(agent.len()).expect("a short agent")][..],
            &agent,
        ]
        .concat();
        assert_eq!(body(80, agent_field.len()), agent_field);
        assert_eq!(
            &a[24 + 81 + agent.len()..],
            [7, 0, 0, 0, 0],
            "start height, relay 0"
        );
        let read = decode(&a, false);
        let want = Message::Version {
            version: 170_200,
            addr_recv: Some(to),
            agent: zeal_agent(),
            start_height: 7,
        };
        assert_eq!(read, Ok(want));
    }

    #[test]
    fn frames_that_break_a_header_rule_are_refused() {
        let testnet = hex("fa1af9bf 76657261636b000000000000 00000000 5df6e0e2");
        assert_eq!(decode(&testnet, true), Err(CodecError::Magic));
        let bad_sum = hex("24e92764 76657261636b000000000000 00000000 5df6e0e3");
        assert_eq!(decode(&bad_sum, true), Err(CodecError::Checksum));

        // Padded with something other than NUL, or not ASCII.
        for command in [
            "70696e67 00000000 00000078",
            "70696e67 20202020 20202020",
            "70e96e67 00000000 00000000",
            "70696e67 0a000000 00000000",
        ] {
            let frame = hex(&format!("24e92764 {command} 00000000 5df6e0e2"));
            assert_eq!(decode(&frame, true), Err(CodecError::Command), "{command}");
        }

        // A length over its cap is refused from the header alone; at the cap, the body is read.
        for (command, cap, shaken) in [
            (&b"version"[..], 1 << 10, false),
            (b"inv", 1 << 10, false),
            (b"version", 64 << 10, true),
            (b"addr", 64 << 10, true),
            (b"inv", 2 << 20, true),
            (b"ping", 2 << 20, true),
            (b"tx", 2 << 20, true),
        ] {
            let at = decode(&header(command, cap), shaken);
            let over = decode(&header(command, cap + 1), shaken);
            assert_eq!(
                (at, over),
                (Err(CodecError::Incomplete), Err(CodecError::TooLong))
            );
        }
    }

    #[test]
    fn counts_must_be_canonical_and_fit_in_the_declared_body() {
        // Time 1,000, services 1, 203.0.113.7:8233.
        let entry = hex("e8030000 0100000000000000 00000000000000000000ffffcb007107 2029");
        let addrs = |count: &str, n: usize| {
            let body = [hex(count), entry.repeat(n)].concat();
            decode(&frame(b"addr", &body), true).map(|m| match m {
                Message::Addr(addrs) => addrs.len(),
                other => panic!("{other:?}"),
            })
        };
        assert_eq!(addrs("01", 1), Ok(1));
        assert_eq!(addrs("fde803", 1_000), Ok(1_000));
        assert_eq!(
            addrs("01", 2),
            Ok(1),
            "bytes past the entries are left unread"
        );
        assert_eq!(
            addrs("fd0100", 1),
            Err(CodecError::Malformed),
            "1 written in 3 B"
        );
        assert_eq!(
            addrs("fde903", 1_001),
            Err(CodecError::Malformed),
            "1,001 entries"
        );
        assert_eq!(
            addrs("02", 1),
            Err(CodecError::Malformed),
            "2 × 30 B > 30 B left"
        );
        let huge = addrs("ffffffffffffffffff", 1);
        assert_eq!(
            huge,
            Err(CodecError::Malformed),
            "a count whose bytes overflow"
        );

        for (bytes, n) in [
            ("fc", Ok(0xfc)),
            ("fdfd00", Ok(0xfd)),
            ("fdfc00", Err(CodecError::Malformed)),
            ("fe00000100", Ok(1 << 16)),
            ("feffff0000", Err(CodecError::Malformed)),
            ("ff0000000001000000", Ok(1 << 32)),
            ("ffffffffff00000000", Err(CodecError::Malformed)),
            ("fd01", Err(CodecError::Malformed)),
        ] {
            let bytes = hex(bytes);
            assert_eq!(
                Body {
                    kept: &bytes,
                    unkept: 0
                }
                .compact(),
                n
            );
        }
    }

    #[test]
    fn a_user_agent_holds_256_bytes_at_most() {
        let version = |count: &str, n: usize| {
            let body = [vec![0; 80], hex(count), vec![b'a'; n], vec![0; 4]].concat();
            decode(&frame(b"version", &body), false).map(|m| match m {
                Message::Version { agent, .. } => agent.0.len(),
                other => panic!("{other:?}"),
            })
        };
        assert_eq!(version("fd0001", 256), Ok(256));
        assert_eq!(version("fd0101", 257), Err(CodecError::Malformed));
        assert_eq!(
            version("fd0c00", 12),
            Err(CodecError::Malformed),
            "12 written in 3 B"
        );
        assert_eq!(
            version("0d", 12),
            Err(CodecError::Malformed),
            "13 B, 12 sent"
        );
    }

    #[test]
    fn mapped_addresses_become_ipv4_and_unusable_ones_none() {
        let body = hex(concat!(
            "04",
            "01000000 0100000000000000 00000000000000000000ffffcb007107 2029", // ::ffff:203.0.113.7
            "02000000 0000000000000000 20010db8000000000000000000000007 2029", // 2001:db8::7
            "03000000 0000000000000000 00000000000000000000000000000000 2029", // [::]
            "04000000 0000000000000000 00000000000000000000ffffcb007108 0000", // port 0
        ));
        let (v4, v6) = (peer("203.0.113.7", 8233), peer("2001:db8::7", 8233));
        let want = vec![(1, Some(v4)), (2, Some(v6)), (3, None), (4, None)];
        assert_eq!(
            decode(&frame(b"addr", &body), true),
            Ok(Message::Addr(want))
        );
        assert!(v4.to_connect().is_ipv4());
    }

    #[test]
    fn an_inv_reports_up_to_2_blocks_and_skips_other_types() {
        // A transaction, a block, a ZIP 239 transaction (68 B), an unknown type, and a block.
        let entries = [
            entry(1, 0x11),
            entry(BLOCK, 0xbb),
            entry(WTX, 0x55),
            entry(9, 0x99),
        ];
        let body = [&hex("05")[..], &entries.concat(), &entry(BLOCK, 0xcc)].concat();
        let blocks = vec![[0xbb; 32], [0xcc; 32]];
        assert_eq!(
            decode(&frame(b"inv", &body), true),
            Ok(Message::Inv(blocks))
        );
        let three = [
            &hex("03")[..],
            &entry(BLOCK, 1),
            &entry(BLOCK, 2),
            &entry(BLOCK, 3),
        ]
        .concat();
        assert_eq!(
            decode(&frame(b"inv", &three), true),
            Ok(Message::Inv(Vec::new()))
        );
        // A `getdata` of the same entries gets them all back in its `notfound`.
        assert_eq!(answer(&body), NotFound(body));
        let cut = [hex("02"), entry(WTX, 1)[..40].to_vec()].concat();
        assert_eq!(
            decode(&frame(b"inv", &cut), true),
            Err(CodecError::Malformed)
        );
    }

    #[test]
    fn only_the_first_1000_inventory_entries_are_parsed() {
        // 50,000 entries, 1.8 MB: transactions, but for blocks at the 1,000th and 1,001st.
        let kind = |i| if i == 999 || i == 1_000 { BLOCK } else { 1 };
        let entries: Vec<_> = (0..50_000_u32)
            .map(|i| entry(kind(i), i.to_le_bytes()[0]))
            .collect();
        let body = [hex("fd50c3"), entries.concat()].concat();
        let block = 999_u32.to_le_bytes()[0];
        assert_eq!(
            decode(&frame(b"inv", &body), true),
            Ok(Message::Inv(vec![[block; 32]]))
        );
        // The `notfound` lists the first 1,000, with their count.
        let first = [hex("fde803"), entries[..1_000].concat()].concat();
        assert_eq!(answer(&body), NotFound(first));
    }

    #[test]
    fn a_2_mib_padded_ping_gives_its_nonce_and_the_next_frame_follows() {
        let mut body = 0x0123_4567_89ab_cdef_u64.to_le_bytes().to_vec();
        body.resize(2 << 20, 0xaa);
        let stream = [frame(b"ping", &body), hex(VERACK)].concat();
        let mut r = &stream[..];
        let ping = now(read(&mut r, MAINNET, true));
        assert_eq!(ping, Ok(Message::Ping(0x0123_4567_89ab_cdef)));
        assert_eq!(now(read(&mut r, MAINNET, true)), Ok(Message::Verack));
        assert!(r.is_empty());
        let short = frame(b"ping", &[1; 7]);
        assert_eq!(decode(&short, true), Err(CodecError::Malformed));
    }

    /// xorshift64, seeded by the case, so that a failure names its seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize // lossless: the tests run where a usize is 64 bits
        }

        fn bytes<const N: usize>(&mut self) -> [u8; N] {
            std::array::from_fn(|_| self.next().to_le_bytes()[0])
        }

        /// Random bytes, fewer than `n` of them.
        fn vec(&mut self, n: usize) -> Vec<u8> {
            let len = self.below(n);
            (0..len).map(|_| self.next().to_le_bytes()[0]).collect()
        }
    }

    /// Runs `check` for seeds 1 to 2,000, and names the seed that fails.
    fn cases(check: impl Fn(&mut Rng)) {
        for seed in 1..=2_000_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            if catch_unwind(AssertUnwindSafe(|| check(&mut rng))).is_err() {
                panic!("the case with seed {seed} failed");
            }
        }
    }

    fn random_peer(rng: &mut Rng) -> PeerAddr {
        loop {
            let ip: IpAddr = match rng.below(2) {
                0 => Ipv4Addr::from(rng.bytes::<4>()).into(),
                _ => Ipv6Addr::from(rng.bytes::<16>()).into(),
            };
            if let Some(peer) = PeerAddr::new(ip, u16::from_le_bytes(rng.bytes())) {
                return peer;
            }
        }
    }

    /// The body of a `getdata`: a count, and entries of random types.
    fn random_getdata(rng: &mut Rng, n: usize) -> Vec<u8> {
        let kinds = [0, 1, BLOCK, 3, WTX, 9];
        let entries = (0..n).map(|_| entry(kinds[rng.below(kinds.len())], rng.bytes::<1>()[0]));
        let entries: Vec<_> = entries.collect();
        [compact(n as u64), entries.concat()].concat() // lossless: a usize is 64 bits here
    }

    /// A message Zeal sends, with random fields: its frame, and the message it reads as. Zeal reads
    /// no `notfound`, so that frame is relabelled `getdata`, whose body has the same layout.
    fn random_out(rng: &mut Rng) -> (Vec<u8>, Message) {
        match rng.below(8) {
            0 => {
                let version = u32::from_le_bytes(rng.bytes());
                let (to, start_height) = (random_peer(rng), u32::from_le_bytes(rng.bytes()));
                let frame = Out::Version(version, to, start_height).frame(MAINNET);
                let addr_recv = Some(to);
                let agent = zeal_agent();
                (
                    frame,
                    Message::Version {
                        version,
                        addr_recv,
                        agent,
                        start_height,
                    },
                )
            }
            1 => (Out::Verack.frame(MAINNET), Message::Verack),
            2 => {
                let nonce = rng.next();
                (Out::Pong(nonce).frame(MAINNET), Message::Pong(nonce))
            }
            3 => (Out::GetAddr.frame(MAINNET), Message::GetAddr),
            4 => (Out::NoAddr.frame(MAINNET), Message::Addr(Vec::new())),
            5 => (Out::NoInv.frame(MAINNET), Message::Inv(Vec::new())),
            6 => (Out::NoHeaders.frame(MAINNET), Message::Headers),
            _ => {
                // Now and then a count past 252, which takes 3 B.
                let most = if rng.below(20) == 0 {
                    MAX_ENTRIES + 1
                } else {
                    20
                };
                let n = rng.below(most);
                let answer = answer(&random_getdata(rng, n));
                let mut frame = Out::NotFound(&answer).frame(MAINNET);
                frame[4..16].copy_from_slice(b"getdata\0\0\0\0\0");
                (frame, Message::GetData(answer))
            }
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic_or_pass_the_caps() {
        let commands: [&[u8]; 14] = [
            b"version",
            b"verack",
            b"ping",
            b"pong",
            b"getaddr",
            b"addr",
            b"inv",
            b"getdata",
            b"getheaders",
            b"getblocks",
            b"mempool",
            b"headers",
            b"tx",
            b"",
        ];
        cases(|rng| {
            let bytes = match rng.below(3) {
                0 => rng.vec(100),
                1 => [hex("24e92764"), rng.vec(200)].concat(),
                _ => {
                    // A valid frame around a random body, which often starts with a small count.
                    let mut body = rng.vec(3_000);
                    if let Some(first) = body.first_mut().filter(|_| rng.below(2) == 0) {
                        *first %= 4;
                    }
                    frame(commands[rng.below(commands.len())], &body)
                }
            };
            let capped = match decode(&bytes, rng.below(2) == 0) {
                Ok(Message::Version { agent, .. }) => agent.0.len() <= 256,
                Ok(Message::Addr(addrs)) => addrs.len() <= MAX_ENTRIES,
                Ok(Message::Inv(blocks)) => blocks.len() <= 2,
                Ok(Message::GetData(answer)) => answer.0.len() <= 3 + MAX_ENTRIES * 68,
                _ => true,
            };
            assert!(capped);
        });
    }

    #[test]
    fn what_zeal_sends_reads_back_as_sent() {
        cases(|rng| {
            let (frame, message) = random_out(rng);
            assert_eq!(decode(&frame, true), Ok(message));
        });
    }

    #[test]
    fn a_changed_body_byte_fails_the_checksum_and_a_changed_magic_byte_the_magic() {
        cases(|rng| {
            let (mut frame, _) = random_out(rng);
            let (body, flip) = (frame.len() - 24, rng.bytes::<1>()[0].max(1));
            let (at, error) = match rng.below(2) {
                0 if body > 0 => (24 + rng.below(body), CodecError::Checksum),
                _ => (rng.below(4), CodecError::Magic),
            };
            frame[at] ^= flip;
            assert_eq!(decode(&frame, true), Err(error));
        });
    }

    #[test]
    fn a_cut_frame_is_incomplete() {
        cases(|rng| {
            let (frame, _) = random_out(rng);
            let cut = rng.below(frame.len());
            assert_eq!(decode(&frame[..cut], true), Err(CodecError::Incomplete));
        });
    }

    /// Hands out `data` 1 to 64 bytes at a time.
    struct Chunks<'a> {
        data: &'a [u8],
        rng: Rng,
    }

    impl AsyncRead for Chunks<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let n = (self.rng.below(64) + 1)
                .min(self.data.len())
                .min(buf.remaining());
            let (head, rest) = self.data.split_at(n);
            buf.put_slice(head);
            self.data = rest;
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn a_stream_in_random_chunks_reads_as_it_does_whole() {
        cases(|rng| {
            let n = 1 + rng.below(8);
            let (frames, messages): (Vec<_>, Vec<_>) = (0..n).map(|_| random_out(rng)).unzip();
            let stream = frames.concat();
            let mut whole = &stream[..];
            let mut chunks = Chunks {
                data: &stream,
                rng: Rng(rng.next()),
            };
            for message in &messages {
                assert_eq!(now(read(&mut whole, MAINNET, true)).as_ref(), Ok(message));
                assert_eq!(now(read(&mut chunks, MAINNET, true)).as_ref(), Ok(message));
            }
            assert!(whole.is_empty() && chunks.data.is_empty());
        });
    }

    #[test]
    fn compact_sizes_round_trip_in_their_shortest_form_only() {
        cases(|rng| {
            let n = rng.next() >> rng.below(64);
            let short = compact(n);
            let mut body = Body {
                kept: &short,
                unkept: 0,
            };
            assert_eq!((body.compact(), body.kept.len()), (Ok(n), 0));
            for (marker, width) in [(0xfd, 2), (0xfe, 4), (0xff, 8)] {
                let fits = width == 8 || n >> (8 * width) == 0;
                if fits && 1 + width > short.len() {
                    let long = [&[marker][..], &n.to_le_bytes()[..width]].concat();
                    let refused = Body {
                        kept: &long,
                        unkept: 0,
                    }
                    .compact();
                    assert_eq!(refused, Err(CodecError::Malformed), "{n} as {long:02x?}");
                }
            }
        });
    }
}
