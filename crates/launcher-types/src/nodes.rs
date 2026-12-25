//! Nodes: the processes Zeal runs. Each is one implementation ([`NodeKind`]) of a Zcash full
//! node, on one [`Network`]. See docs/MULTI-NODE.md.

use std::{borrow::Cow, fmt};

use serde::{Deserialize, Serialize};

use crate::{DEFAULT_STOP_GRACE_SECS, Network, ZebradChannel};

/// The most nodes Zeal runs: adding another is refused at this many.
pub const MAX_NODES: usize = 8;

/// A node's id: a short slug of lowercase ASCII letters, digits and dashes (`zebrad-mainnet`),
/// unique and stable for the node's life. It names the node's folders and travels with every
/// node-scoped command and event.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NodeId(String);

impl NodeId {
    /// The longest id, so that folder names stay short.
    pub const MAX_LEN: usize = 40;

    /// `id` if it is a valid slug: 1 to [`NodeId::MAX_LEN`] characters from `a-z`, `0-9` and
    /// `-`, starting with a letter and not ending with a dash, and not one of the names of
    /// Zeal's and the computer's history series ([`crate::history::ZEAL`],
    /// [`crate::history::MACHINE`]), which share a namespace with the nodes'.
    pub fn new(id: impl Into<String>) -> Option<Self> {
        let id = id.into();
        let valid = !id.is_empty()
            && id != crate::history::ZEAL
            && id != crate::history::MACHINE
            && id.len() <= Self::MAX_LEN
            && id.starts_with(|c: char| c.is_ascii_lowercase())
            && !id.ends_with('-')
            && id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        valid.then_some(NodeId(id))
    }

    /// The id for a new node of `kind` on `network` that none of `taken` has:
    /// `zebrad-mainnet`, then `zebrad-mainnet-2`, `zebrad-mainnet-3` and so on.
    pub fn suggest<'a>(
        kind: NodeKind,
        network: Network,
        taken: impl IntoIterator<Item = &'a NodeId> + Clone,
    ) -> NodeId {
        let base = format!("{}-{}", kind.slug(), network.as_str().to_ascii_lowercase());
        let free = |candidate: &str| taken.clone().into_iter().all(|id| id.0 != candidate);
        if free(&base) {
            return NodeId(base);
        }
        (2u32..)
            .map(|n| format!("{base}-{n}"))
            .find(|candidate| free(candidate))
            .map(NodeId)
            .expect("an unbounded range has a free number")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for NodeId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        NodeId::new(id.clone()).ok_or_else(|| format!("not a valid node id: {id:?}"))
    }
}

impl From<NodeId> for String {
    fn from(id: NodeId) -> Self {
        id.0
    }
}

/// The implementation a node runs: Zeal runs zebrad and Zakura (docs/MULTI-NODE.md).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// The Zcash Foundation's node, bundled with Zeal.
    #[default]
    Zebrad,
    /// Valar Group and Project Tachyon's Zebra fork, with pruning and snapshots.
    Zakura,
}

impl NodeKind {
    /// Every kind, in the order the add-node dialog offers them.
    pub const ALL: [NodeKind; 2] = [NodeKind::Zebrad, NodeKind::Zakura];

    /// The kind's name in ids and folder names.
    pub fn slug(self) -> &'static str {
        match self {
            NodeKind::Zebrad => "zebrad",
            NodeKind::Zakura => "zakura",
        }
    }

    /// The kind's name for people: the project's own spelling.
    pub fn label(self) -> &'static str {
        match self {
            NodeKind::Zebrad => "Zebra",
            NodeKind::Zakura => "Zakura",
        }
    }

    /// The kind's program, as its version is reported ("zakurad 1.8.0").
    pub fn program(self) -> &'static str {
        match self {
            NodeKind::Zebrad => "zebrad",
            NodeKind::Zakura => "zakurad",
        }
    }

    /// The configuration file a node of the kind has in its folder.
    pub const fn config_file(self) -> &'static str {
        match self {
            NodeKind::Zebrad => "zebrad.toml",
            NodeKind::Zakura => "zakura.toml",
        }
    }

    /// Whether Zeal ships the kind's binary. Every other kind runs a program the user has.
    pub fn bundled(self) -> bool {
        self == NodeKind::Zebrad
    }

    /// One sentence for the add-node card: what the kind is, not where its program comes from.
    pub fn summary(self) -> &'static str {
        match self {
            NodeKind::Zebrad => "The Zcash Foundation's node.",
            NodeKind::Zakura => {
                "A Zebra fork built for scale, with block pruning and snapshots for a fast start."
            }
        }
    }
}

impl NodeKind {
    /// The ports a node of this kind listens on by default, before any clash is resolved:
    /// what its own documentation uses.
    pub fn default_ports(self, network: Network) -> Vec<NodePort> {
        let testnet = network == Network::Testnet;
        let pick = |mainnet: u16, testnet_port: u16| if testnet { testnet_port } else { mainnet };
        let port = |role, port| NodePort { role, port };
        let mut ports = vec![
            port(PortRole::P2p, pick(8233, 18233)),
            port(PortRole::Rpc, pick(8232, 18232)),
            port(PortRole::Metrics, 9999),
            port(PortRole::Health, pick(8080, 18080)),
        ];
        if self == NodeKind::Zakura {
            ports.push(port(PortRole::Quic, pick(8234, 18234)));
        }
        ports
    }
}

/// The ports a new node of `kind` on `network` gets beside nodes that hold `taken`: the kind's
/// defaults for the network, moved with [`assign_ports`] out of the way of `taken` and of the
/// kind's defaults on the other network. A second Mainnet zebrad so gets 28233 and 28232, not
/// Testnet's 18233 and 18232, and a tool pointed at Testnet's default RPC port never reaches a
/// Mainnet node.
pub fn node_ports(kind: NodeKind, network: Network, taken: &[u16]) -> Vec<NodePort> {
    let wanted = kind.default_ports(network);
    let other = match network {
        Network::Mainnet => Network::Testnet,
        Network::Testnet => Network::Mainnet,
    };
    let mut avoid = taken.to_vec();
    avoid.extend(
        kind.default_ports(other)
            .into_iter()
            .map(|port| port.port)
            .filter(|port| !wanted.iter().any(|own| own.port == *port)),
    );
    assign_ports(&wanted, &avoid)
}

/// The default P2P ports, 8233 (Mainnet) and 18233 (Testnet), kept for each network's primary
/// listener: DNS seeders list only peers on the default port. [`assign_ports`] gives them to
/// a P2P port that asks for one and is free, and never moves a port onto them.
pub const RESERVED_PORTS: [u16; 2] = [8233, 18233];

/// Ports zebra-network 7.0.0 refuses to dial (`peer/priority.rs`), so a node listening for
/// peers on one is never reached: [`assign_ports`] gives none of them to a P2P port.
pub const REFUSED_P2P_PORTS: [u16; 7] = [8232, 18232, 18344, 8033, 18033, 16125, 26125];

/// Why `port` cannot serve `role`: `zebra-network` refuses to dial [`REFUSED_P2P_PORTS`], so a
/// P2P listener on one can never be reached by peers.
pub fn port_role_problem(role: PortRole, port: u16) -> Option<&'static str> {
    match role {
        PortRole::P2p if REFUSED_P2P_PORTS.contains(&port) => {
            Some("peers refuse to connect to this port; pick another P2P port")
        }
        _ => None,
    }
}

/// Whether `port` may serve `role` when [`assign_ports`] places it: not one of
/// [`REFUSED_P2P_PORTS`] for P2P, and not one of [`RESERVED_PORTS`] for anything else.
fn port_fits(role: PortRole, port: u16) -> bool {
    match role {
        PortRole::P2p => port_role_problem(role, port).is_none(),
        _ => !RESERVED_PORTS.contains(&port),
    }
}

/// `wanted` with every port that `taken` holds moved out of the way: up by 10,000 at a time
/// (8233 becomes 28233, skipping the reserved 18233, then 38233), which keeps a port
/// recognisable, and up by one when that runs out of room. A port never moves onto one of
/// [`RESERVED_PORTS`], and a P2P port never lands on one of [`REFUSED_P2P_PORTS`]. Ports are
/// also kept apart from each other. The backend checks again, against the OS, when the node
/// starts.
pub fn assign_ports(wanted: &[NodePort], taken: &[u16]) -> Vec<NodePort> {
    let mut used: Vec<u16> = taken.to_vec();
    wanted
        .iter()
        .map(|want| {
            let mut port = want.port;
            // A moved port is no primary listener: the reserved ports are not for it.
            let mut moved = false;
            while used.contains(&port)
                || !port_fits(want.role, port)
                || (moved && RESERVED_PORTS.contains(&port))
            {
                port = port
                    .checked_add(10_000)
                    .unwrap_or(port.wrapping_add(1).max(1024));
                moved = true;
            }
            used.push(port);
            NodePort {
                role: want.role,
                port,
            }
        })
        .collect()
}

/// How an implementation names itself in its logs: the words Zeal's log detectors key on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogDialect {
    /// Its binary, the first part of its own targets: `zebrad::signal`.
    pub bin: &'static str,
    /// The prefix of its libraries' targets: `zebra_state::service`.
    pub crates: &'static str,
    /// Its name in messages: "Zebra could not load the provided configuration".
    pub product: &'static str,
    /// Its name in the fatal error line: "error: zebrad fatal error: ".
    pub fatal: &'static str,
}

impl LogDialect {
    pub const ZEBRAD: LogDialect = LogDialect {
        bin: "zebrad",
        crates: "zebra",
        product: "Zebra",
        fatal: "zebrad",
    };
    pub const ZAKURA: LogDialect = LogDialect {
        bin: "zakurad",
        crates: "zakura",
        product: "Zakura",
        fatal: "zakura",
    };
}

/// `target` as zebrad names it, so one rule reads both implementations' lines: Zakura's
/// `zakurad::` becomes `zebrad::` and `zakura_` becomes `zebra_`. For reading lines only:
/// they are shown as written.
pub fn canonical_target(target: &str) -> Cow<'_, str> {
    let (zakura, zebrad) = (LogDialect::ZAKURA, LogDialect::ZEBRAD);
    if let Some(rest) = target
        .strip_prefix(zakura.bin)
        .filter(|r| r.starts_with("::"))
    {
        return Cow::Owned(format!("{}{rest}", zebrad.bin));
    }
    match target.strip_prefix(zakura.crates) {
        Some(rest) if rest.starts_with('_') => Cow::Owned(format!("{}{rest}", zebrad.crates)),
        _ => Cow::Borrowed(target),
    }
}

impl fmt::Display for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// What a port of a node is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortRole {
    /// Connections from other nodes.
    P2p,
    /// The JSON-RPC interface.
    Rpc,
    /// The Prometheus metrics page.
    Metrics,
    /// The health endpoint, whose `/ready` says whether the node is near the network's tip.
    Health,
    /// Zakura's QUIC listener for other Zakura nodes, on UDP.
    Quic,
}

impl PortRole {
    pub fn label(self) -> &'static str {
        match self {
            PortRole::P2p => "P2P",
            PortRole::Rpc => "RPC",
            PortRole::Metrics => "metrics",
            PortRole::Health => "health",
            PortRole::Quic => "QUIC",
        }
    }
}

/// A port a node listens on, as assigned when the node was added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodePort {
    pub role: PortRole,
    pub port: u16,
}

/// Where a node's program comes from. On the wire it is tagged by `from`:
/// `{"from": "bundled"}`, `{"from": "bundled_beta"}`, `{"from": "bundled_nightly"}`,
/// `{"from": "release", "tag": "v7.3.0"}` or `{"from": "file", "path": "/opt/zakurad"}`.
/// Zeal resolves it to a binary at every start.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum NodeProgram {
    /// The stable zebrad bundled with Zeal.
    #[default]
    Bundled,
    /// The beta zebrad bundled with Zeal.
    BundledBeta,
    /// The nightly zebrad bundled with Zeal.
    BundledNightly,
    /// A release of the node's kind, downloaded and verified by Zeal; the repository follows
    /// from the kind.
    Release { tag: String },
    /// A binary the user picked: unverified.
    File { path: String },
}

impl NodeProgram {
    /// The bundled Zebra channel this program runs, `None` for a release or a picked file.
    pub fn channel(&self) -> Option<ZebradChannel> {
        match self {
            NodeProgram::Bundled => Some(ZebradChannel::Stable),
            NodeProgram::BundledBeta => Some(ZebradChannel::Beta),
            NodeProgram::BundledNightly => Some(ZebradChannel::Nightly),
            NodeProgram::Release { .. } | NodeProgram::File { .. } => None,
        }
    }

    /// The program for people, on a node of `kind`: "Zebra 8.0.0 (bundled)",
    /// "v7.3.0 (verified release)" or "zakurad (unverified, picked by you)".
    pub fn label(&self, kind: NodeKind) -> String {
        let (channel, which) = match self {
            NodeProgram::Bundled => (ZebradChannel::Stable, "bundled"),
            NodeProgram::BundledBeta => (ZebradChannel::Beta, "bundled beta"),
            NodeProgram::BundledNightly => (ZebradChannel::Nightly, "bundled nightly"),
            NodeProgram::Release { tag } => return format!("{tag} (verified release)"),
            NodeProgram::File { path } => {
                // The file name, from a path of the backend's computer, whose separator the
                // UI's platform need not share.
                let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
                return format!("{name} (unverified, picked by you)");
            }
        };
        format!("{} {} ({which})", kind.label(), channel.version())
    }

    /// The bundled program for `channel`.
    pub fn from_channel(channel: ZebradChannel) -> Self {
        match channel {
            ZebradChannel::Stable => NodeProgram::Bundled,
            ZebradChannel::Beta => NodeProgram::BundledBeta,
            ZebradChannel::Nightly => NodeProgram::BundledNightly,
        }
    }
}

/// A release of a kind that Zeal lists, downloads or keeps (Linux only; docs/MULTI-NODE.md,
/// Releases).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub kind: NodeKind,
    /// Its tag, `v7.3.0`.
    pub tag: String,
    /// When it was published, in seconds since the Unix epoch; 0 when Zeal's list lacks it.
    pub published_at: u64,
    /// Whether it is one of the newest stable releases Zeal offers.
    pub in_window: bool,
    /// Whether a Mainnet node halted at its end of support or a newer release's: it does not
    /// run on Mainnet, though it still does on the test networks.
    #[serde(default)]
    pub retired: bool,
    pub state: ReleaseState,
}

/// Where a release is on its way to a program Zeal runs. On the wire it is tagged by `state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReleaseState {
    /// Listed, not downloaded.
    Listed,
    /// Being downloaded: `done` bytes of the archive, of `total` when the server said.
    Downloading { done: u64, total: Option<u64> },
    /// Downloaded, verified and kept: the program's sha256, and the commit it was built from
    /// when its signature names one.
    Verified {
        sha256: String,
        commit: Option<String>,
    },
    /// The download failed; it is tried again at `retry_at` (seconds since the Unix epoch).
    Failed { why: String, retry_at: Option<u64> },
    /// It failed verification: never run, and not downloaded again by this version of Zeal.
    Rejected { why: String },
    /// There is no build of it for this computer, or its build does not run here.
    Unsupported { why: String },
}

/// What everyone lists about a node: who it is and where it lives, not how it is doing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: NodeId,
    /// The name people see, editable: "Zebra · Mainnet" by default.
    pub name: String,
    pub kind: NodeKind,
    pub network: Network,
    /// The node's data folder: its chain state is in the `state` folder inside it.
    pub data_dir: String,
    /// The node's own folder, `<app data>/nodes/<id>`, with its configuration, log and
    /// cookie: removing the node with its data deletes it too. `None` for the first node,
    /// whose files are the launcher's own and stay.
    #[serde(default)]
    pub own_folder: Option<String>,
    /// The ports it listens on.
    pub ports: Vec<NodePort>,
    /// Where its program comes from.
    #[serde(default)]
    pub program: NodeProgram,
    /// Zeal starts the node when it opens, once the first run is done.
    #[serde(default = "autostart_default")]
    pub autostart: bool,
    /// How long a requested stop may take before the node is killed, in seconds.
    #[serde(default = "stop_grace_default")]
    pub stop_grace_secs: u64,
}

fn autostart_default() -> bool {
    true
}

fn stop_grace_default() -> u64 {
    DEFAULT_STOP_GRACE_SECS
}

impl NodeInfo {
    /// The longest name a node can have, in characters.
    pub const MAX_NAME_LEN: usize = 64;

    /// The default name of a node: its kind and network, "Zebra · Mainnet".
    pub fn default_name(kind: NodeKind, network: Network) -> String {
        format!("{} · {network}", kind.label())
    }

    /// The default name for a new node that none of `taken` has, ignoring case and
    /// surrounding spaces as the name rule does: "Zebra · Testnet", then "Zebra · Testnet 2",
    /// "Zebra · Testnet 3" and so on.
    pub fn unique_default_name<'a>(
        kind: NodeKind,
        network: Network,
        taken: impl IntoIterator<Item = &'a str> + Clone,
    ) -> String {
        let base = Self::default_name(kind, network);
        let free = |candidate: &str| {
            let candidate = candidate.to_lowercase();
            taken
                .clone()
                .into_iter()
                .all(|name| name.trim().to_lowercase() != candidate)
        };
        if free(&base) {
            return base;
        }
        (2u32..)
            .map(|n| format!("{base} {n}"))
            .find(|candidate| free(candidate))
            .expect("an unbounded range has a free number")
    }

    /// Whether `name` is a default name of a node of `kind` on `network`: "Zebra · Mainnet",
    /// or a numbered one such as "Zebra · Mainnet 2".
    pub fn is_default_name(name: &str, kind: NodeKind, network: Network) -> bool {
        match name.strip_prefix(&Self::default_name(kind, network)) {
            Some("") => true,
            Some(rest) => rest
                .strip_prefix(' ')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            None => false,
        }
    }

    /// The port the node listens on for `role`, if it has one.
    pub fn port(&self, role: PortRole) -> Option<u16> {
        self.ports
            .iter()
            .find(|port| port.role == role)
            .map(|port| port.port)
    }
}

/// A node to add (`add_node`): what the user chose, and what the backend fills in when it is
/// left out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDraft {
    pub kind: NodeKind,
    pub network: Network,
    /// The name people see. Not empty, and not the name of another node.
    pub name: String,
    /// The node's id; `None`: the backend picks the first free one for the kind and network
    /// ([`NodeId::suggest`]), skipping the folders of removed nodes whose data was kept.
    #[serde(default)]
    pub id: Option<NodeId>,
    /// The ports; `None`: the kind's defaults, moved out of the way of every other node's
    /// ports, of the other network's defaults and of ports already in use on this computer
    /// ([`node_ports`]).
    #[serde(default)]
    pub ports: Option<Vec<NodePort>>,
    /// The data folder; `None`: a folder of its own in the launcher's data folder.
    #[serde(default)]
    pub data_dir: Option<String>,
    #[serde(default)]
    pub program: NodeProgram,
    #[serde(default = "autostart_default")]
    pub autostart: bool,
    /// Keep only the recent blocks' transactions: Zakura only, chosen when the node is added,
    /// for good (a pruned database cannot become an archive again).
    #[serde(default)]
    pub prune: bool,
}

/// A change to a node (`update_node`): each field that is set replaces the node's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeUpdate {
    /// A new name: not empty, and not the name of another node.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub autostart: Option<bool>,
    /// A new stop grace period, within [`STOP_GRACE_SECS`](crate::STOP_GRACE_SECS); it takes
    /// effect when Zeal next opens.
    #[serde(default)]
    pub stop_grace_secs: Option<u64>,
    /// A new network: the ports move to the network's defaults, out of the way of the other
    /// nodes and of ports in use on this computer, and a default name follows. The change
    /// takes effect on the node's next start.
    #[serde(default)]
    pub network: Option<Network>,
    /// A new program, resolved at the node's next start.
    #[serde(default)]
    pub program: Option<NodeProgram>,
    /// New ports, checked as a new node's are: one for each role, none 0, none twice, none
    /// another node's and none in use on this computer, though a port the node holds already
    /// is not probed. They take effect on the node's next start.
    #[serde(default)]
    pub ports: Option<Vec<NodePort>>,
    /// Makes the node the config file's, as `zeal-headless`'s reload does for each node its file
    /// names: follow mode no longer touches it. Never on the wire, so neither the UI nor the
    /// website can claim or release a node.
    #[serde(skip)]
    pub from_file: bool,
}

/// An event about one node: which node, and what changed. The node-scoped `status` event
/// carries one. A node's statistics, details, metrics and resources go out in
/// the `tick` event ([`events::TICK`](crate::events::TICK)) instead, each node's in a
/// [`NodeTick`](crate::NodeTick) that names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeEvent<T> {
    pub node: NodeId,
    pub value: T,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_short_lowercase_slugs() {
        assert!(NodeId::new("zebrad-mainnet").is_some());
        assert!(NodeId::new("zakura-mainnet-2").is_some());
        for bad in [
            "",
            "Zebrad",
            "2zebrad",
            "zebrad-",
            "zebrad mainnet",
            "zébrad",
            "-a",
            // Review wave R27: the names of Zeal's and the computer's history series.
            crate::history::ZEAL,
            crate::history::MACHINE,
        ] {
            assert_eq!(NodeId::new(bad), None, "{bad:?}");
        }
        assert!(NodeId::new("zeal-2").is_some());
        assert!(NodeId::new("a".repeat(NodeId::MAX_LEN)).is_some());
        assert_eq!(NodeId::new("a".repeat(NodeId::MAX_LEN + 1)), None);
    }

    #[test]
    fn ids_deserialize_only_when_valid() {
        let id: NodeId = serde_json::from_str("\"zebrad-testnet\"").unwrap();
        assert_eq!(id.as_str(), "zebrad-testnet");
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"zebrad-testnet\"");
        assert!(serde_json::from_str::<NodeId>("\"Not An Id\"").is_err());
    }

    #[test]
    fn suggested_ids_skip_the_taken_ones() {
        let none: Vec<NodeId> = Vec::new();
        assert_eq!(
            NodeId::suggest(NodeKind::Zebrad, Network::Mainnet, &none).as_str(),
            "zebrad-mainnet"
        );
        let taken = [
            NodeId::new("zebrad-mainnet").unwrap(),
            NodeId::new("zebrad-mainnet-2").unwrap(),
        ];
        assert_eq!(
            NodeId::suggest(NodeKind::Zebrad, Network::Mainnet, &taken).as_str(),
            "zebrad-mainnet-3"
        );
        assert_eq!(
            NodeId::suggest(NodeKind::Zakura, Network::Testnet, &taken).as_str(),
            "zakura-testnet"
        );
    }

    #[test]
    fn ports_move_out_of_each_others_way() {
        let zebrad = NodeKind::Zebrad.default_ports(Network::Mainnet);
        assert_eq!(assign_ports(&zebrad, &[]), zebrad);
        let taken: Vec<u16> = zebrad.iter().map(|port| port.port).collect();
        let second = assign_ports(&NodeKind::Zakura.default_ports(Network::Mainnet), &taken);
        let numbers: Vec<u16> = second.iter().map(|port| port.port).collect();
        // The P2P port skips Testnet's default, 18233, which a Testnet primary listener may
        // still want; the RPC port may take 18232.
        assert_eq!(numbers, [28233, 18232, 19999, 18080, 8234]);
        // A Testnet zebrad already holds 18233 and 18232: the next step is 28233.
        let third = assign_ports(
            &NodeKind::Zakura.default_ports(Network::Mainnet),
            &[8233, 8232, 18233, 18232],
        );
        let numbers: Vec<u16> = third.iter().map(|port| port.port).collect();
        assert_eq!(numbers, [28233, 28232, 9999, 8080, 8234]);
        // A fourth Mainnet node goes on to 38233.
        let fourth = assign_ports(
            &NodeKind::Zebrad.default_ports(Network::Mainnet),
            &[8233, 8232, 9999, 28233, 28232, 19999],
        );
        let numbers: Vec<u16> = fourth.iter().map(|port| port.port).collect();
        assert_eq!(numbers, [38233, 18232, 29999, 8080]);
        // Near the top of the range the step is one.
        let high = assign_ports(
            &[NodePort {
                role: PortRole::Rpc,
                port: 60_000,
            }],
            &[60_000],
        );
        assert_eq!(high[0].port, 60_001);
    }

    #[test]
    fn reserved_and_refused_ports_stay_free() {
        let p2p = |port| NodePort {
            role: PortRole::P2p,
            port,
        };
        // A primary listener keeps its network's default port while it is free.
        for network in [Network::Mainnet, Network::Testnet] {
            let zebrad = NodeKind::Zebrad.default_ports(network);
            assert_eq!(assign_ports(&zebrad, &[]), zebrad);
        }
        // No other role gets a reserved port, even one that asks for it.
        let rpc = NodePort {
            role: PortRole::Rpc,
            port: 18233,
        };
        assert_eq!(assign_ports(&[rpc], &[])[0].port, 28233);
        // A P2P port never lands where zebra-network refuses to dial, nor on a reserved port.
        for refused in REFUSED_P2P_PORTS {
            let port = assign_ports(&[p2p(refused)], &[])[0].port;
            assert!(
                !REFUSED_P2P_PORTS.contains(&port) && !RESERVED_PORTS.contains(&port),
                "{refused} moved to {port}"
            );
        }
        assert_eq!(assign_ports(&[p2p(16_125)], &[])[0].port, 36_125);
        // Other roles may use them: 8232 is zebrad's own RPC port.
        let rpc = NodePort {
            role: PortRole::Rpc,
            port: 8232,
        };
        assert_eq!(assign_ports(&[rpc], &[]), [rpc]);
    }

    #[test]
    fn a_node_stays_off_the_other_networks_default_ports() {
        let numbers =
            |ports: Vec<NodePort>| -> Vec<u16> { ports.iter().map(|port| port.port).collect() };
        let zebrad = NodeKind::Zebrad;
        // Beside the first Mainnet node, a Testnet node keeps Testnet's defaults but the
        // metrics port both share...
        let first = [8233, 8232, 9999, 8080];
        assert_eq!(
            numbers(node_ports(zebrad, Network::Testnet, &first)),
            [18233, 18232, 19999, 18080]
        );
        // ...and a second Mainnet node skips Testnet's.
        assert_eq!(
            numbers(node_ports(zebrad, Network::Mainnet, &first)),
            [28233, 28232, 19999, 28080]
        );
        // A Testnet node after that still gets Testnet's own.
        assert_eq!(
            numbers(node_ports(
                zebrad,
                Network::Testnet,
                &[8233, 8232, 9999, 8080, 28233, 28232, 19999, 28080]
            )),
            [18233, 18232, 29999, 18080]
        );
        // With nothing else, the defaults.
        assert_eq!(
            node_ports(zebrad, Network::Mainnet, &[]),
            zebrad.default_ports(Network::Mainnet)
        );
    }

    #[test]
    fn node_payloads_fill_in_what_older_ones_lack() {
        // A node as the phase 1 mock sent it: no program, autostart or stop grace.
        let info: NodeInfo = serde_json::from_value(serde_json::json!({
            "id": "zebrad-testnet",
            "name": "Zebra · Testnet",
            "kind": "zebrad",
            "network": "testnet",
            "data_dir": "/data/nodes/zebrad-testnet",
            "ports": [{"role": "p2p", "port": 18233}, {"role": "rpc", "port": 18232}],
        }))
        .expect("an older node payload");
        assert_eq!(info.program, NodeProgram::Bundled);
        assert!(info.autostart);
        assert_eq!(info.stop_grace_secs, DEFAULT_STOP_GRACE_SECS);
        assert_eq!(info.port(PortRole::Rpc), Some(18232));
        assert_eq!(info.port(PortRole::Metrics), None);
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["program"], serde_json::json!({"from": "bundled"}));

        let draft: NodeDraft = serde_json::from_value(serde_json::json!({
            "kind": "zebrad",
            "network": "mainnet",
            "name": "Zebra · Mainnet 2",
        }))
        .expect("a draft with the choices only");
        assert_eq!(
            (draft.id, draft.ports, draft.data_dir),
            (None, None, None),
            "the backend fills these in"
        );
        assert!(draft.autostart);
        assert_eq!(
            serde_json::from_str::<NodeUpdate>("{}").unwrap(),
            NodeUpdate::default()
        );
        let event = NodeEvent {
            node: NodeId::new("zebrad-mainnet").unwrap(),
            value: 7u32,
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({"node": "zebrad-mainnet", "value": 7})
        );
    }

    #[test]
    fn a_kinds_summary_says_nothing_of_where_its_program_comes_from() {
        // The add-node card shows it on the desktop and on the website, whose server bundles
        // no zebrad: the card's other line says where each one's program comes from.
        for kind in NodeKind::ALL {
            assert!(
                !kind.summary().to_lowercase().contains("bundled"),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn kinds_have_slugs_and_default_names() {
        for kind in NodeKind::ALL {
            assert!(NodeId::new(kind.slug()).is_some(), "{kind:?}");
        }
        // A kind Zeal does not run fails to parse, as any unknown kind does.
        assert!(serde_json::from_str::<NodeKind>("\"zcashd\"").is_err());
        assert!(NodeKind::Zebrad.bundled());
        assert_eq!(
            NodeKind::ALL.iter().filter(|kind| kind.bundled()).count(),
            1
        );
        assert_eq!(
            NodeInfo::default_name(NodeKind::Zebrad, Network::Testnet),
            "Zebra · Testnet"
        );
        assert_eq!(
            NodeInfo::unique_default_name(NodeKind::Zebrad, Network::Testnet, ["Zebra · Mainnet"]),
            "Zebra · Testnet"
        );
        assert_eq!(
            NodeInfo::unique_default_name(
                NodeKind::Zebrad,
                Network::Testnet,
                ["Zebra · Testnet", "Zebra · Testnet 2"]
            ),
            "Zebra · Testnet 3"
        );
        // Taken ignoring case and surrounding spaces, as a node's name is.
        assert_eq!(
            NodeInfo::unique_default_name(
                NodeKind::Zebrad,
                Network::Testnet,
                ["zebra · testnet", " ZEBRA · TESTNET 2 "]
            ),
            "Zebra · Testnet 3"
        );
        for (name, default) in [
            ("Zebra · Testnet", true),
            ("Zebra · Testnet 3", true),
            ("Zebra · Testnet node", false),
            ("Zebra · Testnet ", false),
            ("Zebra · Mainnet", false),
            ("My node", false),
        ] {
            assert_eq!(
                NodeInfo::is_default_name(name, NodeKind::Zebrad, Network::Testnet),
                default,
                "{name:?}"
            );
        }
    }
}
