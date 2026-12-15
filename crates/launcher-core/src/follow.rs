//! Follow mode (docs/HEADLESS.md, "Follow mode"; `zeal-headless` only, off by default): the
//! newest stable releases of each kind it follows run as nodes, as consmon runs them. Every
//! [`EVERY`] the pure [`plan`] reads each kind's window ([`crate::releases::window`]), the nodes
//! and the [`Disk`], and [`apply`] carries it out through the registry, each change a VERSIONS
//! alert. It changes only the nodes it made ([`NodeSpec::followed`]), and removes them with their
//! data.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    Network, NodeId, NodeKind, NodeProgram, ReleaseInfo, ReleaseState, Settings,
    alerts::{Alert, AlertKind},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use crate::{
    alerts::Forget,
    firstrun::{self, Measure},
    fsutil, impls,
    nodes::{NodeLayout, NodeSpec},
    paths::Paths,
    registry::{NodeHandle, RegistryHandle},
    settings::SettingsHandle,
    supervisor::StartOptions,
};

/// How often follow mode compares the nodes with the window.
pub const EVERY: Duration = Duration::from_secs(60);
/// A release whose download or verification has failed this long, in seconds, is unavailable.
pub const UNAVAILABLE_AFTER: u64 = 2 * 86_400;
/// Every how many passes the followed nodes' folders are walked: every 10 minutes, as the
/// Recorder sizes the chain states. A walk of a Mainnet archive takes about 0.2 s.
const SIZE_PASSES: u64 = 10;
/// A gigabyte, as `follow_min_free_gb` counts it.
const GB: u64 = 1_000_000_000;

/// `headless.toml`'s `[releases] follow*` keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FollowConfig {
    /// The kinds whose window runs as nodes; none, the default, turns follow mode off.
    pub kinds: Vec<NodeKind>,
    /// The network of the nodes it makes.
    pub network: Network,
    /// The Zakura nodes it makes are pruned; a zebrad never is.
    pub prune: bool,
    /// The free space a new node of each kind needs before it starts, in GB.
    pub min_free_gb: BTreeMap<NodeKind, u64>,
}

/// What follow mode remembers between passes, of releases named `<kind> <tag>`; `failing` is
/// kept in `<data>/zeal/follow.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowState {
    /// The window's releases whose download or verification fails: since when follow mode saw it
    /// fail (Unix seconds), and whether VERSIONS told it unavailable.
    #[serde(default)]
    pub failing: BTreeMap<String, (u64, bool)>,
    /// The releases told "not started" (low disk, or a folder in the way), told again only once
    /// one started.
    #[serde(skip)]
    pub not_started: BTreeSet<String>,
}

/// What a pass reads of `<data>/nodes`, where follow mode makes its nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Disk {
    /// The bytes free on its volume.
    pub free: u64,
    /// The bytes each followed node's folder takes; one left out takes none.
    pub sizes: BTreeMap<NodeId, u64>,
    /// The names of the folders in it, where follow mode never makes a node: a node the config
    /// file dropped keeps its chain in its folder.
    pub folders: BTreeSet<String>,
}

impl Disk {
    /// Reads `nodes_dir`, missing before the first node, its volume and the folders of the
    /// followed `nodes`, a folder that cannot be read taking none. Blocking: it walks each folder.
    pub fn read(nodes_dir: &Path, nodes: &[NodeSpec]) -> io::Result<Self> {
        let folders = match fs::read_dir(nodes_dir) {
            Ok(entries) => (entries
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned())))
            .collect::<io::Result<_>>()?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
            Err(err) => return Err(err),
        };
        let size = |node: &NodeSpec| {
            let dir = nodes_dir.join(node.id.as_str());
            let size = firstrun::dir_size(&dir, firstrun::SIZE_WALK_LIMIT, Measure::Allocated);
            (node.id.clone(), size.map_or(0, |(bytes, _)| bytes))
        };
        Ok(Self {
            free: firstrun::free_space(nodes_dir)?,
            sizes: nodes.iter().filter(|n| n.followed).map(size).collect(),
            folders,
        })
    }
}

/// What a pass changes.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// The nodes of releases new in the window, to add and start.
    pub add: Vec<NodeSpec>,
    /// Followed nodes whose release left the window or is unavailable, to remove with their data.
    pub remove: Vec<NodeSpec>,
    /// The VERSIONS alerts that change no node: unavailable, not started.
    pub alerts: Vec<Alert>,
}

/// The pass of `config` over `releases` (each kind's window and states), `nodes` and the `disk`
/// where a new node goes, at `now` (Unix seconds), which updates `state`. A kind whose window is
/// empty, as before its list was ever fetched, changes nothing.
pub fn plan(
    config: &FollowConfig,
    state: &mut FollowState,
    releases: &[ReleaseInfo],
    nodes: &[NodeSpec],
    disk: &Disk,
    now: u64,
) -> Plan {
    let (mut plan, network, mut free) = (Plan::default(), config.network, disk.free);
    let net = network.as_str().to_ascii_lowercase();
    for &kind in &config.kinds {
        let mut window: Vec<&ReleaseInfo> = (releases.iter())
            .filter(|r| r.kind == kind && r.in_window)
            .collect();
        if window.is_empty() {
            continue;
        }
        // Newest first, by semver, as `window` gives them: the list is by publication time. A
        // window tag is `vX.Y.Z`.
        let numbers = |r: &&ReleaseInfo| -> Vec<u64> {
            (r.tag.trim_start_matches('v').split('.'))
                .map(|n| n.parse().unwrap_or(0))
                .collect()
        };
        window.sort_by_key(|r| std::cmp::Reverse(numbers(r)));
        let (slug, mut wanted) = (kind.slug(), Vec::new());
        let kept = |key: &String| {
            let in_window = |tag| window.iter().any(|r| r.tag == tag);
            key.split_once(' ')
                .is_some_and(|(k, tag)| k != slug || in_window(tag))
        };
        state.failing.retain(|key, _| kept(key));
        state.not_started.retain(kept);
        for release in window {
            let (tag, key) = (release.tag.as_str(), format!("{slug} {}", release.tag));
            match &release.state {
                ReleaseState::Verified { .. } => drop(state.failing.remove(&key)),
                ReleaseState::Failed { .. }
                | ReleaseState::Rejected { .. }
                | ReleaseState::Unsupported { .. } => {
                    state.failing.entry(key.clone()).or_insert((now, false));
                }
                _ => {}
            }
            match state.failing.get_mut(&key) {
                Some((since, told)) if now.saturating_sub(*since) >= UNAVAILABLE_AFTER => {
                    if !std::mem::replace(told, true) {
                        let text = format!(
                            "{slug} {tag} on {net} unavailable: its download or verification \
                             failed for 2 days"
                        );
                        plan.alerts.push(versions(now, network, None, text));
                    }
                }
                _ => wanted.push(tag),
            }
        }
        let need = (config.min_free_gb.get(&kind).copied().unwrap_or(0)).saturating_mul(GB);
        // A followed node that stays holds back the space it has yet to take: one made a minute
        // ago nearly all of it.
        let followed = |n: &&NodeSpec| n.followed && n.kind == kind && n.network == network;
        for node in nodes.iter().filter(followed) {
            match tag_of(node).filter(|tag| wanted.contains(tag)) {
                Some(_) => {
                    let size = disk.sizes.get(&node.id).copied().unwrap_or(0);
                    free = free.saturating_sub(need.saturating_sub(size));
                }
                None => plan.remove.push(node.clone()),
            }
        }
        for tag in wanted {
            let id = format!("{slug}-{}-{net}", tag.replace('.', "-"));
            // Made already, or another node's id, which it never takes.
            let Some(id) = NodeId::new(id).filter(|id| nodes.iter().all(|n| n.id != *id)) else {
                continue;
            };
            let key = format!("{slug} {tag}");
            if disk.folders.contains(id.as_str()) {
                if state.not_started.insert(key) {
                    let text = format!(
                        "{slug} {tag} on {net} not started: nodes/{id} holds a folder follow mode \
                         did not make"
                    );
                    plan.alerts.push(versions(now, network, None, text));
                }
                continue;
            }
            match free.checked_sub(need) {
                Some(left) => {
                    free = left;
                    state.not_started.remove(&key);
                    // In a folder of its own, started at launch.
                    plan.add.push(NodeSpec {
                        name: id.to_string(),
                        id,
                        kind,
                        program: NodeProgram::Release { tag: tag.into() },
                        ports: Vec::new(),
                        layout: NodeLayout::Folder,
                        prune: config.prune && impls::of(kind).prunable,
                        followed: true,
                        ..NodeSpec::first(network)
                    });
                }
                None if state.not_started.insert(key) => {
                    let (free, need) = (free / GB, need / GB);
                    let text = format!(
                        "{slug} {tag} on {net} not started: low disk, {free} GB free, {need} GB \
                         needed"
                    );
                    plan.alerts.push(versions(now, network, None, text));
                }
                None => {}
            }
        }
    }
    plan
}

fn tag_of(node: &NodeSpec) -> Option<&str> {
    match &node.program {
        NodeProgram::Release { tag } => Some(tag),
        _ => None,
    }
}

/// A VERSIONS alert; `text` holds only kinds, tags, ids, the network and numbers.
fn versions(at: u64, network: Network, node: Option<&NodeId>, text: String) -> Alert {
    Alert {
        at,
        kind: AlertKind::Versions,
        network: Some(network),
        node: node.cloned(),
        text: format!("VERSIONS {text}"),
        detail: None,
    }
}

/// Carries out `plan` through `registry` and returns its VERSIONS alerts at `now`: the plan's
/// own, then one per change made. The removals go first, so a new node may take their ports;
/// each new node is then added and started with `settings`. A change refused (a node still
/// starting cannot be removed) is logged, and the next pass plans it again.
pub async fn apply(
    registry: &RegistryHandle,
    settings: &Settings,
    plan: Plan,
    now: u64,
) -> Vec<Alert> {
    let mut alerts = plan.alerts;
    for node in plan.remove {
        let (id, tag) = (&node.id, tag_of(&node).unwrap_or("its program"));
        match registry.remove(id, true).await {
            Ok(_) => {
                let kind = node.kind.slug();
                let text =
                    format!("{id} removed with its data: {kind} {tag} is no longer followed");
                alerts.push(versions(now, node.network, Some(id), text));
            }
            Err(err) => tracing::warn!(node = %id, %err, "follow mode could not remove the node"),
        }
    }
    for spec in plan.add {
        let (id, kind, network) = (spec.id.clone(), spec.kind.slug(), spec.network);
        let text = format!(
            "{id} added and started: {kind} {} is new in the window",
            tag_of(&spec).unwrap_or_default()
        );
        let added = registry.add_spec(spec).await;
        match added.and_then(|_| registry.node(&id)) {
            Ok(node) => {
                let settings = settings.clone();
                tokio::spawn(async move {
                    if let Err(err) = node.start(&settings, StartOptions::default()).await {
                        tracing::warn!(node = %node.id, %err, "the followed node did not start");
                    }
                });
                alerts.push(versions(now, network, Some(&id), text));
            }
            Err(err) => tracing::warn!(node = %id, %err, "follow mode could not add the node"),
        }
    }
    alerts
}

/// Runs follow mode every [`EVERY`], from one after the start (the nodes set to start at launch
/// have been started, and the release lists fetched), while the releases task runs: its alerts
/// go to the Alerts task on `alerts`, and what it remembers to `<data>/zeal/follow.json`.
pub fn spawn(
    config: FollowConfig,
    paths: &Paths,
    registry: &RegistryHandle,
    settings: &SettingsHandle,
    releases: watch::Receiver<Arc<Vec<ReleaseInfo>>>,
    alerts: mpsc::Sender<Forget>,
) {
    let file = paths.releases_file().with_file_name("follow.json");
    let (dir, registry, settings) = (paths.nodes_dir(), registry.clone(), settings.clone());
    tokio::spawn(async move {
        // Only Zeal writes it: one that does not read starts the two days again.
        let saved = fs::read(&file).map(|json| serde_json::from_slice(&json));
        let mut state: FollowState = saved.ok().and_then(Result::ok).unwrap_or_default();
        let mut every = tokio::time::interval_at(tokio::time::Instant::now() + EVERY, EVERY);
        // A pass that waits for a node's stop delays the next one.
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The followed nodes' sizes at the last walk. A chain grows, so between walks a size is
        // low and holds back more; a node made since takes none.
        let (mut sizes, mut passes) = (BTreeMap::new(), 0u64);
        while releases.has_changed().is_ok() {
            every.tick().await;
            let nodes: Vec<NodeSpec> = registry.nodes().iter().map(NodeHandle::spec).collect();
            let walk = passes % SIZE_PASSES == 0;
            passes = passes.wrapping_add(1);
            let (dir, seen) = (dir.clone(), if walk { nodes.clone() } else { Vec::new() });
            let disk = tokio::task::spawn_blocking(move || Disk::read(&dir, &seen)).await;
            // Without its folders, a pass might take one: it waits for the next minute.
            let Ok(mut disk) = (disk.map_err(io::Error::other).flatten())
                .inspect_err(|err| tracing::warn!(%err, "follow mode cannot read <data>/nodes"))
            else {
                continue;
            };
            if walk {
                sizes.clone_from(&disk.sizes);
            } else {
                sizes.retain(|id, _| nodes.iter().any(|node| node.id == *id));
                disk.sizes.clone_from(&sizes);
            }
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            let now = now.map_or(0, |since| since.as_secs());
            let failing = state.failing.clone();
            let plan = plan(&config, &mut state, &releases.borrow(), &nodes, &disk, now);
            if state.failing != failing {
                let json = serde_json::to_vec(&state).expect("plain data serializes");
                let saved = (file.parent().map_or(Ok(()), fs::create_dir_all))
                    .and_then(|()| fsutil::write_atomic(&file, &json));
                if let Err(err) = saved {
                    tracing::warn!(%err, "follow mode could not save follow.json");
                }
            }
            for alert in apply(&registry, &settings.current(), plan, now).await {
                let _ = alerts.send(Forget::Raise(alert)).await;
            }
        }
    });
}
