//! `headless.toml` (docs/HEADLESS.md): read up to [`MAX_BYTES`], every key known, and checked
//! whole before anything starts, so a mistake exits 2 and changes nothing.

use std::{
    collections::{BTreeMap, HashMap},
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use launcher_core::{
    alerts::{notifier::UrlOverride, status::url_hash},
    follow::FollowConfig,
    impls,
    nodes::{self, NodeLayout, NodeSpec, PeerCache},
    releases, settings, supervisor,
    zeal::BUNDLED_REFUSED,
};
use launcher_types::{
    Baselines, DEFAULT_STOP_GRACE_SECS, MAX_NODES, Network, NodeId, NodeKind, NodePort,
    NodeProgram, PerfSettings, PortRole, Settings,
    alerts::{AlertSettings, WebhookFormat},
    status::Mode,
};
use serde::{Deserialize, de::IgnoredAny};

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
/// The networks with their keys in the file.
const NETWORKS: [(Network, &str); 2] =
    [(Network::Mainnet, "mainnet"), (Network::Testnet, "testnet")];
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
    node: Vec<Node>,
}

/// `[map]` (docs/MAP.md): `crawl` left out keeps launcher.json's; `geoip` is off unless set.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Map {
    crawl: Option<bool>,
    #[serde(default)]
    geoip: bool,
}

/// `[perf]`: a key left out takes the default, measuring on.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Perf {
    enabled: Option<bool>,
    #[serde(default)]
    baseline: Baseline,
}

/// `baseline = { mainnet = "zebrad-v7-3-0" }`, each optional.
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

/// `{ release = "v7.3.0" }` or `{ file = "/opt/zebrad" }`; `bundled` is read only to refuse it.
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
    pub zeal: Core,
}

/// The part of the config Zeal itself takes.
#[derive(Clone, Debug, Default)]
pub struct Core {
    /// The name the status document and the webhook's texts give this Zeal.
    pub name: String,
    /// `None`: `launcher.json`'s; `Some(None)`: no status server.
    pub status_addr: Option<Option<SocketAddr>>,
    pub revive: bool,
    /// `None`: `launcher.json`'s.
    pub alerts: Option<AlertSettings>,
    /// `None`: `launcher.json`'s.
    pub perf: Option<PerfSettings>,
    /// Network crawling; `None`: `launcher.json`'s.
    pub crawl: Option<bool>,
    /// `$ZEAL_WEBHOOK_URL` and `$ZEAL_HEARTBEAT_URL`, over the file's and `launcher.json`'s,
    /// and never saved.
    pub urls: UrlOverride,
    pub keep: usize,
    pub follow: FollowConfig,
    /// The file's nodes, each [`NodeSpec::from_file`].
    pub nodes: Vec<NodeSpec>,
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
        zeal: Core {
            name,
            status_addr: status_addr.transpose()?,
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

impl Core {
    /// Puts the file's settings and nodes in `launcher.json`'s, without the environment's URLs
    /// ([`Self::urls`]). A node the file names takes its program and the ports it gives; one it
    /// named before and no longer names leaves the list, its data kept; one it never named stays
    /// as it is.
    pub fn reconcile(
        &self,
        settings: &mut Settings,
        saved: &mut Vec<NodeSpec>,
    ) -> Result<(), String> {
        if let Some(addr) = self.status_addr {
            settings.status_addr = addr;
        }
        if let Some(alerts) = &self.alerts {
            settings.alerts = alerts.clone();
        }
        if let Some(perf) = &self.perf {
            settings.perf = perf.clone();
        }
        if let Some(crawl) = self.crawl {
            settings.crawl_network = crawl;
        }
        saved.retain(|old| !old.from_file || self.nodes.iter().any(|node| node.id == old.id));
        for node in &self.nodes {
            let Some(old) = saved.iter_mut().find(|old| old.id == node.id) else {
                saved.push(node.clone());
                continue;
            };
            if (old.kind, old.network, old.prune) != (node.kind, node.network, node.prune) {
                return Err(format!(
                    "node {}: launcher.json has it with another kind, network or prune, which \
                     a node keeps: give it another id",
                    node.id
                ));
            }
            old.program = node.program.clone();
            for port in &node.ports {
                old.ports.retain(|kept| kept.role != port.role);
                old.ports.push(*port);
            }
            // The file's from now on: follow mode no longer touches it.
            (old.from_file, old.followed) = (true, false);
        }
        Ok(())
    }
}

impl Config {
    /// The plan `check` prints. URLs show as the first 8 hex digits of their sha256.
    pub fn plan(&self) -> String {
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
        // The nodes stop side by side, each within its cap; then the history and the outbox.
        let cap = supervisor::shutdown_cap(Duration::from_secs(DEFAULT_STOP_GRACE_SECS));
        let stop = cap.saturating_add(STOP_MARGIN).as_secs();
        lines.push(format!("TimeoutStopSec={stop} or more"));
        lines.join("\n")
    }
}

impl Core {
    /// Refuses a `[perf]` baseline that names no node of its network in `nodes` (those of
    /// `launcher.json`, reconciled), where follow mode makes none: a typo would compare the
    /// network's nodes with its default baseline, and nothing would say so.
    pub fn check_baseline(&self, nodes: &[NodeSpec]) -> Result<(), String> {
        let Some(perf) = &self.perf else {
            return Ok(());
        };
        for (network, key) in NETWORKS {
            let follows = !self.follow.kinds.is_empty() && self.follow.network == network;
            let on = |id: &&NodeId| nodes.iter().any(|n| n.id == **id && n.network == network);
            if let Some(id) = perf.baseline.of(network).filter(|id| !follows && !on(id)) {
                return Err(format!(
                    "[perf] baseline {key} {:?} names no node on {key}",
                    id.as_str()
                ));
            }
        }
        Ok(())
    }
}

impl Config {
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
