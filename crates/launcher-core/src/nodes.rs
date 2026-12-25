//! The nodes Zeal runs, as `launcher.json` keeps them: what each one is, where
//! its files are and which ports it has. The registry (`crate::registry`)
//! runs them; this module is the plain data and the rules about it.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use launcher_types::{
    DEFAULT_STOP_GRACE_SECS, MAX_NODES, Network, NodeDraft, NodeId, NodeInfo, NodeKind, NodePort,
    NodeProgram, NodeUpdate, PortRole, STOP_GRACE_SECS, ZebradChannel, node_ports,
    port_role_problem,
};
use serde::{Deserialize, Serialize};

use crate::{
    config::ManagedKeys,
    impls,
    paths::{NodePaths, Paths},
};

/// Where a node keeps its files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeLayout {
    /// In the launcher's own directories, where the single zebrad has always
    /// kept them ([`Paths::launcher_node`]): the first node, migrated from a
    /// single-node launcher or created at the first run.
    Launcher,
    /// In a folder of its own, `<data>/nodes/<id>` ([`Paths::node_folder`]).
    #[default]
    Folder,
}

/// Who sets a node's `network.cache_dir`, the folder zebrad keeps its peer
/// cache in (`<dir>/network/<network>.peers`). zebrad's default shares one
/// cache among every zebrad of the user, so each node Zeal creates gets its
/// own (docs/HERD.md, Peer diversity).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerCache {
    /// Not decided yet: the node was saved before Zeal set the key. Loading
    /// the list decides (`crate::settings::peer_cache::adopt`), and until then the key
    /// stays as written.
    #[default]
    Undecided,
    /// Zeal sets the key to the node's own folder ([`NodePaths::data_dir`]).
    Own,
    /// The node's `zebrad.toml` keeps the value its user gave it before Zeal
    /// set the key (`false`, or a folder), and Zeal leaves it alone.
    Kept,
}

/// A node as `launcher.json` stores it. [`NodeSpec::info`] is what the UI
/// sees of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSpec {
    pub id: NodeId,
    /// The name people see.
    pub name: String,
    pub kind: NodeKind,
    pub network: Network,
    #[serde(default)]
    pub program: NodeProgram,
    /// The data folder the user chose, whose `state` folder holds the chain;
    /// `None`: the layout's own ([`NodePaths::data_dir`]), so the folder
    /// follows the launcher's data directory if that ever moves.
    #[serde(default)]
    pub data_dir: Option<String>,
    /// The ports it listens on, one per role.
    pub ports: Vec<NodePort>,
    /// Start it when Zeal opens, once the first run is done.
    #[serde(default = "autostart_default")]
    pub autostart: bool,
    /// How long a requested stop may take before it is killed, in seconds.
    #[serde(default = "stop_grace_default")]
    pub stop_grace_secs: u64,
    pub layout: NodeLayout,
    /// Who sets `network.cache_dir`.
    #[serde(default)]
    pub peer_cache: PeerCache,
    /// Keeps only the recent blocks' transactions ([`NodeDraft::prune`]): Zakura only, set
    /// when the node is added, for good.
    #[serde(default)]
    pub prune: bool,
    /// Named by `zeal-headless`'s config file, which owns it: the file's reconcile changes or
    /// removes only such nodes (docs/HEADLESS.md).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_file: bool,
    /// Made by `zeal-headless`'s follow mode ([`crate::follow`]), which removes it with its data
    /// once its release leaves the window. Follow mode never touches a node without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub followed: bool,
}

fn autostart_default() -> bool {
    true
}

fn stop_grace_default() -> u64 {
    DEFAULT_STOP_GRACE_SECS
}

impl NodeSpec {
    /// The first node: the bundled zebrad on `network`, in the launcher's own
    /// directories, with the network's default ports. A fresh install starts
    /// with it, and a single-node launcher's settings become it.
    pub fn first(network: Network) -> Self {
        let kind = NodeKind::Zebrad;
        NodeSpec {
            id: NodeId::suggest(kind, network, &Vec::new()),
            name: NodeInfo::default_name(kind, network),
            kind,
            network,
            program: NodeProgram::Bundled,
            data_dir: None,
            ports: kind.default_ports(network),
            autostart: true,
            stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
            layout: NodeLayout::Launcher,
            peer_cache: PeerCache::Own,
            prune: false,
            from_file: false,
            followed: false,
        }
    }

    /// Where the node's own files are: its implementation's config file, pid file, cookie,
    /// log.
    pub fn paths(&self, launcher: &Paths) -> NodePaths {
        let files = match self.layout {
            NodeLayout::Launcher => launcher.launcher_node(),
            NodeLayout::Folder => launcher.node_folder(&self.id),
        };
        files.with_config_file(self.kind.config_file())
    }

    /// The node's data folder: the one the user chose, or its layout's.
    pub fn data_dir(&self, launcher: &Paths) -> PathBuf {
        match &self.data_dir {
            Some(dir) => PathBuf::from(dir),
            None => self.paths(launcher).data_dir().to_path_buf(),
        }
    }

    /// The node's chain state, `state.cache_dir`: the `state` folder in its
    /// data folder.
    pub fn state_dir(&self, launcher: &Paths) -> PathBuf {
        self.data_dir(launcher).join("state")
    }

    /// The node's port for `role`, if it has one.
    pub fn port(&self, role: PortRole) -> Option<u16> {
        self.ports
            .iter()
            .find(|port| port.role == role)
            .map(|port| port.port)
    }

    /// The folder of the node's peer cache, `network.cache_dir`, while Zeal
    /// sets it ([`PeerCache::Own`]): the node's own folder, so its peer file
    /// is `<folder>/network/<network>.peers`.
    pub fn peer_cache_dir(&self, launcher: &Paths) -> Option<PathBuf> {
        (self.peer_cache == PeerCache::Own).then(|| self.paths(launcher).data_dir().to_path_buf())
    }

    /// The `zebrad.toml` keys the launcher manages for the node: its network,
    /// its ports, its peer cache, its cookie and its state folder, and the keys
    /// only its implementation has ([`impls::Impl::own_keys`]). A role the
    /// node has no port for gets the network's default.
    pub fn managed_keys(&self, launcher: &Paths) -> ManagedKeys {
        let files = self.paths(launcher);
        let defaults = ManagedKeys::defaults(self.network, &files, self.state_dir(launcher));
        let loopback = |port: u16| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let mut keys = ManagedKeys {
            p2p_port: self.port(PortRole::P2p).unwrap_or(defaults.p2p_port),
            peer_cache_dir: self.peer_cache_dir(launcher),
            rpc_addr: self.port(PortRole::Rpc).map_or(defaults.rpc_addr, loopback),
            metrics_addr: self
                .port(PortRole::Metrics)
                .map_or(defaults.metrics_addr, loopback),
            health_addr: self
                .port(PortRole::Health)
                .map_or(defaults.health_addr, loopback),
            ..defaults
        };
        let quic = self.port(PortRole::Quic);
        impls::of(self.kind).own_keys(&mut keys, files.data_dir(), quic, self.prune);
        keys
    }

    /// The node as the UI sees it.
    pub fn info(&self, launcher: &Paths) -> NodeInfo {
        NodeInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            network: self.network,
            data_dir: self.data_dir(launcher).display().to_string(),
            own_folder: (self.layout == NodeLayout::Folder)
                .then(|| self.paths(launcher).data_dir().display().to_string()),
            ports: self.ports.clone(),
            program: self.program.clone(),
            autostart: self.autostart,
            stop_grace_secs: self.stop_grace_secs,
        }
    }
}

/// Why a node list cannot be kept.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NodeListError {
    /// A launcher needs at least one node.
    #[error("the node list is empty")]
    Empty,
    /// Two nodes have the same id.
    #[error("two nodes have the id {0}")]
    DuplicateId(NodeId),
    /// More than one node keeps its files in the launcher's own directories.
    #[error("more than one node keeps its files in the launcher's directories")]
    SharedFiles,
    /// A node has no name.
    #[error("the node {0} has no name")]
    NoName(NodeId),
    /// A node's stop grace period is outside the bounds.
    #[error("the stop grace period of {0} must be between {min} and {max} s", min = STOP_GRACE_SECS.start(), max = STOP_GRACE_SECS.end())]
    StopGrace(NodeId),
    /// A node runs a program of another kind: a bundled zebrad on a Zakura node.
    #[error("the node {0} runs a program of another kind")]
    KindMismatch(NodeId),
    /// A port is given twice, in one node or in two.
    #[error("the port {1} of {0} is given twice")]
    DuplicatePort(NodeId, u16),
    /// A node has a port of a role its kind does not listen on, or two of one role.
    #[error("the {} port {port} of {id} cannot be used: {why}", role.label())]
    BadRole {
        id: NodeId,
        role: PortRole,
        port: u16,
        why: &'static str,
    },
}

/// Checks the rules every saved node list keeps: at least one node, unique
/// ids, at most one node in the launcher's directories, a name each, stop
/// grace periods within bounds, programs of the node's kind, no port
/// given twice, and one port at most for each role its kind listens on.
pub fn check_list(nodes: &[NodeSpec]) -> Result<(), NodeListError> {
    if nodes.is_empty() {
        return Err(NodeListError::Empty);
    }
    for (index, node) in nodes.iter().enumerate() {
        if nodes[..index].iter().any(|other| other.id == node.id) {
            return Err(NodeListError::DuplicateId(node.id.clone()));
        }
        if node.name.trim().is_empty() {
            return Err(NodeListError::NoName(node.id.clone()));
        }
        if !STOP_GRACE_SECS.contains(&node.stop_grace_secs) {
            return Err(NodeListError::StopGrace(node.id.clone()));
        }
        // Zeal bundles zebrad only.
        if node.program.channel().is_some() && !node.kind.bundled() {
            return Err(NodeListError::KindMismatch(node.id.clone()));
        }
        let earlier = nodes[..index].iter().flat_map(|other| &other.ports);
        for (at, port) in node.ports.iter().enumerate() {
            let why = (port.port == 0)
                .then_some("pick a port above 0")
                .or_else(|| role_problem(node.kind, &node.ports[..at], port.role));
            if let Some(why) = why {
                let (id, role, port) = (node.id.clone(), port.role, port.port);
                return Err(NodeListError::BadRole {
                    id,
                    role,
                    port,
                    why,
                });
            }
            if earlier
                .clone()
                .chain(&node.ports[..at])
                .any(|p| p.port == port.port)
            {
                return Err(NodeListError::DuplicatePort(node.id.clone(), port.port));
            }
        }
    }
    let shared = nodes
        .iter()
        .filter(|node| node.layout == NodeLayout::Launcher)
        .count();
    if shared > 1 {
        return Err(NodeListError::SharedFiles);
    }
    Ok(())
}

/// Why a node could not be added, changed or removed. The message is for the
/// user, after "Could not add the node: " or the like.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NodeError {
    /// No node has the id.
    #[error("there is no node {0}")]
    NotFound(NodeId),
    /// The list already holds [`MAX_NODES`] nodes.
    #[error("Zeal runs at most {MAX_NODES} nodes")]
    TooMany,
    /// Pruning was asked for a kind that cannot prune.
    #[error("{0} nodes cannot be pruned")]
    NotPrunable(NodeKind),
    /// The bundled channel cannot be selected with the current version pins.
    #[error("the bundled {} channel is not available", .0.as_str())]
    ProgramUnavailable(ZebradChannel),
    /// A downloaded release, off Linux.
    #[error("Zebra and Zakura publish Linux binaries only")]
    ProgramNotOffered,
    /// A bundled program on a kind Zeal does not bundle.
    #[error("Zeal bundles zebrad only: pick a {program} program for a {0} node", program = .0.program())]
    NotBundled(NodeKind),
    /// A picked file that [`crate::impls::check_program`] refused, and why.
    #[error("{0}")]
    ProgramRefused(String),
    /// The node's name is empty.
    #[error("give the node a name")]
    NoName,
    /// The node's name is longer than [`NodeInfo::MAX_NAME_LEN`].
    #[error("the name is longer than {} characters", NodeInfo::MAX_NAME_LEN)]
    LongName,
    /// Another node has the name.
    #[error("another node is called {0:?}")]
    NameTaken(String),
    /// Another node has the id.
    #[error("another node has the id {0}")]
    IdTaken(NodeId),
    /// A removed node whose data was kept still has its folder under the id.
    #[error("the id {0} belongs to a removed node whose files are still in {1}")]
    IdHasFiles(NodeId, String),
    /// The node lacks a port its kind listens on.
    #[error("the node needs a {} port", .0.label())]
    MissingPort(PortRole),
    /// A port is 0 or listed twice.
    #[error("the {} port {port} cannot be used: {why}", role.label())]
    BadPort {
        role: PortRole,
        port: u16,
        why: &'static str,
    },
    /// Another node has the port.
    #[error("the {} port {port} is {holder}'s", role.label())]
    PortTaken {
        role: PortRole,
        port: u16,
        holder: String,
    },
    /// Another program on this computer has the port.
    #[error("the {} port {port} is in use by another program", role.label())]
    PortInUse { role: PortRole, port: u16 },
    /// The system keeps the port from Zeal's nodes: on Unix, one below 1024.
    #[error("the system does not let Zeal's nodes use the {} port {port}", role.label())]
    PortDenied { role: PortRole, port: u16 },
    /// The data folder is not an absolute path.
    #[error("the data folder {0:?} is not an absolute path")]
    RelativeDataDir(String),
    /// The data folder, or its chain state, is another node's or overlaps it.
    #[error("{dir} is {holder}'s data folder, or overlaps it")]
    DataDirTaken { dir: String, holder: String },
    /// The data folder, or its chain state, is a removed node's whose files
    /// are still being deleted.
    #[error(
        "{dir} overlaps the data of {holder}, which was removed and is still being deleted: \
         try again once that has finished"
    )]
    DataDirDeleting { dir: String, holder: String },
    /// A Zakura node's chain state folder holds zebrad's database ([`check_zakura_state`]).
    #[error(
        "{0} holds a zebrad database{or_zakura}, which Zakura would convert into its own: choose \
         another folder",
        or_zakura = if .0.ends_with("v30") { " (or a Zakura 1.8 one: both are v30)" } else { "" }
    )]
    ZebradState(String),
    /// The stop grace period is out of bounds.
    #[error("the stop grace period of {0} s must be between {min} and {max} s", min = STOP_GRACE_SECS.start(), max = STOP_GRACE_SECS.end())]
    StopGrace(u64),
    /// The node is the only one.
    #[error("Zeal needs a node: add another before removing {0}")]
    LastNode(String),
    /// The node left the list, but some of its files could not be deleted:
    /// not a refusal, so the message says what happened.
    #[error("{name} was removed, but {path} could not be deleted: {why}")]
    LeftBehind {
        name: String,
        path: String,
        why: String,
    },
    /// Something else is under way on the node, or a file operation failed.
    #[error("{0}")]
    Failed(String),
    /// The registry has shut down.
    #[error("Zeal is shutting down")]
    Closed,
}

/// The rules for a node's name: not empty once trimmed, at most
/// [`NodeInfo::MAX_NAME_LEN`] characters, and no other node's (ignoring case).
/// Returns the trimmed name.
fn check_name<'a>(
    name: &str,
    others: impl IntoIterator<Item = &'a NodeSpec>,
) -> Result<String, NodeError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(NodeError::NoName);
    }
    if name.chars().count() > NodeInfo::MAX_NAME_LEN {
        return Err(NodeError::LongName);
    }
    if others
        .into_iter()
        .any(|other| other.name.trim().to_lowercase() == name.to_lowercase())
    {
        return Err(NodeError::NameTaken(name.to_string()));
    }
    Ok(name.to_string())
}

/// Refuses a program this release does not offer a node of `kind`: a bundled channel on a kind
/// Zeal does not bundle or that the pins make unavailable, a release off Linux, or a release
/// tag that cannot name a folder. A picked file passes: the registry checked it by running it
/// ([`crate::impls::check_program`]). A release is downloaded and verified as the node starts.
fn check_offered(kind: NodeKind, program: &NodeProgram) -> Result<(), NodeError> {
    match (program, program.channel()) {
        (_, Some(_)) if !kind.bundled() => Err(NodeError::NotBundled(kind)),
        (_, Some(channel)) if channel.is_available() => Ok(()),
        (_, Some(channel)) => Err(NodeError::ProgramUnavailable(channel)),
        (NodeProgram::File { .. }, None) => Ok(()),
        #[cfg(target_os = "linux")]
        (NodeProgram::Release { tag }, None) if crate::releases::is_tag(tag) => Ok(()),
        #[cfg(target_os = "linux")]
        (NodeProgram::Release { tag }, None) => Err(NodeError::ProgramRefused(format!(
            "{tag:?} is not a release tag"
        ))),
        (_, None) => Err(NodeError::ProgramNotOffered),
    }
}

/// The node that has `port`, among `nodes`.
fn holder_of(nodes: &[NodeSpec], port: u16) -> Option<&NodeSpec> {
    nodes
        .iter()
        .find(|node| node.ports.iter().any(|held| held.port == port))
}

/// The ports a new node of `kind` on `network` gets: the kind's defaults, moved
/// out of the way of every node's ports and of the other network's defaults
/// ([`node_ports`]), and then of ports another program on this computer holds
/// (`in_use`).
pub fn assign_free_ports(
    kind: NodeKind,
    network: Network,
    nodes: &[NodeSpec],
    in_use: &dyn Fn(PortRole, u16) -> bool,
) -> Vec<NodePort> {
    let mut taken: Vec<u16> = nodes
        .iter()
        .flat_map(|node| node.ports.iter().map(|port| port.port))
        .collect();
    // Each round skips at least one port more; give up after a few rounds and
    // let the start report what is still taken.
    for _ in 0..16 {
        let ports = node_ports(kind, network, &taken);
        let busy: Vec<u16> = ports
            .iter()
            .filter(|port| in_use(port.role, port.port))
            .map(|port| port.port)
            .collect();
        if busy.is_empty() {
            return ports;
        }
        taken.extend(busy);
    }
    node_ports(kind, network, &taken)
}

/// Gives each of `nodes` a port for every role its kind listens on that it has none for, as a
/// node saved before Zeal gave the role a port: the one [`assign_free_ports`] gives the role,
/// out of the way of every node's ports, those given here included. Whether any node got one.
pub fn add_missing_ports(nodes: &mut [NodeSpec], in_use: &dyn Fn(PortRole, u16) -> bool) -> bool {
    let mut added = false;
    for index in 0..nodes.len() {
        let node = &nodes[index];
        let roles = node.kind.default_ports(node.network);
        if roles.iter().all(|port| node.port(port.role).is_some()) {
            continue;
        }
        let free = assign_free_ports(node.kind, node.network, nodes, in_use);
        let node = &mut nodes[index];
        let missing = free
            .into_iter()
            .filter(|port| node.port(port.role).is_none());
        node.ports.extend(missing.collect::<Vec<_>>());
        added = true;
    }
    added
}

/// Gives the first of `nodes`, while the first run sets it up, the ports [`assign_free_ports`]
/// gives it beside the others when another program holds one of its own (`in_use`): it was
/// made with its kind's defaults, unprobed. Whether they moved.
pub fn free_first_ports(nodes: &mut [NodeSpec], in_use: &dyn Fn(PortRole, u16) -> bool) -> bool {
    let Some((first, others)) = nodes.split_first_mut() else {
        return false;
    };
    if !first.ports.iter().any(|port| in_use(port.role, port.port)) {
        return false;
    }
    first.ports = assign_free_ports(first.kind, first.network, others, in_use);
    true
}

/// Why a port of `role` does not belong in a node of `kind` beside the `earlier` ones: the kind
/// does not listen on it, or an earlier port has the role.
pub(crate) fn role_problem(
    kind: NodeKind,
    earlier: &[NodePort],
    role: PortRole,
) -> Option<&'static str> {
    if !(kind.default_ports(Network::Mainnet).iter()).any(|port| port.role == role) {
        Some("this kind of node does not listen on it")
    } else if earlier.iter().any(|port| port.role == role) {
        Some("the node has a port for it already")
    } else {
        None
    }
}

/// Refuses `ports` for a node of `kind` on `network` that leave out a role the
/// kind listens on, give a role twice or one the kind does not listen on, or give
/// a port that is zero, given twice, one of the `others`' or held by another
/// program on this computer (`in_use`).
fn check_ports(
    kind: NodeKind,
    network: Network,
    ports: &[NodePort],
    others: &[NodeSpec],
    in_use: &dyn Fn(PortRole, u16) -> bool,
) -> Result<(), NodeError> {
    for wanted in kind.default_ports(network) {
        if !ports.iter().any(|port| port.role == wanted.role) {
            return Err(NodeError::MissingPort(wanted.role));
        }
    }
    for (index, port) in ports.iter().enumerate() {
        let bad = |why| NodeError::BadPort {
            role: port.role,
            port: port.port,
            why,
        };
        if port.port == 0 {
            return Err(bad("pick a port above 0"));
        }
        if let Some(why) = role_problem(kind, &ports[..index], port.role) {
            return Err(bad(why));
        }
        if let Some(why) = port_role_problem(port.role, port.port) {
            return Err(bad(why));
        }
        if ports[..index].iter().any(|other| other.port == port.port) {
            return Err(bad("it is given twice"));
        }
        if let Some(holder) = holder_of(others, port.port) {
            return Err(NodeError::PortTaken {
                role: port.role,
                port: port.port,
                holder: holder.name.clone(),
            });
        }
        if in_use(port.role, port.port) {
            return Err(NodeError::PortInUse {
                role: port.role,
                port: port.port,
            });
        }
    }
    Ok(())
}

/// Whether two chain state folders are the same or one holds the other.
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The node `draft` describes, checked against the `nodes` there are: at most
/// [`MAX_NODES`], a kind this release adds, a free name and id (none of
/// another node, and none whose folder a removed node left behind), ports no
/// other node has and no other program holds (`in_use`), and a data folder
/// that [`check_data_dir`] accepts. What the draft leaves out is filled in:
/// the first free id, the kind's default ports moved out of the way, and a
/// folder of its own under [`Paths::nodes_dir`].
pub fn plan_new_node(
    draft: &NodeDraft,
    nodes: &[NodeSpec],
    paths: &Paths,
    in_use: &dyn Fn(PortRole, u16) -> bool,
) -> Result<NodeSpec, NodeError> {
    if nodes.len() >= MAX_NODES {
        return Err(NodeError::TooMany);
    }
    if draft.prune && !impls::of(draft.kind).prunable {
        return Err(NodeError::NotPrunable(draft.kind));
    }
    check_offered(draft.kind, &draft.program)?;
    let name = check_name(&draft.name, nodes)?;
    let has_files = |id: &NodeId| paths.node_folder(id).data_dir().exists();
    let id = match &draft.id {
        Some(id) => {
            if nodes.iter().any(|node| &node.id == id) {
                return Err(NodeError::IdTaken(id.clone()));
            }
            if has_files(id) {
                let folder = paths.node_folder(id).data_dir().display().to_string();
                return Err(NodeError::IdHasFiles(id.clone(), folder));
            }
            id.clone()
        }
        None => {
            let mut taken: Vec<NodeId> = nodes.iter().map(|node| node.id.clone()).collect();
            loop {
                let id = NodeId::suggest(draft.kind, draft.network, &taken);
                if !has_files(&id) {
                    break id;
                }
                taken.push(id);
            }
        }
    };
    let ports = match &draft.ports {
        None => assign_free_ports(draft.kind, draft.network, nodes, in_use),
        Some(ports) => {
            check_ports(draft.kind, draft.network, ports, nodes, in_use)?;
            ports.clone()
        }
    };
    if let Some(dir) = &draft.data_dir
        && !Path::new(dir).is_absolute()
    {
        return Err(NodeError::RelativeDataDir(dir.clone()));
    }
    let node = NodeSpec {
        id,
        name,
        kind: draft.kind,
        network: draft.network,
        program: draft.program.clone(),
        data_dir: draft.data_dir.clone(),
        ports,
        autostart: draft.autostart,
        stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
        layout: NodeLayout::Folder,
        peer_cache: PeerCache::Own,
        prune: draft.prune,
        from_file: false,
        followed: false,
    };
    check_data_dir(&node, nodes, paths, &Path::to_path_buf)?;
    Ok(node)
}

/// The ids whose `<data>/nodes/<id>` exists: [`plan_new_node`] gives none of
/// them to a new node, so a removed node's kept folder holds its id back. The
/// add-node dialog shows the id and folder a new node gets from these and the
/// listed nodes'. A folder name is lowercased before it is read as an id and
/// then looked up as `plan_new_node` does, so a case-insensitive disk holds
/// back what it would. Reads the disk; nothing when the folder cannot be read.
pub fn ids_with_files(paths: &Paths) -> Vec<NodeId> {
    let Ok(entries) = std::fs::read_dir(paths.nodes_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|name| NodeId::new(name.to_ascii_lowercase()))
        .filter(|id| paths.node_folder(id).data_dir().exists())
        .collect()
}

/// Refuses a data folder that is another node's, whose chain state is
/// another node's or holds it or lies inside it, or that lies in another
/// node's own folder, which that node's removal deletes whole (and the other
/// way round), or in the first node's history folder, which its removal or
/// the deletion of its data deletes whole too. Every folder is mapped by `resolve` before it is compared:
/// [`crate::firstrun::resolve`] tells two spellings of one folder (through a
/// symbolic link, a junction or a substituted drive) apart from two folders,
/// but reads the disk, which can hang on a dead network mount;
/// `&Path::to_path_buf` compares them as written.
pub fn check_data_dir(
    node: &NodeSpec,
    others: &[NodeSpec],
    paths: &Paths,
    resolve: &dyn Fn(&Path) -> PathBuf,
) -> Result<(), NodeError> {
    let others = others.iter().filter(|other| other.id != node.id);
    match data_dir_clash(node, others, paths, resolve) {
        Some(holder) => Err(NodeError::DataDirTaken {
            dir: node.data_dir(paths).display().to_string(),
            holder: holder.name.clone(),
        }),
        None => Ok(()),
    }
}

/// Refuses a Zakura node whose chain state folder holds a zebrad database: `state/v26` (zebrad
/// 1.9 to 2.3), `v27` (2.4 to 5), `v28` (6), `v29` (7) or `v30` (8). Zakura renames the newest
/// database older than its own format into it (1.9.1's `v32`), walking down to `v26` but not to
/// `v25`, and zebrad could not read it again. Zakura 1.8 wrote `v30` too, so its folder is
/// refused as well: the smaller harm. Zakura's later ones (`v31` and up) are its own, which it
/// upgrades. Reads the disk.
pub fn check_zakura_state(node: &NodeSpec, paths: &Paths) -> Result<(), NodeError> {
    if node.kind != NodeKind::Zakura {
        return Ok(());
    }
    let databases = node.state_dir(paths).join("state");
    let mut zebrads = (26..=30).map(|version| databases.join(format!("v{version}")));
    match zebrads.find(|db| db.exists()) {
        Some(db) => Err(NodeError::ZebradState(db.display().to_string())),
        None => Ok(()),
    }
}

/// The first of `others` whose files `node`'s data folder reaches by the
/// rules of [`check_data_dir`], with every folder mapped by `resolve`. Unlike
/// the checks, it compares a node with the same id too: a removed node's id
/// can be a new node's.
pub fn data_dir_clash<'a>(
    node: &NodeSpec,
    others: impl IntoIterator<Item = &'a NodeSpec>,
    paths: &Paths,
    resolve: &dyn Fn(&Path) -> PathBuf,
) -> Option<&'a NodeSpec> {
    let data = resolve(&node.data_dir(paths));
    let state = resolve(&node.state_dir(paths));
    // What removing a node with its data deletes whole besides its chain state: its own
    // folder, or for the first node, whose folder is the launcher's and stays, its history.
    let own_folder = |spec: &NodeSpec| {
        let files = spec.paths(paths);
        resolve(&match spec.layout {
            NodeLayout::Folder => files.data_dir().to_path_buf(),
            NodeLayout::Launcher => files.history_dir(),
        })
    };
    let own = own_folder(node);
    others.into_iter().find(|other| {
        let other_data = resolve(&other.data_dir(paths));
        other_data == data
            || overlaps(&resolve(&other.state_dir(paths)), &state)
            || data.starts_with(own_folder(other))
            || other_data.starts_with(&own)
    })
}

/// `node` with `update` applied, checked against the `others`: a free name,
/// a stop grace within bounds, a new program this release offers (taken at
/// the next start), for a new network the ports [`assign_free_ports`] gives
/// on it, with a default name following the network, and new ports that
/// [`check_ports`] accepts. A port in `held` is not probed (`in_use`) for the
/// same protocol (UDP for [`PortRole::Quic`], TCP for the others), so a running
/// node can be changed: pass the running process's launched ports, or `&[]`
/// when the node is stopped so every port is probed against the OS. With
/// `rename`, a node in the launcher's directories also takes the network's id
/// (the first run, before anything ran or could depend on the node).
pub fn plan_update(
    node: &NodeSpec,
    update: &NodeUpdate,
    others: &[NodeSpec],
    rename: bool,
    held: &[NodePort],
    in_use: &dyn Fn(PortRole, u16) -> bool,
) -> Result<NodeSpec, NodeError> {
    let same_proto = |a: PortRole, b: PortRole| (a == PortRole::Quic) == (b == PortRole::Quic);
    let in_use = |role, port| {
        !held
            .iter()
            .any(|own| own.port == port && same_proto(own.role, role))
            && in_use(role, port)
    };
    let mut next = node.clone();
    if let Some(name) = &update.name {
        next.name = check_name(name, others)?;
    }
    if let Some(autostart) = update.autostart {
        next.autostart = autostart;
    }
    if let Some(secs) = update.stop_grace_secs {
        if !STOP_GRACE_SECS.contains(&secs) {
            return Err(NodeError::StopGrace(secs));
        }
        next.stop_grace_secs = secs;
    }
    if let Some(program) = &update.program
        && *program != node.program
    {
        check_offered(node.kind, program)?;
        next.program = program.clone();
    }
    if let Some(network) = update.network
        && network != node.network
    {
        next.network = network;
        next.ports = assign_free_ports(node.kind, network, others, &in_use);
        if update.name.is_none() && NodeInfo::is_default_name(&node.name, node.kind, node.network) {
            let names: Vec<&str> = others.iter().map(|other| other.name.as_str()).collect();
            next.name = NodeInfo::unique_default_name(node.kind, network, names);
        }
        if rename && node.layout == NodeLayout::Launcher {
            let ids: Vec<NodeId> = others.iter().map(|other| other.id.clone()).collect();
            next.id = NodeId::suggest(node.kind, network, &ids);
        }
    }
    if let Some(ports) = &update.ports {
        check_ports(node.kind, next.network, ports, others, &in_use)?;
        next.ports = ports.clone();
    }
    if update.from_file {
        (next.from_file, next.followed) = (true, false);
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use launcher_types::{REFUSED_P2P_PORTS, RESERVED_PORTS, ZebradChannel};

    use super::*;

    #[test]
    fn the_first_node_keeps_the_single_nodes_files_and_ports() {
        let paths = Paths::under("/root");
        let node = NodeSpec::first(Network::Testnet);
        assert_eq!(node.id.as_str(), "zebrad-testnet");
        assert_eq!(node.name, "Zebra · Testnet");
        assert_eq!(node.paths(&paths), paths.launcher_node());
        assert_eq!(node.state_dir(&paths), paths.data_dir().join("state"));
        let keys = node.managed_keys(&paths);
        assert_eq!(
            keys,
            ManagedKeys {
                peer_cache_dir: Some(paths.data_dir().to_path_buf()),
                ..ManagedKeys::defaults(
                    Network::Testnet,
                    &paths.launcher_node(),
                    paths.launcher_node().default_state_dir()
                )
            },
            "the managed keys of a single-node launcher, with a peer cache of its own"
        );
        let info = node.info(&paths);
        assert_eq!(info.data_dir, paths.data_dir().display().to_string());
        assert_eq!(
            info.own_folder, None,
            "the launcher's files are not the node's"
        );
        assert_eq!(info.port(PortRole::P2p), Some(18233));
    }

    #[test]
    fn a_node_in_its_own_folder_gets_its_own_ports_cookie_and_state() {
        let paths = Paths::under("/root");
        let node = NodeSpec {
            id: NodeId::new("zebrad-mainnet-2").unwrap(),
            layout: NodeLayout::Folder,
            ports: vec![
                NodePort {
                    role: PortRole::P2p,
                    port: 18233,
                },
                NodePort {
                    role: PortRole::Rpc,
                    port: 18232,
                },
                NodePort {
                    role: PortRole::Metrics,
                    port: 19999,
                },
                NodePort {
                    role: PortRole::Health,
                    port: 28080,
                },
            ],
            ..NodeSpec::first(Network::Mainnet)
        };
        let folder = paths.nodes_dir().join("zebrad-mainnet-2");
        let keys = node.managed_keys(&paths);
        assert_eq!(keys.p2p_port, 18233);
        assert_eq!(keys.rpc_addr.to_string(), "127.0.0.1:18232");
        assert_eq!(keys.metrics_addr.to_string(), "127.0.0.1:19999");
        assert_eq!(keys.health_addr.to_string(), "127.0.0.1:28080");
        assert_eq!(keys.cookie_dir, folder.join("rpc"));
        assert_eq!(keys.state_dir, folder.join("state"));
        assert_eq!(keys.peer_cache_dir, Some(folder.clone()));
        // A chosen data folder holds the state, not the node's own files or its peers.
        let moved = NodeSpec {
            data_dir: Some("/big/disk".into()),
            ..node
        };
        assert_eq!(moved.state_dir(&paths), PathBuf::from("/big/disk/state"));
        assert_eq!(moved.peer_cache_dir(&paths), Some(folder.clone()));
        // A node that kept its own value is left alone.
        let kept = NodeSpec {
            peer_cache: PeerCache::Kept,
            ..moved.clone()
        };
        assert_eq!(kept.managed_keys(&paths).peer_cache_dir, None);
        assert_eq!(
            moved.paths(&paths).zebrad_config(),
            folder.join("zebrad.toml")
        );
        let info = moved.info(&paths);
        assert_eq!(info.data_dir, "/big/disk");
        assert_eq!(info.own_folder, Some(folder.display().to_string()));
    }

    fn draft(network: Network, name: &str) -> NodeDraft {
        NodeDraft {
            kind: NodeKind::Zebrad,
            network,
            name: name.into(),
            id: None,
            ports: None,
            data_dir: None,
            program: NodeProgram::Bundled,
            autostart: true,
            prune: false,
        }
    }

    fn port(role: PortRole, port: u16) -> NodePort {
        NodePort { role, port }
    }

    fn nothing_in_use(_: PortRole, _: u16) -> bool {
        false
    }

    #[test]
    fn a_new_node_gets_its_own_id_ports_and_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let first = NodeSpec::first(Network::Mainnet);
        let nodes = [first.clone()];

        // A Testnet node takes Testnet's defaults: nothing else has them.
        let testnet = plan_new_node(
            &draft(Network::Testnet, "Zebra · Testnet"),
            &nodes,
            &paths,
            &nothing_in_use,
        )
        .expect("a Testnet node");
        assert_eq!(testnet.id.as_str(), "zebrad-testnet");
        assert_eq!(testnet.layout, NodeLayout::Folder);
        // Testnet's own P2P and RPC defaults; the metrics port is 9999 on both
        // networks, so it moves.
        let numbers: Vec<u16> = testnet.ports.iter().map(|port| port.port).collect();
        assert_eq!(numbers, [18233, 18232, 19999, 18080]);
        assert_eq!(
            testnet.paths(&paths),
            paths.node_folder(&testnet.id),
            "a folder of its own"
        );

        // A second Mainnet node moves out of the first's way, and off Testnet's
        // defaults.
        let second = plan_new_node(
            &draft(Network::Mainnet, "Zebra · Mainnet 2"),
            &nodes,
            &paths,
            &nothing_in_use,
        )
        .expect("a second Mainnet node");
        assert_eq!(second.id.as_str(), "zebrad-mainnet-2");
        let numbers: Vec<u16> = second.ports.iter().map(|port| port.port).collect();
        assert_eq!(numbers, [28233, 28232, 19999, 28080]);

        // A port another program holds is skipped too.
        let held = |_: PortRole, port: u16| port == 28232;
        let around = plan_new_node(
            &draft(Network::Mainnet, "Zebra · Mainnet 2"),
            &nodes,
            &paths,
            &held,
        )
        .expect("ports around the held one");
        assert_eq!(around.port(PortRole::Rpc), Some(38232));
        assert!(!around.ports.iter().any(|port| port.port == 28232));

        // The folder a removed node left behind keeps its id from being reused.
        std::fs::create_dir_all(paths.node_folder(&testnet.id).data_dir()).expect("mkdir");
        let next = plan_new_node(
            &draft(Network::Testnet, "Zebra · Testnet"),
            &nodes,
            &paths,
            &nothing_in_use,
        )
        .expect("the next id");
        assert_eq!(next.id.as_str(), "zebrad-testnet-2");
        let asked = NodeDraft {
            id: Some(testnet.id.clone()),
            ..draft(Network::Testnet, "Zebra · Testnet")
        };
        assert!(matches!(
            plan_new_node(&asked, &nodes, &paths, &nothing_in_use),
            Err(NodeError::IdHasFiles(id, _)) if id == testnet.id
        ));
    }

    #[test]
    fn the_ids_with_files_are_the_ones_a_new_node_skips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let nodes = [NodeSpec::first(Network::Mainnet)];
        let id = |id: &str| NodeId::new(id).expect("a valid id");
        // No nodes folder yet: nothing is held back.
        assert!(ids_with_files(&paths).is_empty());

        // A removed node kept its folder, and a file that is no node's sits beside it.
        std::fs::create_dir_all(paths.node_folder(&id("zebrad-testnet")).data_dir())
            .expect("mkdir");
        std::fs::write(paths.nodes_dir().join("Not An Id"), "").expect("write");
        assert_eq!(ids_with_files(&paths), [id("zebrad-testnet")]);

        // The dialog suggests the id `plan_new_node` gives, from the listed nodes and these.
        let listed = nodes.iter().map(|node| &node.id);
        let with_files = ids_with_files(&paths);
        let shown = NodeId::suggest(
            NodeKind::Zebrad,
            Network::Testnet,
            listed.chain(&with_files),
        );
        let planned = plan_new_node(
            &draft(Network::Testnet, "Zebra · Testnet"),
            &nodes,
            &paths,
            &nothing_in_use,
        )
        .expect("a Testnet node");
        assert_eq!(planned.id, id("zebrad-testnet-2"));
        assert_eq!(shown, planned.id);
    }

    #[test]
    fn new_nodes_accept_each_available_bundled_channel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let mut nodes = vec![NodeSpec::first(Network::Mainnet)];
        for channel in ZebradChannel::ALL {
            let program = NodeProgram::from_channel(channel);
            let requested = NodeDraft {
                program: program.clone(),
                ..draft(Network::Testnet, &format!("Zebra {}", channel.as_str()))
            };
            let planned = plan_new_node(&requested, &nodes, &paths, &nothing_in_use);
            if channel.is_available() {
                let node = planned.expect("an available bundled channel");
                assert_eq!(node.program, program);
                nodes.push(node);
            } else {
                assert_eq!(planned, Err(NodeError::ProgramUnavailable(channel)));
            }
        }
        // A picked file, which the registry ran first, is either kind's; a bundled program is
        // zebrad's only; a release, by any tag that can name a folder, on Linux only.
        let plan = |kind, program| {
            let requested = NodeDraft {
                kind,
                program,
                ..draft(Network::Testnet, "Picked")
            };
            plan_new_node(&requested, &nodes, &paths, &nothing_in_use).map(|node| node.program)
        };
        for kind in NodeKind::ALL {
            assert_eq!(plan(kind, picked()), Ok(picked()), "{kind:?}");
        }
        assert_eq!(
            plan(NodeKind::Zakura, NodeProgram::Bundled),
            Err(NodeError::NotBundled(NodeKind::Zakura))
        );
        #[cfg(target_os = "linux")]
        {
            assert_eq!(plan(NodeKind::Zakura, release()), Ok(release()));
            let traversal = NodeProgram::Release {
                tag: "../v1".into(),
            };
            let refused = plan(NodeKind::Zebrad, traversal);
            assert!(
                matches!(refused, Err(NodeError::ProgramRefused(_))),
                "{refused:?}"
            );
        }
        #[cfg(not(target_os = "linux"))]
        assert_eq!(
            plan(NodeKind::Zebrad, release()),
            Err(NodeError::ProgramNotOffered)
        );
    }

    fn picked() -> NodeProgram {
        NodeProgram::File {
            path: "/opt/zebrad".into(),
        }
    }

    /// A downloaded release.
    fn release() -> NodeProgram {
        NodeProgram::Release {
            tag: "v7.3.0".into(),
        }
    }

    #[test]
    fn an_update_changes_the_program_to_another_bundled_channel_a_picked_file_or_a_release() {
        let node = NodeSpec::first(Network::Mainnet);
        let plan = |update: NodeUpdate| {
            plan_update(&node, &update, &[], false, &node.ports, &nothing_in_use)
        };
        let kept = plan(NodeUpdate {
            name: Some("Archive".into()),
            network: Some(Network::Testnet),
            ..NodeUpdate::default()
        })
        .expect("update");
        assert_eq!(kept.program, node.program, "kept unless asked");
        let to = |program: NodeProgram| NodeUpdate {
            program: Some(program),
            ..NodeUpdate::default()
        };
        for channel in [ZebradChannel::Beta, ZebradChannel::Nightly] {
            let program = NodeProgram::from_channel(channel);
            let moved = plan(to(program.clone())).map(|node| node.program);
            if channel.is_available() {
                assert_eq!(moved, Ok(program.clone()), "another bundled channel");
            } else {
                assert_eq!(moved, Err(NodeError::ProgramUnavailable(channel)));
            }
            // A node on a channel the pins no longer offer keeps it through other changes.
            let holder = NodeSpec {
                program: program.clone(),
                ..node.clone()
            };
            let renamed = NodeUpdate {
                name: Some("Archive".into()),
                ..to(program.clone())
            };
            assert_eq!(
                plan_update(
                    &holder,
                    &renamed,
                    &[],
                    false,
                    &holder.ports,
                    &nothing_in_use
                )
                .map(|node| node.program),
                Ok(program)
            );
        }
        assert_eq!(plan(to(picked())).map(|node| node.program), Ok(picked()));
        #[cfg(target_os = "linux")]
        assert_eq!(plan(to(release())).map(|node| node.program), Ok(release()));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(plan(to(release())), Err(NodeError::ProgramNotOffered));
        // A node that has one already (from a hand edit) keeps it through other changes.
        let holder = NodeSpec {
            program: release(),
            ..node.clone()
        };
        assert!(
            plan_update(
                &holder,
                &to(release()),
                &[],
                false,
                &holder.ports,
                &nothing_in_use
            )
            .is_ok()
        );
    }

    #[test]
    fn a_draft_that_breaks_a_rule_is_refused() {
        // An absolute root on every OS: a draft's folder must be absolute, and "/root" is
        // not on Windows.
        let paths = Paths::under(if cfg!(windows) { r"C:\root" } else { "/root" });
        let first = NodeSpec::first(Network::Mainnet);
        let nodes = vec![first.clone()];
        let refused = |draft: NodeDraft| {
            plan_new_node(&draft, &nodes, &paths, &nothing_in_use).expect_err("refused")
        };
        assert_eq!(
            refused(NodeDraft {
                kind: NodeKind::Zakura,
                ..draft(Network::Mainnet, "Zakura")
            }),
            NodeError::NotBundled(NodeKind::Zakura)
        );
        assert_eq!(
            refused(NodeDraft {
                prune: true,
                ..draft(Network::Testnet, "Pruned")
            }),
            NodeError::NotPrunable(NodeKind::Zebrad)
        );
        assert_eq!(refused(draft(Network::Testnet, "  ")), NodeError::NoName);
        assert_eq!(
            refused(draft(
                Network::Testnet,
                &"x".repeat(NodeInfo::MAX_NAME_LEN + 1)
            )),
            NodeError::LongName
        );
        assert_eq!(
            refused(draft(Network::Testnet, "zebra · MAINNET")),
            NodeError::NameTaken("zebra · MAINNET".into())
        );
        assert_eq!(
            refused(NodeDraft {
                id: Some(first.id.clone()),
                ..draft(Network::Mainnet, "Another")
            }),
            NodeError::IdTaken(first.id.clone())
        );
        // Ports: another node's, given twice, 0, missing a role, another program's.
        let ports = |list: &[(PortRole, u16)]| {
            Some(
                list.iter()
                    .map(|&(role, n)| port(role, n))
                    .collect::<Vec<_>>(),
            )
        };
        let with_ports = |list: &[(PortRole, u16)]| NodeDraft {
            ports: ports(list),
            ..draft(Network::Testnet, "Zebra · Testnet")
        };
        assert_eq!(
            refused(with_ports(&[
                (PortRole::P2p, 18233),
                (PortRole::Rpc, 8232),
                (PortRole::Metrics, 19999),
                (PortRole::Health, 18080)
            ])),
            NodeError::PortTaken {
                role: PortRole::Rpc,
                port: 8232,
                holder: first.name.clone()
            }
        );
        assert!(matches!(
            refused(with_ports(&[
                (PortRole::P2p, 18233),
                (PortRole::Rpc, 18233),
                (PortRole::Metrics, 19999),
                (PortRole::Health, 18080)
            ])),
            NodeError::BadPort { port: 18233, .. }
        ));
        assert!(matches!(
            refused(with_ports(&[
                (PortRole::P2p, 0),
                (PortRole::Rpc, 18232),
                (PortRole::Metrics, 19999),
                (PortRole::Health, 18080)
            ])),
            NodeError::BadPort { port: 0, .. }
        ));
        assert_eq!(
            refused(with_ports(&[
                (PortRole::P2p, 18233),
                (PortRole::Rpc, 18232)
            ])),
            NodeError::MissingPort(PortRole::Metrics)
        );
        // M4 review: a role given twice, or one a zebrad does not listen on, was saved, and
        // probed before every start.
        for (extra, why) in [
            ((PortRole::P2p, 30000), "the node has a port for it already"),
            (
                (PortRole::Quic, 18234),
                "this kind of node does not listen on it",
            ),
        ] {
            let (role, port) = extra;
            assert_eq!(
                refused(with_ports(&[
                    (PortRole::P2p, 18233),
                    (PortRole::Rpc, 18232),
                    (PortRole::Metrics, 19999),
                    (PortRole::Health, 18080),
                    extra
                ])),
                NodeError::BadPort { role, port, why }
            );
        }
        let held = |_: PortRole, port: u16| port == 18232;
        assert_eq!(
            plan_new_node(
                &with_ports(&[
                    (PortRole::P2p, 18233),
                    (PortRole::Rpc, 18232),
                    (PortRole::Metrics, 19999),
                    (PortRole::Health, 18080)
                ]),
                &nodes,
                &paths,
                &held
            ),
            Err(NodeError::PortInUse {
                role: PortRole::Rpc,
                port: 18232
            })
        );
        // Data folders: another node's, one inside another's chain state, a relative one.
        let with_dir = |dir: &str| NodeDraft {
            data_dir: Some(dir.into()),
            ..draft(Network::Testnet, "Zebra · Testnet")
        };
        let launcher_data = paths.data_dir().display().to_string();
        assert!(matches!(
            refused(with_dir(&launcher_data)),
            NodeError::DataDirTaken { holder, .. } if holder == first.name
        ));
        let inside = paths.data_dir().join("state").join("mine");
        assert!(matches!(
            refused(with_dir(inside.to_str().unwrap())),
            NodeError::DataDirTaken { .. }
        ));
        assert!(matches!(
            refused(with_dir("relative/folder")),
            NodeError::RelativeDataDir(_)
        ));
        // A folder of its own elsewhere is fine.
        let big = if cfg!(windows) {
            r"D:\big\testnet"
        } else {
            "/mnt/big/testnet"
        };
        let elsewhere = plan_new_node(&with_dir(big), &nodes, &paths, &nothing_in_use)
            .expect("a folder elsewhere");
        assert_eq!(
            elsewhere.state_dir(&paths),
            PathBuf::from(big).join("state")
        );
        // At most MAX_NODES.
        let full: Vec<NodeSpec> = (0..MAX_NODES)
            .map(|n| NodeSpec {
                id: NodeId::new(format!("node-{n}")).unwrap(),
                name: format!("Node {n}"),
                ..first.clone()
            })
            .collect();
        assert_eq!(
            plan_new_node(
                &draft(Network::Testnet, "One more"),
                &full,
                &paths,
                &nothing_in_use
            ),
            Err(NodeError::TooMany)
        );
    }

    #[test]
    fn a_data_folder_in_another_nodes_own_folder_is_refused() {
        let paths = Paths::under(if cfg!(windows) { r"C:\root" } else { "/root" });
        let elsewhere = PathBuf::from(if cfg!(windows) { r"D:\big" } else { "/mnt/big" });
        let first = NodeSpec::first(Network::Mainnet);
        let testnet = plan_new_node(
            &draft(Network::Testnet, "Zebra · Testnet"),
            std::slice::from_ref(&first),
            &paths,
            &nothing_in_use,
        )
        .expect("a node in its own folder");
        let own = paths.node_folder(&testnet.id).data_dir().to_path_buf();
        let with_dir = |dir: &Path| NodeDraft {
            data_dir: Some(dir.display().to_string()),
            ..draft(Network::Testnet, "Another")
        };
        let taken_by = |result: Result<NodeSpec, NodeError>, holder: &str| {
            assert!(
                matches!(&result, Err(NodeError::DataDirTaken { holder: h, .. }) if h == holder),
                "{result:?}"
            );
        };
        // Removing the Testnet node with its data deletes its own folder whole, and a
        // chain kept in it with it.
        let nodes = vec![first.clone(), testnet.clone()];
        taken_by(
            plan_new_node(
                &with_dir(&own.join("chain")),
                &nodes,
                &paths,
                &nothing_in_use,
            ),
            &testnet.name,
        );
        // The same once the Testnet node keeps its chain elsewhere: the old chain left in
        // its own folder cannot be reused from there.
        let moved = NodeSpec {
            data_dir: Some(elsewhere.join("testnet").display().to_string()),
            ..testnet.clone()
        };
        let nodes = vec![first.clone(), moved.clone()];
        taken_by(
            plan_new_node(&with_dir(&own), &nodes, &paths, &nothing_in_use),
            &moved.name,
        );
        // An existing node moving there is refused as well.
        let first_there = NodeSpec {
            data_dir: Some(own.join("chain").display().to_string()),
            ..first.clone()
        };
        assert!(matches!(
            check_data_dir(&first_there, &nodes, &paths, &Path::to_path_buf),
            Err(NodeError::DataDirTaken { holder, .. }) if holder == moved.name
        ));
        // And a node whose own folder would hold another node's chain.
        let first_in_own = NodeSpec {
            data_dir: Some(own.join("chain").display().to_string()),
            ..first.clone()
        };
        assert!(matches!(
            check_data_dir(
                &moved,
                std::slice::from_ref(&first_in_own),
                &paths,
                &Path::to_path_buf
            ),
            Err(NodeError::DataDirTaken { holder, .. }) if holder == first.name
        ));
        // The first node's history folder goes whole with that node or its chain
        // (review wave R12), so a chain kept in it would go too.
        let history = first.paths(&paths).history_dir();
        taken_by(
            plan_new_node(&with_dir(&history), &nodes, &paths, &nothing_in_use),
            &first.name,
        );
        taken_by(
            plan_new_node(
                &with_dir(&history.join("chain")),
                &nodes,
                &paths,
                &nothing_in_use,
            ),
            &first.name,
        );
        // Next to it is fine.
        plan_new_node(
            &with_dir(&paths.nodes_dir().join("kept-chain")),
            &nodes,
            &paths,
            &nothing_in_use,
        )
        .expect("a folder of the user's beside the nodes' own");
    }

    #[test]
    fn a_new_network_moves_the_ports_the_default_name_and_during_the_first_run_the_id() {
        let first = NodeSpec::first(Network::Mainnet);
        let to_testnet = NodeUpdate {
            network: Some(Network::Testnet),
            ..NodeUpdate::default()
        };
        let moved = plan_update(
            &first,
            &to_testnet,
            &[],
            false,
            &first.ports,
            &nothing_in_use,
        )
        .expect("update");
        assert_eq!(moved.network, Network::Testnet);
        assert_eq!(
            moved.ports,
            NodeKind::Zebrad.default_ports(Network::Testnet)
        );
        assert_eq!(moved.name, "Zebra · Testnet");
        assert_eq!(
            moved.id, first.id,
            "ids are stable once the first run is done"
        );
        let renamed = plan_update(
            &first,
            &to_testnet,
            &[],
            true,
            &first.ports,
            &nothing_in_use,
        )
        .expect("update");
        assert_eq!(renamed.id.as_str(), "zebrad-testnet");

        // Out of the way of another node; a name the user gave stays.
        let other = NodeSpec {
            id: NodeId::new("zebrad-testnet").unwrap(),
            layout: NodeLayout::Folder,
            ..NodeSpec::first(Network::Testnet)
        };
        let named = NodeSpec {
            name: "Archive".into(),
            ..first.clone()
        };
        let moved = plan_update(
            &named,
            &to_testnet,
            std::slice::from_ref(&other),
            true,
            &named.ports,
            &nothing_in_use,
        )
        .expect("update");
        let numbers: Vec<u16> = moved.ports.iter().map(|port| port.port).collect();
        assert_eq!(numbers, [28233, 28232, 19999, 28080]);
        assert_eq!(moved.name, "Archive");
        assert_eq!(moved.id.as_str(), "zebrad-testnet-2");

        // The default name follows the name rule, which ignores case: another node's
        // "zebra · testnet" takes "Zebra · Testnet".
        let lower = NodeSpec {
            name: "zebra · testnet".into(),
            ..other.clone()
        };
        let moved = plan_update(
            &first,
            &to_testnet,
            std::slice::from_ref(&lower),
            false,
            &first.ports,
            &nothing_in_use,
        )
        .expect("update");
        assert_eq!(moved.name, "Zebra · Testnet 2");
        assert_eq!(check_name(&moved.name, [&lower]), Ok(moved.name.clone()));

        // Names and stop grace periods keep their rules; autostart is a switch.
        assert_eq!(
            plan_update(
                &first,
                &NodeUpdate {
                    name: Some("zebra · testnet".into()),
                    ..NodeUpdate::default()
                },
                std::slice::from_ref(&other),
                false,
                &first.ports,
                &nothing_in_use
            ),
            Err(NodeError::NameTaken("zebra · testnet".into()))
        );
        assert_eq!(
            plan_update(
                &first,
                &NodeUpdate {
                    stop_grace_secs: Some(1),
                    ..NodeUpdate::default()
                },
                &[],
                false,
                &first.ports,
                &nothing_in_use
            ),
            Err(NodeError::StopGrace(1))
        );
        let quiet = plan_update(
            &first,
            &NodeUpdate {
                autostart: Some(false),
                stop_grace_secs: Some(120),
                name: Some("  Main  ".into()),
                ..NodeUpdate::default()
            },
            &[],
            false,
            &first.ports,
            &nothing_in_use,
        )
        .expect("update");
        assert!(!quiet.autostart);
        assert_eq!(quiet.stop_grace_secs, 120);
        assert_eq!(quiet.name, "Main");
        assert_eq!(quiet.ports, first.ports, "the same network keeps its ports");
    }

    #[test]
    fn node_lists_keep_their_rules() {
        let first = NodeSpec::first(Network::Mainnet);
        let second = NodeSpec {
            id: NodeId::new("zebrad-testnet").unwrap(),
            layout: NodeLayout::Folder,
            ports: node_ports(NodeKind::Zebrad, Network::Testnet, &[9999]),
            ..NodeSpec::first(Network::Testnet)
        };
        assert_eq!(check_list(&[first.clone(), second.clone()]), Ok(()));
        assert_eq!(check_list(&[]), Err(NodeListError::Empty));
        assert_eq!(
            check_list(&[first.clone(), first.clone()]),
            Err(NodeListError::DuplicateId(first.id.clone()))
        );
        let shared = NodeSpec {
            layout: NodeLayout::Launcher,
            ..second.clone()
        };
        assert_eq!(
            check_list(&[first.clone(), shared]),
            Err(NodeListError::SharedFiles)
        );
        let unnamed = NodeSpec {
            name: " ".into(),
            ..second.clone()
        };
        assert_eq!(
            check_list(&[first.clone(), unnamed]),
            Err(NodeListError::NoName(second.id.clone()))
        );
        let hasty = NodeSpec {
            stop_grace_secs: 0,
            ..second.clone()
        };
        assert_eq!(
            check_list(&[first.clone(), hasty]),
            Err(NodeListError::StopGrace(second.id.clone()))
        );

        // Row 3 / seed 6: no port twice, in two nodes or in one, and no bundled zebrad on a
        // Zakura node.
        let mut clash = second.clone();
        clash.ports[2].port = 9999;
        assert_eq!(
            check_list(&[first.clone(), clash.clone()]),
            Err(NodeListError::DuplicatePort(second.id.clone(), 9999))
        );
        clash.ports[2].port = 18232;
        assert_eq!(
            check_list(&[first.clone(), clash]),
            Err(NodeListError::DuplicatePort(second.id.clone(), 18232))
        );
        let mut extra = second.clone();
        extra.ports.push(port(PortRole::P2p, 30000));
        assert_eq!(
            check_list(&[first.clone(), extra]),
            Err(NodeListError::BadRole {
                id: second.id.clone(),
                role: PortRole::P2p,
                port: 30000,
                why: "the node has a port for it already"
            })
        );
        let zakura = NodeSpec {
            kind: NodeKind::Zakura,
            ..second.clone()
        };
        assert_eq!(
            check_list(&[first.clone(), zakura.clone()]),
            Err(NodeListError::KindMismatch(second.id.clone()))
        );
        let picked = NodeSpec {
            program: NodeProgram::File {
                path: "/opt/zakurad".into(),
            },
            ..zakura
        };
        assert_eq!(check_list(&[first, picked]), Ok(()));
    }

    /// SplitMix64 (Steele, Lea and Flood 2014): seeded, so a failure replays.
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            // usize is at most 64 bits on every target, and the remainder is below n.
            ((z ^ (z >> 31)) % n as u64) as usize
        }
    }

    /// Over random sets of ports other programs hold: a new node's ports are one per role,
    /// apart, free, no other node's, never on a refused P2P port, and on a reserved one only as
    /// the network's own P2P port; an add takes them as they are. An edit of a running node's
    /// ports accepts exactly what an add accepts: the ports the node holds are not probed.
    #[test]
    fn assigned_ports_are_free_and_an_edit_accepts_what_an_add_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let other = NodeSpec::first(Network::Mainnet);
        let others = std::slice::from_ref(&other);
        // 0, and every default port of both networks with the moves the assignment tries.
        let mut pool = vec![0];
        for network in [Network::Mainnet, Network::Testnet] {
            for wanted in NodeKind::Zebrad.default_ports(network) {
                pool.extend((0..4).map(|step| wanted.port + step * 10_000));
            }
        }
        let mut rng = SplitMix64(0x5EED_0007);
        let mut accepted = 0;
        for _ in 0..2_000 {
            let network = [Network::Mainnet, Network::Testnet][rng.below(2)];
            let roles = NodeKind::Zebrad.default_ports(network);
            // A node running on ports of the pool, which no other program holds.
            let edited = NodeSpec {
                id: NodeId::new("zebrad-edited").unwrap(),
                name: "Edited".into(),
                layout: NodeLayout::Folder,
                ports: node_ports(NodeKind::Zebrad, network, &[8233, 8232, 9999, 8080]),
                ..NodeSpec::first(network)
            };
            let held = |port: u16| edited.ports.iter().any(|own| own.port == port);
            let taken: Vec<u16> = (0..rng.below(9))
                .map(|_| pool[rng.below(pool.len())])
                .filter(|&port| !held(port))
                .collect();
            let in_use = |_: PortRole, port: u16| taken.contains(&port);
            let with_ports = |ports: &[NodePort]| NodeDraft {
                ports: Some(ports.to_vec()),
                ..draft(network, "Added")
            };

            let assigned = assign_free_ports(NodeKind::Zebrad, network, others, &in_use);
            let assigned_roles: Vec<PortRole> = assigned.iter().map(|given| given.role).collect();
            let wanted_roles: Vec<PortRole> = roles.iter().map(|wanted| wanted.role).collect();
            assert_eq!(assigned_roles, wanted_roles);
            for (index, given) in assigned.iter().enumerate() {
                let clash = assigned[..index].iter().any(|p| p.port == given.port);
                let busy =
                    in_use(given.role, given.port) || holder_of(others, given.port).is_some();
                let refused =
                    given.role == PortRole::P2p && REFUSED_P2P_PORTS.contains(&given.port);
                let reserved = RESERVED_PORTS.contains(&given.port) && *given != roles[0];
                assert!(
                    !(clash || busy || refused || reserved),
                    "{given:?} beside {taken:?}"
                );
            }
            let added = plan_new_node(&with_ports(&assigned), others, &paths, &in_use);
            assert_eq!(added.map(|node| node.ports), Ok(assigned));

            let mut ports: Vec<NodePort> = roles
                .iter()
                .map(|wanted| port(wanted.role, pool[rng.below(pool.len())]))
                .collect();
            if rng.below(8) == 0 {
                ports.remove(rng.below(ports.len()));
            }
            let added = plan_new_node(&with_ports(&ports), others, &paths, &in_use);
            let running = |role, port| in_use(role, port) || held(port);
            let update = NodeUpdate {
                ports: Some(ports.clone()),
                ..NodeUpdate::default()
            };
            let changed = plan_update(&edited, &update, others, false, &edited.ports, &running);
            if changed.is_ok() {
                accepted += 1;
            }
            assert_eq!(
                changed.map(|node| node.ports),
                added.map(|node| node.ports),
                "{ports:?} beside {taken:?}"
            );
        }
        // Both outcomes are tried often.
        assert!(
            (200..1_800).contains(&accepted),
            "{accepted} of 2,000 accepted"
        );
    }

    #[test]
    fn port_edits_reject_refused_p2p_and_probe_across_udp_tcp_or_when_stopped() {
        let mut zakura = NodeSpec {
            id: NodeId::new("zakura-mainnet").unwrap(),
            name: "Zakura".into(),
            kind: NodeKind::Zakura,
            network: Network::Mainnet,
            ports: NodeKind::Zakura.default_ports(Network::Mainnet),
            ..NodeSpec::first(Network::Mainnet)
        };
        // Setting P2P to an RPC port zebra-network refuses to dial is rejected.
        let mut bad_p2p = zakura.ports.clone();
        bad_p2p[0].port = 8232;
        bad_p2p[1].port = 28232;
        let err = plan_update(
            &zakura,
            &NodeUpdate {
                ports: Some(bad_p2p),
                ..NodeUpdate::default()
            },
            &[],
            false,
            &[],
            &|_, _| false,
        )
        .expect_err("refused P2P port");
        assert!(
            matches!(
                err,
                NodeError::BadPort {
                    role: PortRole::P2p,
                    port: 8232,
                    ..
                }
            ),
            "{err:?}"
        );

        // Holding UDP QUIC 8234 does not skip probing TCP RPC 8234 when another app holds TCP 8234.
        let mut swap_quic_to_rpc = zakura.ports.clone();
        swap_quic_to_rpc[1].port = 8234; // Rpc -> 8234 (TCP)
        swap_quic_to_rpc[4].port = 28234; // Quic -> 28234 (UDP)
        let tcp_8234_busy = |role: PortRole, port: u16| role != PortRole::Quic && port == 8234;
        let err = plan_update(
            &zakura,
            &NodeUpdate {
                ports: Some(swap_quic_to_rpc),
                ..NodeUpdate::default()
            },
            &[],
            false,
            &zakura.ports,
            &tcp_8234_busy,
        )
        .expect_err("TCP 8234 probed despite UDP 8234 held");
        assert_eq!(
            err,
            NodeError::PortInUse {
                role: PortRole::Rpc,
                port: 8234
            }
        );

        // When stopped (`held = &[]`), even a port already in `spec.ports` is probed.
        zakura.ports[1].port = 28232;
        let err = plan_update(
            &zakura,
            &NodeUpdate {
                ports: Some(zakura.ports.clone()),
                ..NodeUpdate::default()
            },
            &[],
            false,
            &[],
            &|role, port| role == PortRole::Rpc && port == 28232,
        )
        .expect_err("stopped node probes its configured ports");
        assert_eq!(
            err,
            NodeError::PortInUse {
                role: PortRole::Rpc,
                port: 28232
            }
        );
    }
}
