//! The mock's node-scoped API, the same as the backend's: every node command and event takes a
//! node's id, routed to the mock's main zebrad (the full simulation, the first node) or to a
//! node of `?herd` or one the add-node dialog added. Adding, changing and removing nodes keep
//! the backend's rules (`launcher_core::nodes`), and every node's changes go to the handlers the
//! UI registered, also those of nodes added later: a status at once, the other values in the
//! next tick, which goes out every 5 s with what changed, as the backend's does. The main node
//! can be removed too, as long as another node stays; its commands then find no node.
//!
//! Every node keeps its newest lines in a [`LogRing`], as the supervisor does, whether or not
//! the page streams them: the window streams one node's log at a time, and `log_history` reads
//! the ring.

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::VecDeque,
    rc::Rc,
    sync::atomic::Ordering,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    ApplyError, ApplyErrorKind, ApplyOutcome, ConfigDocument, DEFAULT_STOP_GRACE_SECS, ExitClass,
    ExitInfo, LogCounts, LogLine, MAX_NODES, MachineResources, Network, NodeDataDirChoice,
    NodeDraft, NodeEvent, NodeId, NodeInfo, NodeKind, NodePort, NodeProgram, NodeResources,
    NodeStats, NodeTick, NodeUpdate, PeerInfo, Phase, ReleaseInfo, ReleaseState, STOP_GRACE_SECS,
    Status, Tick,
    alerts::{Alert, AlertKind},
    herd::HerdState,
    node_ports,
    status::{
        LogStatus, Mode, NetworkStatus, NodeStatus, PeerSetStatus, ProgramStatus, StatusDoc,
        ZealStatus,
    },
};
use leptos::prelude::*;

use super::{DEFAULT_DATA_DIR, herd, mock, resources, resources::OsFlag, sleep, status::Live};
use crate::{clock, components::zebrad_channel::channel_available, format};

type Handlers<T> = RefCell<Vec<Rc<dyn Fn(T)>>>;

/// How often a tick goes out, as the backend's (`launcher_core::tick::TICK_INTERVAL`).
const TICK_INTERVAL: Duration = Duration::from_secs(5);

/// How many lines each node keeps, as the supervisor's ring does: what a subscription replays
/// and `log_history` reads.
const RING_LINES: usize = 2_000;

/// How often a subscription sends the lines its node logged since the last batch.
const LOG_BATCH_INTERVAL: Duration = Duration::from_millis(400);

/// A node's newest [`RING_LINES`] lines, oldest first, as its supervisor keeps them.
#[derive(Clone)]
pub(super) struct LogRing(ArcRwSignal<VecDeque<LogLine>>);

impl LogRing {
    pub(super) fn new() -> Self {
        LogRing(ArcRwSignal::new(VecDeque::new()))
    }

    /// Keeps `line`, the oldest line going once the ring is full. No one tracks the ring, so
    /// nothing is notified.
    pub(super) fn push(&self, line: LogLine) {
        self.0.update_untracked(|ring| {
            ring.push_back(line);
            if ring.len() > RING_LINES {
                ring.pop_front();
            }
        });
    }

    /// The kept lines with `seq >= since`, oldest first.
    fn since(&self, since: u64) -> Vec<LogLine> {
        self.0.with_untracked(|ring| {
            ring.iter()
                .filter(|line| line.seq >= since)
                .cloned()
                .collect()
        })
    }
}

/// What changed since the last tick.
#[derive(Default)]
struct Pending {
    /// Each node's changed values, in the order they first changed.
    nodes: Vec<NodeTick>,
    /// The computer's resources, when they changed.
    machine: Option<Option<MachineResources>>,
}

thread_local! {
    static NODES: Handlers<Vec<NodeInfo>> = RefCell::new(Vec::new());
    static STATUS: Handlers<NodeEvent<Status>> = RefCell::new(Vec::new());
    static TICKS: Handlers<Tick> = RefCell::new(Vec::new());
    static PENDING: RefCell<Pending> = RefCell::new(Pending::default());
    /// Whether the main node's signals already feed the handlers.
    static WATCHING_MAIN: RefCell<bool> = const { RefCell::new(false) };
    /// The ids of removed nodes whose data was kept: like the backend, a new node does not get
    /// one while its folder is there.
    static KEPT: RefCell<Vec<NodeId>> = const { RefCell::new(Vec::new()) };
    /// The main node was removed.
    static MAIN_REMOVED: RefCell<bool> = const { RefCell::new(false) };
    /// Bumped by every `subscribe_logs` and `unsubscribe_logs`: as the backend's registry, the
    /// window streams one node's log, and a subscription stops once it is not the newest.
    static LOG_SUBSCRIPTION: Cell<u64> = const { Cell::new(0) };
    /// `?declared`: the nodes the page started with, which headless.toml names.
    static DECLARED: OnceCell<Vec<NodeId>> = const { OnceCell::new() };
}

/// The nodes `?declared` makes headless.toml's: those the page started with.
pub(super) fn declared() -> Vec<NodeId> {
    DECLARED.with(|declared| {
        let ids = || list().into_iter().map(|info| info.id).collect();
        declared.get_or_init(ids).clone()
    })
}

/// Refuses a change to `node` as the website's server refuses one to a node headless.toml
/// names, under `?declared`.
fn refuse_declared(node: &NodeId) -> Result<(), String> {
    match mock().flags.declared && declared().contains(node) {
        true => Err("declared in headless.toml: edit the file and reload".into()),
        false => Ok(()),
    }
}

fn main_removed() -> bool {
    MAIN_REMOVED.with_borrow(|removed| *removed)
}

/// Calls every handler in `list` with `value`. The handlers are copied out first, so one may
/// register another.
fn emit<T: Clone>(list: &'static std::thread::LocalKey<Handlers<T>>, value: T) {
    let handlers: Vec<Rc<dyn Fn(T)>> = list.with_borrow(Clone::clone);
    for handler in handlers {
        handler(value.clone());
    }
}

fn register<T>(list: &'static std::thread::LocalKey<Handlers<T>>, handler: impl Fn(T) + 'static) {
    list.with_borrow_mut(|handlers| handlers.push(Rc::new(handler)));
    watch_main();
}

/// Feeds the main node's status to the handlers, queues its statistics, details, RPC problem,
/// metrics, resources and log counts and the computer's resources for the ticks, and sends a
/// tick every [`TICK_INTERVAL`]; once.
fn watch_main() {
    if WATCHING_MAIN.with_borrow_mut(|watching| std::mem::replace(watching, true)) {
        return;
    }
    let mock = mock();
    let info = mock.info.clone();
    let id = move || info.with_untracked(|info| info.id.clone());
    let status = mock.status.clone();
    let main = id.clone();
    Effect::new(move |_| emit_status(&main(), status.get()));
    let stats = mock.stats.clone();
    let main = id.clone();
    Effect::new(move |_| queue_stats(&main(), stats.get()));
    let details = mock.details.clone();
    let main = id.clone();
    Effect::new(move |_| {
        let details = details.get();
        queue(&main(), |tick| tick.details = Some(details));
    });
    let rpc_error = mock.rpc_error.clone();
    let main = id.clone();
    Effect::new(move |_| {
        let problem = rpc_error.get();
        queue(&main(), |tick| tick.rpc_error = Some(problem));
    });
    let metrics = mock.metrics.clone();
    let main = id.clone();
    Effect::new(move |_| {
        let metrics = metrics.get();
        queue(&main(), |tick| tick.metrics = Some(metrics));
    });
    let log_counts = mock.log_counts.clone();
    let main = id.clone();
    Effect::new(move |_| queue_logs(&main(), log_counts.get()));
    let resources = mock.resources.clone();
    Effect::new(move |replaced: Option<Option<NodeResources>>| {
        let sample = resources.get();
        queue_resources(&id(), replaced.flatten(), sample.clone());
        sample
    });
    resources::report_machine();
    set_interval(send_tick, TICK_INTERVAL);
}

pub(super) fn emit_status(node: &NodeId, status: Status) {
    emit(
        &STATUS,
        NodeEvent {
            node: node.clone(),
            value: status,
        },
    );
}

/// A tick for `node` that carries nothing yet.
pub(super) fn unchanged(node: &NodeId) -> NodeTick {
    NodeTick {
        id: node.clone(),
        stats: None,
        details: None,
        rpc_error: None,
        metrics: None,
        resources: None,
        ended: None,
        logs: None,
    }
}

/// Notes a change of `node`'s values for the next tick: `set` fills in what changed.
pub(super) fn queue(node: &NodeId, set: impl FnOnce(&mut NodeTick)) {
    PENDING.with_borrow_mut(|pending| {
        let index = match pending.nodes.iter().position(|tick| tick.id == *node) {
            Some(index) => index,
            None => {
                pending.nodes.push(unchanged(node));
                pending.nodes.len() - 1
            }
        };
        set(&mut pending.nodes[index]);
    });
}

pub(super) fn queue_stats(node: &NodeId, stats: Option<NodeStats>) {
    queue(node, |tick| tick.stats = Some(stats));
}

/// Notes `node`'s new log counts for the next tick, which carries the newest.
pub(super) fn queue_logs(node: &NodeId, counts: LogCounts) {
    queue(node, |tick| tick.logs = Some(counts));
}

/// Notes `node`'s new sample for the next tick. A sample of another run that it replaces
/// (`replaced`), with `None` or with a newer run's, is noted first as that run's last, as the
/// backend's hub publishes it: the tick may otherwise carry only the `None`.
pub(super) fn queue_resources(
    node: &NodeId,
    replaced: Option<NodeResources>,
    sample: Option<NodeResources>,
) {
    let ended = replaced.filter(|last| sample.as_ref().is_none_or(|next| next.run != last.run));
    queue(node, |tick| {
        if let Some(last) = ended {
            tick.ended = Some(Some(last));
        }
        tick.resources = Some(sample);
    });
}

pub(super) fn queue_machine(machine: Option<MachineResources>) {
    PENDING.with_borrow_mut(|pending| pending.machine = Some(machine));
}

/// Sends what changed since the last tick to the `tick` handlers, as the backend does: only
/// the nodes in the list, in its order, and nothing when nothing changed.
pub(super) fn send_tick() {
    let Pending { mut nodes, machine } = PENDING.take();
    let order: Vec<NodeId> = list().into_iter().map(|info| info.id).collect();
    nodes.retain(|tick| order.contains(&tick.id));
    nodes.sort_by_key(|tick| order.iter().position(|id| *id == tick.id));
    if nodes.is_empty() && machine.is_none() {
        return;
    }
    emit(
        &TICKS,
        Tick {
            at_ms: unix_ms(clock::now()),
            nodes,
            machine,
            zeal: None,
        },
    );
}

/// `at` in milliseconds since the Unix epoch, as a tick's `at_ms`; 0 before it.
pub(super) fn unix_ms(at: SystemTime) -> u64 {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    // u64 milliseconds reach 584 million years past the epoch.
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// Sends the node list to the `nodes` handlers, as the backend does after every change.
pub(super) fn emit_nodes() {
    emit(&NODES, list());
}

/// Every node with its status and newest statistics, as the API gives them: for the mock's
/// herd.
pub(super) fn snapshot() -> Vec<(NodeInfo, Status, Option<NodeStats>)> {
    list()
        .into_iter()
        .filter_map(|info| {
            if is_main(&info.id) {
                let mock = mock();
                return Some((
                    info,
                    mock.status.get_untracked(),
                    mock.stats.get_untracked(),
                ));
            }
            let status = herd::status(&info.id)?;
            let stats = herd::stats(&info.id)?;
            Some((info, status, stats))
        })
        .collect()
}

/// The nodes, the main one first while it is there.
pub(super) fn list() -> Vec<NodeInfo> {
    let main = (!main_removed()).then(|| mock().info.get_untracked());
    main.into_iter().chain(herd::infos()).collect()
}

/// Whether `node` is the main node, while it is there.
fn is_main(node: &NodeId) -> bool {
    !main_removed() && mock().info.with_untracked(|info| &info.id == node)
}

fn not_found(node: &NodeId) -> String {
    format!("there is no node {node}")
}

pub async fn list_nodes() -> Vec<NodeInfo> {
    sleep(50).await;
    list()
}

/// The kept folders' ids. The backend lists the listed nodes' folders too, which the add-node
/// dialog knows already.
pub async fn node_ids_with_files() -> Vec<NodeId> {
    sleep(50).await;
    KEPT.with_borrow(Clone::clone)
}

pub fn on_nodes(handler: impl Fn(Vec<NodeInfo>) + 'static) {
    register(&NODES, handler);
}

pub fn on_status(handler: impl Fn(NodeEvent<Status>) + 'static) {
    register(&STATUS, handler);
}

/// Calls `handler` with every tick: first, with `?backfill`, one for each 5 s of the main node's
/// resources and the computer's from before the page loaded, then every 5 s what changed.
pub fn on_tick(handler: impl Fn(Tick) + 'static) {
    let main = mock().info.with_untracked(|info| info.id.clone());
    for tick in resources::backfilled_ticks(&main) {
        handler(tick);
    }
    register(&TICKS, handler);
}

pub async fn get_status(node: &NodeId) -> Result<Status, String> {
    if is_main(node) {
        return Ok(super::get_status().await);
    }
    sleep(50).await;
    herd::status(node).ok_or_else(|| not_found(node))
}

/// The main node's peers as zebrad lists them now, built from its statistics: `None` while it
/// has none (it does not run, or its RPC fails with `?rpcfail`). The herd's light nodes list
/// none either.
pub async fn get_node_peers(node: &NodeId) -> Result<Option<Vec<PeerInfo>>, String> {
    sleep(50).await;
    if is_main(node) {
        let mock = mock();
        let tick = mock.ticks.load(Ordering::Relaxed);
        let scenario = mock.flags.scenario();
        return Ok(mock.stats.with_untracked(|stats| {
            stats
                .as_ref()
                .map(|stats| super::details::peers(stats, tick, scenario))
        }));
    }
    herd::status(node)
        .map(|_| None)
        .ok_or_else(|| not_found(node))
}

/// The status document `get_status_doc` gives: [`status_doc_with`] of every node now, with the
/// figures each node's Dashboard shows.
pub async fn get_status_doc(alerts: bool) -> StatusDoc {
    sleep(50).await;
    let mock = mock();
    let live: Vec<(NodeId, Live)> = snapshot()
        .into_iter()
        .map(|(info, status, stats)| {
            let sample =
                herd::resources(&info.id).unwrap_or_else(|| mock.resources.get_untracked());
            let mut live = Live::of(&status, sample.as_ref(), stats.as_ref());
            if is_main(&info.id) {
                live.data_bytes = Some(mock.state_bytes.load(Ordering::Relaxed));
            }
            (info.id, live)
        })
        .collect();
    let of = |node: &NodeStatus| {
        live.iter()
            .find(|(id, _)| *id == node.id)
            .map_or_else(Live::default, |(_, live)| live.clone())
    };
    let mut doc = status_doc_with(&list(), clock::now(), &of);
    if !alerts {
        doc.alerts.clear();
    }
    doc
}

/// The status document of `nodes` at `now`, with what the UI reads of it: each node's peer set,
/// each network's UNREACHABLE and the alerts. As `?herd` runs them, Zakura · Mainnet has inbound
/// peers and the main zebrad has had none in 6 h (a sibling may hold the slots), and no Testnet
/// node has had one, so Testnet is UNREACHABLE; any other node is not known yet. The alerts are
/// a STALLED and RECOVERED of the first node, and the UNREACHABLE of each node it holds for.
/// Every node runs at the tip with its kind's typical figures ([`Live::typical`]): for the
/// native tests, which have no mock running.
#[cfg(test)]
pub fn status_doc(nodes: &[NodeInfo], now: SystemTime) -> StatusDoc {
    status_doc_with(nodes, now, &|node| Live::typical(node.kind, node.network))
}

/// The status document of `nodes` at `now`, as `status_doc` describes it, with each node's phase
/// and figures now from `live` of it.
fn status_doc_with(
    nodes: &[NodeInfo],
    now: SystemTime,
    live: &dyn Fn(&NodeStatus) -> Live,
) -> StatusDoc {
    let now = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let reachable = |info: &NodeInfo| match info.id.as_str() {
        "zakura-mainnet" => Some(true),
        "zebrad-mainnet" | "zebrad-testnet" | "zakura-testnet" => Some(false),
        _ => None,
    };
    let unreachable = |network| {
        let mut ours = nodes
            .iter()
            .filter(|info| info.network == network)
            .peekable();
        ours.peek().is_some() && ours.all(|info| reachable(info) == Some(false))
    };
    let alert = |ago: u64, kind, info: &NodeInfo, text: String| Alert {
        at: now.saturating_sub(ago),
        kind,
        network: Some(info.network),
        node: Some(info.id.clone()),
        text,
        detail: None,
    };
    let mut alerts = Vec::new();
    if let Some(first) = nodes.first() {
        let id = &first.id;
        let stalled = format!(
            "STALLED {id}: no progress for 30m (running, block 3,160,000, 0 automatic restarts)"
        );
        alerts.push(alert(7_200, AlertKind::Stalled, first, stalled));
        let recovered = format!("RECOVERED {id} (block 3,160,000)");
        alerts.push(alert(6_000, AlertKind::Recovered, first, recovered));
    }
    for info in nodes.iter().filter(|info| unreachable(info.network)) {
        let network = info.network;
        let text = format!(
            "UNREACHABLE {}: Zeal's Running nodes on {network} had no inbound peer in 6h",
            info.id
        );
        alerts.push(alert(3_600, AlertKind::Unreachable, info, text));
    }
    let node = |info: &NodeInfo| NodeStatus {
        id: info.id.clone(),
        name: info.name.clone(),
        kind: info.kind,
        program: ProgramStatus {
            program: info.program.clone(),
            verified: None,
            commit: None,
            sha256: None,
        },
        version: None,
        network: info.network,
        state: "running".into(),
        pruned: false,
        restarts: 0,
        uptime_secs: None,
        height: None,
        headers: None,
        behind: None,
        peers: None,
        ready: None,
        rpc_error: None,
        stalled: false,
        logs: LogStatus { warn: 0, error: 0 },
        now: None,
        lifetime: None,
        data_bytes: None,
        sync: None,
        efficiency: None,
        eos: None,
        zeal_requests_per_min: None,
        peer_set: Some(PeerSetStatus {
            inbound: u16::from(reachable(info) == Some(true)) * 3,
            outbound: 8,
            joined_24h: None,
            left_24h: None,
            out_top_group: 2,
            reachable: reachable(info),
            turned_away_24h: Some([3, 41, 17]),
            handshake_ms_24h: Some(180),
            rtt_ms: Some([95, 310]),
            ping_stalled: 1,
        }),
        book: None,
        day: None,
    };
    let networks = [Network::Mainnet, Network::Testnet];
    let has = |network: &Network| nodes.iter().any(|info| info.network == *network);
    let network = |network| NetworkStatus {
        network,
        top: None,
        herd: HerdState::Off,
        chain_stalled: false,
        splits: Vec::new(),
        unreachable: unreachable(network),
        perf: None,
    };
    let mut doc = StatusDoc {
        zeal: ZealStatus {
            version: env!("CARGO_PKG_VERSION").into(),
            mode: Mode::Desktop,
            name: String::new(),
            started_at: now,
            cpu_cores: None,
            rss: None,
            written_bps: None,
            requests_per_min: None,
            webhook: None,
            p2p: None,
        },
        updated_at: now,
        volumes: Vec::new(),
        networks: networks.into_iter().filter(has).map(network).collect(),
        nodes: nodes.iter().map(node).collect(),
        alerts,
    };
    super::status::fill(&mut doc, live);
    doc
}

/// The ring of `node`.
fn log_ring(node: &NodeId) -> Option<LogRing> {
    if is_main(node) {
        Some(mock().log.clone())
    } else {
        herd::log_ring(node)
    }
}

/// Streams `node`'s log to `on_batch`, as the bridge does: the ring first, from `since` on, then
/// every 400 ms the lines logged since, until another subscription or `unsubscribe_logs` ends
/// it.
pub fn subscribe_logs(
    node: &NodeId,
    since: Option<u64>,
    on_batch: impl Fn(Vec<LogLine>) + 'static,
) -> Result<(), String> {
    let ring = log_ring(node).ok_or_else(|| not_found(node))?;
    let mine = LOG_SUBSCRIPTION.with(|generation| {
        let mine = generation.get().wrapping_add(1);
        generation.set(mine);
        mine
    });
    let on_batch: Rc<dyn Fn(Vec<LogLine>)> = Rc::new(on_batch);
    let from = since.unwrap_or(0);
    set_timeout(
        move || send_logs(ring, mine, from, on_batch),
        Duration::ZERO,
    );
    Ok(())
}

/// One batch of the subscription `mine`: the ring's lines from `next` on, while it is the newest.
fn send_logs(ring: LogRing, mine: u64, next: u64, on_batch: Rc<dyn Fn(Vec<LogLine>)>) {
    if LOG_SUBSCRIPTION.with(Cell::get) != mine {
        return;
    }
    let batch = ring.since(next);
    let next = batch.last().map_or(next, |line| line.seq.saturating_add(1));
    if !batch.is_empty() {
        on_batch(batch);
    }
    set_timeout(
        move || send_logs(ring, mine, next, on_batch),
        LOG_BATCH_INTERVAL,
    );
}

/// Ends the window's log subscription.
pub fn unsubscribe_logs() {
    LOG_SUBSCRIPTION.with(|generation| generation.set(generation.get().wrapping_add(1)));
}

/// `node`'s kept lines with `seq >= since`.
pub async fn log_history(node: &NodeId, since: u64) -> Result<Vec<LogLine>, String> {
    sleep(50).await;
    Ok(log_ring(node).ok_or_else(|| not_found(node))?.since(since))
}

pub async fn start_node(node: &NodeId) -> Result<(), String> {
    if is_main(node) {
        return super::start_zebrad().await;
    }
    herd::start_node(node)
        .await
        .ok_or_else(|| not_found(node))?
}

pub async fn start_node_killing_stale(node: &NodeId) -> Result<(), String> {
    if is_main(node) {
        super::start_zebrad_killing_stale().await;
        return Ok(());
    }
    herd::start_node(node)
        .await
        .ok_or_else(|| not_found(node))?
}

pub async fn stop_node(node: &NodeId) -> Result<(), String> {
    if is_main(node) {
        super::stop_zebrad().await;
        return Ok(());
    }
    herd::stop_node(node).await.ok_or_else(|| not_found(node))
}

pub async fn restart_node(node: &NodeId) -> Result<(), String> {
    if is_main(node) {
        super::restart_zebrad().await;
        return Ok(());
    }
    herd::restart_node(node)
        .await
        .ok_or_else(|| not_found(node))
}

pub async fn read_config(node: &NodeId) -> Result<ConfigDocument, String> {
    if is_main(node) {
        return super::config::read_config().await;
    }
    sleep(150).await;
    herd::read_config(node)
}

pub async fn apply_config(
    node: &NodeId,
    text: String,
    token: String,
) -> Result<ApplyOutcome, ApplyError> {
    if is_main(node) {
        return super::config::apply_config(text, token).await;
    }
    sleep(300).await;
    herd::apply_config(node, text, token)
        .await
        .map_err(|message| ApplyError {
            kind: ApplyErrorKind::Conflict,
            message,
        })
}

pub async fn reset_config(node: &NodeId) -> Result<ConfigDocument, String> {
    if is_main(node) {
        return super::config::reset_config().await;
    }
    sleep(300).await;
    herd::reset_config(node)
}

pub async fn choose_data_dir(node: &NodeId, path: String) -> Result<NodeDataDirChoice, String> {
    refuse_declared(node)?;
    if is_main(node) {
        let choice = super::choose_data_dir(path).await?;
        emit_nodes();
        return Ok(choice);
    }
    Err("(mock) only the main node's data folder can be changed".into())
}

pub async fn delete_node_data(node: &NodeId) -> Result<u64, String> {
    if is_main(node) {
        return super::delete_node_data().await;
    }
    sleep(700).await;
    herd::delete_data(node)
}

/// The rules for a name, as the backend keeps them: not empty, at most
/// [`NodeInfo::MAX_NAME_LEN`] characters, no other node's (ignoring case).
fn check_name(name: &str, others: &[NodeInfo]) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("give the node a name".into());
    }
    if name.chars().count() > NodeInfo::MAX_NAME_LEN {
        return Err(format!(
            "the name is longer than {} characters",
            NodeInfo::MAX_NAME_LEN
        ));
    }
    if others
        .iter()
        .any(|other| other.name.trim().to_lowercase() == name.to_lowercase())
    {
        return Err(format!("another node is called {name:?}"));
    }
    Ok(name.to_owned())
}

/// The backend's program guard, plus the browser mock's explicit unavailable-Beta state. A
/// picked file is run first ([`check_program`]), as the backend's registry does.
async fn check_new_program(
    kind: NodeKind,
    program: &NodeProgram,
    beta_unavailable: bool,
) -> Result<(), String> {
    if let NodeProgram::File { path } = program {
        return check_program(kind, path.clone()).await.map(drop);
    }
    check_offered(kind, program, beta_unavailable)
}

/// [`check_new_program`] for a program that is not a picked file.
fn check_offered(
    kind: NodeKind,
    program: &NodeProgram,
    beta_unavailable: bool,
) -> Result<(), String> {
    let channel = match program {
        // On Linux (the mock's default) releases are downloaded as their node starts.
        NodeProgram::Release { .. } if !releases_offered() => return Err(NOT_OFFERED.into()),
        NodeProgram::File { .. } | NodeProgram::Release { .. } => return Ok(()),
        _ if !kind.bundled() => {
            return Err(format!(
                "Zeal bundles zebrad only: pick a {} program for a {kind} node",
                kind.program()
            ));
        }
        bundled => bundled.channel().expect("a bundled program has a channel"),
    };
    if channel_available(channel, beta_unavailable) {
        Ok(())
    } else {
        Err(format!(
            "the bundled {} channel is not available",
            channel.as_str()
        ))
    }
}

thread_local! {
    /// The releases the mock downloaded, by kind and tag.
    static FETCHED: RefCell<Vec<(NodeKind, String)>> = const { RefCell::new(Vec::new()) };
    /// The releases downloading, with the bytes done of [`ARCHIVE_BYTES`].
    static DOWNLOADING: RefCell<Vec<(NodeKind, String, u64)>> = const { RefCell::new(Vec::new()) };
}

/// The size of every mock release's archive.
const ARCHIVE_BYTES: u64 = 50_000_000;

/// The backend's refusal of a release off Linux.
const NOT_OFFERED: &str = "Zebra and Zakura publish Linux binaries only";

/// Whether the mock's computer runs releases: unless `?os=` makes it macOS or Windows.
pub fn releases_offered() -> bool {
    mock().flags.os == OsFlag::Linux
}

/// The backend's releases of `kind`: the two newest of each kind, listed until fetched, and a
/// tag downloading or downloaded besides. None off Linux.
pub fn list_releases(kind: NodeKind) -> Vec<ReleaseInfo> {
    if !releases_offered() {
        return Vec::new();
    }
    let tags: [(&str, u64); 2] = match kind {
        NodeKind::Zebrad => [("v7.3.0", 4), ("v7.2.0", 40)],
        NodeKind::Zakura => [("v1.9.1", 9), ("v1.9.0", 30)],
    };
    let now = (clock::now().duration_since(UNIX_EPOCH)).map_or(0, |since| since.as_secs());
    let fetched = FETCHED.with_borrow(Clone::clone);
    let downloading = DOWNLOADING.with_borrow(Clone::clone);
    let listed = tags.map(|(tag, days)| (tag.to_owned(), now.saturating_sub(days * 86_400)));
    let extra = (fetched.iter().map(|(of, tag)| (of, tag)))
        .chain(downloading.iter().map(|(of, tag, _)| (of, tag)))
        .filter(|(of, tag)| **of == kind && !tags.iter().any(|(listed, _)| listed == tag))
        .map(|(_, tag)| (tag.clone(), 0));
    (listed.into_iter().chain(extra))
        .map(|(tag, published_at)| ReleaseInfo {
            kind,
            in_window: published_at > 0,
            retired: false,
            state: match downloading
                .iter()
                .find(|(of, at, _)| *of == kind && *at == tag)
            {
                Some((_, _, done)) => ReleaseState::Downloading {
                    done: *done,
                    total: Some(ARCHIVE_BYTES),
                },
                None if fetched.contains(&(kind, tag.clone())) => ReleaseState::Verified {
                    sha256: "0".repeat(64),
                    commit: (kind == NodeKind::Zebrad).then(|| "3f5c9d2e7a41".into()),
                },
                None => ReleaseState::Listed,
            },
            tag,
            published_at,
        })
        .collect()
}

/// Keeps `kind`'s release `tag` as downloaded.
pub fn mark_fetched(kind: NodeKind, tag: &str) {
    if !is_fetched(kind, tag) {
        FETCHED.with_borrow_mut(|fetched| fetched.push((kind, tag.to_owned())));
    }
}

/// Whether the mock downloaded `kind`'s release `tag`.
pub fn is_fetched(kind: NodeKind, tag: &str) -> bool {
    FETCHED.with_borrow(|fetched| {
        fetched
            .iter()
            .any(|(of, at)| (*of, at.as_str()) == (kind, tag))
    })
}

/// A start of a node on `program`, as the backend's: a release not downloaded yet is fetched
/// first, `status` naming it meanwhile. `Ok(false)` when `current` says a stop came meanwhile:
/// the start ends. A release that cannot be had fails the start before anything runs.
pub async fn fetch_for_start(
    kind: NodeKind,
    program: NodeProgram,
    status: &ArcRwSignal<Status>,
    current: impl Fn() -> bool,
) -> Result<bool, String> {
    let NodeProgram::Release { tag } = program else {
        return Ok(true);
    };
    if is_fetched(kind, &tag) {
        return Ok(true);
    }
    status.update(|status| status.downloading = Some(tag.clone()));
    let fetched = fetch_release(kind, tag).await;
    if !current() {
        return Ok(false);
    }
    status.update(|status| status.downloading = None);
    let Err(why) = fetched else {
        return Ok(true);
    };
    let why = format!("release not downloaded: {why}");
    status.update(|status| {
        status.phase = Phase::Failed {
            class: ExitClass::SpawnFailed,
        };
        status.last_exit = Some(ExitInfo {
            code: None,
            class: ExitClass::SpawnFailed,
            detail: Some(why.clone()),
            at: clock::now(),
            requested: false,
            spawned: false,
        });
    });
    Err(why)
}

/// The backend's download and verification of `kind`'s release `tag`, a fifth of the archive
/// every 400 ms: a `v` tag verifies. None off Linux. A release is listed once, however often it
/// is fetched, as the backend's are: a fetch while it downloads shares that download.
pub async fn fetch_release(kind: NodeKind, tag: String) -> Result<(), String> {
    if !releases_offered() {
        return Err(NOT_OFFERED.into());
    }
    if is_fetched(kind, &tag) {
        return Ok(());
    }
    DOWNLOADING.with_borrow_mut(|downloading| {
        if !(downloading.iter()).any(|(of, at, _)| (*of, at) == (kind, &tag)) {
            downloading.push((kind, tag.clone(), 0));
        }
    });
    for _ in 0..5 {
        sleep(400).await;
        DOWNLOADING.with_borrow_mut(|downloading| {
            for (_, _, done) in downloading
                .iter_mut()
                .filter(|(of, at, _)| *of == kind && *at == tag)
            {
                *done = done.saturating_add(ARCHIVE_BYTES / 5).min(ARCHIVE_BYTES);
            }
        });
    }
    DOWNLOADING
        .with_borrow_mut(|downloading| downloading.retain(|(of, at, _)| (*of, at) != (kind, &tag)));
    if !tag.starts_with('v') {
        return Err(format!("{tag} has no {} release", kind.label()));
    }
    mark_fetched(kind, &tag);
    Ok(())
}

/// The backend's refresh of the release lists.
pub async fn refresh_releases() {
    sleep(300).await;
}

/// The file picker for a node's program: the mock picks a zakurad.
pub async fn pick_program() -> Option<String> {
    sleep(300).await;
    Some("/usr/local/bin/zakurad".into())
}

/// The backend's `--version` check of a picked file, by its name: one named after the kind's
/// program (`zakurad`, `zebrad-7.3.0`) answers with a version, any other is another program.
pub async fn check_program(kind: NodeKind, path: String) -> Result<String, String> {
    sleep(600).await;
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let found = name.split(['-', '.']).next().unwrap_or_default();
    match (found, kind) {
        ("", _) => Err("this is a folder, not a program".into()),
        ("zakurad", NodeKind::Zakura) => Ok("1.9.1".into()),
        ("zebrad", NodeKind::Zebrad) => Ok(launcher_types::ZebradChannel::Stable.version().into()),
        (other, _) => Err(format!("this is {other}, not {}", kind.program())),
    }
}

/// The backend's check of a draft's or an edit's ports (`check_ports`), short of probing them: one for
/// each role the kind listens on, none 0, none twice and none another node's.
fn check_ports(
    kind: NodeKind,
    network: launcher_types::Network,
    ports: &[NodePort],
    nodes: &[NodeInfo],
) -> Result<(), String> {
    if let Some(missing) = (kind.default_ports(network).into_iter())
        .find(|wanted| !ports.iter().any(|port| port.role == wanted.role))
    {
        return Err(format!("the node needs a {} port", missing.role.label()));
    }
    for (index, port) in ports.iter().enumerate() {
        let role = port.role.label();
        if port.port == 0 {
            return Err(format!(
                "the {role} port 0 cannot be used: pick a port above 0"
            ));
        }
        if ports[..index].iter().any(|other| other.port == port.port) {
            return Err(format!(
                "the {role} port {} cannot be used: it is given twice",
                port.port
            ));
        }
        if let Some(holder) = nodes
            .iter()
            .find(|node| node.ports.iter().any(|other| other.port == port.port))
        {
            return Err(format!(
                "the {role} port {} is {}'s",
                port.port, holder.name
            ));
        }
    }
    Ok(())
}

fn taken_ports(nodes: &[NodeInfo]) -> Vec<u16> {
    nodes
        .iter()
        .flat_map(|node| node.ports.iter().map(|port| port.port))
        .collect()
}

pub async fn add_node(draft: NodeDraft) -> Result<NodeInfo, String> {
    sleep(400).await;
    let nodes = list();
    if nodes.len() >= MAX_NODES {
        return Err(format!("Zeal runs at most {MAX_NODES} nodes"));
    }
    if draft.prune && draft.kind != NodeKind::Zakura {
        return Err(format!("{} nodes cannot be pruned", draft.kind));
    }
    check_new_program(draft.kind, &draft.program, mock().flags.beta_unavailable).await?;
    let name = check_name(&draft.name, &nodes)?;
    let mut taken: Vec<NodeId> = nodes.iter().map(|node| node.id.clone()).collect();
    taken.extend(KEPT.with_borrow(Clone::clone));
    let id = match draft.id {
        Some(id) if taken.contains(&id) => return Err(format!("another node has the id {id}")),
        Some(id) => id,
        None => NodeId::suggest(draft.kind, draft.network, &taken),
    };
    if let Some(ports) = &draft.ports {
        check_ports(draft.kind, draft.network, ports, &nodes)?;
    }
    let ports = draft
        .ports
        .unwrap_or_else(|| node_ports(draft.kind, draft.network, &taken_ports(&nodes)));
    if let Some(dir) = &draft.data_dir {
        if !dir.starts_with('/') {
            return Err(format!("the data folder {dir:?} is not an absolute path"));
        }
        if let Some(holder) = nodes.iter().find(|node| &node.data_dir == dir) {
            return Err(format!(
                "{dir} is {}'s data folder, or overlaps it",
                holder.name
            ));
        }
    }
    let own_folder = format!("{DEFAULT_DATA_DIR}/nodes/{id}");
    let info = NodeInfo {
        data_dir: draft.data_dir.unwrap_or_else(|| own_folder.clone()),
        own_folder: Some(own_folder),
        id,
        name,
        kind: draft.kind,
        network: draft.network,
        ports,
        program: draft.program,
        autostart: draft.autostart,
        stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
    };
    herd::add_node(info.clone());
    emit_nodes();
    Ok(info)
}

pub async fn update_node(node: &NodeId, update: NodeUpdate) -> Result<NodeInfo, String> {
    sleep(200).await;
    let nodes = list();
    let current = nodes
        .iter()
        .find(|info| &info.id == node)
        .cloned()
        .ok_or_else(|| not_found(node))?;
    let others: Vec<NodeInfo> = nodes.into_iter().filter(|info| &info.id != node).collect();
    if update
        .program
        .as_ref()
        .is_some_and(|p| *p != current.program)
        || update.ports.as_ref().is_some_and(|p| *p != current.ports)
        || update.network.is_some_and(|n| n != current.network)
        || update.autostart.is_some_and(|on| !on && current.autostart)
    {
        refuse_declared(node)?;
    }
    let mut next = current.clone();
    if let Some(name) = &update.name {
        next.name = check_name(name, &others)?;
    }
    if let Some(autostart) = update.autostart {
        next.autostart = autostart;
    }
    if let Some(secs) = update.stop_grace_secs {
        if !STOP_GRACE_SECS.contains(&secs) {
            return Err(format!(
                "the stop grace period of {secs} s must be between {} and {} s",
                STOP_GRACE_SECS.start(),
                STOP_GRACE_SECS.end()
            ));
        }
        next.stop_grace_secs = secs;
    }
    if let Some(program) = &update.program
        && *program != current.program
    {
        check_new_program(current.kind, program, mock().flags.beta_unavailable).await?;
        next.program = program.clone();
    }
    if let Some(network) = update.network
        && network != current.network
    {
        next.network = network;
        next.ports = node_ports(current.kind, network, &taken_ports(&others));
        if update.name.is_none()
            && NodeInfo::is_default_name(&current.name, current.kind, current.network)
        {
            let names: Vec<&str> = others.iter().map(|other| other.name.as_str()).collect();
            next.name = NodeInfo::unique_default_name(current.kind, network, names);
        }
        // The first run gives the first node its network's id.
        let first_run = !mock()
            .settings
            .with_untracked(|settings| settings.first_run_done);
        if first_run && is_main(node) {
            let ids: Vec<NodeId> = others.iter().map(|other| other.id.clone()).collect();
            next.id = NodeId::suggest(current.kind, network, &ids);
        }
    }
    if let Some(ports) = &update.ports {
        check_ports(current.kind, next.network, ports, &others)?;
        next.ports = ports.clone();
    }
    if is_main(node) {
        mock().info.set(next.clone());
    } else {
        herd::set_info(node, next.clone());
    }
    emit_nodes();
    Ok(next)
}

pub async fn remove_node(node: &NodeId, delete_data: bool) -> Result<u64, String> {
    sleep(300).await;
    refuse_declared(node)?;
    if let [only] = list().as_slice() {
        return Err(format!(
            "Zeal needs a node: add another before removing {}",
            only.name
        ));
    }
    if is_main(node) {
        return remove_main(delete_data).await;
    }
    let name = herd::infos()
        .into_iter()
        .find(|info| &info.id == node)
        .map(|info| info.name)
        .ok_or_else(|| not_found(node))?;
    herd::stop_node(node).await.ok_or_else(|| not_found(node))?;
    sleep(800).await;
    let freed = herd::remove(node, delete_data).ok_or_else(|| not_found(node))?;
    // `?leftover`: the node leaves the list, but its folder stays, which keeps its id.
    let leftover = delete_data && mock().flags.leftover;
    if !delete_data || leftover {
        KEPT.with_borrow_mut(|kept| kept.push(node.clone()));
    }
    emit_nodes();
    if leftover {
        return Err(format!(
            "{name} was removed, but {DEFAULT_DATA_DIR}/nodes/{node} could not be deleted: (mock) permission denied"
        ));
    }
    Ok(freed)
}

/// Removes the main node, as the backend removes the first node: stopped first, refused while a
/// zebrad from an earlier launcher run is still running (`?stale`), and with its data deleted
/// its chain state (and, in the backend, its stored history) goes while the launcher's own files
/// stay. Its id is free again, as its files are not a folder of its own (`?leftover` leaves its
/// chain state behind).
async fn remove_main(delete_data: bool) -> Result<u64, String> {
    let mock = mock();
    if let Some(stale) = mock.status.with_untracked(|status| status.stale.clone()) {
        return Err(format!(
            "a zebrad from an earlier Zeal run is still running (pid {}): stop it, or start \
             the node and let Zeal stop it, then remove the node",
            stale.pid
        ));
    }
    if !format::data_change_allowed(&mock.phase()) {
        mock.stop(false);
        sleep(1600).await;
    }
    let name = mock.info.with_untracked(|info| info.name.clone());
    MAIN_REMOVED.with_borrow_mut(|removed| *removed = true);
    emit_nodes();
    if !delete_data {
        return Ok(0);
    }
    if mock.flags.leftover {
        return Err(format!(
            "{name} was removed, but {} could not be deleted: (mock) permission denied",
            mock.state_dir()
        ));
    }
    Ok(mock.state_bytes.swap(0, Ordering::Relaxed))
}

/// The main node at first: Zebra on Mainnet in the launcher's own folders, with zebrad's
/// default ports.
pub(super) fn first_node(data_dir: &str, network: launcher_types::Network) -> NodeInfo {
    let kind = NodeKind::Zebrad;
    NodeInfo {
        id: NodeId::suggest(kind, network, &Vec::new()),
        name: NodeInfo::default_name(kind, network),
        kind,
        network,
        data_dir: data_dir.to_owned(),
        own_folder: None,
        ports: kind.default_ports(network),
        program: NodeProgram::Bundled,
        autostart: true,
        stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_keep_the_backends_rules() {
        let first = first_node(DEFAULT_DATA_DIR, Network::Mainnet);
        assert!(check_name("  ", &[]).is_err());
        assert!(check_name("zebra · mainnet", std::slice::from_ref(&first)).is_err());
        assert_eq!(
            check_name("  Archive ", std::slice::from_ref(&first)),
            Ok("Archive".to_owned())
        );
    }

    #[test]
    fn add_node_checks_pins_and_the_mock_beta_override() {
        let check = |program: &NodeProgram, beta_unavailable| {
            check_offered(NodeKind::Zebrad, program, beta_unavailable)
        };
        for channel in launcher_types::ZebradChannel::ALL {
            let program = NodeProgram::from_channel(channel);
            assert_eq!(
                check(&program, false).is_ok(),
                channel.is_available(),
                "the normal mock must follow the {channel:?} pin"
            );
        }
        assert_eq!(
            check(&NodeProgram::BundledBeta, true),
            Err("the bundled beta channel is not available".to_owned())
        );
        assert_eq!(check(&NodeProgram::Bundled, true), Ok(()));
        assert_eq!(
            check(&NodeProgram::BundledNightly, true).is_ok(),
            launcher_types::ZebradChannel::Nightly.is_available(),
            "the override leaves Nightly to its pin"
        );
    }
}
