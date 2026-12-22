//! `headless.toml` (docs/HEADLESS.md): read up to [`MAX_BYTES`], every key known, and checked
//! whole before anything starts, so a mistake exits 2 and changes nothing.

use std::{
    collections::{BTreeMap, HashMap},
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use launcher_core::{
    alerts::{notifier::UrlOverride, status::url_hash},
    follow::FollowConfig,
    impls,
    nodes::{self, NodeLayout, NodeSpec, PeerCache},
    releases, settings, supervisor,
    zeal::{BUNDLED_REFUSED, Headless, NETWORKS},
};
use launcher_types::{
    Baselines, DEFAULT_STOP_GRACE_SECS, MAX_NODES, Network, NodeId, NodeKind, NodePort,
    NodeProgram, PerfSettings, PortRole,
    alerts::{AlertSettings, WebhookFormat},
    status::Mode,
};
use serde::{Deserialize, de::IgnoredAny};

use crate::web::auth::TokenHash;

/// The largest config file read.
const MAX_BYTES: u64 = 1024 * 1024;
/// The longest `name`, in characters.
const MAX_NAME: usize = 64;
/// The most releases of a kind `[releases] keep` offers.
const MAX_KEEP: usize = 10;
/// The free space a new followed node needs by default, in GB: a zebrad archive takes about
/// 300, a pruned Zakura less than 40.
const MIN_FREE_GB: [(NodeKind, u64); 2] = [(NodeKind::Zebrad, 350), (NodeKind::Zakura, 40)];
/// The largest `follow_min_free_gb`: a petabyte.
const MAX_FREE_GB: u64 = 1_000_000;
/// The stop's time past the nodes' own: the history's flush and the outbox's drain, 10 s each,
/// and a margin.
const STOP_MARGIN: Duration = Duration::from_secs(30);
/// The website's writes in flight, which end before the nodes stop: up to 10 s.
const WEB_DRAIN: Duration = Duration::from_secs(10);
/// Where the website listens by default.
const LISTEN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9901);
/// The warnings `check` prints and a start logs ([`Config::warnings`]).
const LOOSE: &str = "the config or its folder can be written by group or others, who could \
                     then name the programs Zeal runs and make themselves admin: chmod go-w";
const PUBLIC: &str = "web: plain HTTP between the proxy and Zeal: let only the proxy's address \
                      reach [web] listen in the firewall";
const SHARED: &str = "web: [web] listen is launcher.json's status_addr too: change one";
const OFF: &str = "web: off until admin_token is set: run `zeal-headless token admin`";
const BAD_HASH: &str = "[web] admin_token and viewer_token must be \"sha256:\" and 64 lowercase \
                        hex digits, as `zeal-headless token` prints them";
/// The URLs are secrets: the error does not name them.
const BAD_URL: &str = "webhook and heartbeat URLs must be http:// or https:// URLs with a host, \
                       of at most 2 KiB, without spaces";

/// The file as written. Every table refuses a key it does not know.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    data_dir: Option<PathBuf>,
    name: Option<String>,
    status_addr: Option<String>,
    revive: Option<bool>,
    alerts: Option<Alerts>,
    releases: Option<Releases>,
    perf: Option<Perf>,
    map: Option<Map>,
    #[serde(default)]
    web: WebTable,
    #[serde(default)]
    node: Vec<Node>,
}

/// `[web]`: a token left out or `""` is not set.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct WebTable {
    listen: Option<String>,
    admin_token: String,
    viewer_token: String,
}

/// `[map]` (docs/MAP.md).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Map {
    crawl: Option<bool>,
    #[serde(default)]
    geoip: bool,
}

/// `[perf]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Perf {
    enabled: Option<bool>,
    #[serde(default)]
    baseline: Baseline,
}

/// `baseline = { mainnet = "zebrad-v8-0-0" }`, each optional.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    mainnet: Option<NodeId>,
    testnet: Option<NodeId>,
}

/// `[alerts]`: a key left out takes headless's default ([`AlertSettings::for_mode`]).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Alerts {
    #[serde(default)]
    webhook_url: String,
    #[serde(default)]
    webhook_format: WebhookFormat,
    #[serde(default)]
    heartbeat_url: String,
    digest: Option<bool>,
    unreachable: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Releases {
    keep: Option<usize>,
    follow: Vec<NodeKind>,
    follow_network: Network,
    follow_prune: Option<bool>,
    follow_min_free_gb: HashMap<NodeKind, u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    id: NodeId,
    kind: NodeKind,
    program: Program,
    network: Network,
    /// `{ p2p = 28233, rpc = 28232, metrics = 19999, health = 18080 }`, each optional.
    #[serde(default)]
    ports: HashMap<PortRole, u16>,
    #[serde(default)]
    prune: bool,
}

/// `{ release = "v8.0.0" }` or `{ file = "/opt/zebrad" }`; `bundled` is read only to refuse it.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Program {
    Release(String),
    File(String),
    Bundled(IgnoredAny),
}

/// The config, checked, with the environment's overrides.
pub struct Config {
    pub path: PathBuf,
    pub data_dir: PathBuf,
    /// Keep DB-IP's GeoIP table current: fetch it when absent and each month.
    pub geoip: bool,
    pub web: Web,
    pub zeal: Headless,
}

/// `[web]`, checked: `listen` is `None` for `""`, and the website is off without `admin`.
pub struct Web {
    pub listen: Option<SocketAddr>,
    pub admin: Option<TokenHash>,
    pub viewer: Option<TokenHash>,
}

impl Web {
    /// Where the website listens: `listen`, once an admin token is set. It binds at the start
    /// only, so a reload that changes this waits for a restart.
    pub fn serves(&self) -> Option<SocketAddr> {
        self.listen.filter(|_| self.admin.is_some())
    }
}

/// Reads and checks the config at `path`; the error names the file.
pub fn load(path: &Path) -> Result<Config, String> {
    let at = |err: String| format!("{}: {err}", path.display());
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_string(&mut text))
        .map_err(|err| at(err.to_string()))?;
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_BYTES {
        return Err(at(format!("larger than {MAX_BYTES} bytes")));
    }
    let file: File = toml::from_str(&text).map_err(|err| at(toml_error(&text, &err)))?;
    check(path, file).map_err(at)
}

/// `err` with its line and column, but not toml's excerpt of that line, which may hold a URL:
/// `line 5, column 1: unknown field ...`. A URL in the message itself, such as a string given
/// where a boolean goes, shows as `<url>`.
/// Whether listeners at `a` and `b` would refuse each other: the same port, on the same address
/// or with either on every address (Linux refuses a wildcard beside a specific address).
pub fn clash(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port() && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
}

fn toml_error(text: &str, err: &toml::de::Error) -> String {
    let message = hide_urls(err.message().trim_end());
    let Some(span) = err.span() else {
        return message;
    };
    let before = &text.as_bytes()[..span.start.min(text.len())];
    let line = before.iter().filter(|&&byte| byte == b'\n').count();
    let start = before
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |at| at + 1);
    let column = String::from_utf8_lossy(&before[start..]).chars().count();
    let (line, column) = (line.saturating_add(1), column.saturating_add(1));
    format!("line {line}, column {column}: {message}")
}

/// `text` with each `scheme://...` up to a space or a quote replaced by `<url>`.
fn hide_urls(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find("://") {
        let scheme = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
        out.push_str(rest[..at].trim_end_matches(scheme));
        out.push_str("<url>");
        let tail = &rest[at + 3..];
        let end = |c: char| c.is_whitespace() || "\"'`".contains(c);
        rest = &tail[tail.find(end).unwrap_or(tail.len())..];
    }
    out.push_str(rest);
    out
}

/// A variable of the environment that is set and not empty.
fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn check(path: &Path, file: File) -> Result<Config, String> {
    let data_dir = match (file.data_dir, env("STATE_DIRECTORY")) {
        (Some(dir), _) => dir,
        // systemd lists one folder per StateDirectory entry, separated by colons.
        (None, Some(dirs)) => PathBuf::from(dirs.split(':').next().unwrap_or_default()),
        (None, None) => dirs::data_dir()
            .ok_or("no data_dir, $STATE_DIRECTORY or $XDG_DATA_HOME")?
            .join("zeal-headless"),
    };
    if !data_dir.is_absolute() {
        return Err("data_dir must be an absolute path".into());
    }
    let name = file.name.unwrap_or_else(hostname);
    let count = name.chars().count();
    if count == 0 || count > MAX_NAME || name.chars().any(char::is_control) {
        return Err(format!(
            "name must be 1 to {MAX_NAME} characters, none a control"
        ));
    }
    let status_addr = file.status_addr.map(|addr| match addr.as_str() {
        "" => Ok(None),
        addr => addr.parse().map(Some).map_err(|_| {
            format!("status_addr {addr:?} is not an address and port, such as 127.0.0.1:9900")
        }),
    });
    let status_addr = status_addr.transpose()?;
    let listen = match file.web.listen.as_deref() {
        None => Some(LISTEN),
        Some("") => None,
        Some(addr) => Some(addr.parse().map_err(|_| {
            format!("[web] listen {addr:?} is not an address and port, such as {LISTEN}")
        })?),
    };
    if let (Some(listen), Some(Some(status))) = (listen, status_addr)
        && clash(listen, status)
    {
        return Err("[web] listen must differ from status_addr".into());
    }
    // A mistake never shows the text given for a token.
    let hash = |text: &str| (!text.is_empty()).then(|| TokenHash::parse(text).ok_or(BAD_HASH));
    let admin = hash(&file.web.admin_token).transpose()?;
    let viewer = hash(&file.web.viewer_token).transpose()?;
    if viewer.is_some() && viewer == admin {
        return Err("[web] viewer_token must differ from admin_token".into());
    }
    let headless = AlertSettings::for_mode(Mode::Headless);
    let alerts = file.alerts.map(|alerts| AlertSettings {
        webhook_url: Some(alerts.webhook_url).filter(|url| !url.is_empty()),
        webhook_format: alerts.webhook_format,
        heartbeat_url: Some(alerts.heartbeat_url).filter(|url| !url.is_empty()),
        digest: alerts.digest.unwrap_or(headless.digest),
        unreachable: alerts.unreachable.unwrap_or(headless.unreachable),
    });
    let urls = UrlOverride {
        webhook_url: env("ZEAL_WEBHOOK_URL"),
        heartbeat_url: env("ZEAL_HEARTBEAT_URL"),
    };
    let in_file = alerts
        .iter()
        .flat_map(|a| [&a.webhook_url, &a.heartbeat_url]);
    if !in_file
        .chain([&urls.webhook_url, &urls.heartbeat_url])
        .all(|url| url.as_deref().is_none_or(settings::sendable))
    {
        return Err(BAD_URL.into());
    }
    let given = file.releases.unwrap_or_default();
    let keep = given.keep.unwrap_or(releases::KEEP);
    if !(1..=MAX_KEEP).contains(&keep) {
        return Err(format!("[releases] keep must be 1 to {MAX_KEEP}"));
    }
    let mut follow = FollowConfig {
        kinds: given.follow,
        network: given.follow_network,
        prune: given.follow_prune.unwrap_or(true),
        min_free_gb: BTreeMap::from(MIN_FREE_GB),
    };
    follow.kinds.sort_unstable();
    follow.kinds.dedup();
    follow.min_free_gb.extend(given.follow_min_free_gb);
    if follow.min_free_gb.values().any(|&gb| gb > MAX_FREE_GB) {
        return Err(format!(
            "[releases] follow_min_free_gb must be at most {MAX_FREE_GB}"
        ));
    }
    let followed = keep.saturating_mul(follow.kinds.len());
    if file.node.len().saturating_add(followed) > MAX_NODES {
        return Err(format!(
            "at most {MAX_NODES} nodes, [releases] keep times the kinds followed included"
        ));
    }
    let (crawl, geoip) = file.map.map_or((None, false), |map| (map.crawl, map.geoip));
    let nodes: Vec<_> = file.node.into_iter().map(node).collect::<Result<_, _>>()?;
    if !nodes.is_empty() {
        nodes::check_list(&nodes).map_err(|err| err.to_string())?;
    }
    Ok(Config {
        path: path.to_path_buf(),
        data_dir,
        geoip,
        web: Web {
            listen,
            admin,
            viewer,
        },
        zeal: Headless {
            name,
            status_addr,
            revive: file.revive.unwrap_or(true),
            alerts,
            perf: file.perf.map(|perf| PerfSettings {
                enabled: perf.enabled.unwrap_or(true),
                baseline: Baselines {
                    mainnet: perf.baseline.mainnet,
                    testnet: perf.baseline.testnet,
                },
            }),
            crawl,
            urls,
            keep,
            follow,
            nodes,
        },
    })
}

/// The node `node` names, in a folder of its own, started at launch.
fn node(node: Node) -> Result<NodeSpec, String> {
    let id = node.id;
    let program = match node.program {
        Program::Release(tag) if releases::is_tag(&tag) => NodeProgram::Release { tag },
        Program::Release(tag) => return Err(format!("node {id}: {tag:?} is not a release tag")),
        Program::File(path) if Path::new(&path).is_absolute() => NodeProgram::File { path },
        Program::File(_) => {
            return Err(format!("node {id}: a program file needs an absolute path"));
        }
        Program::Bundled(_) => return Err(format!("node {id}: {BUNDLED_REFUSED}")),
    };
    if node.prune && !impls::of(node.kind).prunable {
        return Err(format!(
            "node {id}: {} nodes cannot be pruned",
            node.kind.slug()
        ));
    }
    let ports = node.ports.into_iter();
    let ports = ports.map(|(role, port)| NodePort { role, port }).collect();
    Ok(NodeSpec {
        name: id.to_string(),
        id,
        kind: node.kind,
        network: node.network,
        program,
        data_dir: None,
        ports,
        autostart: true,
        stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
        layout: NodeLayout::Folder,
        peer_cache: PeerCache::Own,
        prune: node.prune,
        from_file: true,
        followed: false,
    })
}

/// This computer's name, or `zeal`.
fn hostname() -> String {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    match name.trim() {
        "" => "zeal".into(),
        name => name.into(),
    }
}

impl Config {
    /// The plan `check` prints, with `grace` the longest stop grace of the nodes a start would
    /// have. URLs show as the first 8 hex digits of their sha256.
    pub fn plan(&self, grace: Duration) -> String {
        let (saved, z) = ("as launcher.json has it".to_string(), &self.zeal);
        let addr = z.status_addr.map_or(saved.clone(), |addr| {
            addr.map_or("off".into(), |addr| addr.to_string())
        });
        // The environment's, else the file's.
        let url = |env: &Option<String>, file: Option<&Option<String>>| match env
            .as_ref()
            .or(file.and_then(Option::as_ref))
        {
            Some(url) => format!("sha256 {}", url_hash(url)),
            None if file.is_some() => "none".into(),
            None => saved.clone(),
        };
        let perf = (z.perf.as_ref()).map_or(saved.clone(), |p| {
            let mut plan = ["off", "on"][usize::from(p.enabled)].to_string();
            for (network, key) in NETWORKS {
                if let Some(id) = p.baseline.of(network) {
                    plan.push_str(&format!(", baseline {key} {id}"));
                }
            }
            plan
        });
        let on = |on: bool| ["off", "on"][usize::from(on)].to_string();
        let crawl = z.crawl.map_or(saved.clone(), on);
        let set = |hash: &Option<TokenHash>| ["not set", "set"][usize::from(hash.is_some())];
        let web = self.web.listen.map_or("off".into(), |addr| {
            let (admin, viewer) = (set(&self.web.admin), set(&self.web.viewer));
            format!("http://{addr}/, admin token {admin}, viewer token {viewer}")
        });
        let alerts = z.alerts.as_ref();
        let webhook = url(&z.urls.webhook_url, alerts.map(|a| &a.webhook_url));
        let heartbeat = url(&z.urls.heartbeat_url, alerts.map(|a| &a.heartbeat_url));
        let mut lines = vec![
            format!("config        {}", self.path.display()),
            format!("data_dir      {}", self.data_dir.display()),
            format!("name          {}", z.name),
            format!("status_addr   {addr}"),
            format!("revive        {}", if z.revive { "on" } else { "off" }),
            format!("webhook_url   {webhook}"),
            format!("heartbeat_url {heartbeat}"),
            format!("keep          {} releases of each kind", z.keep),
            format!("follow        {}", self.follow_plan()),
            format!("perf          {perf}"),
            format!("map           crawl {crawl}, geoip {}", on(self.geoip)),
            format!("web           {web}"),
        ];
        lines.extend(z.nodes.iter().map(|node| {
            let ports = node
                .ports
                .iter()
                .map(|p| format!(", {} {}", p.role.label(), p.port));
            let ports: String = if node.ports.is_empty() {
                ", free ports".into()
            } else {
                ports.collect()
            };
            let (id, kind, network) = (&node.id, node.kind.slug(), node.network.as_str());
            let pruned = if node.prune { ", pruned" } else { "" };
            let program = node.program.label(node.kind);
            format!("node          {id}: {kind} on {network}{pruned}, {program}{ports}")
        }));
        // The website's writes end first; then the nodes stop side by side, each within its cap;
        // then the history and the outbox.
        let drain = self.web.listen.map_or(Duration::ZERO, |_| WEB_DRAIN);
        let cap = supervisor::shutdown_cap(grace);
        let stop = drain
            .saturating_add(cap)
            .saturating_add(STOP_MARGIN)
            .as_secs();
        lines.push(format!("TimeoutStopSec={stop} or more"));
        lines.join("\n")
    }
}

impl Config {
    /// The warnings, with `status_addr` the status address in use: launcher.json's, as the
    /// file's never equals `listen`.
    pub fn warnings(&self, status_addr: Option<SocketAddr>) -> Vec<&'static str> {
        let loose = |path: &Path| std::fs::metadata(path).is_ok_and(|m| m.mode() & 0o022 != 0);
        let folder = self.path.parent().filter(|dir| !dir.as_os_str().is_empty());
        let listen = self.web.listen;
        let warnings = [
            (loose(&self.path) || loose(folder.unwrap_or(Path::new(".")))).then_some(LOOSE),
            (listen.is_some_and(|addr| !addr.ip().is_loopback())).then_some(PUBLIC),
            (listen.zip(status_addr).is_some_and(|(a, b)| clash(a, b))).then_some(SHARED),
            (listen.is_some() && self.web.admin.is_none()).then_some(OFF),
        ];
        warnings.into_iter().flatten().collect()
    }

    /// `zebrad (needs 350 GB free), zakura (needs 40 GB free) on mainnet, Zakura pruned`, or
    /// `off`.
    fn follow_plan(&self) -> String {
        let follow = &self.zeal.follow;
        let gb = |kind| follow.min_free_gb.get(kind).copied().unwrap_or(0);
        let each = (follow.kinds.iter()).map(|k| format!("{} (needs {} GB free)", k.slug(), gb(k)));
        let (kinds, network) = (each.collect::<Vec<_>>(), follow.network.as_str());
        let pruned = if follow.prune { ", Zakura pruned" } else { "" };
        match kinds.join(", ") {
            kinds if kinds.is_empty() => "off".into(),
            kinds => format!("{kinds} on {}{pruned}", network.to_ascii_lowercase()),
        }
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::Settings;

    use super::*;

    /// `[perf]` goes to launcher.json's settings, its keys left out taking the default; without
    /// it, launcher.json keeps its own.
    #[test]
    fn perf_goes_to_the_settings_when_the_file_has_it() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("headless.toml");
        let data = format!("data_dir = {:?}\n", dir.path().display().to_string());
        let reconciled = |text: &str| {
            std::fs::write(&path, format!("{data}{text}")).expect("the config");
            let config = load(&path).expect("it loads");
            let mut settings = Settings::default();
            settings.perf.enabled = false;
            config
                .zeal
                .reconcile(&mut settings, &mut Vec::new())
                .expect("it fits");
            settings.perf
        };
        assert!(!reconciled("").enabled, "launcher.json's");
        let perf = reconciled("[perf]\nbaseline = { testnet = \"zakura-b\" }");
        assert!(perf.enabled);
        assert_eq!(
            perf.baseline.of(Network::Testnet).map(NodeId::as_str),
            Some("zakura-b")
        );
        assert_eq!(perf.baseline.mainnet, None);
    }

    /// The unit's `systemctl reload` sends SIGHUP before it runs `check`, so a file `check`
    /// refuses (a node whose network changed) still applies its tokens, as SIGHUP applies them
    /// (docs/WEB.md, "Rotation"); the reload still fails on what `check` refuses.
    #[test]
    fn the_units_reload_sends_sighup_before_check_can_fail_it() {
        let unit = include_str!("../../../dist/zeal-headless.service");
        let reloads: Vec<&str> = (unit.lines())
            .filter_map(|line| line.strip_prefix("ExecReload="))
            .collect();
        assert_eq!(
            reloads,
            [
                "/bin/kill -HUP $MAINPID",
                "/usr/local/bin/zeal-headless check --config /etc/zeal/headless.toml",
            ]
        );
    }

    /// `[web] listen` and `status_addr` clash on one port where either is a wildcard, as Linux
    /// refuses the second listener there: the load refuses it, and the start warns of it.
    #[test]
    fn listen_and_status_addr_clash_through_a_wildcard() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("headless.toml");
        let data = format!("data_dir = {:?}\n", dir.path().display().to_string());
        let loaded = |status: &str, listen: &str| {
            let text = format!("{data}status_addr = {status:?}\n[web]\nlisten = {listen:?}\n");
            std::fs::write(&path, text).expect("the config");
            load(&path)
        };
        for (status, listen) in [
            ("127.0.0.1:9901", "0.0.0.0:9901"),
            ("[::]:9901", "127.0.0.1:9901"),
            ("0.0.0.0:9901", "[::1]:9901"),
        ] {
            let err = loaded(status, listen).err().unwrap_or_default();
            let refused = "[web] listen must differ from status_addr";
            assert!(err.ends_with(refused), "{status} {listen}: {err}");
        }
        let apart = loaded("127.0.0.2:9901", "127.0.0.1:9901").expect("two addresses");
        let wildcard = loaded("127.0.0.1:9900", "0.0.0.0:9901").expect("two ports");
        let shared = |config: &Config, addr: &str| {
            let warnings = config.warnings(addr.parse().ok());
            warnings.contains(&SHARED)
        };
        assert!(shared(&wildcard, "127.0.0.1:9901"));
        assert!(shared(&wildcard, "[::]:9901"));
        assert!(!shared(&wildcard, "127.0.0.1:9900"));
        assert!(!shared(&apart, "127.0.0.2:9901"));
    }

    /// `[map] crawl` goes to launcher.json's Network crawling setting, which keeps its own
    /// without it; `geoip` is off unless set; another key in `[map]` is refused.
    #[test]
    fn map_sets_crawling_and_the_geoip_table() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("headless.toml");
        let data = format!("data_dir = {:?}\n", dir.path().display().to_string());
        let loaded = |text: &str| {
            std::fs::write(&path, format!("{data}{text}")).expect("the config");
            load(&path)
        };
        let reconciled = |text: &str| {
            let config = loaded(text).expect("it loads");
            let mut settings = Settings {
                crawl_network: true,
                ..Settings::default()
            };
            config
                .zeal
                .reconcile(&mut settings, &mut Vec::new())
                .expect("it fits");
            (settings.crawl_network, config.geoip)
        };
        assert_eq!(reconciled(""), (true, false), "launcher.json's");
        assert_eq!(reconciled("[map]\ngeoip = true"), (true, true));
        assert_eq!(reconciled("[map]\ncrawl = false"), (false, false));
        let err = loaded("[map]\ncrawler = true")
            .err()
            .expect("an unknown key");
        assert!(err.contains("unknown field"), "{err}");
    }
}
