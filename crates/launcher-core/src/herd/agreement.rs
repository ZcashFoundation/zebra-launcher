//! The agreement actor (docs/HERD.md, Actors and channels): one task per network runs the
//! engine's rounds ([`launcher_herd::herd::Engine`]) over the nodes' tips and publishes the
//! network's [`HerdView`] on a `watch`.
//!
//! ```text
//!   registry ── watch<Vec<MemberInput>> ──▶ agreement[network] ── watch<HerdView> ──▶ `herd`
//!   each node ── status, stats (best), spec ─▶ │ probes through TipSource, over the
//!                       a tip or phase changed  │ monitor's RpcClient of the run
//!                                               │ (a Semaphore per node, a timeout each)
//! ```
//!
//! Rounds run only while two or more of the network's nodes are Running: then a
//! round runs when a node's tip or phase changes (changes within 250 ms make one round) and
//! every 10 s for the engine's timers. With fewer, there is nothing to compare: after one last
//! round, unpublished, so the engine sees the node that left, the actor publishes
//! [`HerdView::off`] and sleeps until a member or a phase changes, so a single node costs no
//! probes and no timer. The engine keeps what it knew through the spell, and tells a node's
//! runs apart by their start time (`Status::started_at`), so a node that stopped or restarted
//! with no round to see it still goes through its probation again, and its cached answers
//! are dropped. Probes run concurrently,
//! at most two per node, each with a 3 s timeout, and their answers reach the engine as they
//! arrive, so a slow node does not hold up the others. Each round ends with the engine's split
//! check (docs/HERD.md, Splits), whose probes, syncing nodes' included, go through the same
//! permits and timeout, and its `HerdView::splits`. A round whose tips moved while it ran
//! runs once more before it is published. No locks: the actor owns the engine and the
//! sources. A task beside each actor holds the view's sender and starts a new actor, with a
//! fresh engine, when one panics, and adds to Zeal's restart counter ([`HerdConfig::restarts`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_herd::herd::{Engine, MemberFacts, Now, Probe, ProbeResult};
use launcher_types::{
    BuildId, Network, NodeDetails, NodeId, NodeStats, Phase, Status,
    herd::{BlockRef, HerdView},
};
use tokio::{
    sync::{Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::{Instant, MissedTickBehavior},
};

use super::tips::{RpcTipSource, TipSource};
use crate::{
    nodes::NodeSpec,
    registry::{NodeHandle, RegistryHandle},
    rpc::RpcClient,
};

/// The networks, each with a herd of its own.
pub const NETWORKS: [Network; 2] = [Network::Mainnet, Network::Testnet];

/// How the actors run.
#[derive(Clone, Debug)]
pub struct HerdConfig {
    /// A round at least this often while the herd compares, for the timers: the monitor's
    /// tip poll.
    pub every: Duration,
    /// Tip changes this close together make one round.
    pub coalesce: Duration,
    /// How long a probe may take.
    pub probe_timeout: Duration,
    /// Probes in flight per node, so they never queue behind the monitor's poll.
    pub per_node: usize,
    /// The restarts of Zeal's tasks after a panic, which a restarted actor adds to and the
    /// Alerts task raises ZEAL ERROR for.
    pub restarts: Arc<AtomicU64>,
}

impl Default for HerdConfig {
    fn default() -> Self {
        HerdConfig {
            every: Duration::from_secs(10),
            coalesce: Duration::from_millis(250),
            probe_timeout: Duration::from_secs(3),
            per_node: 2,
            restarts: Arc::default(),
        }
    }
}

/// One node as the actors follow it.
#[derive(Clone, Debug)]
pub struct MemberInput {
    pub id: NodeId,
    /// Tells apart a node removed and added again under the same id.
    pub serial: u64,
    pub spec: watch::Receiver<NodeSpec>,
    pub status: watch::Receiver<Status>,
    pub stats: watch::Receiver<Option<NodeStats>>,
    pub details: watch::Receiver<Option<NodeDetails>>,
    /// The monitor's client of the node's current run, which the probes share.
    pub rpc: watch::Receiver<Option<RpcClient>>,
}

impl MemberInput {
    /// The member for a registry node.
    pub fn of(node: &NodeHandle) -> Self {
        MemberInput {
            id: node.id.clone(),
            serial: node.serial,
            spec: node.watch_spec(),
            status: node.supervisor.watch_status(),
            stats: node.stats.clone(),
            details: node.details.clone(),
            rpc: node.rpc.clone(),
        }
    }

    pub(crate) fn network(&self) -> Network {
        self.spec.borrow().network
    }

    /// Whether it is Running, with a chain the herd compares.
    pub(crate) fn runs(&self) -> bool {
        self.status.borrow().phase == Phase::Running
    }

    fn tip(&self) -> Option<BlockRef> {
        self.stats
            .borrow()
            .as_ref()
            .and_then(|stats| stats.best.clone())
    }

    /// Its facts. The program is the one its run executes: a program saved since names only
    /// later runs. A node that never ran is named by its spec's.
    fn facts(&self) -> MemberFacts {
        let spec = self.spec.borrow().clone();
        let (phase, started_at, build, program) = {
            let status = self.status.borrow();
            let build = status.build.as_ref().and_then(BuildId::tag);
            let program = status.program.as_ref().unwrap_or(&spec.program);
            let program = program.label(spec.kind);
            (status.phase.clone(), status.started_at, build, program)
        };
        MemberFacts {
            id: self.id.clone(),
            name: spec.name,
            kind: spec.kind,
            program,
            build,
            phase,
            started_at,
            stats: self.stats.borrow().clone(),
        }
    }
}

/// The herds' views. Cheap to clone; the actors stop when every handle and every receiver is
/// gone. The default has no network, for a reader of [`HerdHandle::views`] with no herd.
#[derive(Clone, Debug, Default)]
pub struct HerdHandle {
    views: Vec<(Network, watch::Receiver<HerdView>)>,
}

impl HerdHandle {
    /// `network`'s view, following its changes.
    pub fn watch(&self, network: Network) -> watch::Receiver<HerdView> {
        self.views
            .iter()
            .find(|(candidate, _)| *candidate == network)
            .map(|(_, view)| view.clone())
            .expect("every network has an actor")
    }

    /// Every network's view now, Mainnet first: the `get_herd` snapshot.
    pub fn views(&self) -> Vec<HerdView> {
        self.views
            .iter()
            .map(|(_, view)| view.borrow().clone())
            .collect()
    }
}

/// Starts the actors over the registry's nodes and their RPC. Must be called inside a Tokio
/// runtime.
pub fn spawn(registry: &RegistryHandle, config: HerdConfig) -> HerdHandle {
    spawn_with(members_of(registry), config, |client: &RpcClient| {
        RpcTipSource::new(client.clone())
    })
}

/// The registry's nodes as members, kept up to date by a task until the registry or every
/// receiver is gone.
pub fn members_of(registry: &RegistryHandle) -> watch::Receiver<Vec<MemberInput>> {
    let mut nodes = registry.watch_nodes();
    let members = |nodes: &[NodeHandle]| nodes.iter().map(MemberInput::of).collect::<Vec<_>>();
    let (tx, rx) = watch::channel(members(&nodes.borrow_and_update()));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = nodes.changed() => if changed.is_err() {
                    return;
                },
                () = tx.closed() => return,
            }
            tx.send_replace(members(&nodes.borrow_and_update()));
        }
    });
    rx
}

/// Like [`spawn`], with the members and the sources given: `new_source` builds a node's
/// source from the client its monitor made for the run, for each run.
pub(crate) fn spawn_with<S, F>(
    members: watch::Receiver<Vec<MemberInput>>,
    config: HerdConfig,
    new_source: F,
) -> HerdHandle
where
    S: TipSource,
    F: Fn(&RpcClient) -> S + Send + Sync + 'static,
{
    let new_source = Arc::new(new_source);
    let views = NETWORKS
        .iter()
        .map(|&network| {
            let (tx, rx) = watch::channel(HerdView::off(network, SystemTime::now()));
            tokio::spawn(supervise(
                network,
                members.clone(),
                config.clone(),
                new_source.clone(),
                Arc::new(tx),
            ));
            (network, rx)
        })
        .collect();
    HerdHandle { views }
}

/// Runs `network`'s actor, and a new one with a fresh engine after a panic, so the view never
/// stays on its last sentence with no one updating it (docs/HERD.md, Actors and channels). The
/// view's sender is shared with the actor, so it outlives a panicked one. A new actor starts
/// a round's interval later, so a panic at every round does not spin.
async fn supervise<S, F>(
    network: Network,
    members: watch::Receiver<Vec<MemberInput>>,
    config: HerdConfig,
    new_source: Arc<F>,
    out: Arc<watch::Sender<HerdView>>,
) where
    S: TipSource,
    F: Fn(&RpcClient) -> S + Send + Sync + 'static,
{
    loop {
        let (ticks_tx, ticks_rx) = mpsc::channel(1);
        let actor = Actor {
            network,
            members: members.clone(),
            config: config.clone(),
            new_source: new_source.clone(),
            out: out.clone(),
            engine: Engine::new(network),
            start: Instant::now(),
            sources: BTreeMap::new(),
            forwarders: BTreeMap::new(),
            ticks_tx,
            ticks_rx,
        };
        match tokio::spawn(actor.run()).await {
            Err(err) if err.is_panic() => {
                config.restarts.fetch_add(1, Ordering::Relaxed);
                tracing::error!(network = network.as_str(), %err, "herd checks restarted");
            }
            _ => return,
        }
        tokio::select! {
            () = tokio::time::sleep(config.every) => {}
            () = out.closed() => return,
        }
    }
}

/// A node's source for its current run.
struct Source<S> {
    /// The run's client the source was built from.
    client: RpcClient,
    source: S,
    permits: Arc<Semaphore>,
}

struct Actor<S, F> {
    network: Network,
    members: watch::Receiver<Vec<MemberInput>>,
    config: HerdConfig,
    new_source: Arc<F>,
    out: Arc<watch::Sender<HerdView>>,
    engine: Engine,
    start: Instant,
    sources: BTreeMap<NodeId, Source<S>>,
    /// The task per member that says when its tip, phase or spec changed.
    forwarders: BTreeMap<(NodeId, u64), JoinHandle<()>>,
    ticks_tx: mpsc::Sender<()>,
    ticks_rx: mpsc::Receiver<()>,
}

impl<S, F> Drop for Actor<S, F> {
    fn drop(&mut self) {
        for task in self.forwarders.values() {
            task.abort();
        }
    }
}

impl<S, F> Actor<S, F>
where
    S: TipSource,
    F: Fn(&RpcClient) -> S + Send + Sync + 'static,
{
    async fn run(mut self) {
        self.follow();
        loop {
            let flow = if self.comparing() {
                self.compare().await
            } else {
                self.idle().await
            };
            if flow.is_break() {
                return;
            }
        }
    }

    /// Whether two or more of the network's members run: only then is there
    /// something to compare.
    fn comparing(&self) -> bool {
        self.members
            .borrow()
            .iter()
            .filter(|member| member.network() == self.network && member.runs())
            .nth(1)
            .is_some()
    }

    /// Runs a round at once, then when a tip or phase changes and every `every`, until fewer
    /// than two members run. Breaks when the actor is to stop.
    async fn compare(&mut self) -> ControlFlow<()> {
        let mut every = tokio::time::interval(self.config.every);
        every.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                changed = self.members.changed() => {
                    if changed.is_err() {
                        return ControlFlow::Break(());
                    }
                    self.follow();
                }
                Some(()) = self.ticks_rx.recv() => {
                    tokio::time::sleep(self.config.coalesce).await;
                    while self.ticks_rx.try_recv().is_ok() {}
                }
                _ = every.tick() => {}
                () = self.out.closed() => return ControlFlow::Break(()),
            }
            if !self.comparing() {
                // One last round, unpublished, so the engine sees the node that left: back,
                // it goes through its probation again.
                self.round().await;
                return ControlFlow::Continue(());
            }
            let view = self.round().await;
            self.publish(view);
        }
    }

    /// Publishes Off and waits, with no timer and no probes, until two members run. The
    /// engine keeps what it knew: a spell Off longer than a minute restarts its timers and
    /// the herd's grace, as a sleep does, so they never count time the herd did not watch,
    /// and a member whose run changed meanwhile starts afresh, as the facts carry each run's
    /// start time. Breaks when the actor is to stop.
    async fn idle(&mut self) -> ControlFlow<()> {
        self.sources.clear();
        self.publish(HerdView::off(self.network, SystemTime::now()));
        loop {
            tokio::select! {
                changed = self.members.changed() => {
                    if changed.is_err() {
                        return ControlFlow::Break(());
                    }
                    self.follow();
                }
                Some(()) = self.ticks_rx.recv() => {}
                () = self.out.closed() => return ControlFlow::Break(()),
            }
            if self.comparing() {
                return ControlFlow::Continue(());
            }
        }
    }

    /// Starts a forwarder for each new member and stops those of members that left.
    fn follow(&mut self) {
        let members = self.members.borrow_and_update().clone();
        let present: BTreeSet<(NodeId, u64)> = members
            .iter()
            .map(|member| (member.id.clone(), member.serial))
            .collect();
        self.forwarders.retain(|key, task| {
            let keep = present.contains(key);
            if !keep {
                task.abort();
            }
            keep
        });
        let ids: BTreeSet<&NodeId> = members.iter().map(|member| &member.id).collect();
        self.sources.retain(|id, _| ids.contains(id));
        for member in members {
            let key = (member.id.clone(), member.serial);
            if !self.forwarders.contains_key(&key) {
                let task = tokio::spawn(forward(member, self.network, self.ticks_tx.clone()));
                self.forwarders.insert(key, task);
            }
        }
    }

    /// One round, and once more if the tips moved meanwhile: the view it ends with.
    async fn round(&mut self) -> HerdView {
        let mut again = false;
        loop {
            let members: Vec<MemberInput> = self
                .members
                .borrow()
                .iter()
                .filter(|member| member.network() == self.network)
                .cloned()
                .collect();
            self.refresh_sources(&members);
            let facts: Vec<MemberFacts> = members.iter().map(MemberInput::facts).collect();
            let tips: Vec<Option<BlockRef>> = facts
                .iter()
                .map(|fact| fact.stats.as_ref().and_then(|stats| stats.best.clone()))
                .collect();
            let now = Now {
                mono: self.start.elapsed(),
                wall: SystemTime::now(),
            };
            let probes = self.engine.begin(facts, now);
            self.run_probes(probes).await;
            let view = self.engine.finish();
            let moved = members
                .iter()
                .zip(&tips)
                .any(|(member, tip)| member.tip() != *tip);
            if !moved || again {
                return view;
            }
            again = true;
        }
    }

    /// Asks `probes` and every follow-up the engine asks for, feeding it each answer as it
    /// arrives.
    async fn run_probes(&mut self, probes: Vec<Probe>) {
        let mut running = JoinSet::new();
        let mut ready = self.spawn_probes(&mut running, probes);
        loop {
            let answers = if ready.is_empty() {
                match running.join_next().await {
                    Some(Ok(answer)) => vec![answer],
                    Some(Err(err)) => {
                        tracing::warn!(%err, "a probe task failed");
                        continue;
                    }
                    None => return,
                }
            } else {
                std::mem::take(&mut ready)
            };
            let next = self.engine.answer(answers);
            ready = self.spawn_probes(&mut running, next);
        }
    }

    /// Starts each probe on its node's source, holding one of its permits and within the
    /// timeout. A node without a source answers at once that the probe failed.
    fn spawn_probes(
        &self,
        running: &mut JoinSet<(Probe, ProbeResult)>,
        probes: Vec<Probe>,
    ) -> Vec<(Probe, ProbeResult)> {
        let mut failed = Vec::new();
        for probe in probes {
            let Some(source) = self.sources.get(&probe.node) else {
                failed.push((probe, ProbeResult::Failed));
                continue;
            };
            let (tips, permits) = (source.source.clone(), source.permits.clone());
            let timeout = self.config.probe_timeout;
            running.spawn(async move {
                let result = match permits.acquire_owned().await {
                    Ok(_permit) => {
                        tokio::time::timeout(timeout, tips.hash_at(probe.height, timeout))
                            .await
                            .unwrap_or(ProbeResult::Failed)
                    }
                    Err(_) => ProbeResult::Failed,
                };
                (probe, result)
            });
        }
        failed
    }

    /// A source for each running member, rebuilt when its monitor makes a new client: a new
    /// run.
    fn refresh_sources(&mut self, members: &[MemberInput]) {
        for member in members {
            let running = member.status.borrow().phase == Phase::Running;
            let client = running.then(|| member.rpc.borrow().clone()).flatten();
            let Some(client) = client else {
                self.sources.remove(&member.id);
                continue;
            };
            if self
                .sources
                .get(&member.id)
                .is_some_and(|source| source.client.same_client(&client))
            {
                continue;
            }
            let source = (self.new_source)(&client);
            self.sources.insert(
                member.id.clone(),
                Source {
                    client,
                    source,
                    permits: Arc::new(Semaphore::new(self.config.per_node)),
                },
            );
        }
    }

    /// Publishes `view`; receivers hear of it when more than its time changed.
    fn publish(&self, view: HerdView) {
        self.out.send_if_modified(|current| {
            let changed = HerdView {
                updated_at: view.updated_at,
                ..current.clone()
            } != view;
            *current = view;
            changed
        });
    }
}

/// Says when `member`'s tip, phase or spec changed, while it is on `network` (or its spec
/// moved it), until its channels or the actor are gone. It reads what it compares against
/// when it is called, not when its task first runs: the actor decides whether to compare
/// right after it spawns the task, and with no herd it waits for a tick alone, so a change
/// made in between must still be said.
pub(super) fn forward(
    mut member: MemberInput,
    network: Network,
    ticks: mpsc::Sender<()>,
) -> impl Future<Output = ()> + Send + 'static {
    let tip_of = |stats: &Option<NodeStats>| stats.as_ref().and_then(|stats| stats.best.clone());
    let mut tip = tip_of(&member.stats.borrow_and_update());
    let mut phase = member.status.borrow_and_update().phase.clone();
    member.spec.borrow_and_update();
    async move {
        loop {
            let changed = tokio::select! {
                changed = member.stats.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = tip_of(&member.stats.borrow_and_update());
                    let moved = now != tip;
                    tip = now;
                    moved && member.network() == network
                }
                changed = member.status.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = member.status.borrow_and_update().phase.clone();
                    let moved = now != phase;
                    phase = now;
                    moved && member.network() == network
                }
                changed = member.spec.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    member.spec.borrow_and_update();
                    true
                }
            };
            if changed
                && matches!(
                    ticks.try_send(()),
                    Err(mpsc::error::TrySendError::Closed(_))
                )
            {
                return;
            }
        }
    }
}
