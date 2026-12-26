//! The launcher-managed `zebrad.toml`.
//!
//! The file is minimal: the keys the launcher manages plus whatever the user
//! added, never the full `zebrad generate` output. zebrad rejects unknown
//! fields, so a defaulted key copied from an older generate output would break
//! the node as soon as a newer zebrad drops it. Edits go through
//! [`toml_edit`], which keeps the user's comments and layout.
//!
//! The managed keys ([`ManagedKeys`]: `network.network`, the port of
//! `network.listen_addr`, `network.cache_dir`, `rpc.listen_addr`,
//! `rpc.enable_cookie_auth`, `rpc.cookie_dir`, `metrics.endpoint_addr`,
//! `health.listen_addr`, `health.enforce_on_test_networks` and
//! `state.cache_dir`, and Zakura's `network.identity_dir`,
//! `network.zakura.listen_addr` and `state.storage_mode`) are
//! launcher-owned: the supervisor and the RPC monitor
//! rely on their values, and two nodes must not share a port, a cookie, a
//! state folder or a peer cache. [`ensure`] rewrites them before every spawn
//! of zebrad, crash restarts included, and [`begin_apply_with_managed`]
//! overrides any user edit to them before saving, so an edit to a managed key
//! never takes effect.
//!
//! Saving from the editor is a small protocol with rollback:
//! [`begin_apply_with_managed`] (or [`begin_apply`], which leaves the managed
//! keys as written) checks the compare-and-swap token from [`read`], validates
//! the text, keeps the current file as `zebrad.toml.bak`, writes a
//! `zebrad.toml.pending` marker and replaces the file atomically. The caller
//! restarts zebrad and then calls [`PendingApply::commit`] or
//! [`PendingApply::rollback`]. If the launcher dies in between, [`recover`]
//! rolls back on the next start.
//!
//! [`reset`] replaces the file with the minimal one, keeping the old file as
//! `zebrad.toml.bak` too.

use std::{
    fmt, fs,
    hash::{DefaultHasher, Hasher},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
};

pub use launcher_types::ConfigDocument;
use launcher_types::Network;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

use crate::{fsutil, paths::NodePaths};

/// The default Mainnet P2P port.
pub const MAINNET_P2P_PORT: u16 = 8233;
/// The default Testnet P2P port.
pub const TESTNET_P2P_PORT: u16 = 18233;
/// The default Mainnet RPC port.
pub const MAINNET_RPC_PORT: u16 = 8232;
/// The default Testnet RPC port.
pub const TESTNET_RPC_PORT: u16 = 18232;
/// The default Prometheus metrics port.
pub const METRICS_PORT: u16 = 9999;
/// The default Mainnet health port.
pub const MAINNET_HEALTH_PORT: u16 = 8080;
/// The default Testnet health port.
pub const TESTNET_HEALTH_PORT: u16 = 18080;

/// The comment at the top of a newly created config file: the program it configures (Zakura
/// when `keys` has Zakura's identity folder) and the keys the launcher keeps there
/// ([`ManagedKeys::entries`]), wrapped at 72 columns.
fn header(keys: &ManagedKeys) -> Result<String, ConfigError> {
    let program = if keys.identity_dir.is_some() {
        "Zakura"
    } else {
        "zebrad"
    };
    let mut names = vec![
        "network.network".to_string(),
        "the port of network.listen_addr".to_string(),
    ];
    if keys.peer_cache_dir.is_some() {
        names.push("network.cache_dir".to_string());
    }
    names.extend(
        keys.entries()?
            .into_iter()
            .skip(1)
            .map(|(section, key, _)| format!("{section}.{key}")),
    );
    let last = names.pop().expect("the entries are never empty");
    let text = format!(
        "The launcher keeps {} and {last} up to date. Add your own settings below; the \
         reference shows every option with its default. Keys you do not set use {program}'s \
         defaults.",
        names.join(", ")
    );
    let mut lines = vec![
        format!("# {program} configuration managed by Zeal."),
        "#".into(),
    ];
    let mut line = String::from("#");
    for word in text.split(' ') {
        if line.len() + 1 + word.len() > 72 {
            lines.push(std::mem::replace(&mut line, String::from("#")));
        }
        line.push(' ');
        line.push_str(word);
    }
    lines.push(line);
    Ok(lines.join("\n") + "\n\n")
}

/// The values the launcher owns in `zebrad.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedKeys {
    /// `network.network`.
    pub network: Network,
    /// The port of `network.listen_addr`, where zebrad accepts peers. Only
    /// the port is the launcher's: the address stays as written. The key is
    /// written only when the port is not the one zebrad uses without it
    /// ([`default_p2p_port`]), so a file that never set it is left alone.
    pub p2p_port: u16,
    /// `network.cache_dir`, where zebrad keeps its peer cache
    /// (`<dir>/network/<network>.peers`); `None` leaves the key as written,
    /// for a node that kept its own value ([`PeerCacheKey`]).
    pub peer_cache_dir: Option<PathBuf>,
    /// `rpc.listen_addr`. Always loopback.
    pub rpc_addr: SocketAddr,
    /// `metrics.endpoint_addr`. Always loopback.
    pub metrics_addr: SocketAddr,
    /// `health.listen_addr`, where the monitor asks `/ready`. Always loopback.
    /// `health.enforce_on_test_networks` is always true beside it, so `/ready`
    /// on Testnet says whether the node is synced too.
    pub health_addr: SocketAddr,
    /// `rpc.cookie_dir`, where zebrad writes its auth cookie.
    pub cookie_dir: PathBuf,
    /// `state.cache_dir`, where the chain state lives.
    pub state_dir: PathBuf,
    /// Zakura's `network.identity_dir`, where it keeps its iroh key; `None` for zebrad.
    pub identity_dir: Option<PathBuf>,
    /// Zakura's `network.zakura.listen_addr`, its QUIC listener; `None` for zebrad.
    pub quic_addr: Option<SocketAddr>,
    /// Zakura's `state.storage_mode`: `"pruned"` for a node pruned when it was added,
    /// `"archive"` otherwise, so an edit cannot prune a node whose spec says it keeps every
    /// block; `None` for zebrad, which has no such key, so it stays as written.
    pub storage_mode: Option<&'static str>,
}

impl ManagedKeys {
    /// The defaults for `network`: P2P on zebrad's default port, RPC on
    /// `127.0.0.1:8232` (Mainnet) or `127.0.0.1:18232` (Testnet), metrics on
    /// `127.0.0.1:9999`, health on `127.0.0.1:8080` (Mainnet) or
    /// `127.0.0.1:18080` (Testnet), and the cookie in [`NodePaths::rpc_cookie_dir`].
    /// The peer cache is left as written; a node's spec sets it
    /// (`NodeSpec::managed_keys`).
    pub fn defaults(network: Network, paths: &NodePaths, state_dir: impl Into<PathBuf>) -> Self {
        let (rpc_port, health_port) = match network {
            Network::Mainnet => (MAINNET_RPC_PORT, MAINNET_HEALTH_PORT),
            Network::Testnet => (TESTNET_RPC_PORT, TESTNET_HEALTH_PORT),
        };
        Self {
            network,
            p2p_port: default_p2p_port(network),
            peer_cache_dir: None,
            rpc_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, rpc_port)),
            metrics_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, METRICS_PORT)),
            health_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, health_port)),
            cookie_dir: paths.rpc_cookie_dir(),
            state_dir: state_dir.into(),
            identity_dir: None,
            quic_addr: None,
            storage_mode: None,
        }
    }

    /// The `(section, key, value)` triples, in file order; a section may be dotted
    /// (`network.zakura`).
    fn entries(&self) -> Result<Vec<(&'static str, &'static str, Value)>, ConfigError> {
        let mut entries = vec![
            ("network", "network", Value::from(self.network.as_str())),
            ("rpc", "listen_addr", Value::from(self.rpc_addr.to_string())),
            ("rpc", "enable_cookie_auth", Value::from(true)),
            (
                "rpc",
                "cookie_dir",
                Value::from(path_str("rpc.cookie_dir", &self.cookie_dir)?),
            ),
            (
                "metrics",
                "endpoint_addr",
                Value::from(self.metrics_addr.to_string()),
            ),
            (
                "health",
                "listen_addr",
                Value::from(self.health_addr.to_string()),
            ),
            ("health", "enforce_on_test_networks", Value::from(true)),
            (
                "state",
                "cache_dir",
                Value::from(path_str("state.cache_dir", &self.state_dir)?),
            ),
        ];
        if let Some(dir) = &self.identity_dir {
            let dir = path_str("network.identity_dir", dir)?;
            entries.push(("network", "identity_dir", Value::from(dir)));
        }
        if let Some(addr) = self.quic_addr {
            entries.push((
                "network.zakura",
                "listen_addr",
                Value::from(addr.to_string()),
            ));
        }
        if let Some(mode) = self.storage_mode {
            entries.push(("state", "storage_mode", Value::from(mode)));
        }
        Ok(entries)
    }
}

/// Reading or writing `zebrad.toml` failed.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// A filesystem operation failed.
    #[error("config file I/O failed: {0}")]
    Io(#[from] io::Error),
    /// The existing file is not valid TOML.
    #[error("zebrad.toml is not valid TOML: {0}")]
    Toml(#[from] toml_edit::TomlError),
    /// A section the launcher manages holds something other than a table.
    #[error("`{0}` in zebrad.toml must be a table")]
    NotATable(String),
    /// A managed path cannot be written to TOML.
    #[error("`{key}` cannot be set: the path {path:?} is not valid UTF-8")]
    NonUtf8Path {
        /// The managed key, such as `state.cache_dir`.
        key: String,
        /// The path that could not be written.
        path: PathBuf,
    },
    /// A change from the editor is still being applied ([`begin_apply`]);
    /// its backup is the file a [`recover`] would restore.
    #[error("a configuration change is still being applied")]
    ApplyInProgress,
}

/// Saving an edited `zebrad.toml` was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum ConfigEditError {
    /// The text does not parse as TOML.
    #[error("invalid TOML: {0}")]
    InvalidToml(String),
    /// A key has a value the launcher does not allow.
    #[error("`{key}` is not allowed: {reason}")]
    Forbidden {
        /// The dotted key, such as `rpc.listen_addr`.
        key: String,
        /// Why, worded for the user.
        reason: String,
    },
    /// The file changed since it was read; reload and edit again.
    #[error("zebrad.toml changed since it was opened")]
    Conflict,
    /// Another change is still being applied.
    #[error("another configuration change is still being applied")]
    ApplyInProgress,
    /// A filesystem operation failed.
    #[error("config file I/O failed: {0}")]
    Io(#[from] io::Error),
}

/// Creates `zebrad.toml` with only the managed keys if it is missing, or sets
/// the managed keys in place in the existing file, keeping everything else.
///
/// The file is only rewritten when a managed value actually changes, and the
/// result says whether it was: a running zebrad needs a restart only then.
pub fn ensure(paths: &NodePaths, keys: &ManagedKeys) -> Result<bool, ConfigError> {
    let path = paths.zebrad_config();
    let existing = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let (text, changed) = match &existing {
        Some(text) => {
            let mut doc: DocumentMut = text.parse()?;
            let mut changed = strip_expression_keys(&mut doc);
            changed |= set_managed(&mut doc, keys)?;
            (with_line_endings_of(text, &doc), changed)
        }
        None => (render_minimal(keys)?, true),
    };
    if changed {
        fs::create_dir_all(paths.config_dir())?;
        fsutil::write_atomic(&path, text.as_bytes())?;
    }
    Ok(changed)
}

/// `doc` as text, with the line endings of `original`, the text it was parsed from: toml_edit
/// ends the lines it writes (keys and headers) with LF but keeps the CRLF of the comments and
/// blank lines it read, so a CRLF file would come back with mixed endings. A text with any
/// CRLF gets CRLF throughout, as the config editor writes it (`restore_line_endings`).
fn with_line_endings_of(original: &str, doc: &DocumentMut) -> String {
    let text = doc.to_string();
    if original.contains("\r\n") {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        text
    }
}

/// The minimal file for `keys`: a short header and the managed keys only.
pub fn render_minimal(keys: &ManagedKeys) -> Result<String, ConfigError> {
    let mut doc = DocumentMut::new();
    set_managed(&mut doc, keys)?;
    let header = header(keys)?;
    let mut first = true;
    for (_, item) in doc.as_table_mut().iter_mut() {
        if let Some(table) = item.as_table_mut() {
            table
                .decor_mut()
                .set_prefix(if first { header.as_str() } else { "\n" });
            first = false;
        }
    }
    Ok(doc.to_string())
}

/// Sets every managed key, and turns `zcashd_compat` off where the file turns it on (the
/// launcher does not support it; a file without it gains no section), returning whether
/// anything changed.
fn set_managed(doc: &mut DocumentMut, keys: &ManagedKeys) -> Result<bool, ConfigError> {
    let mut changed = false;
    if lookup(doc, "zcashd_compat", "enabled").is_some_and(|item| item.as_bool() != Some(false)) {
        changed |= set_key(doc, "zcashd_compat", "enabled", Value::from(false))?;
    }
    for (section, key, value) in keys.entries()? {
        changed |= set_key(doc, section, key, value)?;
        if (section, key) == ("network", "network") {
            changed |= set_p2p_port(doc, keys.network, keys.p2p_port)?;
            if let Some(dir) = &keys.peer_cache_dir {
                changed |= set_key(
                    doc,
                    "network",
                    "cache_dir",
                    Value::from(path_str("network.cache_dir", dir)?),
                )?;
            }
        }
    }
    Ok(changed)
}

/// The port zebrad listens on for peers when `network.listen_addr` names
/// none: 8233 on Mainnet, 18233 on Testnet.
pub fn default_p2p_port(network: Network) -> u16 {
    match network {
        Network::Mainnet => MAINNET_P2P_PORT,
        Network::Testnet => TESTNET_P2P_PORT,
    }
}

/// A `network.listen_addr` value split into its address, as written, and its
/// port, if it names one: `[::]:8233`, `0.0.0.0`, `localhost:18233`.
fn split_listen_addr(text: &str) -> (String, Option<u16>) {
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return (bracketed(addr.ip()), Some(addr.port()));
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return (bracketed(ip), None);
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => match port.parse::<u16>() {
            Ok(port) => (host.to_string(), Some(port)),
            Err(_) => (text.to_string(), None),
        },
        _ => (text.to_string(), None),
    }
}

/// An address as it goes before `:<port>`: IPv6 in brackets.
fn bracketed(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

/// The P2P port zebrad uses with `doc`: the one in `network.listen_addr`, or
/// the network's default.
fn p2p_port_of(doc: &DocumentMut, network: Network) -> u16 {
    lookup(doc, "network", "listen_addr")
        .and_then(Item::as_str)
        .and_then(|text| split_listen_addr(text).1)
        .unwrap_or_else(|| default_p2p_port(network))
}

/// Makes zebrad listen for peers on `port`: sets the port of
/// `network.listen_addr`, keeping its address, or adds `[::]:<port>` when
/// the key is missing and `port` is not the network's default. A value that
/// is not a string is replaced, unless zebrad would use the default port
/// anyway. Returns whether anything changed.
fn set_p2p_port(doc: &mut DocumentMut, network: Network, port: u16) -> Result<bool, ConfigError> {
    let default = default_p2p_port(network);
    let host = match lookup(doc, "network", "listen_addr") {
        None if port == default => return Ok(false),
        None => bracketed(Ipv6Addr::UNSPECIFIED.into()),
        Some(item) => match item.as_str().map(split_listen_addr) {
            Some((_, Some(current))) if current == port => return Ok(false),
            Some((_, None)) if port == default => return Ok(false),
            Some((host, _)) => host,
            None if port == default => return Ok(false),
            None => bracketed(Ipv6Addr::UNSPECIFIED.into()),
        },
    };
    set_key(
        doc,
        "network",
        "listen_addr",
        Value::from(format!("{host}:{port}")),
    )
}

/// The explicit P2P host IP configured in `network.listen_addr`, if `zebrad.toml` sets one.
pub fn read_p2p_listen_ip(paths: &NodePaths) -> Option<IpAddr> {
    let text = fs::read_to_string(paths.zebrad_config()).ok()?;
    let doc: DocumentMut = text.parse().ok()?;
    let raw = lookup(&doc, "network", "listen_addr")?.as_str()?;
    let (host, _) = split_listen_addr(raw);
    host.trim_matches(['[', ']']).parse::<IpAddr>().ok()
}

/// Whether the `zebrad.toml` in `paths` sets `mining.miner_address`; not when the file is
/// missing or does not parse.
pub fn read_miner(paths: &NodePaths) -> bool {
    let text = fs::read_to_string(paths.zebrad_config()).ok();
    let doc = text.and_then(|text| text.parse::<DocumentMut>().ok());
    doc.is_some_and(|doc| lookup(&doc, "mining", "miner_address").is_some())
}

/// The P2P port zebrad uses with the `zebrad.toml` in `paths`: the port of
/// `network.listen_addr`, or the network's default when it names none or
/// the file is missing or cannot be read.
pub fn read_p2p_port(paths: &NodePaths, network: Network) -> u16 {
    fs::read_to_string(paths.zebrad_config())
        .ok()
        .and_then(|text| text.parse::<DocumentMut>().ok())
        .map_or_else(
            || default_p2p_port(network),
            |doc| p2p_port_of(&doc, network),
        )
}

/// What a `zebrad.toml` says about `network.cache_dir`, zebrad's peer cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerCacheKey {
    /// No key, or `true`: zebrad's default cache directory, which every
    /// zebrad of the user shares.
    Shared,
    /// `false`: no peer cache.
    Off,
    /// Anything else, as written: a folder of the user's.
    Custom(String),
}

/// `network.cache_dir` in the `zebrad.toml` in `paths`: [`PeerCacheKey::Shared`]
/// when the file or the key is missing. Fails when the file cannot be read or
/// parsed.
pub fn read_peer_cache(paths: &NodePaths) -> Result<PeerCacheKey, ConfigError> {
    let text = match fs::read_to_string(paths.zebrad_config()) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(PeerCacheKey::Shared),
        Err(err) => return Err(err.into()),
    };
    let doc: DocumentMut = text.parse()?;
    Ok(match lookup(&doc, "network", "cache_dir") {
        None => PeerCacheKey::Shared,
        Some(item) => match (item.as_bool(), item.as_str()) {
            (Some(true), _) => PeerCacheKey::Shared,
            (Some(false), _) => PeerCacheKey::Off,
            (_, Some(path)) => PeerCacheKey::Custom(path.to_string()),
            _ => PeerCacheKey::Custom(item.to_string().trim().to_string()),
        },
    })
}

/// Sets `section.key` to `new`, keeping the existing key's comments; a dotted `section` is a
/// table in a table (`network.zakura`).
fn set_key(
    doc: &mut DocumentMut,
    section: &str,
    key: &str,
    new: Value,
) -> Result<bool, ConfigError> {
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for name in section.split('.') {
        if !table.contains_key(name) {
            table.insert(name, Item::Table(Table::new()));
        }
        table = table
            .get_mut(name)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| ConfigError::NotATable(section.to_string()))?;
    }
    match table.get_mut(key) {
        Some(Item::Value(old)) => {
            if same_value(old, &new) {
                return Ok(false);
            }
            let decor = old.decor().clone();
            *old = new;
            *old.decor_mut() = decor;
        }
        Some(other) => *other = Item::Value(new),
        None => {
            table.insert(key, Item::Value(new));
        }
    }
    Ok(true)
}

fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.value() == b.value(),
        (Value::Boolean(a), Value::Boolean(b)) => a.value() == b.value(),
        _ => false,
    }
}

/// The TOML string for the managed `key`'s `path`.
fn path_str(key: &str, path: &Path) -> Result<String, ConfigError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| ConfigError::NonUtf8Path {
            key: key.to_string(),
            path: path.to_path_buf(),
        })
}

/// Reads `zebrad.toml` with its compare-and-swap token.
pub fn read(paths: &NodePaths) -> Result<ConfigDocument, ConfigError> {
    let path = paths.zebrad_config();
    let bytes = fs::read(&path)?;
    let token = token(&bytes);
    let text =
        String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(ConfigDocument {
        text,
        token,
        path: path.display().to_string(),
    })
}

/// A hex digest of `bytes`, used to detect changes, not for security.
fn token(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    format!("{:016x}-{}", hasher.finish(), bytes.len())
}

/// The listener addresses that must stay on loopback.
const LOOPBACK_KEYS: [(&str, &str); 6] = [
    ("rpc", "listen_addr"),
    ("rpc", "indexer_listen_addr"),
    ("rpc", "lightwalletd_listen_addr"),
    ("metrics", "endpoint_addr"),
    ("health", "listen_addr"),
    // The tracing filter endpoint (`filter-reload` builds) takes unauthenticated requests.
    ("tracing", "endpoint_addr"),
];

/// Checks an edited `zebrad.toml` before it is saved.
///
/// The text must parse, and the security- and supervision-relevant keys must
/// keep values the launcher supports: no top-level quoted keys with `.`, `[`
/// or `]` (which zebrad's `config` loader expands as nested paths), listeners on
/// loopback, RPC cookie auth on without static HTTP Basic credentials, text
/// logs on stdout (no `tracing.progress_bar`, `tracing.log_file`, or JSON
/// `tracing.log_format`), and `zcashd_compat` off. Everything else is left to
/// zebrad.
pub fn validate(text: &str) -> Result<(), ConfigEditError> {
    let doc: DocumentMut = text
        .parse()
        .map_err(|err: toml_edit::TomlError| ConfigEditError::InvalidToml(err.to_string()))?;
    reject_expression_keys(&doc)?;
    let forbidden = |section: &str, key: &str, reason: &str| ConfigEditError::Forbidden {
        key: format!("{section}.{key}"),
        reason: reason.to_string(),
    };

    for (section, key) in LOOPBACK_KEYS {
        let Some(item) = lookup(&doc, section, key) else {
            continue;
        };
        let loopback = item
            .as_str()
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .is_some_and(|addr| addr.ip().is_loopback());
        if !loopback {
            return Err(forbidden(
                section,
                key,
                "must be a loopback address such as \"127.0.0.1:8232\", so the node is not reachable from other machines",
            ));
        }
    }
    if let Some(item) = lookup(&doc, "rpc", "enable_cookie_auth")
        && item.as_bool() != Some(true)
    {
        return Err(forbidden(
            "rpc",
            "enable_cookie_auth",
            "must be true: the launcher authenticates to zebrad with the RPC cookie",
        ));
    }
    for key in ["rpc_user", "rpc_password", "rpc_password_file"] {
        if lookup(&doc, "rpc", key).is_some() {
            return Err(forbidden(
                "rpc",
                key,
                "must not be set: static RPC credentials disable the RPC cookie the launcher authenticates with",
            ));
        }
    }
    for key in ["progress_bar", "log_file"] {
        if lookup(&doc, "tracing", key).is_some() {
            return Err(forbidden(
                "tracing",
                key,
                "must not be set: it moves zebrad's logs away from the launcher",
            ));
        }
    }
    if let Some(item) = lookup(&doc, "tracing", "log_format")
        && item.as_str() != Some("text")
    {
        return Err(forbidden(
            "tracing",
            "log_format",
            "must be \"text\" (or omitted): the launcher reads zebrad's text log lines",
        ));
    }
    if let Some(item) = lookup(&doc, "zcashd_compat", "enabled")
        && item.as_bool() != Some(false)
    {
        return Err(forbidden(
            "zcashd_compat",
            "enabled",
            "is not supported by the launcher; remove it or set it to false",
        ));
    }
    Ok(())
}

/// Whether `key` holds characters zebrad's `config` crate parses as a path expression (`.`, `[`
/// or `]`): a quoted top-level TOML key such as `"rpc.listen_addr"` is a flat key to TOML, but
/// `config` splits it on `.` and merges it over `[rpc]`. `config` reads nested keys as written,
/// so `"NU6.1"` under `[network.testnet_parameters.activation_heights]` is an ordinary key.
fn is_expression_key(key: &str) -> bool {
    key.contains(['.', '[', ']'])
}

/// Refuses `doc` when a top-level TOML key contains `.`, `[` or `]`.
fn reject_expression_keys(doc: &DocumentMut) -> Result<(), ConfigEditError> {
    if let Some((key, _)) = doc.iter().find(|(key, _)| is_expression_key(key)) {
        return Err(ConfigEditError::Forbidden {
            key: key.to_string(),
            reason: "top-level quoted keys containing `.`, `[` or `]` are not allowed; write a `[section]` table instead".to_string(),
        });
    }
    Ok(())
}

/// Removes any top-level quoted key containing `.`, `[` or `]` from `doc`, returning whether
/// anything was removed.
fn strip_expression_keys(doc: &mut DocumentMut) -> bool {
    let bad: Vec<String> = doc
        .iter()
        .filter(|(key, _)| is_expression_key(key))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in &bad {
        doc.remove(key);
    }
    !bad.is_empty()
}

/// `section.key`, whether written as a `[section]` table, an inline table or a
/// dotted key.
fn lookup<'a>(doc: &'a DocumentMut, section: &str, key: &str) -> Option<&'a Item> {
    doc.as_table()
        .get(section)?
        .as_table_like()?
        .get(key)
        .filter(|item| !item.is_none())
}

/// A configuration change written to disk but not yet confirmed by a zebrad run.
///
/// Call [`PendingApply::commit`] once zebrad started with the new file,
/// [`PendingApply::rollback`] if it refused it, or [`PendingApply::abandon`]
/// if the launcher exits before zebrad loaded it. Dropping it does none of
/// these: the pending marker stays, so [`recover`] rolls back on the next
/// launch.
#[must_use = "a pending apply must be committed or rolled back"]
#[derive(Debug)]
pub struct PendingApply {
    paths: NodePaths,
}

impl PendingApply {
    /// Keeps the new file. The previous version stays as `zebrad.toml.bak`.
    pub fn commit(self) -> Result<(), ConfigError> {
        fsutil::remove_if_exists(&self.paths.pending_apply_marker())?;
        Ok(())
    }

    /// Restores the previous file from `zebrad.toml.bak`.
    pub fn rollback(self) -> Result<(), ConfigError> {
        restore_backup(&self.paths)
    }

    /// Restores the previous file as [`recover`] does at the next launch,
    /// keeping the new one as `zebrad.toml.abandoned` first: for a change the
    /// launcher's exit interrupted before zebrad loaded the new file, whose
    /// edit then has no other copy (the editor's window is closing).
    pub fn abandon(self) -> Result<Option<Recovered>, ConfigError> {
        recover(&self.paths)
    }
}

/// Starts saving `new_text` as `zebrad.toml`; see the module docs.
///
/// Fails with [`ConfigEditError::Conflict`] when the file no longer matches
/// `expected_token`, and with [`ConfigEditError::Forbidden`] or
/// [`ConfigEditError::InvalidToml`] when [`validate`] refuses the text. The
/// file is unchanged when an error is returned.
pub fn begin_apply(
    paths: &NodePaths,
    new_text: &str,
    expected_token: &str,
) -> Result<PendingApply, ConfigEditError> {
    let config = paths.zebrad_config();
    let current = fs::read(&config)?;
    if token(&current) != expected_token {
        return Err(ConfigEditError::Conflict);
    }
    validate(new_text)?;

    let marker = paths.pending_apply_marker();
    if marker.exists() {
        return Err(ConfigEditError::ApplyInProgress);
    }
    fsutil::write_copy_atomic(&paths.zebrad_config_backup(), &current, &config)?;
    fsutil::write_atomic(
        &marker,
        b"zebrad.toml is being replaced; zebrad.toml.bak is the previous version\n",
    )?;
    if let Err(err) = fsutil::write_atomic(&config, new_text.as_bytes()) {
        // The rename did not happen, so the old file is still in place.
        let _ = fsutil::remove_if_exists(&marker);
        return Err(err.into());
    }
    Ok(PendingApply {
        paths: paths.clone(),
    })
}

/// Like [`begin_apply`], but first sets the launcher-managed keys in
/// `new_text` to `keys`, so user edits to them are overridden
/// deterministically instead of being reverted silently by the next
/// [`ensure`]. Everything else in the text, including comments, is kept.
///
/// A managed section that is not a table (for example `rpc = 5`) is refused
/// with [`ConfigEditError::Forbidden`].
pub fn begin_apply_with_managed(
    paths: &NodePaths,
    new_text: &str,
    expected_token: &str,
    keys: &ManagedKeys,
) -> Result<PendingApply, ConfigEditError> {
    let mut doc: DocumentMut = new_text
        .parse()
        .map_err(|err: toml_edit::TomlError| ConfigEditError::InvalidToml(err.to_string()))?;
    reject_expression_keys(&doc)?;
    set_managed(&mut doc, keys).map_err(|err| match err {
        ConfigError::NotATable(section) => ConfigEditError::Forbidden {
            key: section,
            reason: "must be a table: the launcher manages keys in it".to_string(),
        },
        ConfigError::NonUtf8Path { key, path } => ConfigEditError::Forbidden {
            key,
            reason: format!("the launcher's path {path:?} is not valid UTF-8"),
        },
        ConfigError::Toml(err) => ConfigEditError::InvalidToml(err.to_string()),
        ConfigError::ApplyInProgress => ConfigEditError::ApplyInProgress,
        ConfigError::Io(err) => ConfigEditError::Io(err),
    })?;
    begin_apply(paths, &with_line_endings_of(new_text, &doc), expected_token)
}

/// Replaces `zebrad.toml` with a fresh minimal managed file (the one [`ensure`]
/// creates when there is none) and returns it with its token.
///
/// The current file, if any, is kept as `zebrad.toml.before-reset`
/// ([`NodePaths::zebrad_config_before_reset`]), so a reset can be undone by
/// hand; only the next reset replaces it, not the saves that put settings
/// back one at a time (they keep `zebrad.toml.bak`). The bytes are copied
/// unchanged, so an unparsable or non-UTF-8 file is kept as well. Refused
/// with [`ConfigError::ApplyInProgress`] while an apply is pending (its
/// marker exists), because a [`recover`] would put that apply's previous
/// file back over the reset one. The caller makes sure no zebrad is running
/// and no apply runs at the same time.
pub fn reset(paths: &NodePaths, keys: &ManagedKeys) -> Result<ConfigDocument, ConfigError> {
    if paths.pending_apply_marker().exists() {
        return Err(ConfigError::ApplyInProgress);
    }
    let text = render_minimal(keys)?;
    let config = paths.zebrad_config();
    fs::create_dir_all(paths.config_dir())?;
    match fs::read(&config) {
        Ok(current) => {
            fsutil::write_copy_atomic(&paths.zebrad_config_before_reset(), &current, &config)?
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    fsutil::write_atomic(&config, text.as_bytes())?;
    tracing::info!(kept = %paths.zebrad_config_before_reset().display(), "reset zebrad.toml to the managed defaults");
    // What `read` would return, from the text just written.
    Ok(ConfigDocument {
        token: token(text.as_bytes()),
        text,
        path: config.display().to_string(),
    })
}

/// What [`recover`] rolled back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    /// Where the configuration that was being applied when the launcher
    /// stopped is kept ([`NodePaths::zebrad_config_abandoned`]); `None` when
    /// there was no `zebrad.toml`.
    pub abandoned: Option<PathBuf>,
}

impl fmt::Display for Recovered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "a configuration change was interrupted by a launcher exit; restored the previous zebrad.toml",
        )?;
        match &self.abandoned {
            Some(path) => write!(f, " and kept the interrupted one as {}", path.display()),
            None => Ok(()),
        }
    }
}

/// Rolls back a configuration change interrupted by a launcher crash. Call it
/// at launcher start, before zebrad is started. The interrupted file is kept
/// as `zebrad.toml.abandoned` first: the edit has no other copy.
///
/// Returns `None` when no change was pending.
pub fn recover(paths: &NodePaths) -> Result<Option<Recovered>, ConfigError> {
    let marker = paths.pending_apply_marker();
    if !marker.exists() {
        return Ok(None);
    }
    let abandoned_bytes = match fs::read(paths.zebrad_config()) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if !paths.zebrad_config_backup().exists() {
        // The marker is written after the backup, so this only happens if the
        // backup was deleted by hand. There is nothing to restore.
        tracing::warn!("pending config marker without a backup; keeping zebrad.toml");
        fsutil::remove_if_exists(&marker)?;
        return Ok(None);
    }
    let abandoned = match abandoned_bytes {
        Some(bytes) => {
            let path = paths.zebrad_config_abandoned();
            fsutil::write_copy_atomic(&path, &bytes, &paths.zebrad_config())?;
            Some(path)
        }
        None => None,
    };
    restore_backup(paths)?;
    Ok(Some(Recovered { abandoned }))
}

/// [`recover`], for a caller that holds the node's config permit, so that no
/// change is in flight: a pending marker is then one an earlier change left
/// when its rollback or its commit failed, or one the recovery at launch
/// could not clear. Undoing that change now, as the next launch would, keeps
/// every later save and reset from being refused until then.
pub fn recover_leftover(paths: &NodePaths) -> Result<(), ConfigError> {
    if let Some(recovered) = recover(paths)? {
        tracing::warn!(
            abandoned = ?recovered.abandoned,
            "restored the zebrad.toml from before a configuration change that could not finish"
        );
    }
    Ok(())
}

fn restore_backup(paths: &NodePaths) -> Result<(), ConfigError> {
    fsutil::copy_atomic(&paths.zebrad_config_backup(), &paths.zebrad_config())?;
    fsutil::remove_if_exists(&paths.pending_apply_marker())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;

    const GENERATED: &str = include_str!("../tests/fixtures/zebrad-8.0.0-generate.toml");

    fn setup() -> (tempfile::TempDir, NodePaths, ManagedKeys) {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under("/launcher").launcher_node();
        let keys = ManagedKeys::defaults(Network::Mainnet, &paths, "/chain/state");
        // Render with fixed paths, then point the layout at the tempdir.
        let paths = Paths::under(dir.path()).launcher_node();
        (dir, paths, keys)
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("list")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn defaults_per_network() {
        let paths = Paths::under("/l").launcher_node();
        let main = ManagedKeys::defaults(Network::Mainnet, &paths, "/s");
        let test = ManagedKeys::defaults(Network::Testnet, &paths, "/s");
        assert_eq!(main.rpc_addr.to_string(), "127.0.0.1:8232");
        assert_eq!(test.rpc_addr.to_string(), "127.0.0.1:18232");
        assert_eq!(main.metrics_addr.to_string(), "127.0.0.1:9999");
        assert_eq!(main.health_addr.to_string(), "127.0.0.1:8080");
        assert_eq!(test.health_addr.to_string(), "127.0.0.1:18080");
        assert_eq!(main.cookie_dir, paths.rpc_cookie_dir());
    }

    #[test]
    fn ensure_creates_the_minimal_file() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let text = fs::read_to_string(paths.zebrad_config()).expect("read");
        let cookie_dir = Paths::under("/launcher").launcher_node().rpc_cookie_dir();
        let expected = format!(
            "{header}[network]
network = \"Mainnet\"

[rpc]
listen_addr = \"127.0.0.1:8232\"
enable_cookie_auth = true
cookie_dir = {cookie}

[metrics]
endpoint_addr = \"127.0.0.1:9999\"

[health]
listen_addr = \"127.0.0.1:8080\"
enforce_on_test_networks = true

[state]
cache_dir = \"/chain/state\"
",
            cookie = Value::from(cookie_dir.to_str().expect("utf-8")),
            header = header(&keys).expect("header"),
        );
        assert_eq!(text, expected);
        validate(&text).expect("the managed file passes validation");
        assert_eq!(files(paths.config_dir()), ["zebrad.toml"]);
    }

    /// R74: the header of a new file names the program it configures and every key the
    /// launcher keeps there, Zakura's own keys included, so a hand edit to one is not reverted
    /// without notice.
    #[test]
    fn the_header_names_the_program_and_its_managed_keys() {
        let (_dir, _paths, keys) = setup();
        let header = |keys: &ManagedKeys| {
            let text = render_minimal(keys).expect("render");
            let end = text.find("\n[").expect("a table");
            text[..end].replace("\n# ", " ")
        };
        let zebrad = header(&keys);
        assert!(zebrad.starts_with("# zebrad configuration"), "{zebrad}");
        let mut zakura_keys = keys.clone();
        crate::impls::of(launcher_types::NodeKind::Zakura).own_keys(
            &mut zakura_keys,
            Path::new("/node"),
            Some(8234),
            true,
        );
        let zakura = header(&zakura_keys);
        assert!(zakura.starts_with("# Zakura configuration"), "{zakura}");
        for (section, key, _) in zakura_keys.entries().expect("entries") {
            let name = format!("{section}.{key}");
            assert!(zakura.contains(&name), "{name} missing from:\n{zakura}");
            let zakura_only = keys
                .entries()
                .expect("entries")
                .iter()
                .all(|(s, k, _)| (*s, *k) != (section, key));
            assert_eq!(zebrad.contains(&name), !zakura_only, "{name} in:\n{zebrad}");
        }
    }

    /// R74: `zcashd_compat` is forced off: a file that turned it on outside the editor gets
    /// it turned off before the next spawn, and one that never set it gains no section.
    #[test]
    fn ensure_turns_zcashd_compat_off() {
        let (_dir, paths, keys) = setup();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        for on in [
            "[zcashd_compat]\nenabled = true\nmanage_zcashd = true\n",
            "zcashd_compat = { enabled = true }\n",
        ] {
            fs::write(paths.zebrad_config(), on).expect("edit");
            assert!(ensure(&paths, &keys).expect("ensure"), "{on}");
            let text = fs::read_to_string(paths.zebrad_config()).expect("read");
            validate(&text).expect("the file passes validation");
            assert!(!ensure(&paths, &keys).expect("ensure"), "already off");
        }
        fs::remove_file(paths.zebrad_config()).expect("remove");
        ensure(&paths, &keys).expect("ensure");
        let text = fs::read_to_string(paths.zebrad_config()).expect("read");
        assert!(!text.contains("zcashd_compat"), "{text}");
    }

    /// Zakura's own keys, one in a dotted section (`network.zakura`), are written, left alone
    /// once right, and put back after an edit, which keeps the user's key and comment beside
    /// them, whether the section is a table or dotted keys in `[network]`.
    #[test]
    fn zakuras_dotted_section_keys_round_trip_through_ensure() {
        let (_dir, paths, keys) = setup();
        let keys = ManagedKeys {
            identity_dir: Some("/node/identity".into()),
            quic_addr: Some("0.0.0.0:8234".parse().expect("an address")),
            storage_mode: Some("pruned"),
            ..keys
        };
        assert!(ensure(&paths, &keys).expect("ensure"), "written");
        let text = fs::read_to_string(paths.zebrad_config()).expect("read");
        for written in [
            "identity_dir = \"/node/identity\"",
            "[network.zakura]\nlisten_addr = \"0.0.0.0:8234\"",
            "storage_mode = \"pruned\"",
        ] {
            assert!(text.contains(written), "{written:?} missing from:\n{text}");
        }
        assert!(!ensure(&paths, &keys).expect("ensure"), "already right");

        let table = text.replace(
            "listen_addr = \"0.0.0.0:8234\"",
            "# mine\nlisten_addr = \"0.0.0.0:9\"\nbootstrap_peers = []",
        );
        let dotted = "[network]\nzakura.listen_addr = \"0.0.0.0:9\"\nzakura.bootstrap_peers = []\n";
        for edited in [table.as_str(), dotted] {
            fs::write(paths.zebrad_config(), edited).expect("edit");
            assert!(ensure(&paths, &keys).expect("ensure"), "{edited}");
            let text = fs::read_to_string(paths.zebrad_config()).expect("read");
            let doc: DocumentMut = text.parse().expect("TOML");
            let zakura = &doc["network"]["zakura"];
            assert_eq!(
                zakura["listen_addr"].as_str(),
                Some("0.0.0.0:8234"),
                "{text}"
            );
            assert!(zakura["bootstrap_peers"].is_array(), "{text}");
            assert_eq!(text.contains("# mine\n"), edited == table, "{text}");
        }
    }

    /// Zakura's storage mode follows the node's spec both ways: a node added unpruned gets
    /// `"archive"` written over a `"pruned"` an edit set, so its database is never pruned
    /// while its status says it is not; zebrad, which has no such key, gets none.
    #[test]
    fn zakuras_storage_mode_follows_the_spec_both_ways() {
        let (_dir, paths, keys) = setup();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let edited = "[state]\nstorage_mode = \"pruned\"\n";
        for (kind, prune, kept) in [
            (launcher_types::NodeKind::Zakura, false, "archive"),
            (launcher_types::NodeKind::Zakura, true, "pruned"),
            // zebrad's file keeps what the user wrote (zebrad itself refuses it).
            (launcher_types::NodeKind::Zebrad, false, "pruned"),
        ] {
            let mut keys = keys.clone();
            crate::impls::of(kind).own_keys(&mut keys, Path::new("/node"), None, prune);
            fs::write(paths.zebrad_config(), edited).expect("edit");
            ensure(&paths, &keys).expect("ensure");
            let text = fs::read_to_string(paths.zebrad_config()).expect("read");
            let doc: DocumentMut = text.parse().expect("TOML");
            let mode = doc["state"].get("storage_mode").and_then(|v| v.as_str());
            assert_eq!(mode, Some(kept), "{kind:?} {prune}");
        }
    }

    #[test]
    fn ensure_keeps_user_edits_and_comments() {
        let (_dir, paths, keys) = setup();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let user = "\
# My node.
[network]
network = \"Testnet\" # was testing
listen_addr = \"[::]:8233\"

[rpc]
# RPC for my wallet
listen_addr = \"127.0.0.1:1234\"
lightwalletd_listen_addr = \"127.0.0.1:9067\"

[mempool]
# keep it small
tx_cost_limit = 1000
";
        fs::write(paths.zebrad_config(), user).expect("write");
        ensure(&paths, &keys).expect("ensure");
        let text = fs::read_to_string(paths.zebrad_config()).expect("read");
        for kept in [
            "# My node.",
            "network = \"Mainnet\" # was testing",
            "listen_addr = \"[::]:8233\"",
            "# RPC for my wallet\nlisten_addr = \"127.0.0.1:8232\"",
            // A development build's light client server wrote it; Zeal leaves it (UNINSTALL.md).
            "lightwalletd_listen_addr = \"127.0.0.1:9067\"",
            "# keep it small\ntx_cost_limit = 1000",
            "enable_cookie_auth = true",
            "[metrics]\nendpoint_addr = \"127.0.0.1:9999\"",
            "[state]\ncache_dir = \"/chain/state\"",
        ] {
            assert!(text.contains(kept), "{kept:?} missing from:\n{text}");
        }
        assert!(!text.contains("Testnet"), "{text}");

        // A second ensure with the same keys does not touch the file.
        let before = read(&paths).expect("read").token;
        ensure(&paths, &keys).expect("ensure again");
        assert_eq!(read(&paths).expect("read").token, before);
    }

    #[test]
    fn the_p2p_port_is_written_only_when_zebrad_would_not_use_it_anyway() {
        let (_dir, paths, keys) = setup();
        // The default port: a file without the key keeps going without it.
        ensure(&paths, &keys).expect("ensure");
        let text = fs::read_to_string(paths.zebrad_config()).expect("read");
        assert!(!text.contains("listen_addr = \"[::]"), "{text}");
        assert_eq!(read_p2p_port(&paths, Network::Mainnet), MAINNET_P2P_PORT);

        // Another port is added to the [network] section, on every address.
        let moved = ManagedKeys {
            p2p_port: 28233,
            ..keys.clone()
        };
        ensure(&paths, &moved).expect("ensure");
        let text = fs::read_to_string(paths.zebrad_config()).expect("read");
        assert!(
            text.contains("[network]\nnetwork = \"Mainnet\"\nlisten_addr = \"[::]:28233\"\n"),
            "{text}"
        );
        assert_eq!(read_p2p_port(&paths, Network::Mainnet), 28233);
        // Once written, the same port leaves the file alone.
        let token = read(&paths).expect("read").token;
        ensure(&paths, &moved).expect("ensure again");
        assert_eq!(read(&paths).expect("read").token, token);
        // A missing file reads as the network's default.
        let other = Paths::under(_dir.path().join("elsewhere")).launcher_node();
        assert_eq!(read_p2p_port(&other, Network::Testnet), TESTNET_P2P_PORT);
    }

    #[test]
    fn the_peer_cache_is_the_nodes_own_or_left_as_written() {
        let (_dir, paths, keys) = setup();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        fs::write(
            paths.zebrad_config(),
            "[network]\nnetwork = \"Mainnet\"\ncache_dir = true # shared\n",
        )
        .expect("write");
        assert_eq!(read_peer_cache(&paths).expect("read"), PeerCacheKey::Shared);
        // Left as written while the node keeps its own value.
        ensure(&paths, &keys).expect("ensure");
        assert!(
            fs::read_to_string(paths.zebrad_config())
                .expect("read")
                .contains("cache_dir = true # shared")
        );
        // Set to the node's folder, keeping the comment; an edit cannot change it.
        let own = ManagedKeys {
            peer_cache_dir: Some(PathBuf::from("/nodes/zebrad-mainnet-2")),
            ..keys
        };
        ensure(&paths, &own).expect("ensure");
        let text = fs::read_to_string(paths.zebrad_config()).expect("read");
        assert!(
            text.contains("cache_dir = \"/nodes/zebrad-mainnet-2\" # shared"),
            "{text}"
        );
        assert_eq!(
            read_peer_cache(&paths).expect("read"),
            PeerCacheKey::Custom("/nodes/zebrad-mainnet-2".into())
        );
        let current = read(&paths).expect("read");
        let edited = current
            .text
            .replace("/nodes/zebrad-mainnet-2", "/elsewhere");
        begin_apply_with_managed(&paths, &edited, &current.token, &own)
            .expect("apply")
            .commit()
            .expect("commit");
        assert!(
            fs::read_to_string(paths.zebrad_config())
                .expect("read")
                .contains("cache_dir = \"/nodes/zebrad-mainnet-2\"")
        );
        // A new file has it in the network section.
        let minimal = render_minimal(&own).expect("render");
        let doc: DocumentMut = minimal.parse().expect("toml");
        assert_eq!(
            doc["network"]["cache_dir"].as_str(),
            Some("/nodes/zebrad-mainnet-2")
        );
        // What other files say.
        for (text, expected) in [
            ("[rpc]\n", PeerCacheKey::Shared),
            ("[network]\ncache_dir = false\n", PeerCacheKey::Off),
            (
                "[network]\ncache_dir = 5\n",
                PeerCacheKey::Custom("5".into()),
            ),
        ] {
            fs::write(paths.zebrad_config(), text).expect("write");
            assert_eq!(read_peer_cache(&paths).expect("read"), expected, "{text}");
        }
        fs::write(paths.zebrad_config(), "[network\n").expect("write");
        assert!(read_peer_cache(&paths).is_err());
        fs::remove_file(paths.zebrad_config()).expect("remove");
        assert_eq!(read_peer_cache(&paths).expect("read"), PeerCacheKey::Shared);
    }

    #[test]
    fn the_p2p_port_keeps_the_address_the_user_wrote() {
        let (_dir, paths, keys) = setup();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        for (written, port, expected) in [
            // The port already matches: nothing to change.
            ("0.0.0.0:8233", 8233, "0.0.0.0:8233"),
            ("[::1]:18233", 18233, "[::1]:18233"),
            // No port is the network's default port.
            ("127.0.0.1", 8233, "127.0.0.1"),
            ("localhost", 8233, "localhost"),
            // Another port replaces the written one; the address stays.
            ("0.0.0.0:8233", 28233, "0.0.0.0:28233"),
            ("127.0.0.1", 9233, "127.0.0.1:9233"),
            ("::", 9233, "[::]:9233"),
            ("[::1]", 9233, "[::1]:9233"),
            ("localhost:8233", 18234, "localhost:18234"),
        ] {
            fs::write(
                paths.zebrad_config(),
                format!("[network]\nlisten_addr = \"{written}\" # mine\n"),
            )
            .expect("write");
            let keys = ManagedKeys {
                p2p_port: port,
                ..keys.clone()
            };
            ensure(&paths, &keys).expect("ensure");
            let text = fs::read_to_string(paths.zebrad_config()).expect("read");
            assert!(
                text.contains(&format!("listen_addr = \"{expected}\" # mine")),
                "{written} with port {port}:\n{text}"
            );
            assert_eq!(read_p2p_port(&paths, Network::Mainnet), port, "{written}");
        }

        // An edit in the editor keeps its address and gets the node's port back.
        let keys = ManagedKeys {
            p2p_port: 28233,
            ..keys
        };
        ensure(&paths, &keys).expect("ensure");
        let current = read(&paths).expect("read");
        let edited = current.text.replace("localhost:28233", "localhost:9000");
        begin_apply_with_managed(&paths, &edited, &current.token, &keys)
            .expect("begin")
            .commit()
            .expect("commit");
        let text = read(&paths).expect("read").text;
        assert!(text.contains("listen_addr = \"localhost:28233\""), "{text}");
    }

    #[test]
    fn ensure_refuses_a_non_table_section() {
        let (_dir, paths, keys) = setup();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        fs::write(paths.zebrad_config(), "rpc = 5\n").expect("write");
        assert!(matches!(
            ensure(&paths, &keys),
            Err(ConfigError::NotATable(s)) if s == "rpc"
        ));
    }

    #[test]
    fn validate_accepts_the_generated_reference() {
        validate(GENERATED).expect("zebrad generate output is valid");
        validate("").expect("an empty file is valid");
        validate(
            "[rpc]\nlisten_addr = \"[::1]:8232\"\nindexer_listen_addr = \"127.0.0.1:8230\"\nlightwalletd_listen_addr = \"127.0.0.1:9067\"\n[health]\nlisten_addr = \"127.0.0.1:8080\"\n",
        )
        .expect("loopback addresses are valid");
        validate("zcashd_compat = { enabled = false }\n").expect("compat off is valid");
        validate("[tracing]\nlog_format = \"text\"\n").expect("text log_format is valid");
        // zebrad 8.0.0's emergency freeze heights, a table zebrad itself checks.
        validate("[consensus.shielded_pool_freeze_heights]\norchard = 3700000\n")
            .expect("freeze heights are valid");
    }

    #[test]
    fn quoted_dotted_or_bracketed_keys_are_rejected_and_stripped_by_ensure() {
        for (text, expected_key) in [
            (
                "\"rpc.lightwalletd_listen_addr\" = \"0.0.0.0:9067\"\n",
                "rpc.lightwalletd_listen_addr",
            ),
            (
                "\"rpc.listen_addr\" = \"0.0.0.0:8232\"\n",
                "rpc.listen_addr",
            ),
            (
                "[mempool]\ntx_cost_limit = 500\n[\"network.zakura\"]\nlisten_addr = \"0.0.0.0:9999\"\n",
                "network.zakura",
            ),
            ("\"metrics[0]\" = \"0.0.0.0:9999\"\n", "metrics[0]"),
        ] {
            match validate(text) {
                Err(ConfigEditError::Forbidden { key, reason }) => {
                    assert_eq!(key, expected_key, "{text}");
                    assert!(reason.contains("quoted keys"), "{reason}");
                }
                other => panic!("{text:?} gave {other:?}"),
            }
        }

        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let original = read(&paths).expect("read");
        assert!(matches!(
            begin_apply_with_managed(
                &paths,
                "\"rpc.listen_addr\" = \"0.0.0.0:8232\"\n",
                &original.token,
                &keys,
            ),
            Err(ConfigEditError::Forbidden { key, .. }) if key == "rpc.listen_addr"
        ));

        // Hand-edited quoted keys on disk are removed before zebrad starts.
        fs::write(
            paths.zebrad_config(),
            "\"rpc.listen_addr\" = \"0.0.0.0:8232\"\n\"rpc.enable_cookie_auth\" = false\n[mempool]\ntx_cost_limit = 500\n",
        )
        .expect("write");
        assert!(ensure(&paths, &keys).expect("ensure strips quoted dotted keys"));
        let cleaned = fs::read_to_string(paths.zebrad_config()).expect("read");
        assert!(!cleaned.contains("\"rpc."), "{cleaned}");
        assert!(!cleaned.contains("0.0.0.0:8232"), "{cleaned}");
        assert!(cleaned.contains("tx_cost_limit = 500"), "{cleaned}");
        validate(&cleaned).expect("cleaned file validates");
    }

    #[test]
    fn nested_quoted_keys_with_dots_or_brackets_are_kept_and_accepted() {
        // zebrad's `config` loader reads a nested key as written, and a custom testnet's
        // activation heights need `"NU6.1"`, `"NU6.2"` and `"NU6.3"`.
        const NU6_1: &str =
            "\n[network.testnet_parameters.activation_heights]\n\"NU6.1\" = 2_000_001\n";

        // A file with the key keeps it at every launch and spawn.
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let minimal = read(&paths).expect("read");
        fs::write(paths.zebrad_config(), format!("{}{NU6_1}", minimal.text)).expect("write");
        let changed = ensure(&paths, &keys).expect("ensure");
        let kept = read(&paths).expect("read");
        assert!(kept.text.contains("\"NU6.1\" = 2_000_001"), "{}", kept.text);
        assert!(
            !changed,
            "no managed key changed, so the file is not rewritten"
        );

        // The editor saves it.
        let edited = kept.text.replace("2_000_001", "2_000_002");
        begin_apply_with_managed(&paths, &edited, &kept.token, &keys)
            .expect("the editor saves a nested quoted key")
            .commit()
            .expect("commit");
        let saved = read(&paths).expect("read");
        assert!(
            saved.text.contains("\"NU6.1\" = 2_000_002"),
            "{}",
            saved.text
        );

        for text in [
            NU6_1,
            "network = { testnet_parameters = { activation_heights = { \"NU6.2\" = 1 } } }\n",
            "[network]\n\"zakura.listen_addr\" = \"0.0.0.0:9999\"\n",
            "[rpc]\n\"listen_addr[0]\" = \"0.0.0.0:8232\"\n",
            "rpc = { \"enable_cookie_auth.x\" = false }\n",
        ] {
            if let Err(err) = validate(text) {
                panic!("{text:?} gave {err}");
            }
        }
    }

    #[test]
    fn validate_rejects_forbidden_values() {
        for (text, key) in [
            ("[rpc]\nlisten_addr = \"0.0.0.0:8232\"\n", "rpc.listen_addr"),
            ("rpc.listen_addr = \"[::]:8232\"\n", "rpc.listen_addr"),
            (
                "[rpc]\nlisten_addr = \"localhost:8232\"\n",
                "rpc.listen_addr",
            ),
            ("[rpc]\nlisten_addr = 8232\n", "rpc.listen_addr"),
            (
                "[rpc]\nindexer_listen_addr = \"0.0.0.0:8230\"\n",
                "rpc.indexer_listen_addr",
            ),
            (
                "[rpc]\nlightwalletd_listen_addr = \"[::]:9067\"\n",
                "rpc.lightwalletd_listen_addr",
            ),
            (
                "[metrics]\nendpoint_addr = \"192.168.1.2:9999\"\n",
                "metrics.endpoint_addr",
            ),
            (
                "health = { listen_addr = \"0.0.0.0:8080\" }\n",
                "health.listen_addr",
            ),
            (
                "[tracing]\nendpoint_addr = \"0.0.0.0:3000\"\n",
                "tracing.endpoint_addr",
            ),
            (
                "[rpc]\nenable_cookie_auth = false\n",
                "rpc.enable_cookie_auth",
            ),
            (
                "[tracing]\nprogress_bar = \"summary\"\n",
                "tracing.progress_bar",
            ),
            ("[tracing]\nlog_file = \"/tmp/z.log\"\n", "tracing.log_file"),
            ("[tracing]\nlog_format = \"json\"\n", "tracing.log_format"),
            ("[rpc]\nrpc_user = \"alice\"\n", "rpc.rpc_user"),
            ("[rpc]\nrpc_password = \"secret\"\n", "rpc.rpc_password"),
            (
                "[rpc]\nrpc_password_file = \"/tmp/pw\"\n",
                "rpc.rpc_password_file",
            ),
            ("[zcashd_compat]\nenabled = true\n", "zcashd_compat.enabled"),
        ] {
            match validate(text) {
                Err(ConfigEditError::Forbidden { key: got, reason }) => {
                    assert_eq!(got, key, "{text}");
                    assert!(!reason.is_empty());
                }
                other => panic!("{text:?} gave {other:?}"),
            }
        }
        assert!(matches!(
            validate("[rpc\n"),
            Err(ConfigEditError::InvalidToml(_))
        ));
    }

    #[test]
    fn apply_commit_keeps_the_new_file_and_a_backup() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let original = read(&paths).expect("read");
        let new_text = format!("{}\n[mempool]\ntx_cost_limit = 1000\n", original.text);

        let pending = begin_apply(&paths, &new_text, &original.token).expect("begin");
        assert!(paths.pending_apply_marker().exists());
        assert_eq!(read(&paths).expect("read").text, new_text);
        pending.commit().expect("commit");

        assert!(!paths.pending_apply_marker().exists());
        assert_eq!(read(&paths).expect("read").text, new_text);
        assert_eq!(
            fs::read_to_string(paths.zebrad_config_backup()).expect("backup"),
            original.text
        );
        assert_eq!(recover(&paths).expect("recover"), None);
        assert_eq!(
            files(paths.config_dir()),
            ["zebrad.toml", "zebrad.toml.bak"]
        );
    }

    #[test]
    fn apply_rollback_restores_the_previous_file() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let original = read(&paths).expect("read");
        let pending =
            begin_apply(&paths, "[mempool]\ntx_cost_limit = 1\n", &original.token).expect("begin");
        pending.rollback().expect("rollback");
        assert_eq!(read(&paths).expect("read"), original);
        assert!(!paths.pending_apply_marker().exists());
        assert_eq!(
            files(paths.config_dir()),
            ["zebrad.toml", "zebrad.toml.bak"]
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_non_utf8_managed_path_is_refused_by_key() {
        use std::os::unix::ffi::OsStrExt;

        let (_dir, paths, mut keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let original = read(&paths).expect("read");
        keys.state_dir = PathBuf::from(std::ffi::OsStr::from_bytes(b"/chain/\xff"));

        let err = begin_apply_with_managed(&paths, &original.text, &original.token, &keys)
            .expect_err("a non-UTF-8 path cannot be written to TOML");
        assert!(
            matches!(
                &err,
                ConfigEditError::Forbidden { key, reason }
                    if key == "state.cache_dir" && reason.contains("UTF-8")
            ),
            "{err:?}"
        );
        assert!(matches!(
            ensure(&paths, &keys),
            Err(ConfigError::NonUtf8Path { key, .. }) if key == "state.cache_dir"
        ));
        // Nothing was written by either.
        assert_eq!(read(&paths).expect("read"), original);
        assert_eq!(files(paths.config_dir()), ["zebrad.toml"]);
    }

    #[test]
    fn apply_with_managed_overrides_edits_to_managed_keys() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let original = read(&paths).expect("read");
        let edited = "\
# my edit
[network]
network = \"Testnet\" # switched
[rpc]
listen_addr = \"127.0.0.1:1234\"
cookie_dir = \"/elsewhere\"
[state]
cache_dir = \"/other/state\"
[health]
listen_addr = \"127.0.0.1:1235\"
enforce_on_test_networks = false
[mempool]
tx_cost_limit = 1000
";
        let pending =
            begin_apply_with_managed(&paths, edited, &original.token, &keys).expect("begin");
        pending.commit().expect("commit");
        let text = read(&paths).expect("read").text;
        for kept in [
            "# my edit",
            "network = \"Mainnet\" # switched",
            "listen_addr = \"127.0.0.1:8232\"",
            "enable_cookie_auth = true",
            "cache_dir = \"/chain/state\"",
            "endpoint_addr = \"127.0.0.1:9999\"",
            "listen_addr = \"127.0.0.1:8080\"",
            "enforce_on_test_networks = true",
            "tx_cost_limit = 1000",
        ] {
            assert!(text.contains(kept), "{kept:?} missing from:\n{text}");
        }
        for gone in ["Testnet", "1234", "1235", "/elsewhere", "/other/state"] {
            assert!(!text.contains(gone), "{gone:?} kept in:\n{text}");
        }
        // The result is what ensure would produce: it has nothing to change.
        let token = read(&paths).expect("read").token;
        ensure(&paths, &keys).expect("ensure");
        assert_eq!(read(&paths).expect("read").token, token);

        // Forbidden values outside the managed keys are still refused, and a
        // managed section that is not a table is refused too.
        let current = read(&paths).expect("read");
        assert!(matches!(
            begin_apply_with_managed(
                &paths,
                "[rpc]\nindexer_listen_addr = \"0.0.0.0:1\"\n",
                &current.token,
                &keys
            ),
            Err(ConfigEditError::Forbidden { key, .. }) if key == "rpc.indexer_listen_addr"
        ));
        assert!(matches!(
            begin_apply_with_managed(&paths, "rpc = 5\n", &current.token, &keys),
            Err(ConfigEditError::Forbidden { key, .. }) if key == "rpc"
        ));
        assert!(matches!(
            begin_apply_with_managed(&paths, "[rpc\n", &current.token, &keys),
            Err(ConfigEditError::InvalidToml(_))
        ));
        assert_eq!(read(&paths).expect("read"), current);
    }

    /// A file saved from a Windows editor ends its lines with CRLF. Rewritten by toml_edit, it
    /// came back with LF after keys and headers and CRLF in comments and blank lines, and the
    /// config editor, which writes every line of such a file with CRLF, never matched it.
    #[test]
    fn a_crlf_file_keeps_crlf_line_endings() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let crlf = |text: &str| text.replace("\r\n", "\n").replace('\n', "\r\n");
        let all_crlf = |text: &str| !text.replace("\r\n", "").contains('\n');
        let managed = fs::read_to_string(paths.zebrad_config()).expect("read");

        // A managed key ensure sets again.
        let user = crlf(&format!(
            "{}\n# mine\n[mempool]\ntx_cost_limit = 1000\n",
            managed.replace("127.0.0.1:9999", "127.0.0.1:1")
        ));
        fs::write(paths.zebrad_config(), &user).expect("write");
        assert!(ensure(&paths, &keys).expect("ensure"));
        let ensured = read(&paths).expect("read");
        assert!(all_crlf(&ensured.text), "{:?}", ensured.text);
        assert_eq!(ensured.text, user.replace("127.0.0.1:1", "127.0.0.1:9999"));

        // A save of the draft the config editor makes of it.
        let edited = ensured.text.replace("1000", "2000");
        begin_apply_with_managed(&paths, &edited, &ensured.token, &keys)
            .expect("begin")
            .commit()
            .expect("commit");
        assert_eq!(read(&paths).expect("read").text, edited);

        // An LF file stays LF.
        let lf = edited.replace("\r\n", "\n");
        let current = read(&paths).expect("read");
        begin_apply_with_managed(&paths, &lf, &current.token, &keys)
            .expect("begin")
            .commit()
            .expect("commit");
        assert_eq!(read(&paths).expect("read").text, lf);
    }

    /// A `zebrad.toml` kept in a dotfiles folder and linked into place stays linked: a save
    /// from the config editor and an `ensure` that sets a managed key again write the linked file.
    #[cfg(unix)]
    #[test]
    fn saves_write_through_a_linked_zebrad_toml() {
        let (dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let target = dir.path().join("dotfiles-zebrad.toml");
        fs::rename(paths.zebrad_config(), &target).expect("move the file");
        std::os::unix::fs::symlink(&target, paths.zebrad_config()).expect("symlink");
        let is_link = || {
            fs::symlink_metadata(paths.zebrad_config())
                .expect("lstat")
                .is_symlink()
        };

        let current = read(&paths).expect("read");
        let edited = format!("{}\n[mempool]\ntx_cost_limit = 1000\n", current.text);
        begin_apply_with_managed(&paths, &edited, &current.token, &keys)
            .expect("begin")
            .commit()
            .expect("commit");
        assert!(is_link());
        assert_eq!(fs::read_to_string(&target).expect("read"), edited);

        fs::write(&target, edited.replace("127.0.0.1:9999", "127.0.0.1:1")).expect("write");
        assert!(ensure(&paths, &keys).expect("ensure"));
        assert!(is_link());
        assert_eq!(fs::read_to_string(&target).expect("read"), edited);
    }

    /// A `zakura.toml` the user made owner-only, for the identity key it holds inline, stays
    /// so through a save, an `ensure` that sets a managed key again, a rollback at launch and
    /// a reset, and the `.bak`, `.abandoned` and `.before-reset` copies of it are owner-only too.
    #[cfg(unix)]
    #[test]
    fn an_owner_only_config_and_its_copies_stay_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, paths, keys) = setup();
        let paths = paths.with_config_file("zakura.toml");
        ensure(&paths, &keys).expect("ensure");
        let config = paths.zebrad_config();
        let text = fs::read_to_string(&config).expect("read").replace(
            "[network]\n",
            "[network]\nzakura_node_secret_key = \"0123456789abcdef\"\n",
        );
        fs::write(&config, &text).expect("write");
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).expect("chmod");
        let assert_owner_only = |files: &[PathBuf]| {
            for file in files {
                let mode = fs::metadata(file).expect("stat").permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{} is {mode:o}", file.display());
            }
        };

        let current = read(&paths).expect("read");
        begin_apply(&paths, &format!("{}# edit\n", current.text), &current.token)
            .expect("begin")
            .commit()
            .expect("commit");
        assert_owner_only(&[config.clone(), paths.zebrad_config_backup()]);

        fs::write(&config, text.replace("127.0.0.1:9999", "127.0.0.1:1")).expect("write");
        assert!(ensure(&paths, &keys).expect("ensure"));
        assert_owner_only(std::slice::from_ref(&config));

        let current = read(&paths).expect("read");
        // A launcher exit mid-apply: the pending apply is never resolved.
        drop(
            begin_apply(&paths, &format!("{}# lost\n", current.text), &current.token)
                .expect("begin"),
        );
        assert!(recover(&paths).expect("recover").is_some());
        assert_owner_only(&[config.clone(), paths.zebrad_config_abandoned()]);

        reset(&paths, &keys).expect("reset");
        assert_owner_only(&[config, paths.zebrad_config_before_reset()]);
    }

    #[test]
    fn recover_rolls_back_an_interrupted_apply() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let original = read(&paths).expect("read");
        let new_text = "[mempool]\ntx_cost_limit = 1\n";
        // Simulate a launcher crash: the pending apply is never resolved.
        drop(begin_apply(&paths, new_text, &original.token).expect("begin"));

        let recovered = recover(&paths).expect("recover").expect("rolled back");
        assert_eq!(
            recovered,
            Recovered {
                abandoned: Some(paths.zebrad_config_abandoned())
            }
        );
        // The launcher log names where it is.
        let kept = paths.zebrad_config_abandoned().display().to_string();
        assert!(recovered.to_string().ends_with(&kept), "{recovered}");
        assert_eq!(read(&paths).expect("read"), original);
        // The edit the launcher exit interrupted is kept next to the restored file.
        assert_eq!(
            fs::read_to_string(paths.config_dir().join("zebrad.toml.abandoned"))
                .expect("the abandoned file is kept"),
            new_text
        );
        assert_eq!(recover(&paths).expect("second recover"), None);
    }

    #[test]
    fn reset_writes_the_minimal_file_and_keeps_a_backup() {
        let (_dir, paths, keys) = setup();
        fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let user = "# mine\n[network]\nnetwork = \"Testnet\"\n[mempool]\ntx_cost_limit = 1\n";
        fs::write(paths.zebrad_config(), user).expect("write");

        let doc = reset(&paths, &keys).expect("reset");
        let minimal = render_minimal(&keys).expect("render");
        assert_eq!(doc.text, minimal);
        assert_eq!(doc, read(&paths).expect("read"));
        assert_eq!(doc.path, paths.zebrad_config().display().to_string());
        assert_eq!(
            fs::read_to_string(paths.zebrad_config_before_reset()).expect("kept"),
            user
        );
        assert_eq!(
            files(paths.config_dir()),
            ["zebrad.toml", "zebrad.toml.before-reset"]
        );
        // The result is what ensure keeps.
        ensure(&paths, &keys).expect("ensure");
        assert_eq!(read(&paths).expect("read").token, doc.token);
    }

    /// After a reset, the user puts settings back one at a time from the file the reset
    /// replaced, saving after each: a save must not replace the reset's copy of that file.
    #[test]
    fn a_save_after_a_reset_keeps_the_file_from_before_the_reset() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let custom = format!(
            "{}\n# my settings\n[mempool]\ntx_cost_limit = 1\n",
            read(&paths).expect("read").text
        );
        fs::write(paths.zebrad_config(), &custom).expect("customize");
        let minimal = reset(&paths, &keys).expect("reset");

        let one_back = format!("{}\n[mempool]\ntx_cost_limit = 1\n", minimal.text);
        begin_apply(&paths, &one_back, &minimal.token)
            .expect("begin")
            .commit()
            .expect("commit");
        let kept: Vec<String> = files(paths.config_dir())
            .into_iter()
            .filter(|name| {
                fs::read_to_string(paths.config_dir().join(name))
                    .ok()
                    .as_ref()
                    == Some(&custom)
            })
            .collect();
        assert_eq!(kept, ["zebrad.toml.before-reset"]);
        // The rollback slot holds the file the save replaced.
        assert_eq!(
            fs::read_to_string(paths.zebrad_config_backup()).expect("backup"),
            minimal.text
        );
    }

    #[test]
    fn reset_backs_up_an_unparsable_file_and_creates_a_missing_one() {
        let (_dir, paths, keys) = setup();
        // No file yet: nothing to back up.
        let doc = reset(&paths, &keys).expect("reset");
        assert_eq!(doc.text, render_minimal(&keys).expect("render"));
        assert_eq!(files(paths.config_dir()), ["zebrad.toml"]);

        // A broken, non-UTF-8 file is kept byte for byte.
        let broken = b"[rpc\n\xff\xfe".to_vec();
        fs::write(paths.zebrad_config(), &broken).expect("write");
        reset(&paths, &keys).expect("reset broken");
        assert_eq!(
            fs::read(paths.zebrad_config_before_reset()).expect("kept"),
            broken
        );
        validate(&read(&paths).expect("read").text).expect("valid");
    }

    #[test]
    fn reset_is_refused_while_an_apply_is_pending() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let original = read(&paths).expect("read");
        let pending =
            begin_apply(&paths, "[mempool]\ntx_cost_limit = 1\n", &original.token).expect("begin");
        let applied = read(&paths).expect("read");
        assert!(matches!(
            reset(&paths, &keys),
            Err(ConfigError::ApplyInProgress)
        ));
        // Neither the file nor the backup the rollback needs changed.
        assert_eq!(read(&paths).expect("read"), applied);
        pending.rollback().expect("rollback");
        assert_eq!(read(&paths).expect("read"), original);
    }

    #[test]
    fn apply_detects_conflicts_and_invalid_text() {
        let (_dir, paths, keys) = setup();
        ensure(&paths, &keys).expect("ensure");
        let stale = read(&paths).expect("read");
        fs::write(
            paths.zebrad_config(),
            format!("{}# edited elsewhere\n", stale.text),
        )
        .expect("external edit");
        let edited = read(&paths).expect("read");

        assert!(matches!(
            begin_apply(&paths, "", &stale.token),
            Err(ConfigEditError::Conflict)
        ));
        assert!(matches!(
            begin_apply(&paths, "[rpc]\nenable_cookie_auth = false\n", &edited.token),
            Err(ConfigEditError::Forbidden { .. })
        ));
        // Nothing was written by the refused attempts.
        assert_eq!(read(&paths).expect("read"), edited);
        assert_eq!(files(paths.config_dir()), ["zebrad.toml"]);

        // A second apply while one is pending is refused.
        let pending = begin_apply(&paths, "", &edited.token).expect("begin");
        let current = read(&paths).expect("read");
        assert!(matches!(
            begin_apply(&paths, "", &current.token),
            Err(ConfigEditError::ApplyInProgress)
        ));
        pending.commit().expect("commit");
    }
}
