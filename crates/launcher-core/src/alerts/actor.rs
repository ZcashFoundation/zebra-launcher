//! The Alerts task (docs/ALERTS.md, "The Alerts task"; its perf part, docs/PERF.md "Records"
//! and "Figures"). A task beside the actor holds its outputs and its channel, and after a panic
//! starts a new actor from `alerts.json` and adds to Zeal's restart counter.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_types::{
    BuildId, MAX_NODES, MachineResources, Network, NodeId, NodeKind, Phase, ReleaseInfo, Settings,
    alerts::Alert,
    herd::HerdView,
    status::{MAX_ALERTS, Mode, StatusDoc, WebhookStatus},
    unix_secs,
};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, MissedTickBehavior},
};

use super::{
    rules::{self, Clock, LoadAt, NodeObs, Observation, RuleState, Rules, Thresholds, ZealObs},
    status::{self, Inputs, NodeIn},
    store::{self, encode},
};
use crate::{
    herd::HerdHandle,
    p2p::CrawlView,
    panics,
    paths::Paths,
    peers::{PeerWatchHandle, Samples},
    perf::{
        PerfEnds, ProbeSet, ProbeTip,
        summary::{Health, KEEP_MS, PerfPages, Store, View},
        tracker::{Member, Now, PerfTracker, Timing, index},
        wall_ms,
    },
    recorder::{self, Latest, MACHINE, RecorderHandle},
    registry::{NodeHandle, RegistryHandle},
    resources::HubHandle,
};

/// How often the status document is built.
pub const EVERY: Duration = Duration::from_secs(10);
/// Every how many ticks the rules run: every 30 s.
pub const RULES_EVERY: u64 = 3;
/// The alerts the Notifier has not taken yet, at most: a new one past that is not sent.
const QUEUE: usize = 256;
/// Zeal's version, which the status document names.
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// How often each node's probe counts are taken for its probe health.
const HEALTH_EVERY: Duration = Duration::from_secs(600);
const NETWORKS: [Network; 2] = [Network::Mainnet, Network::Testnet];

/// What the task measures perf with: the ends of [`crate::perf::link`], and the Recorder, which
/// stores the records.
pub type Perf = (PerfEnds, RecorderHandle);

/// The webhook's health, as the Notifier publishes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotifierHealth {
    /// Its queue and its URL's hash; `None` without one.
    pub webhook: Option<WebhookStatus>,
    /// Its deliveries fail.
    pub failing: bool,
}

/// How the task runs.
#[derive(Clone, Debug)]
pub struct AlertsConfig {
    /// Where `alerts.json` and `events.jsonl` are.
    pub paths: Paths,
    pub mode: Mode,
    /// The name the status document gives this Zeal.
    pub name: String,
    /// The time between ticks: [`EVERY`].
    pub every: Duration,
    pub thresholds: Thresholds,
    /// The restarts of Zeal's tasks after a panic, which the rules read and this task adds to.
    pub restarts: Arc<AtomicU64>,
    /// How long the Recorder's `latest` may stay as it was before its thread counts as hung:
    /// [`recorder::STALLED_AFTER`].
    pub recorder_stall: Duration,
}

impl AlertsConfig {
    /// A tick every [`EVERY`], the rules' default thresholds, and no name.
    pub fn new(paths: Paths, mode: Mode, restarts: Arc<AtomicU64>) -> Self {
        let (name, every, thresholds) = (String::new(), EVERY, Thresholds::default());
        Self {
            paths,
            mode,
            name,
            every,
            thresholds,
            restarts,
            recorder_stall: recorder::STALLED_AFTER,
        }
    }
}

/// What the task reads.
#[derive(Clone)]
pub struct Sources {
    /// The nodes as the registry lists them now, called every tick.
    pub nodes: Arc<dyn Fn() -> Arc<Vec<NodeHandle>> + Send + Sync>,
    pub herd: HerdHandle,
    /// The Recorder's newest rows.
    pub latest: watch::Receiver<Arc<Latest>>,
    /// The computer, with the volumes of the nodes' data folders.
    pub machine: watch::Receiver<Option<MachineResources>>,
    pub peers: watch::Receiver<Samples>,
    /// The releases Zeal lists or keeps (Linux only).
    pub releases: watch::Receiver<Arc<Vec<ReleaseInfo>>>,
    pub notifier: watch::Receiver<NotifierHealth>,
    /// Whether perf measures, and the baselines.
    pub settings: watch::Receiver<Settings>,
    /// The registry's resource hub, which feeds the Recorder's rows.
    pub hub: Option<HubHandle>,
    /// The crawl's view, for its cost.
    pub crawl: watch::Receiver<Arc<CrawlView>>,
}

impl Sources {
    /// The registry's nodes, `herd`'s views, `recorder`'s rows, `machine` and PeerWatch's
    /// samples, with no release, no webhook and the default settings.
    pub fn of(
        registry: &RegistryHandle,
        herd: &HerdHandle,
        recorder: &RecorderHandle,
        machine: watch::Receiver<Option<MachineResources>>,
        peers: &PeerWatchHandle,
    ) -> Self {
        let nodes = registry.watch_nodes();
        Self {
            nodes: Arc::new(move || nodes.borrow().clone()),
            herd: herd.clone(),
            latest: recorder.latest(),
            machine,
            peers: peers.samples.clone(),
            releases: watch::channel(Arc::default()).1,
            notifier: watch::channel(NotifierHealth::default()).1,
            settings: watch::channel(Settings::default()).1,
            hub: Some(registry.hub().clone()),
            crawl: watch::channel(Arc::new(None)).1,
        }
    }
}

/// What the task forgets of a node, or an alert raised outside its rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Forget {
    /// Its data was deleted, or its network changed: its sync record
    /// ([`RuleState::forget_sync`]).
    Data(NodeId),
    /// It was removed: all ([`RuleState::forget`]).
    Node(NodeId),
    /// Follow mode's VERSIONS ([`crate::follow`]), kept and sent as the rules' alerts are.
    Raise(Alert),
}

/// The task's channel of the nodes to forget, made before the registry, which holds its sender
/// ([`crate::registry::RegistryConfig::alerts`]), as follow mode does.
pub fn channel() -> (mpsc::Sender<Forget>, mpsc::Receiver<Forget>) {
    mpsc::channel(2 * MAX_NODES)
}

/// Starts the task, which forgets what `forget` names, measures with `perf` if given, and ends
/// once every receiver of the status document is gone: the Notifier drops its own once the
/// settings actor ends. Returns that document, following its changes, the alerts raised, for
/// the Notifier, and each network's Performance page, built again with its figures. Must be
/// called inside a Tokio runtime.
pub fn spawn(
    config: AlertsConfig,
    sources: Sources,
    forget: mpsc::Receiver<Forget>,
    perf: Option<Perf>,
) -> (
    watch::Receiver<Arc<StatusDoc>>,
    mpsc::Receiver<Alert>,
    watch::Receiver<Arc<PerfPages>>,
) {
    let started_at = unix_secs(SystemTime::now());
    // Until the first tick: Zeal and nothing else.
    let empty = status::build(&Inputs {
        now: started_at,
        version: VERSION,
        mode: config.mode,
        name: &config.name,
        started_at,
        webhook: None,
        nodes: Vec::new(),
        herds: &[],
        volumes: &[],
        rules: &RuleState::default(),
        latest: &Latest::default(),
        alerts: &[],
        perf: &PerfPages::default(),
        p2p: None,
    });
    let (status, doc) = watch::channel(Arc::new(empty));
    let (alerts, raised) = mpsc::channel(QUEUE);
    let (pages, page) = watch::channel(Arc::default());
    let out = Out {
        status,
        alerts,
        pages,
        started_at,
    };
    tokio::spawn(supervise(config, sources, forget, perf, out));
    (doc, raised, page)
}

/// What outlives an actor.
struct Out {
    status: watch::Sender<Arc<StatusDoc>>,
    alerts: mpsc::Sender<Alert>,
    pages: watch::Sender<Arc<PerfPages>>,
    /// When the task started, in Unix seconds: Zeal's start.
    started_at: u64,
}

/// Runs the actor, and after a panic, a tick later, a new one from `alerts.json`.
async fn supervise(
    config: AlertsConfig,
    sources: Sources,
    mut forget: mpsc::Receiver<Forget>,
    mut perf: Option<Perf>,
    out: Out,
) {
    loop {
        let path = config.paths.alerts_file();
        let load = move || store::Saved::load(&path);
        let saved = tokio::task::spawn_blocking(load).await.unwrap_or_default();
        let actor = Actor {
            config: &config,
            sources: &sources,
            forget: &mut forget,
            out: &out,
            saved: encode(&saved.rules, &saved.recent),
            rules: Rules {
                thresholds: config.thresholds,
                state: saved.rules,
            },
            recent: saved.recent,
            ticks: 0,
            stepped: Instant::now(),
            recorder_seen: (sources.latest.borrow().clone(), Instant::now()),
            tracker: perf.as_ref().map(|(ends, _)| {
                let (tick, th) = (ends.plans[0].borrow().tick, &config.thresholds);
                PerfTracker::new(Timing::of(tick, th.perf_warmup, th.perf_close))
            }),
            perf: perf.as_mut(),
            probe: Default::default(),
            miners: BTreeMap::new(),
            store: Default::default(),
            health: Health::default(),
        };
        if panics::catch_future(actor.run(), false).await.is_some() {
            return;
        }
        let message = "the alerts task panicked; it starts again";
        let closed = out.status.closed();
        if !panics::after_panic(message, &config.restarts, config.every, closed).await {
            return;
        }
    }
}

struct Actor<'a> {
    config: &'a AlertsConfig,
    sources: &'a Sources,
    forget: &'a mut mpsc::Receiver<Forget>,
    out: &'a Out,
    rules: Rules,
    /// The newest alerts, oldest first, at most [`MAX_ALERTS`].
    recent: Vec<Alert>,
    /// `alerts.json` as it was last loaded or saved.
    saved: Vec<u8>,
    ticks: u64,
    /// The monotonic time the rules have been given up to.
    stepped: Instant,
    /// The Recorder's newest `Latest` and when this task first saw it: the Recorder publishes
    /// a new one every tick, so one that stays past [`AlertsConfig::recorder_stall`] is a
    /// thread that hangs.
    recorder_seen: (Arc<Latest>, Instant),
    perf: Option<&'a mut Perf>,
    probe: [ProbeSet; 2],
    tracker: Option<PerfTracker>,
    /// Whether a Testnet node's run mines, by its config, with the run.
    miners: BTreeMap<NodeId, (u64, bool)>,
    /// Each network's perf records of the last 7 days.
    store: [Store; 2],
    health: Health,
}

impl Actor<'_> {
    async fn run(mut self) {
        if let Some((_, recorder)) = self.perf.as_deref() {
            let since = wall_ms().saturating_sub(KEEP_MS);
            for network in NETWORKS {
                let stored = recorder.perf_blocks(network, since).await;
                let store = &mut self.store[index(network)];
                stored
                    .unwrap_or_default()
                    .iter()
                    .for_each(|b| store.push(b));
            }
        }
        let mut ticks = tokio::time::interval(self.config.every);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticks.tick() => self.tick().await,
                Some(forget) = self.forget.recv() => self.forget(forget).await,
                () = self.out.status.closed() => return,
            }
        }
    }

    /// Forgets what `forget` names and saves `alerts.json` at once: a quit or a panic before
    /// the next step would load it again, for a node that may get the same id.
    async fn forget(&mut self, forget: Forget) {
        match forget {
            Forget::Data(node) => self.rules.state.forget_sync(&node),
            Forget::Node(node) => self.rules.state.forget(&node),
            Forget::Raise(alert) => return self.raise(vec![alert]).await,
        }
        self.save().await;
    }

    /// Builds and publishes the status document, after a step of the rules every
    /// [`RULES_EVERY`]th tick.
    async fn tick(&mut self) {
        let (wall, sources) = (unix_secs(SystemTime::now()), self.sources);
        let (handles, latest) = ((sources.nodes)(), sources.latest.borrow().clone());
        let samples = sources.peers.borrow().clone();
        let notifier = sources.notifier.borrow().clone();
        let herds = sources.herd.views();
        let splits = herds
            .iter()
            .flat_map(|h| h.splits.iter().map(|s| (h.network, s.clone())));
        let machine = sources.machine.borrow().clone();
        if !Arc::ptr_eq(&self.recorder_seen.0, &latest) {
            self.recorder_seen = (Arc::clone(&latest), Instant::now());
        }
        let stalled = self.recorder_seen.1.elapsed() >= self.config.recorder_stall;
        let observe = |node| observe(node, &latest, &samples);
        let (nodes, seen): (Vec<_>, Vec<_>) = handles.iter().map(observe).unzip();
        let obs = Observation {
            nodes,
            splits: splits.collect(),
            volumes: machine.map(|m| m.volumes).unwrap_or_default(),
            releases: sources.releases.borrow().to_vec(),
            zeal: ZealObs {
                restarts: self.config.restarts.load(Ordering::Relaxed),
                // A Recorder or a hub that ended after a panic writes no row again, nor
                // does one whose thread hangs on a folder.
                recorder_failing: latest.failing_since.is_some()
                    || stalled
                    || sources.latest.has_changed().is_err()
                    || sources.hub.as_ref().is_some_and(HubHandle::ended),
                webhook_failing: notifier.failing,
            },
            load: load_at(&latest),
        };
        if self.ticks.is_multiple_of(RULES_EVERY) {
            self.step(&obs, wall).await;
        }
        let context = (herds.as_slice(), latest.as_ref());
        self.measure(&obs, &seen, &handles, context, wall).await;
        self.ticks = self.ticks.wrapping_add(1);
        let doc = status::build(&Inputs {
            now: wall,
            version: VERSION,
            mode: self.config.mode,
            name: &self.config.name,
            started_at: self.out.started_at,
            webhook: notifier.webhook,
            nodes: obs.nodes.iter().zip(&seen).collect(),
            herds: &herds,
            volumes: &obs.volumes,
            rules: &self.rules.state,
            latest: &latest,
            alerts: &self.recent,
            perf: &self.out.pages.borrow(),
            p2p: sources
                .crawl
                .borrow()
                .as_ref()
                .as_ref()
                .map(|crawl| crawl.cost),
        });
        self.out.status.send_replace(Arc::new(doc));
    }

    /// Steps each network's probe set and publishes its plan, then gives the tracker the
    /// sightings that came, the members of the sets measured and the nodes Running outside
    /// their set, and sends the records it finalizes to the Recorder. A Testnet member's config is
    /// read once a run, for its miner address, which counts from the next tick. A network is
    /// measured with two members that have `getbestblockheightandhash`, and a member whose
    /// probes tell nothing ([`ProbeTip::tells_nothing`]) is not measured, though one whose
    /// probes keep failing is still probed, so that it comes back once they answer.
    async fn measure(
        &mut self,
        obs: &Observation,
        seen: &[NodeIn],
        nodes: &[NodeHandle],
        (herds, latest): (&[HerdView], &Latest),
        wall: u64,
    ) {
        let (Some((ends, recorder)), Some(tracker)) = (self.perf.as_deref_mut(), &mut self.tracker)
        else {
            return;
        };
        let tick = ends.plans[0].borrow().tick_at(Instant::now());
        let enabled = self.sources.settings.borrow().perf.enabled;
        let (mut members, mut outside, mut measuring) = (Vec::new(), Vec::new(), [false; 2]);
        let probed = |tells: fn(&ProbeTip) -> bool| -> BTreeSet<NodeId> {
            let tells = nodes.iter().filter(|n| tells(&n.probe.borrow()));
            tells.map(|n| n.id.clone()).collect()
        };
        let (unsupported, silent) = (
            probed(|tip| tip.unsupported),
            probed(ProbeTip::tells_nothing),
        );
        for network in NETWORKS {
            let probe = &mut self.probe[index(network)];
            let on: Vec<&NodeObs> = obs.nodes.iter().filter(|n| n.network == network).collect();
            probe.step(&on, wall, tick);
            let set: BTreeSet<NodeId> = probe.members().map(|(id, _)| id.clone()).collect();
            let measure = enabled && set.difference(&unsupported).count() >= 2;
            measuring[index(network)] = measure;
            let running = on.iter().filter(|n| n.phase == Phase::Running);
            let out = running.filter(|n| !set.contains(&n.id));
            outside.extend(out.map(|n| (n.id.clone(), n.run)));
            ends.plans[index(network)].send_if_modified(|plan| {
                let changed = plan.measure != measure || *plan.probe != set;
                if changed {
                    (plan.measure, plan.probe) = (measure, Arc::new(set));
                }
                changed
            });
            // A set not measured is not probed: the tracker gets none of its nodes.
            if !measure {
                continue;
            }
            for (id, since) in probe.members().filter(|(id, _)| !silent.contains(*id)) {
                let Some((node, seen)) =
                    obs.nodes.iter().zip(seen).find(|(node, _)| node.id == *id)
                else {
                    continue;
                };
                let mines = self.miners.get(id) == Some(&(node.run, true));
                members.push(Member {
                    node: id.clone(),
                    network,
                    run: node.run,
                    since,
                    build: seen.status.build.as_ref().and_then(BuildId::tag),
                    miner: network == Network::Testnet && mines,
                    rtt_p50: rules::sample(node, wall)
                        .and_then(|s| s.rtt_ms)
                        .map(|[p50, _]| p50),
                    peers: (node.stats.as_ref())
                        .map(|s| u16::try_from(s.peers).unwrap_or(u16::MAX)),
                });
            }
        }
        let arrived = std::iter::from_fn(|| ends.sightings.try_recv().ok()).collect();
        let now = Now {
            tick,
            splits: herds
                .iter()
                .filter(|h| !h.splits.is_empty())
                .map(|h| h.network)
                .collect(),
            // The computer's busy cores over the last minute, which f32 holds to far finer
            // than the 2 decimals shown.
            busy_cores: (latest.get(MACHINE))
                .and_then(|r| r.cpu_cores(r.min1))
                .map(|busy| busy as f32),
            members,
            outside,
        };
        for (network, block) in tracker.tick(&now, arrived) {
            self.store[index(network)].push(&block);
            recorder.perf(network, block);
        }
        let every = HEALTH_EVERY.as_millis() / self.config.every.as_millis().max(1);
        let every = u64::try_from(every).unwrap_or(u64::MAX).max(1);
        if self.ticks.is_multiple_of(every) {
            let counts = nodes
                .iter()
                .map(|n| (n.id.clone(), n.probe.borrow().counts));
            self.health.take(counts.collect());
        }
        let tick_ms = u32::try_from(ends.plans[0].borrow().tick.as_millis()).unwrap_or(u32::MAX);
        let dropped = ends.dropped.load(Ordering::Relaxed);
        self.summarize(obs, seen, nodes, (measuring, tick_ms, dropped), &silent);
        // The Testnet members whose run's config was not read yet.
        self.miners
            .retain(|id, _| obs.nodes.iter().any(|n| n.id == *id));
        let miners = &self.miners;
        let unread = |m: &&Member| {
            let read = miners.get(&m.node).is_some_and(|(run, _)| *run == m.run);
            m.network == Network::Testnet && !read
        };
        let paths = |m: &Member| Some(nodes.iter().find(|n| n.id == m.node)?.paths.clone());
        let unread: Vec<_> = (now.members.iter().filter(unread))
            .filter_map(|m| Some((m.node.clone(), m.run, paths(m)?)))
            .collect();
        if unread.is_empty() {
            return;
        }
        let read = tokio::task::spawn_blocking(move || {
            (unread.into_iter())
                .map(|(id, run, paths)| (id, (run, crate::config::read_miner(&paths))))
                .collect::<Vec<_>>()
        });
        self.miners.extend(read.await.unwrap_or_default());
    }

    /// Sums each network's figures and builds its page again where a record finalized since or
    /// what they are summed with changed ([`Store::refresh`]). The baseline is the
    /// settings', else the network's first zebrad node with figures, else its first node with
    /// figures, and each node's figures restart at the build it runs now.
    fn summarize(
        &mut self,
        obs: &Observation,
        seen: &[NodeIn],
        nodes: &[NodeHandle],
        (measuring, tick_ms, dropped): ([bool; 2], u32, u64),
        silent: &BTreeSet<NodeId>,
    ) {
        let settings = self.sources.settings.borrow().perf.clone();
        let (mut pages, mut changed) = (PerfPages::clone(&self.out.pages.borrow()), false);
        for network in NETWORKS {
            let i = index(network);
            let on = obs.nodes.iter().zip(seen);
            let mut on: Vec<_> = on.filter(|(n, _)| n.network == network).collect();
            on.sort_by_key(|(_, seen)| seen.info.kind != NodeKind::Zebrad);
            let tag = |s: &NodeIn| s.status.build.as_ref().and_then(BuildId::tag);
            let builds: Vec<_> = on.iter().map(|(n, s)| (n.id.clone(), tag(s))).collect();
            let baseline = (settings.baseline.of(network))
                .filter(|id| builds.iter().any(|(n, _)| n == *id))
                .cloned();
            let probes = (builds.iter())
                .filter_map(|(id, _)| Some((id, nodes.iter().find(|n| n.id == *id)?)))
                .map(|(id, n)| (id.clone(), self.health.day(id, n.probe.borrow().counts)))
                .collect();
            let miners = &self.miners;
            let mines = on
                .iter()
                .filter(|(n, _)| miners.get(&n.id) == Some(&(n.run, true)));
            let view = View {
                nodes: &builds,
                baseline: baseline.as_ref(),
                measured: (self.probe[i].members())
                    .filter(|(id, _)| !silent.contains(*id))
                    .map(|(id, _)| id.clone())
                    .collect(),
                mines: (mines.filter(|_| network == Network::Testnet))
                    .map(|(n, _)| n.id.clone())
                    .collect(),
                probes: &probes,
                measuring: measuring[i],
                tick_ms,
                dropped,
                min_n: self.rules.thresholds.perf_min_n,
            };
            let Some(page) = self.store[i].refresh(&view, wall_ms()) else {
                continue;
            };
            (pages[i], changed) = (page.map(Arc::new), true);
        }
        if changed {
            self.out.pages.send_replace(Arc::new(pages));
        }
    }

    /// Runs the rules on `obs` and raises their alerts ([`Self::raise`]).
    async fn step(&mut self, obs: &Observation, wall: u64) {
        let elapsed = self.stepped.elapsed().as_secs();
        // Whole seconds are counted, and the rest carries over to the next step.
        self.stepped += Duration::from_secs(elapsed);
        let raised = self.rules.step(obs, Clock { elapsed, wall });
        self.raise(raised).await;
    }

    /// Keeps `raised` among the newest alerts, then saves `alerts.json` if it or what the rules
    /// remember changed, appends them to `events.jsonl` and sends them to the Notifier, in that
    /// order: a crash in between loses an alert rather than sending it twice.
    async fn raise(&mut self, raised: Vec<Alert>) {
        self.recent.extend(raised.iter().cloned());
        self.recent
            .drain(..self.recent.len().saturating_sub(MAX_ALERTS));
        self.save().await;
        let (events_file, events) = (self.config.paths.events_file(), raised.clone());
        let appended = tokio::task::spawn_blocking(move || {
            store::append(&events_file, &events, store::ROTATE_AT)
        });
        if let Ok(Err(err)) = appended.await {
            tracing::warn!(%err, "could not append the alerts to events.jsonl");
        }
        for alert in raised {
            if let Err(err) = self.out.alerts.try_send(alert) {
                tracing::warn!(%err, "the Notifier did not take an alert: it is not sent");
            }
        }
    }

    /// Replaces `alerts.json` if what the rules remember or the newest alerts changed.
    async fn save(&mut self) {
        let state = encode(&self.rules.state, &self.recent);
        store::save_changed(&self.config.paths.alerts_file(), state, &mut self.saved).await;
    }
}

/// The load on the computer at the Recorder's newest rows, for the sync records.
fn load_at(latest: &Latest) -> Option<LoadAt> {
    let machine = latest.get(MACHINE)?.now;
    let others = latest
        .series
        .iter()
        .filter(|(name, _)| name.as_str() != MACHINE);
    Some(LoadAt {
        machine_cpu: machine.cpu_secs,
        machine_secs: machine.up_secs,
        cpu: others
            .map(|(name, r)| (name.clone(), r.now.cpu_secs))
            .collect(),
    })
}

/// `node` as the rules see it, from what its actors, the Recorder (`latest`) and PeerWatch
/// (`samples`) publish, and the rest the status document shows.
fn observe(node: &NodeHandle, latest: &Latest, samples: &Samples) -> (NodeObs, NodeIn) {
    let (spec, status) = (node.spec(), node.supervisor.status());
    let metrics = node.metrics.borrow().as_ref().and_then(|m| m.peers);
    let obs = NodeObs {
        id: node.id.clone(),
        network: spec.network,
        phase: status.phase.clone(),
        run: status.run,
        restarts: status.restarts,
        stats: node.stats.borrow().clone(),
        headers: node.details.borrow().as_ref().and_then(|d| d.headers),
        counters: latest.get(node.id.as_str()).map(|r| r.now),
        rpc_problem: node.rpc_error.borrow().as_ref().map(|p| p.kind),
        last_exit: status.last_exit.clone(),
        revive_at: status.revive_at,
        // A stop under way; one that ended says it was asked for in `last_exit`.
        stop_requested: status.phase == Phase::Stopping,
        peers: samples
            .get(&node.id)
            .filter(|s| s.serial == node.serial)
            .cloned(),
        v2_peers: metrics.and_then(|m| m.v2).is_some_and(|v2| v2 > 0),
    };
    let (peak_rss, fd_limit) = (node.resources.borrow().as_ref())
        .map_or((None, None), |r| (Some(r.peak_memory_bytes), r.fd_limit));
    let logs = *node.log_counts.borrow();
    let (info, pruned) = (node.info(), spec.prune);
    (
        obs,
        NodeIn {
            info,
            status,
            logs,
            pruned,
            peak_rss,
            fd_limit,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::SyncRecord;

    /// A node's data deleted between two steps: its sync record leaves `alerts.json` before the
    /// next step, so a task started again after a quit or a panic does not load it.
    #[tokio::test]
    async fn a_forget_is_saved_before_the_next_step() {
        let dir = tempfile::tempdir().expect("a folder");
        let paths = Paths::under(dir.path());
        let node = NodeId::new("zebrad-testnet").expect("a valid id");
        let mut rules = RuleState::default();
        let synced = SyncRecord {
            synced_at: Some(1),
            ..SyncRecord::default()
        };
        rules.sync.insert(node.clone(), synced);
        store::save(&paths.alerts_file(), &store::encode(&rules, &[])).expect("saved");
        // A step at the first tick, the next three hours later.
        let config = AlertsConfig {
            every: Duration::from_secs(3_600),
            ..AlertsConfig::new(paths.clone(), Mode::Headless, Arc::default())
        };
        let sources = Sources {
            nodes: Arc::new(Arc::<Vec<NodeHandle>>::default),
            herd: HerdHandle::default(),
            latest: watch::channel(Arc::default()).1,
            machine: watch::channel(None).1,
            peers: watch::channel(Samples::default()).1,
            releases: watch::channel(Arc::default()).1,
            notifier: watch::channel(NotifierHealth::default()).1,
            settings: watch::channel(Settings::default()).1,
            hub: None,
            crawl: watch::channel(Arc::new(None)).1,
        };
        let (forget, forgets) = channel();
        let (mut doc, _raised, _) = spawn(config, sources, forgets, None);
        // The first tick publishes its document after its step.
        doc.changed().await.expect("the task runs");
        forget
            .send(Forget::Data(node.clone()))
            .await
            .expect("the task listens");
        let gone = async {
            while store::Saved::load(&paths.alerts_file())
                .rules
                .sync
                .contains_key(&node)
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), gone)
            .await
            .expect("saved before the next step");
    }

    /// A Recorder whose thread ended after a panic writes no row again, and never sets
    /// `failing_since`: its closed `latest` is a failing Recorder all the same.
    #[tokio::test]
    async fn a_recorder_that_ended_is_a_zeal_error() {
        let dir = tempfile::tempdir().expect("a folder");
        let config = AlertsConfig {
            every: Duration::from_millis(10),
            thresholds: Thresholds {
                recorder_failing: 0,
                ..Thresholds::default()
            },
            ..AlertsConfig::new(Paths::under(dir.path()), Mode::Headless, Arc::default())
        };
        let ended = watch::channel(Arc::default()).1;
        let sources = Sources {
            nodes: Arc::new(Arc::<Vec<NodeHandle>>::default),
            herd: HerdHandle::default(),
            latest: ended,
            machine: watch::channel(None).1,
            peers: watch::channel(Samples::default()).1,
            releases: watch::channel(Arc::default()).1,
            notifier: watch::channel(NotifierHealth::default()).1,
            settings: watch::channel(Settings::default()).1,
            hub: None,
            crawl: watch::channel(Arc::new(None)).1,
        };
        let (_forget, forgets) = channel();
        let (_doc, mut raised, _) = spawn(config, sources, forgets, None);
        let sent = tokio::time::timeout(Duration::from_secs(10), raised.recv()).await;
        let alert = sent.expect("raised").expect("the task runs");
        assert_eq!(alert.text, "ZEAL ERROR recorder: failing for 0s");
    }

    /// A Recorder whose thread hangs in the kernel (a node's history on a mount that hangs)
    /// neither ends nor fails a write: a `latest` that stays as it was past
    /// `recorder_stall` is a failing Recorder all the same.
    #[tokio::test]
    async fn a_recorder_that_stopped_ticking_is_a_zeal_error() {
        let dir = tempfile::tempdir().expect("a folder");
        let config = AlertsConfig {
            every: Duration::from_millis(10),
            recorder_stall: Duration::from_millis(50),
            thresholds: Thresholds {
                recorder_failing: 0,
                ..Thresholds::default()
            },
            ..AlertsConfig::new(Paths::under(dir.path()), Mode::Headless, Arc::default())
        };
        // Its sender lives, but nothing is published again.
        let (_hung, latest) = watch::channel(Arc::default());
        let sources = Sources {
            nodes: Arc::new(Arc::<Vec<NodeHandle>>::default),
            herd: HerdHandle::default(),
            latest,
            machine: watch::channel(None).1,
            peers: watch::channel(Samples::default()).1,
            releases: watch::channel(Arc::default()).1,
            notifier: watch::channel(NotifierHealth::default()).1,
            settings: watch::channel(Settings::default()).1,
            hub: None,
            crawl: watch::channel(Arc::new(None)).1,
        };
        let (_forget, forgets) = channel();
        let (_doc, mut raised, _) = spawn(config, sources, forgets, None);
        let sent = tokio::time::timeout(Duration::from_secs(10), raised.recv()).await;
        let alert = sent.expect("raised").expect("the task runs");
        assert_eq!(alert.text, "ZEAL ERROR recorder: failing for 0s");
    }

    /// A Recorder that publishes every tick is not failing, however long the task runs.
    #[tokio::test]
    async fn a_recorder_that_ticks_is_no_zeal_error() {
        let dir = tempfile::tempdir().expect("a folder");
        let config = AlertsConfig {
            every: Duration::from_millis(10),
            recorder_stall: Duration::from_millis(200),
            thresholds: Thresholds {
                recorder_failing: 0,
                ..Thresholds::default()
            },
            ..AlertsConfig::new(Paths::under(dir.path()), Mode::Headless, Arc::default())
        };
        let (ticks, latest) = watch::channel(Arc::<Latest>::default());
        let sources = Sources {
            nodes: Arc::new(Arc::<Vec<NodeHandle>>::default),
            herd: HerdHandle::default(),
            latest,
            machine: watch::channel(None).1,
            peers: watch::channel(Samples::default()).1,
            releases: watch::channel(Arc::default()).1,
            notifier: watch::channel(NotifierHealth::default()).1,
            settings: watch::channel(Settings::default()).1,
            hub: None,
            crawl: watch::channel(Arc::new(None)).1,
        };
        let (_forget, forgets) = channel();
        let (_doc, mut raised, _) = spawn(config, sources, forgets, None);
        let quiet = async {
            loop {
                ticks.send_replace(Arc::default());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            alert = raised.recv() => panic!("no alert expected: {alert:?}"),
            () = quiet => {}
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }

    /// Follow mode's VERSIONS goes where the rules' alerts go: the newest alerts, `events.jsonl`
    /// and the Notifier, without waiting for a step.
    #[tokio::test]
    async fn a_raised_alert_is_kept_and_sent_at_once() {
        let dir = tempfile::tempdir().expect("a folder");
        let paths = Paths::under(dir.path());
        let config = AlertsConfig {
            every: Duration::from_secs(3_600),
            ..AlertsConfig::new(paths.clone(), Mode::Headless, Arc::default())
        };
        let sources = Sources {
            nodes: Arc::new(Arc::<Vec<NodeHandle>>::default),
            herd: HerdHandle::default(),
            latest: watch::channel(Arc::default()).1,
            machine: watch::channel(None).1,
            peers: watch::channel(Samples::default()).1,
            releases: watch::channel(Arc::default()).1,
            notifier: watch::channel(NotifierHealth::default()).1,
            settings: watch::channel(Settings::default()).1,
            hub: None,
            crawl: watch::channel(Arc::new(None)).1,
        };
        let (raise, raises) = channel();
        let (mut doc, mut raised, _) = spawn(config, sources, raises, None);
        doc.changed().await.expect("the task runs");
        let alert = Alert {
            at: 1,
            kind: launcher_types::alerts::AlertKind::Versions,
            network: None,
            node: None,
            text: "VERSIONS zebrad v7.4.0 on mainnet not started: low disk".into(),
            detail: None,
        };
        raise
            .send(Forget::Raise(alert.clone()))
            .await
            .expect("it listens");
        let sent = tokio::time::timeout(Duration::from_secs(10), raised.recv()).await;
        assert_eq!(sent.expect("at once"), Some(alert.clone()));
        let events = std::fs::read_to_string(paths.events_file()).expect("events.jsonl");
        assert!(events.contains("not started: low disk"), "{events}");
        assert_eq!(store::Saved::load(&paths.alerts_file()).recent, [alert]);
    }
}
