//! A small client for zebrad's cookie-authenticated JSON-RPC interface.
//!
//! zebrad writes `__cookie__:<secret>` to `<rpc.cookie_dir>/.cookie` on every
//! start and expects it back as HTTP Basic credentials. A node's monitor makes
//! one [`RpcClient`] for each run, and the node's other callers (the herd's
//! probes) use its clones: they read the cookie once, on the first call that
//! needs it, and share the connections reqwest's pool keeps alive; the monitor
//! asks the node's `/ready` through it too ([`RpcClient::ready`]). zebrad and
//! Zakura refuse a wrong cookie with a `401`, an empty body or a closed
//! connection, so after such an answer the client reads the cookie once more
//! and, if it changed, repeats the call with it. Every request is added to the
//! node's counter.
//!
//! Only the fields the launcher shows are decoded; zebrad may add others.
//! Beyond the handful of required fields every field is optional, so a field
//! a zebrad release renames or drops cannot fail the whole poll. Answers are
//! untrusted: every body is capped ([`BODY_CAP`], [`BOOK_BODY_CAP`]), and peer
//! lists keep their first entries only ([`Bounded`]).

use std::{
    collections::BTreeMap,
    fmt,
    marker::PhantomData,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use launcher_types::{PeerInfo, RpcProblemKind};
use serde::{
    Deserialize,
    de::{DeserializeOwned, IgnoredAny, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use tokio::sync::{OnceCell, watch};

/// How long one call may take, unless it names its own limit with `call_timeout`.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The most bytes an answer may have, but an address book's: a `getpeerinfo` of 300 peers whose
/// 256-byte agents JSON escapes to about 1.7 KB each takes about 0.5 MB.
pub const BODY_CAP: usize = 1 << 20;
/// The most bytes `getnodeaddresses` may answer: 5,000 verbose entries of at most 608 B, with
/// cleaned agents, take about 3.04 MB.
pub const BOOK_BODY_CAP: usize = 4 << 20;
/// The HTTP status of a refused cookie.
const UNAUTHORIZED: u16 = 401;
/// Why building a loopback HTTP client cannot fail.
pub(crate) const BUILDS: &str = "reqwest 0.12 is built without TLS (workspace Cargo.toml), so a \
    client with a timeout and no proxy has no setting that can fail";

/// A call to zebrad failed.
#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    /// The cookie file could not be read, usually because zebrad has not
    /// written it yet.
    #[error("could not read the RPC cookie {path}: {source}")]
    Cookie {
        /// The cookie file.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The HTTP request failed: connection refused, timeout, and so on.
    #[error("RPC request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// zebrad answered with an HTTP error status.
    #[error("RPC request failed with HTTP status {0}")]
    Status(u16),
    /// zebrad answered without a body, as it does when the cookie is wrong.
    #[error("zebrad sent an empty response; the RPC cookie may be out of date")]
    EmptyResponse,
    /// zebrad returned a JSON-RPC error.
    #[error("RPC error {code}: {message}")]
    Rpc {
        /// The JSON-RPC error code, such as `-32601` for an unknown method.
        code: i64,
        /// zebrad's message.
        message: String,
    },
    /// The response was not the expected JSON.
    #[error("unexpected RPC response: {0}")]
    InvalidResponse(String),
    /// The response's body was longer than the call allows.
    #[error("the RPC response is larger than the call allows")]
    TooLarge,
}

impl RpcError {
    /// What kind of failure this is, for an [`RpcProblem`](launcher_types::RpcProblem). A
    /// connection error is a timeout when reqwest says so, which a connect that timed out is
    /// too, and else a refusal when the connect failed.
    pub fn kind(&self) -> RpcProblemKind {
        match self {
            RpcError::Cookie { .. } => RpcProblemKind::Cookie,
            RpcError::Http(err) if err.is_timeout() => RpcProblemKind::Timeout,
            RpcError::Http(err) if err.is_connect() => RpcProblemKind::Refused,
            RpcError::Http(_) => RpcProblemKind::Http,
            RpcError::Status(status) => RpcProblemKind::Status(*status),
            RpcError::EmptyResponse => RpcProblemKind::Empty,
            RpcError::Rpc { code, .. } => RpcProblemKind::Rpc(*code),
            RpcError::InvalidResponse(_) => RpcProblemKind::Invalid,
            RpcError::TooLarge => RpcProblemKind::TooLarge,
        }
    }
}

/// The parts of `getblockchaininfo` the launcher uses.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct BlockchainInfo {
    /// The height of the best verified block.
    pub blocks: u64,
    /// zebrad's estimate of the network chain tip height.
    #[serde(rename = "estimatedheight")]
    pub estimated_height: u64,
    /// Sync progress from 0.0 to 1.0.
    #[serde(rename = "verificationprogress")]
    pub verification_progress: f64,
    /// `main`, `test` or `regtest`.
    pub chain: String,
    /// The hash of the best block, hex.
    #[serde(default, rename = "bestblockhash")]
    pub best_block_hash: Option<String>,
    /// The height of the best chain's headers.
    #[serde(default)]
    pub headers: Option<u64>,
    /// The network difficulty at the tip.
    #[serde(default)]
    pub difficulty: Option<f64>,
    /// zebrad's estimate of the chain state's size on disk, in bytes.
    #[serde(default)]
    pub size_on_disk: Option<u64>,
    /// The issued supply: the sum of the value pools.
    #[serde(default, rename = "chainSupply")]
    pub chain_supply: Option<PoolBalance>,
    /// The value pools and their balances.
    #[serde(default, rename = "valuePools")]
    pub value_pools: Vec<PoolBalance>,
    /// The network upgrades by consensus branch id (hex).
    #[serde(default)]
    pub upgrades: BTreeMap<String, UpgradeInfo>,
}

/// A value pool's balance: `chainSupply` and the `valuePools` entries.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PoolBalance {
    /// The pool: `transparent`, `sprout`, `sapling`, `orchard`, `lockbox`,
    /// `ironwood` or, from zebrad 8.0.0, `fdldf` (the Future Dev and Legal Defense
    /// Fund lockbox); empty for the chain supply.
    #[serde(default)]
    pub id: String,
    /// The balance in zatoshis.
    #[serde(default, rename = "chainValueZat")]
    pub chain_value_zat: Option<u64>,
}

/// A network upgrade's activation, from `upgrades`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct UpgradeInfo {
    /// The upgrade, such as `Sapling` or `NU6`.
    #[serde(default)]
    pub name: String,
    /// Its activation height.
    #[serde(default, rename = "activationheight")]
    pub activation_height: u64,
    /// `active`, `pending` or `disabled`.
    #[serde(default)]
    pub status: String,
}

/// Zatoshis in one ZEC.
pub const ZATOSHIS_PER_ZEC: u64 = 100_000_000;

/// `zat` as ZEC. Exact for every amount zebrad can report: the maximum
/// supply needs 51 bits and an `f64` has 53.
pub fn zat_to_zec(zat: u64) -> f64 {
    zat as f64 / ZATOSHIS_PER_ZEC as f64
}

/// The name of the active network upgrade: among the entries with status
/// `active`, the one with the highest activation height.
pub fn active_upgrade(upgrades: &BTreeMap<String, UpgradeInfo>) -> Option<String> {
    upgrades
        .values()
        .filter(|upgrade| upgrade.status == "active")
        .max_by_key(|upgrade| upgrade.activation_height)
        .map(|upgrade| upgrade.name.clone())
}

/// The parts of `getinfo` the launcher uses.
///
/// Every field is optional, so a field zebrad renames or drops cannot fail
/// the whole poll; a missing field decodes as zero or empty.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Info {
    /// The numeric node version.
    #[serde(default)]
    pub version: u64,
    /// The release, such as `v7.0.0`.
    #[serde(default)]
    pub build: String,
    /// The P2P user agent, such as `/Zebra:7.0.0/`.
    #[serde(default)]
    pub subversion: String,
    /// The P2P protocol version.
    #[serde(default, rename = "protocolversion")]
    pub protocol_version: Option<u32>,
    /// Inbound and outbound peer connections.
    #[serde(default)]
    pub connections: u64,
    /// The last warning or error, or `no errors`.
    #[serde(default)]
    pub errors: String,
}

impl Info {
    /// The last warning or error, if zebrad reports one.
    pub fn last_error(&self) -> Option<&str> {
        let errors = self.errors.trim();
        (!errors.is_empty() && errors != "no errors").then_some(errors)
    }

    /// The release for display, such as `7.0.0`.
    pub fn release(&self) -> String {
        let build = self.build.trim().trim_start_matches('v');
        if !build.is_empty() {
            return build.to_string();
        }
        self.subversion
            .trim_matches('/')
            .trim_start_matches("Zebra:")
            .to_string()
    }
}

/// The parts of `getmempoolinfo` the launcher uses.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MempoolInfo {
    /// Transactions in the mempool.
    pub size: u64,
    /// Their size in bytes.
    #[serde(default)]
    pub bytes: Option<u64>,
    /// The memory the mempool uses, in bytes.
    #[serde(default)]
    pub usage: Option<u64>,
}

/// One `getpeerinfo` entry, in zebrad's field names. `addr` is required, so an entry that names
/// no peer fails the answer. `Debug` prints neither the address nor the user agent.
#[derive(Clone, PartialEq, Deserialize)]
pub struct Peer {
    /// The peer's address, `ip:port`.
    pub addr: String,
    /// The peer connected to us (true) or we to it (false).
    #[serde(default)]
    pub inbound: bool,
    /// The user agent, such as `/Zebra:7.0.0/`; empty when unknown.
    #[serde(default)]
    pub subver: String,
    /// The negotiated protocol version; 0 when unknown.
    #[serde(default)]
    pub version: u32,
    /// The connection state, such as `connected`.
    #[serde(default, alias = "state")]
    pub connection_state: String,
    /// Seconds since the epoch of the last message received; 0 for never.
    #[serde(default)]
    pub lastrecv: u64,
    /// Seconds since the epoch of the last message sent; 0 for never.
    #[serde(default)]
    pub lastsend: u64,
    /// The round-trip ping time in seconds.
    #[serde(default)]
    pub pingtime: Option<f64>,
    /// How long the node has waited for the peer's answer to its last ping, in seconds; read
    /// only by [`crate::peers`]'s count of stalled pings, which skips a value that is not a
    /// number.
    #[serde(default)]
    pub pingwait: Option<f64>,
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Peer")
            .field("inbound", &self.inbound)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// One `getnodeaddresses` entry. Zeal reads the address and port of a default entry, and the
/// state, direction, last message and agent of a verbose one; its other fields are not read, so
/// the times a peer claimed and the node's dialling history never reach Zeal's memory. zebrad
/// leaves out the fields it does not know, and they decode as zero or empty. `Debug` prints
/// neither the address nor the user agent.
#[derive(Clone, Default, PartialEq, Deserialize)]
pub struct NodeAddress {
    /// The IP address.
    pub address: String,
    /// The port: for an inbound entry, the one the peer connected from.
    pub port: u16,
    /// `connected`, `never_connected`, `failed` or `connecting`. Only a verbose answer has it.
    #[serde(default)]
    pub connection_state: Option<String>,
    /// An inbound connection created the entry.
    #[serde(default)]
    pub inbound: bool,
    /// The node's own time of the peer's last message, in seconds since the epoch; 0 for none.
    #[serde(default)]
    pub last_response: u32,
    /// The user agent of the peer's last handshake; empty when unknown.
    #[serde(default)]
    pub subver: String,
}

impl fmt::Debug for NodeAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeAddress")
            .field("connection_state", &self.connection_state)
            .field("inbound", &self.inbound)
            .finish_non_exhaustive()
    }
}

/// A JSON array read up to its first `N` entries. The rest are skipped unread, so however many
/// entries a node lists, Zeal holds `N` at most.
#[derive(Clone, Debug, PartialEq)]
pub struct Bounded<T, const N: usize> {
    /// The first `N` entries, or fewer.
    pub items: Vec<T>,
    /// The array had more than `N` entries.
    pub truncated: bool,
}

impl<'de, T: Deserialize<'de>, const N: usize> Deserialize<'de> for Bounded<T, N> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries<T, const N: usize>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Entries<T, N> {
            type Value = Bounded<T, N>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while items.len() < N
                    && let Some(item) = seq.next_element()?
                {
                    items.push(item);
                }
                let truncated = seq.next_element::<IgnoredAny>()?.is_some();
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Bounded { items, truncated })
            }
        }
        deserializer.deserialize_seq(Entries(PhantomData))
    }
}

impl From<Peer> for PeerInfo {
    /// The wire form: empty strings and zeros become `None`.
    fn from(peer: Peer) -> Self {
        let last_seen = peer.lastrecv.max(peer.lastsend);
        PeerInfo {
            addr: peer.addr,
            inbound: peer.inbound,
            user_agent: (!peer.subver.is_empty()).then_some(peer.subver),
            protocol_version: (peer.version != 0).then_some(peer.version),
            state: (!peer.connection_state.is_empty()).then_some(peer.connection_state),
            last_seen: (last_seen != 0)
                .then(|| UNIX_EPOCH.checked_add(Duration::from_secs(last_seen)))
                .flatten(),
            ping_secs: peer.pingtime,
        }
    }
}

/// `getdeprecationinfo`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DeprecationInfo {
    /// Present on Mainnet only, where end of support is enforced.
    #[serde(default)]
    pub end_of_service: Option<EndOfService>,
}

/// When this zebrad release stops running.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EndOfService {
    /// The last supported block height.
    pub block_height: u64,
    /// The estimated time of the halt, in seconds since the Unix epoch.
    pub estimated_time: i64,
}

/// The largest block Zcash allows, in bytes: no `getblock` size or transaction count is over it.
pub const MAX_BLOCK_BYTES: u32 = 2_000_000;

/// `getbestblockheightandhash`, which Zebra and Zakura answer from a `watch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct BestBlock {
    pub height: u32,
    /// In display order, as [`parse_hash`] reads `getblock`'s hashes, whichever form the node
    /// sends ([`best_hash`]).
    #[serde(deserialize_with = "best_hash")]
    pub hash: [u8; 32],
}

/// The parts of `getblock <hash> 1` perf keeps, each checked: a count over
/// [`MAX_BLOCK_BYTES`] or a hash that is not 64 hex digits fails the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct BlockSummary {
    /// The block's size in bytes.
    #[serde(default, deserialize_with = "in_a_block")]
    pub size: Option<u32>,
    /// Its transactions.
    #[serde(default, rename = "nTx", deserialize_with = "in_a_block")]
    pub tx: Option<u32>,
    /// Its parent; the genesis block has none.
    #[serde(default, rename = "previousblockhash", deserialize_with = "some_hash")]
    pub prev: Option<[u8; 32]>,
}

/// A block hash, 64 hex digits in zebrad's display order, as its 32 bytes in that order.
pub fn parse_hash(hex: &str) -> Option<[u8; 32]> {
    let digits = hex.as_bytes();
    let mut hash = [0; 32];
    if digits.len() != 64 {
        return None;
    }
    for (byte, pair) in hash.iter_mut().zip(digits.chunks_exact(2)) {
        let digit = |c: u8| char::from(c).to_digit(16);
        *byte = u8::try_from((digit(pair[0])? << 4) | digit(pair[1])?).ok()?;
    }
    Some(hash)
}

/// `hash` as [`parse_hash`] reads it.
pub fn hash_hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
    let hex = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
    parse_hash(&hex).ok_or_else(|| serde::de::Error::custom("a block hash is 64 hex digits"))
}

fn some_hash<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
    hash(d).map(Some)
}

/// `getbestblockheightandhash`'s hash, in display order. zebrad (7.0.0 to 8.0.0 at least) and
/// Zakura 1.10.0 send it as 32 numbers, its bytes in internal (serialized) order, the reverse of
/// the display's: their answer's `hash` is a `block::Hash(pub [u8; 32])`, which serde writes as
/// an array. 64 hex digits in display order, as `getblock` and `getblockhash` send hashes, are
/// read too. Anything else fails: a number over 255, fewer than 32, or a 33rd, at which reading
/// stops.
fn best_hash<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
    struct BestHash;
    impl<'de> Visitor<'de> for BestHash {
        type Value = [u8; 32];
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a block hash: 32 numbers from 0 to 255, or 64 hex digits")
        }
        fn visit_str<E: serde::de::Error>(self, hex: &str) -> Result<Self::Value, E> {
            parse_hash(hex).ok_or_else(|| E::custom("a block hash is 64 hex digits"))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut hash = [0; 32];
            // The first number is the last byte in display order.
            for (read, byte) in hash.iter_mut().rev().enumerate() {
                *byte = (seq.next_element()?)
                    .ok_or_else(|| serde::de::Error::invalid_length(read, &self))?;
            }
            match seq.next_element::<IgnoredAny>()? {
                Some(_) => Err(serde::de::Error::invalid_length(33, &self)),
                None => Ok(hash),
            }
        }
    }
    deserializer.deserialize_any(BestHash)
}

fn in_a_block<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    match u32::deserialize(d)? {
        count if count > MAX_BLOCK_BYTES => Err(serde::de::Error::custom("over a block's size")),
        count => Ok(Some(count)),
    }
}

/// `getblock <hash> 2` as Origins reads it: the height, the confirmations (−1 off the best chain)
/// and the first transaction; the others are skipped unread. No `Debug`, which would print the
/// coinbase's text.
#[derive(Clone, Deserialize)]
pub struct Block {
    pub hash: String,
    pub height: u32,
    pub confirmations: i64,
    pub tx: Bounded<Value, 1>,
}

/// A JSON-RPC client for one run of one zebrad. Clones share everything: the HTTP client, whose
/// pool keeps connections alive between calls, the credentials read from the cookie, and the
/// counters.
///
/// The cookie is read on the first call that needs it, once for calls that need it at the
/// same time, and again after an answer that suggests zebrad no longer accepts it
/// ([`may_be_stale_cookie`]); a call is then repeated once if the cookie changed, and every
/// clone sends the new one.
#[derive(Clone)]
pub struct RpcClient {
    shared: Arc<Shared>,
}

/// What the clones of an [`RpcClient`] share.
struct Shared {
    http: reqwest::Client,
    addr: SocketAddr,
    url: String,
    cookie_file: PathBuf,
    /// The `Authorization` header value: a cell the first call that needs it fills from the
    /// cookie, and that a re-read cookie replaces for every clone.
    authorization: watch::Sender<Arc<OnceCell<Arc<str>>>>,
    /// Reads of the cookie file.
    cookie_reads: AtomicU64,
    /// Requests sent to the node, answered or not: the node's counter, shared with its other
    /// clients and its metrics poller.
    requests: Arc<AtomicU64>,
}

impl std::fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The credentials are left out on purpose.
        f.debug_struct("RpcClient")
            .field("url", &self.shared.url)
            .field("cookie_file", &self.shared.cookie_file)
            .finish_non_exhaustive()
    }
}

impl RpcClient {
    /// A client for the zebrad listening on `addr` that authenticates with the
    /// cookie in `cookie_file`, counting its requests on a counter of its own.
    pub fn new(addr: SocketAddr, cookie_file: PathBuf) -> Self {
        Self::counted(addr, cookie_file, Arc::default())
    }

    /// Like [`RpcClient::new`], adding each request it sends to `requests`: the node's
    /// counter, kept across its runs.
    pub fn counted(addr: SocketAddr, cookie_file: PathBuf, requests: Arc<AtomicU64>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            // zebrad is always on loopback; never route through a system proxy or follow redirects.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect(BUILDS);
        Self {
            shared: Arc::new(Shared {
                http,
                addr,
                url: format!("http://{addr}/"),
                cookie_file,
                authorization: watch::Sender::new(Arc::default()),
                cookie_reads: AtomicU64::new(0),
                requests,
            }),
        }
    }

    /// The address of the zebrad this client calls.
    pub fn addr(&self) -> SocketAddr {
        self.shared.addr
    }

    /// How often this client and its clones read the cookie file, for tests.
    pub fn cookie_reads(&self) -> u64 {
        self.shared.cookie_reads.load(Ordering::Relaxed)
    }

    /// Whether `other` is this client or a clone of it.
    pub fn same_client(&self, other: &RpcClient) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Whether the node's health endpoint at `health` answers `GET /ready` with 200, within
    /// `timeout`, counted. Only the status is read: the body is left unread, so its size costs
    /// nothing.
    pub async fn ready(&self, health: SocketAddr, timeout: Duration) -> Result<bool, RpcError> {
        self.shared.requests.fetch_add(1, Ordering::Relaxed);
        let url = format!("http://{health}/ready");
        let response = self.shared.http.get(url).timeout(timeout).send().await?;
        Ok(response.status() == reqwest::StatusCode::OK)
    }

    /// `getpeerinfo`: one entry per peer, the first 1,000.
    pub async fn get_peer_info(&self) -> Result<Bounded<Peer, 1_000>, RpcError> {
        self.call("getpeerinfo", json!([])).await
    }

    /// `getnodeaddresses` for every entry, in up to [`BOOK_BODY_CAP`]. With `verbose`
    /// (`[0, null, true]`), zebrad from Zebra PR #12847 lists its whole address book with states,
    /// 5,000 entries at most, and refuses with `-8` when its RPC has no authentication. Without
    /// (`[0]`), the node lists the addresses it gossips: its book's and its own, 5,001 at most.
    /// A node whose method lacks `verbose` ignores it and answers that list, so the caller tells
    /// the two apart by `connection_state`. The bound follows the answer's shape: only a list
    /// whose every kept entry has a state is cut to 5,000.
    pub async fn get_node_addresses(
        &self,
        verbose: bool,
    ) -> Result<Bounded<NodeAddress, 5_001>, RpcError> {
        let params = if verbose {
            json!([0, null, true])
        } else {
            json!([0])
        };
        let mut book: Bounded<NodeAddress, 5_001> = self
            .call_capped("getnodeaddresses", params, REQUEST_TIMEOUT, BOOK_BODY_CAP)
            .await?;
        if verbose
            && book.items.len() > 5_000
            && book
                .items
                .iter()
                .all(|entry| entry.connection_state.is_some())
        {
            book.items.truncate(5_000);
            book.truncated = true;
        }
        Ok(book)
    }

    /// `getblock <hash> 2` within [`BODY_CAP`], `hash` in P2P order, which RPC names in reverse.
    /// An answer for another block, or with a height past a u32, is invalid.
    pub async fn get_block(&self, hash: [u8; 32]) -> Result<Block, RpcError> {
        let hash: String = hash.iter().rev().map(|b| format!("{b:02x}")).collect();
        let block: Block = self.call("getblock", json!([hash, 2])).await?;
        let invalid = || RpcError::InvalidResponse("another block's answer".to_string());
        let same = block.hash.eq_ignore_ascii_case(&hash);
        same.then_some(block).ok_or_else(invalid)
    }

    /// Calls `method` with `params` and decodes the result, within [`REQUEST_TIMEOUT`].
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, RpcError> {
        self.call_timeout(method, params, REQUEST_TIMEOUT).await
    }

    /// Like [`RpcClient::call`], within `timeout` instead.
    pub async fn call_timeout<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, RpcError> {
        self.call_capped(method, params, timeout, BODY_CAP).await
    }

    /// Like [`RpcClient::call_timeout`], with an answer of at most `cap` bytes.
    async fn call_capped<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cap: usize,
    ) -> Result<T, RpcError> {
        let sent = self.authorization().await?;
        match self
            .exchange(&sent, method, params.clone(), timeout, cap)
            .await
        {
            Err(err) if may_be_stale_cookie(&err) => match self.reread(&sent).await {
                Some(fresh) => self.exchange(&fresh, method, params, timeout, cap).await,
                None => Err(err),
            },
            other => other,
        }
    }

    /// The credentials to send, read from the cookie by the first call that needs them.
    async fn authorization(&self) -> Result<Arc<str>, RpcError> {
        let cell = self.shared.authorization.borrow().clone();
        cell.get_or_try_init(|| self.read_cookie()).await.cloned()
    }

    /// The credentials from the cookie read again after zebrad refused `sent`, when they
    /// differ from it. Calls refused with the same credentials share one read, and one that
    /// comes after a newer cookie was read gets that one without a read.
    async fn reread(&self, sent: &Arc<str>) -> Option<Arc<str>> {
        self.shared.authorization.send_if_modified(|current| {
            let refused = current.get() == Some(sent);
            if refused {
                *current = Arc::default();
            }
            refused
        });
        self.authorization()
            .await
            .ok()
            .filter(|fresh| fresh != sent)
    }

    /// The cookie file as the `Authorization` header value, counted.
    async fn read_cookie(&self) -> Result<Arc<str>, RpcError> {
        self.shared.cookie_reads.fetch_add(1, Ordering::Relaxed);
        read_authorization(&self.shared.cookie_file)
            .await
            .map(Arc::from)
    }

    /// One request with `authorization` and its decoded result, counted. `timeout` replaces
    /// the client's own for this request, and an answer over `cap` bytes is refused.
    async fn exchange<T: DeserializeOwned>(
        &self,
        authorization: &str,
        method: &str,
        params: Value,
        timeout: Duration,
        cap: usize,
    ) -> Result<T, RpcError> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.shared.requests.fetch_add(1, Ordering::Relaxed);
        let mut response = self
            .shared
            .http
            .post(&self.shared.url)
            .timeout(timeout)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(RpcError::Status(status.as_u16()));
        }
        // Refused unread when the node says it is too long, and else counted as it streams in.
        if response
            .content_length()
            .is_some_and(|length| usize::try_from(length).unwrap_or(usize::MAX) > cap)
        {
            return Err(RpcError::TooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            match body.len().checked_add(chunk.len()) {
                Some(read) if read <= cap => body.extend_from_slice(&chunk),
                _ => return Err(RpcError::TooLarge),
            }
        }
        if body.is_empty() {
            return Err(RpcError::EmptyResponse);
        }
        decode(&body)
    }
}

/// zebrad's cookie file as the `Authorization` header value.
async fn read_authorization(cookie_file: &Path) -> Result<String, RpcError> {
    let cookie = tokio::fs::read_to_string(cookie_file)
        .await
        .map_err(|source| RpcError::Cookie {
            path: cookie_file.to_path_buf(),
            source,
        })?;
    let trimmed = cookie.trim();
    if trimmed.is_empty() {
        return Err(RpcError::Cookie {
            path: cookie_file.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the RPC cookie file is empty",
            ),
        });
    }
    Ok(format!("Basic {}", STANDARD.encode(trimmed)))
}

/// Whether `err` may come from a cookie the node no longer accepts: a `401`, an empty body,
/// or a connection that failed for any reason but a timeout.
fn may_be_stale_cookie(err: &RpcError) -> bool {
    match err {
        RpcError::Status(status) => *status == UNAUTHORIZED,
        RpcError::EmptyResponse => true,
        RpcError::Http(err) => !err.is_timeout(),
        RpcError::Cookie { .. }
        | RpcError::Rpc { .. }
        | RpcError::InvalidResponse(_)
        | RpcError::TooLarge => false,
    }
}

/// Decodes a JSON-RPC response body.
fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, RpcError> {
    /// A JSON-RPC response, decoded in one pass: `result` straight into `U`, without an
    /// intermediate `Value` that would allocate every string in it (a block's
    /// 2,688-character solution included).
    #[derive(Deserialize)]
    #[serde(bound = "U: DeserializeOwned")]
    struct Envelope<U> {
        /// `None` when the key is absent; a `null` result is passed to `U`, so a method that
        /// may answer `null` decodes into an `Option`.
        #[serde(default, deserialize_with = "present")]
        result: Option<U>,
        #[serde(default)]
        error: Option<ErrorObject>,
    }
    #[derive(Deserialize)]
    struct ErrorObject {
        code: i64,
        #[serde(default)]
        message: String,
    }
    /// A key that is present, `null` included.
    fn present<'de, D: serde::Deserializer<'de>, U: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Option<U>, D::Error> {
        U::deserialize(deserializer).map(Some)
    }

    let response: Envelope<T> =
        serde_json::from_slice(bytes).map_err(|err| RpcError::InvalidResponse(err.to_string()))?;
    if let Some(ErrorObject { code, message }) = response.error {
        return Err(RpcError::Rpc { code, message });
    }
    response
        .result
        .ok_or_else(|| RpcError::InvalidResponse("no result".to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn decodes_results_and_errors() {
        let info: MempoolInfo =
            decode(br#"{"jsonrpc":"2.0","id":1,"result":{"size":3,"bytes":10}}"#).expect("ok");
        assert_eq!(
            info,
            MempoolInfo {
                size: 3,
                bytes: Some(10),
                usage: None
            }
        );

        let err = decode::<MempoolInfo>(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#,
        )
        .expect_err("error");
        assert!(matches!(err, RpcError::Rpc { code: -32601, .. }), "{err:?}");

        assert!(matches!(
            decode::<MempoolInfo>(b"not json"),
            Err(RpcError::InvalidResponse(_))
        ));
        assert!(matches!(
            decode::<MempoolInfo>(br#"{"result":{"bytes":1}}"#),
            Err(RpcError::InvalidResponse(_))
        ));
        assert!(matches!(
            decode::<MempoolInfo>(br#"{"jsonrpc":"2.0","id":1}"#),
            Err(RpcError::InvalidResponse(_))
        ));
    }

    #[test]
    fn a_null_result_decodes_into_an_option() {
        let none: Option<MempoolInfo> =
            decode(br#"{"jsonrpc":"2.0","id":1,"result":null}"#).expect("ok");
        assert_eq!(none, None);
        // Without an `Option`, `null` is not a result.
        assert!(matches!(
            decode::<MempoolInfo>(br#"{"jsonrpc":"2.0","id":1,"result":null}"#),
            Err(RpcError::InvalidResponse(_))
        ));
        // Fields the type does not name are skipped, however large.
        let solution = "ab".repeat(1344);
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"size":2,"solution":"{solution}","hex":["a"]}}}}"#
        );
        let info: MempoolInfo = decode(body.as_bytes()).expect("ok");
        assert_eq!(info.size, 2);
    }

    /// A loopback server that accepts connections and never answers: it keeps each one open
    /// with `hold`, and closes each at once without it, as zebrad 7.0.0 and Zakura close a
    /// connection that sent a wrong cookie.
    async fn silent_server(hold: bool) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                if hold {
                    held.push(stream);
                }
            }
        });
        (addr, server)
    }

    /// A client of `addr` with a cookie file that holds `__cookie__:x`, and the folder that
    /// keeps the file.
    pub(crate) fn client_of(addr: SocketAddr) -> (RpcClient, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cookie_file = dir.path().join(".cookie");
        std::fs::write(&cookie_file, "__cookie__:x").expect("write");
        let client = RpcClient::new(addr, cookie_file);
        (client, dir)
    }

    #[test]
    fn clients_do_not_print_the_credentials() {
        let client = RpcClient::new(
            "127.0.0.1:8232".parse().expect("an address"),
            PathBuf::from("/nonexistent/.cookie"),
        );
        client
            .shared
            .authorization
            .send_replace(Arc::new(OnceCell::from(Arc::from("Basic c2VjcmV0"))));
        let printed = format!("{client:?}");
        assert!(printed.contains("127.0.0.1:8232"), "{printed}");
        assert!(!printed.contains("c2VjcmV0"), "{printed}");
    }

    /// A lost connection may mean a stale cookie too, and a timeout does not: the kind test
    /// counts the cookie reads after each.
    #[test]
    fn a_refusal_or_an_empty_body_may_mean_a_stale_cookie() {
        assert!(may_be_stale_cookie(&RpcError::Status(401)));
        assert!(may_be_stale_cookie(&RpcError::EmptyResponse));
        // Answers that come past the cookie check say nothing about it.
        assert!(!may_be_stale_cookie(&RpcError::Status(500)));
        assert!(!may_be_stale_cookie(&RpcError::Rpc {
            code: -32601,
            message: String::new(),
        }));
        assert!(!may_be_stale_cookie(&RpcError::InvalidResponse(
            String::new()
        )));
        assert!(!may_be_stale_cookie(&RpcError::TooLarge));
    }

    /// Each variant gives its kind; a connection error is a refusal, a timeout or another
    /// failure, as reqwest reports it. A call gives up at its own time limit, and only a
    /// connection that closed, not a timeout, has the client read the cookie again.
    #[tokio::test]
    async fn rpc_errors_map_to_their_kind() {
        // Nothing listens on the port of a listener that is gone.
        let refused = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("address")
        };
        let (client, _dir) = client_of(refused);
        let err = client
            .call::<Value>("getinfo", json!([]))
            .await
            .expect_err("nothing listens");
        assert_eq!(err.kind(), RpcProblemKind::Refused, "{err:?}");

        let (addr, server) = silent_server(true).await;
        let (client, _dir) = client_of(addr);
        let started = std::time::Instant::now();
        let err = client
            .call_timeout::<Value>("getinfo", json!([]), Duration::from_millis(200))
            .await
            .expect_err("no answer");
        assert_eq!(err.kind(), RpcProblemKind::Timeout, "{err:?}");
        assert!(
            started.elapsed() < REQUEST_TIMEOUT / 2,
            "{:?}",
            started.elapsed()
        );
        assert_eq!(client.cookie_reads(), 1);
        server.abort();

        // Accepted, then closed without an answer: the cookie, read again, is the same.
        let (addr, server) = silent_server(false).await;
        let (client, _dir) = client_of(addr);
        let err = client
            .call::<Value>("getinfo", json!([]))
            .await
            .expect_err("closed without an answer");
        assert_eq!(err.kind(), RpcProblemKind::Http, "{err:?}");
        assert_eq!(client.cookie_reads(), 2);
        server.abort();

        let client = RpcClient::new(refused, PathBuf::from("/nonexistent/.cookie"));
        let err = client
            .call::<Value>("getinfo", json!([]))
            .await
            .expect_err("no cookie");
        assert_eq!(err.kind(), RpcProblemKind::Cookie, "{err:?}");

        for (err, kind) in [
            (RpcError::Status(401), RpcProblemKind::Status(401)),
            (RpcError::EmptyResponse, RpcProblemKind::Empty),
            (
                RpcError::Rpc {
                    code: -32601,
                    message: "Method not found".into(),
                },
                RpcProblemKind::Rpc(-32601),
            ),
            (
                RpcError::InvalidResponse("no result".into()),
                RpcProblemKind::Invalid,
            ),
            (RpcError::TooLarge, RpcProblemKind::TooLarge),
        ] {
            assert_eq!(err.kind(), kind, "{err:?}");
        }
    }

    #[test]
    fn info_tolerates_missing_fields() {
        let info: Info =
            decode(br#"{"jsonrpc":"2.0","id":1,"result":{"build":"v7.1.0"}}"#).expect("ok");
        assert_eq!(info.release(), "7.1.0");
        assert_eq!(info.last_error(), None);
        assert_eq!(info.connections, 0);
        assert_eq!(info.protocol_version, None);
    }

    #[test]
    fn info_helpers() {
        let mut info = Info {
            version: 7_000_050,
            build: "v7.0.0".into(),
            subversion: "/Zebra:7.0.0/".into(),
            protocol_version: Some(170_140),
            connections: 8,
            errors: "no errors".into(),
        };
        assert_eq!(info.last_error(), None);
        assert_eq!(info.release(), "7.0.0");
        info.build.clear();
        info.errors = "disk almost full".into();
        assert_eq!(info.release(), "7.0.0");
        assert_eq!(info.last_error(), Some("disk almost full"));
    }

    #[test]
    fn blockchain_info_with_and_without_the_optional_fields() {
        // An older zebrad: the four required fields only.
        let bare: BlockchainInfo = decode(
            br#"{"result":{"chain":"test","blocks":5,"estimatedheight":9,"verificationprogress":0.5}}"#,
        )
        .expect("ok");
        assert_eq!(bare.blocks, 5);
        assert_eq!(bare.best_block_hash, None);
        assert_eq!(bare.chain_supply, None);
        assert!(bare.value_pools.is_empty());
        assert!(bare.upgrades.is_empty());
        assert_eq!(active_upgrade(&bare.upgrades), None);

        let full: BlockchainInfo = decode(
            br#"{"result":{"chain":"main","blocks":5,"headers":5,"difficulty":2.5,
                "verificationprogress":1.0,"estimatedheight":5,"size_on_disk":4096,
                "bestblockhash":"00aa",
                "chainSupply":{"chainValue":1.5,"chainValueZat":150000000,"monitored":true},
                "valuePools":[{"id":"transparent","chainValue":1.0,"chainValueZat":100000000,"monitored":true},
                              {"id":"sapling","chainValue":0.5,"chainValueZat":50000000,"monitored":true}],
                "upgrades":{"76b809bb":{"name":"Sapling","activationheight":419200,"status":"active"},
                            "c8e71055":{"name":"NU6","activationheight":2726400,"status":"active"},
                            "4dec4df0":{"name":"NU6.1","activationheight":3146400,"status":"pending"}},
                "consensus":{"chaintip":"c8e71055","nextblock":"c8e71055"}}}"#,
        )
        .expect("ok");
        assert_eq!(full.best_block_hash.as_deref(), Some("00aa"));
        assert_eq!(full.headers, Some(5));
        assert_eq!(full.difficulty, Some(2.5));
        assert_eq!(full.size_on_disk, Some(4096));
        assert_eq!(
            full.chain_supply,
            Some(PoolBalance {
                id: String::new(),
                chain_value_zat: Some(150_000_000)
            })
        );
        assert_eq!(full.value_pools.len(), 2);
        assert_eq!(full.value_pools[1].id, "sapling");
        assert_eq!(full.value_pools[1].chain_value_zat, Some(50_000_000));
        assert_eq!(active_upgrade(&full.upgrades).as_deref(), Some("NU6"));
    }

    #[test]
    fn the_active_upgrade_is_the_highest_active_one() {
        fn upgrade(name: &str, height: u64, status: &str) -> UpgradeInfo {
            UpgradeInfo {
                name: name.into(),
                activation_height: height,
                status: status.into(),
            }
        }
        let mut upgrades = BTreeMap::new();
        assert_eq!(active_upgrade(&upgrades), None);
        // Map order (by branch id) does not matter; a pending upgrade at a
        // greater height is not active yet.
        upgrades.insert("zz".to_string(), upgrade("NU6.1", 3_146_400, "pending"));
        upgrades.insert("aa".to_string(), upgrade("NU6", 2_726_400, "active"));
        upgrades.insert("mm".to_string(), upgrade("Sapling", 419_200, "active"));
        upgrades.insert("bb".to_string(), upgrade("Overwinter", 347_500, "active"));
        assert_eq!(active_upgrade(&upgrades).as_deref(), Some("NU6"));
        upgrades.insert("cc".to_string(), upgrade("Nowhere", 9_000_000, "disabled"));
        assert_eq!(active_upgrade(&upgrades).as_deref(), Some("NU6"));
        upgrades.clear();
        upgrades.insert("zz".to_string(), upgrade("NU6.1", 3_146_400, "pending"));
        assert_eq!(active_upgrade(&upgrades), None);
    }

    #[test]
    fn zatoshis_to_zec() {
        assert_eq!(zat_to_zec(0), 0.0);
        assert_eq!(zat_to_zec(1), 0.000_000_01);
        assert_eq!(zat_to_zec(ZATOSHIS_PER_ZEC), 1.0);
        assert_eq!(zat_to_zec(1_593_750_000_000_000), 15_937_500.0);
        // MAX_MONEY, 21 million ZEC, is exact.
        assert_eq!(zat_to_zec(2_100_000_000_000_000), 21_000_000.0);
    }

    #[test]
    fn peers_decode_in_zebrad_shape_and_convert() {
        let peers: Bounded<Peer, 1_000> = decode(
            br#"{"result":[
                {"addr":"192.0.2.1:8233","services":"0000000000000001","lastrecv":1800000000,
                 "inbound":true,"banscore":0,"subver":"/Zebra:7.0.0/","version":170140,
                 "connection_state":"connected","pingtime":0.012,"pingwait":0.0},
                {"addr":"192.0.2.2:8233","inbound":false,"lastsend":1800000010,"state":"failed"}
            ]}"#,
        )
        .expect("ok");
        assert!(!peers.truncated);
        let infos: Vec<PeerInfo> = peers.items.into_iter().map(PeerInfo::from).collect();
        assert_eq!(
            infos[0],
            PeerInfo {
                addr: "192.0.2.1:8233".into(),
                inbound: true,
                user_agent: Some("/Zebra:7.0.0/".into()),
                protocol_version: Some(170_140),
                state: Some("connected".into()),
                last_seen: Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000)),
                ping_secs: Some(0.012),
            }
        );
        // `state` is accepted for `connection_state`; `lastsend` counts as seen.
        assert_eq!(infos[1].state.as_deref(), Some("failed"));
        assert_eq!(
            infos[1].last_seen,
            Some(UNIX_EPOCH + Duration::from_secs(1_800_000_010))
        );
        assert_eq!(infos[1].user_agent, None);
        assert_eq!(infos[1].protocol_version, None);
        assert_eq!(infos[1].ping_secs, None);
    }

    /// A JSON-RPC answer of `result`, padded with spaces to `size` bytes when it is shorter.
    fn answer(result: &str, size: usize) -> Vec<u8> {
        let mut body = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{result}}}"#).into_bytes();
        body.resize(size.max(body.len()), b' ');
        body
    }

    /// A loopback server that answers every request with `body` and closes the connection, with
    /// a Content-Length when `length` and else streamed until it closes, and sends each
    /// request's JSON on the channel.
    pub(crate) async fn answering_server(
        body: Vec<u8>,
        length: bool,
    ) -> (SocketAddr, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("address");
        let (requests, received) = tokio::sync::mpsc::unbounded_channel();
        let body = Arc::new(body);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (body, requests) = (body.clone(), requests.clone());
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut request_length = 0;
                    let mut line = String::new();
                    while stream.read_line(&mut line).await.is_ok_and(|read| read > 2) {
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            request_length = value.trim().parse().expect("a length");
                        }
                        line.clear();
                    }
                    let mut request = vec![0; request_length];
                    stream.read_exact(&mut request).await.expect("the request");
                    let _ = requests.send(serde_json::from_slice(&request).expect("JSON"));
                    let length = match length {
                        true => format!("Content-Length: {}\r\n", body.len()),
                        false => String::new(),
                    };
                    let head = format!("HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n");
                    let stream = stream.get_mut();
                    // Zeal may close the connection once it has read enough.
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (addr, received)
    }

    /// `getblock <hash> 1` asks by the hash in display order and keeps the size, the transaction
    /// count and a checked parent hash; a count over a block's size, a parent that is not 64 hex
    /// digits, or an answer over 1 MiB fails the call.
    #[tokio::test]
    async fn a_block_summary_keeps_bounded_checked_fields() {
        use crate::perf::Probe;
        let (prev, hash) = ("0a".repeat(32), [0xab; 32]);
        let block = |size: &str, prev: &str| {
            let txids = format!(
                "[{}]",
                vec![format!("\"{}\"", "cd".repeat(32)); 3].join(",")
            );
            let body = format!(
                r#"{{"size":{size},"nTx":3,"tx":{txids},"solution":"{}","previousblockhash":"{prev}"}}"#,
                "ef".repeat(1344)
            );
            answer(&body, 0)
        };
        let (addr, mut requests) = answering_server(block("1717", &prev), true).await;
        let (client, _dir) = client_of(addr);
        let summary = client
            .block(hash, Duration::from_secs(5))
            .await
            .expect("a block");
        assert_eq!(
            summary,
            BlockSummary {
                size: Some(1717),
                tx: Some(3),
                prev: parse_hash(&prev),
            }
        );
        assert_eq!(summary.prev, Some([0x0a; 32]));
        let asked = requests.recv().await.expect("a request");
        assert_eq!(asked["params"], json!([hash_hex(&hash), 1]));
        assert_eq!(hash_hex(&hash), "ab".repeat(32));

        let wrong = [
            block("2000001", &prev),
            block("1717", &"0g".repeat(32)),
            block("1717", &"0a".repeat(31)),
            block("1717", &format!("{}é", "0a".repeat(31))),
            answer(r#"{"size":1717,"nTx":4294967296}"#, 0),
            answer(r#"{"size":1717}"#, BODY_CAP + 1),
        ];
        for body in wrong {
            let (addr, _requests) = answering_server(body.clone(), true).await;
            let (client, _dir) = client_of(addr);
            let err = client
                .block(hash, Duration::from_secs(5))
                .await
                .expect_err("refused");
            assert!(
                matches!(err, RpcError::InvalidResponse(_) | RpcError::TooLarge),
                "{err:?}: {}",
                String::from_utf8_lossy(&body[..body.len().min(120)])
            );
        }
        // Fields left out are none: the genesis block has no parent.
        let genesis: BlockSummary = decode(&answer("{}", 0)).expect("no fields");
        assert_eq!((genesis.size, genesis.tx, genesis.prev), (None, None, None));
    }

    /// `getbestblockheightandhash` reads the height and a checked hash, in hex or as zebrad's
    /// 32 numbers, both in the display order of `getblock`'s hashes.
    #[test]
    fn the_best_block_has_a_checked_hash() {
        let best = |hash: &str| {
            decode::<BestBlock>(&answer(&format!(r#"{{"height":7,"hash":{hash}}}"#), 0))
        };
        let hex = "00".repeat(31) + "7f";
        let read = best(&format!(r#""{hex}""#)).expect("a best block");
        assert_eq!(read.height, 7);
        assert_eq!(hash_hex(&read.hash), hex);

        // zebrad's numbers are the bytes in internal order: the first is the last in display.
        let numbers = (0..32).map(|byte| byte.to_string()).collect::<Vec<_>>();
        let read = best(&format!("[{}]", numbers.join(","))).expect("zebrad's form");
        let display: String = (0..32).rev().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hash_hex(&read.hash), display);
        assert_eq!(best(&format!(r#""{display}""#)).expect("hex"), read);

        let mut wrong = vec![
            r#""7f""#.to_string(),
            format!(r#""{}""#, "zz".repeat(32)),
            format!(r#""{}""#, "00".repeat(33)),
            format!("[{}]", vec!["1"; 31].join(",")),
            format!("[{}]", vec!["1"; 33].join(",")),
            format!("[{},256]", vec!["1"; 31].join(",")),
            format!("[{},-1]", vec!["1"; 31].join(",")),
            format!("[{},1.5]", vec!["1"; 31].join(",")),
            format!(r#"[{},"1"]"#, vec!["1"; 31].join(",")),
            "[]".to_string(),
            "{}".to_string(),
            "7".to_string(),
            "null".to_string(),
        ];
        // An array far too long fails at its 33rd number, not after reading them all.
        wrong.push(format!("[{}]", vec!["1"; 100_000].join(",")));
        for hash in wrong {
            assert!(
                matches!(best(&hash), Err(RpcError::InvalidResponse(_))),
                "{}",
                &hash[..hash.len().min(80)]
            );
        }
    }

    /// The answers of a real zebrad 8.0.0 on Regtest after `generate 5`
    /// (tests/fixtures/README.md): `getbestblockheightandhash` sends its hash as 32 numbers,
    /// which read as the same hash as `getblockhash` and `getblock` send in hex for its height,
    /// so perf matches a probe's block with its `getblock` and its parent.
    #[test]
    fn zebrads_best_block_matches_its_getblock() {
        let fixture = |name| {
            let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
            std::fs::read(&path).unwrap_or_else(|err| panic!("{path}: {err}"))
        };
        let raw: Value =
            serde_json::from_slice(&fixture("zebrad-8.0.0-getbestblockheightandhash.json"))
                .expect("JSON");
        assert!(raw["result"]["hash"].is_array(), "zebrad's form: {raw}");
        let best: BestBlock = decode(&fixture("zebrad-8.0.0-getbestblockheightandhash.json"))
            .expect("zebrad's answer");
        let by_height: String = decode(&fixture("zebrad-8.0.0-getblockhash.json")).expect("hex");
        let block: Value = decode(&fixture("zebrad-8.0.0-getblock-1.json")).expect("getblock");
        assert_eq!(best.height, 5);
        assert_eq!(hash_hex(&best.hash), by_height);
        assert_eq!(block["hash"], json!(hash_hex(&best.hash)));
        assert_eq!(block["height"], json!(best.height));
        let summary: BlockSummary =
            decode(&fixture("zebrad-8.0.0-getblock-1.json")).expect("perf's parts");
        assert_eq!((summary.size, summary.tx), (Some(1_630), Some(1)));
        assert_eq!(
            summary.prev.map(|prev| hash_hex(&prev)),
            block["previousblockhash"].as_str().map(str::to_string)
        );
    }

    /// An answer of 1 MiB is read, and one a byte longer is refused, whether the node says its
    /// length first or streams it.
    #[tokio::test]
    async fn answers_are_capped_at_one_mib() {
        for length in [true, false] {
            let (addr, _requests) = answering_server(answer("7", BODY_CAP), length).await;
            let (client, _dir) = client_of(addr);
            let count: u64 = client
                .call("getblockcount", json!([]))
                .await
                .expect("1 MiB");
            assert_eq!(count, 7);

            let (addr, _requests) = answering_server(answer("7", BODY_CAP + 1), length).await;
            let (client, _dir) = client_of(addr);
            let err = client
                .call::<u64>("getblockcount", json!([]))
                .await
                .expect_err("a byte too long");
            assert!(matches!(err, RpcError::TooLarge), "{length}: {err:?}");
        }
    }

    /// `getblock <hash> 2` names the hash in reverse and keeps the height, the confirmations and
    /// the first transaction of a v5 or a v7 block; it refuses another block's answer, a height
    /// past a u32, and an answer over 1 MiB.
    #[tokio::test]
    async fn getblock_reads_the_first_transaction_of_the_block_asked_for() {
        let mut wire = [0x55; 32];
        (wire[0], wire[31]) = (0x01, 0x0a);
        let hash = "0a".to_string() + &"55".repeat(30) + "01";
        let block = |hash: &str, height: u64, tx: &str| {
            format!(r#"{{"hash":"{hash}","confirmations":-1,"height":{height},"tx":{tx}}}"#)
        };
        let get = |body: String| {
            let hash = hash.clone();
            async move {
                let (addr, mut requests) = answering_server(answer(&body, 0), true).await;
                let (client, _dir) = client_of(addr);
                let got = client.get_block(wire).await;
                let request = requests.recv().await.expect("the request");
                assert_eq!(request["params"], json!([hash, 2]));
                got
            }
        };
        let v5 =
            r#"[{"vin":[{"coinbase":"03a02526","sequence":1}],"vout":[]},{"vin":[{"txid":"x"}]}]"#;
        let Ok(read) = get(block(&hash.to_uppercase(), 2_500_000, v5)).await else {
            panic!("the block asked for, whatever the case of its hash");
        };
        assert_eq!((read.height, read.confirmations), (2_500_000, -1));
        assert_eq!(read.tx.items[0]["vin"][0]["coinbase"], "03a02526");
        assert!(read.tx.truncated, "the second transaction is skipped");

        let v7 = r#"[{"vin":[],"coinbase":{"blockHeight":1,"coinbaseData":"f09f8cb8"}}]"#;
        let Ok(read) = get(block(&hash, 1, v7)).await else {
            panic!("a v7 block");
        };
        assert_eq!(read.tx.items[0]["coinbase"]["coinbaseData"], "f09f8cb8");

        let other = get(block(&"7".repeat(64), 1, v5)).await;
        assert!(matches!(other, Err(RpcError::InvalidResponse(_))));
        let high = get(block(&hash, 1 << 32, v5)).await;
        assert!(matches!(high, Err(RpcError::InvalidResponse(_))));
        let large = format!(r#"[{{"hex":"{}"}}]"#, "0".repeat(BODY_CAP));
        assert!(matches!(
            get(block(&hash, 1, &large)).await,
            Err(RpcError::TooLarge)
        ));
    }

    /// The address book may take 4 MiB where `getpeerinfo` may not, and its verbose ask is
    /// `[0, null, true]`.
    #[tokio::test]
    async fn the_address_book_may_take_four_mib() {
        let entry = r#"{"address":"192.0.2.1","port":8233}"#;
        let body = answer(&format!("[{entry},{entry}]"), 7 * BODY_CAP / 2);
        let (addr, mut requests) = answering_server(body, true).await;
        let (client, _dir) = client_of(addr);
        let book = client.get_node_addresses(true).await.expect("3.5 MiB");
        assert_eq!(book.items.len(), 2);
        let asked = requests.recv().await.expect("a request");
        assert_eq!(asked["method"], "getnodeaddresses");
        assert_eq!(asked["params"].to_string(), "[0,null,true]");
        client.get_node_addresses(false).await.expect("3.5 MiB");
        let asked = requests.recv().await.expect("a request");
        assert_eq!(asked["params"].to_string(), "[0]");

        let err = client.get_peer_info().await.expect_err("over 1 MiB");
        assert!(matches!(err, RpcError::TooLarge), "{err:?}");
    }

    /// Asked with `verbose`, a full book (every entry has a state) keeps 5,000 entries, while the
    /// gossiped set of a node that ignores `verbose` keeps 5,001: its book and its own listener.
    #[tokio::test]
    async fn address_books_are_bounded_by_their_shape() {
        let full = r#"{"address":"192.0.2.1","port":8233,"connection_state":"connected"}"#;
        let gossiped = r#"{"address":"192.0.2.1","port":8233}"#;
        for (entry, count, kept, truncated) in [
            (full, 5_001, 5_000, true),
            (gossiped, 5_001, 5_001, false),
            (gossiped, 5_002, 5_001, true),
        ] {
            let body = answer(&format!("[{}]", vec![entry; count].join(",")), 0);
            let (addr, _requests) = answering_server(body, true).await;
            let (client, _dir) = client_of(addr);
            let book = client.get_node_addresses(true).await.expect("under 4 MiB");
            let got = (book.items.len(), book.truncated);
            assert_eq!(got, (kept, truncated), "{count} entries like {entry}");
        }
    }

    /// 1 MiB of peers keeps the first 1,000 and skips the rest unread: the last entry would
    /// fail the answer if it were read, as an entry without `addr` among the first does.
    #[tokio::test]
    async fn peer_lists_keep_their_first_thousand_entries() {
        let entry = r#"{"addr":"192.0.2.1:8233"}"#;
        let mut entries = vec![entry; BODY_CAP / (entry.len() + 1) - 4];
        entries.push("{}");
        let body = answer(&format!("[{}]", entries.join(",")), 0);
        assert!(body.len() <= BODY_CAP, "{}", body.len());
        let (addr, _requests) = answering_server(body, true).await;
        let (client, _dir) = client_of(addr);
        let peers = client.get_peer_info().await.expect("1 MiB");
        assert_eq!(peers.items.len(), 1_000);
        assert!(peers.truncated);

        let err = decode::<Bounded<Peer, 1_000>>(&answer(&format!("[{entry},{{}}]"), 0))
            .expect_err("an entry without addr");
        assert!(matches!(err, RpcError::InvalidResponse(_)), "{err:?}");
        for entry in [r#"{"port":8233}"#, r#"{"address":"192.0.2.1"}"#] {
            let book = decode::<Bounded<NodeAddress, 5_001>>(&answer(&format!("[{entry}]"), 0));
            assert!(matches!(book, Err(RpcError::InvalidResponse(_))), "{entry}");
        }
    }

    /// A verbose entry gives its state, direction, last message and agent, and a default one
    /// its address and port; the fields Zeal does not read, the other times among them, are
    /// skipped.
    #[test]
    fn book_entries_decode_in_both_shapes() {
        let book: Bounded<NodeAddress, 5_001> = decode(
            br#"{"result":[
                {"time":1765400150,"services":1,"address":"198.51.100.4","port":51734,
                 "network":"ipv4","connection_state":"failed","inbound":true,"source":"inbound",
                 "last_response":1765400150,"untrusted_last_seen":1765300000,
                 "last_attempt":1765396000,"last_failure":1765400190,
                 "subver":"/MagicBean:6.10.0/","version":170140},
                {"time":1765400000,"services":1,"address":"2001:db8::5","port":8233,"network":"ipv6"}
            ]}"#,
        )
        .expect("ok");
        assert!(!book.truncated);
        let verbose = NodeAddress {
            address: "198.51.100.4".into(),
            port: 51_734,
            connection_state: Some("failed".into()),
            inbound: true,
            last_response: 1_765_400_150,
            subver: "/MagicBean:6.10.0/".into(),
        };
        let default = NodeAddress {
            address: "2001:db8::5".into(),
            port: 8233,
            ..NodeAddress::default()
        };
        assert!(book.items == [verbose, default]);
    }

    /// The `Debug` of a peer prints neither its address nor its agent.
    #[test]
    fn peers_print_no_address_and_no_agent() {
        let peer = Peer {
            addr: "198.51.100.9:8233".into(),
            inbound: true,
            subver: "/Zebra:7.3.0/".into(),
            version: 170_140,
            connection_state: "connected".into(),
            lastrecv: 1_800_000_000,
            lastsend: 1_800_000_000,
            pingtime: Some(0.012),
            pingwait: None,
        };
        let book = NodeAddress {
            address: "198.51.100.9".into(),
            port: 8233,
            subver: "/Zebra:7.3.0/".into(),
            ..NodeAddress::default()
        };
        let list = Bounded::<Peer, 1> {
            items: vec![peer.clone()],
            truncated: false,
        };
        for printed in [
            format!("{peer:?}"),
            format!("{book:#?}"),
            format!("{:?}", PeerInfo::from(peer)),
            format!("{list:?}"),
        ] {
            assert!(
                !printed.contains("198.51.100.9") && !printed.contains("Zebra"),
                "{printed}"
            );
        }
    }

    #[tokio::test]
    async fn empty_cookie_file_is_rejected_as_cookie_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cookie = dir.path().join(".cookie");
        std::fs::write(&cookie, "   \n").expect("write empty cookie");
        let err = read_authorization(&cookie)
            .await
            .expect_err("empty cookie rejected");
        assert!(matches!(err, RpcError::Cookie { .. }), "{err:?}");
    }
}
