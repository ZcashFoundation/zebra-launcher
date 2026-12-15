//! The Alerts task (docs/ALERTS.md, "The Alerts task"). Every [`EVERY`] it builds the status
//! document from what Zeal's other actors publish, and every [`RULES_EVERY`]th tick it runs the
//! rules first, saves their state and writes and sends their alerts. It makes no node request.
//! A task beside the actor holds its outputs and its channel, and after a panic starts a new
//! actor from `alerts.json` and adds to Zeal's restart counter, which raises ZEAL ERROR.

use std::{
    future::Future,
    panic::AssertUnwindSafe,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, SystemTime},
};

use launcher_types::{
    LogCounts, MAX_NODES, MachineResources, NodeId, NodeInfo, Phase, ReleaseInfo, Status,
    alerts::Alert,
    status::{MAX_ALERTS, Mode, StatusDoc, WebhookStatus},
};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, MissedTickBehavior},
};

use super::{
    rules::{Clock, NodeObs, Observation, RuleState, Rules, Thresholds, ZealObs, unix},
    status::{self, Inputs, NodeIn},
    store,
};
use crate::{
    herd::HerdHandle,
    paths::Paths,
    peers::{PeerWatchHandle, Samples},
    recorder::{Latest, RecorderHandle},
    registry::{NodeHandle, RegistryHandle},
};

/// How often the status document is built.
pub const EVERY: Duration = Duration::from_secs(10);
/// Every how many ticks the rules run: every 30 s.
pub const RULES_EVERY: u64 = 3;
/// The alerts the Notifier has not taken yet, at most: a new one past that is not sent.
const QUEUE: usize = 256;
/// Zeal's version, which the status document names.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The webhook's health, as the Notifier publishes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotifierHealth {
    /// Its URL, which the status document shows only hashed, and its queue; `None` without one.
    pub webhook: Option<(String, WebhookStatus)>,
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
}

impl Sources {
    /// The registry's nodes, `herd`'s views, `recorder`'s rows, `machine` and PeerWatch's
    /// samples, with no release and no webhook.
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
        }
    }
}

/// What the task forgets of a node, or an alert raised outside its rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Forget {
    /// Its data was deleted: its sync record ([`RuleState::forget_sync`]).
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

/// Starts the task, which forgets what `forget` names and ends once every receiver of the
/// status document is gone: the Notifier drops its own once the settings actor ends. Returns
/// that document, following its changes, and the alerts raised, for the Notifier. Must be
/// called inside a Tokio runtime.
pub fn spawn(
    config: AlertsConfig,
    sources: Sources,
    forget: mpsc::Receiver<Forget>,
) -> (watch::Receiver<Arc<StatusDoc>>, mpsc::Receiver<Alert>) {
    let started_at = unix(SystemTime::now());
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
    });
    let (status, doc) = watch::channel(Arc::new(empty));
    let (alerts, raised) = mpsc::channel(QUEUE);
    let out = Out {
        status,
        alerts,
        started_at,
    };
    tokio::spawn(supervise(config, sources, forget, out));
    (doc, raised)
}

/// What outlives an actor.
struct Out {
    status: watch::Sender<Arc<StatusDoc>>,
    alerts: mpsc::Sender<Alert>,
    /// When the task started, in Unix seconds: Zeal's start.
    started_at: u64,
}

/// Runs the actor, and after a panic, a tick later, a new one from `alerts.json`.
async fn supervise(
    config: AlertsConfig,
    sources: Sources,
    mut forget: mpsc::Receiver<Forget>,
    out: Out,
) {
    loop {
        let path = config.paths.alerts_file();
        let saved = tokio::task::spawn_blocking(move || store::load(&path)).await;
        let saved = saved.unwrap_or_default();
        let actor = Actor {
            config: &config,
            sources: &sources,
            forget: &mut forget,
            out: &out,
            saved: store::encode(&saved.rules, &saved.recent),
            rules: Rules {
                thresholds: config.thresholds,
                state: saved.rules,
            },
            recent: saved.recent,
            ticks: 0,
            stepped: Instant::now(),
        };
        if caught(actor.run()).await.is_some() {
            return;
        }
        config.restarts.fetch_add(1, Ordering::Relaxed);
        tracing::error!("the alerts task panicked; it starts again");
        tokio::select! {
            () = tokio::time::sleep(config.every) => {}
            () = out.status.closed() => return,
        }
    }
}

/// `run` to its end, or `None` once it panics. The panic hook logs the panic.
pub(super) async fn caught(run: impl Future<Output = ()>) -> Option<()> {
    let mut run = pin!(run);
    std::future::poll_fn(move |cx| {
        match std::panic::catch_unwind(AssertUnwindSafe(|| run.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Some),
            Err(_) => Poll::Ready(None),
        }
    })
    .await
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
}

impl Actor<'_> {
    async fn run(mut self) {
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
        let (wall, sources) = (unix(SystemTime::now()), self.sources);
        let (nodes, latest) = ((sources.nodes)(), sources.latest.borrow().clone());
        let samples = sources.peers.borrow().clone();
        let notifier = sources.notifier.borrow().clone();
        let herds = sources.herd.views();
        let splits = herds
            .iter()
            .flat_map(|h| h.splits.iter().map(|s| (h.network, s.clone())));
        let machine = sources.machine.borrow().clone();
        let (nodes, seen): (Vec<_>, Vec<_>) = nodes
            .iter()
            .map(|node| observe(node, &latest, &samples))
            .unzip();
        let obs = Observation {
            nodes,
            splits: splits.collect(),
            volumes: machine.map(|m| m.volumes).unwrap_or_default(),
            releases: sources.releases.borrow().to_vec(),
            zeal: ZealObs {
                restarts: self.config.restarts.load(Ordering::Relaxed),
                recorder_failing: latest.failing_since.is_some(),
                webhook_failing: notifier.failing,
            },
        };
        if self.ticks.is_multiple_of(RULES_EVERY) {
            self.step(&obs, wall).await;
        }
        self.ticks = self.ticks.wrapping_add(1);
        let nodes = obs.nodes.iter().zip(&seen);
        let nodes = nodes.map(|(obs, (info, status, logs, pruned, peak_rss))| NodeIn {
            obs,
            info,
            status,
            logs: *logs,
            pruned: *pruned,
            peak_rss: *peak_rss,
        });
        let webhook = notifier.webhook.as_ref();
        let doc = status::build(&Inputs {
            now: wall,
            version: VERSION,
            mode: self.config.mode,
            name: &self.config.name,
            started_at: self.out.started_at,
            webhook: webhook.map(|(url, queue)| (url.as_str(), queue.clone())),
            nodes: nodes.collect(),
            herds: &herds,
            volumes: &obs.volumes,
            rules: &self.rules.state,
            latest: &latest,
            alerts: &self.recent,
        });
        self.out.status.send_replace(Arc::new(doc));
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
            match self.out.alerts.try_send(alert) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!("the webhook's queue is full: an alert is not sent");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    tracing::error!("the Notifier has ended: an alert is not sent");
                }
            }
        }
    }

    /// Replaces `alerts.json` if what the rules remember or the newest alerts changed since it
    /// was last loaded or saved.
    async fn save(&mut self) {
        let state = store::encode(&self.rules.state, &self.recent);
        if state == self.saved {
            return;
        }
        let path = self.config.paths.alerts_file();
        let saved = tokio::task::spawn_blocking(move || match store::save(&path, &state) {
            Ok(()) => Some(state),
            Err(err) => {
                tracing::warn!(%err, "could not save the alerts' state; the next step tries again");
                None
            }
        });
        if let Ok(Some(saved)) = saved.await {
            self.saved = saved;
        }
    }
}

/// What the status document shows of a node besides what the rules see: its settings, its
/// status, its log counts, whether it is pruned, and its run's peak memory.
type Seen = (NodeInfo, Status, LogCounts, bool, Option<u64>);

/// `node` as the rules see it, from what its actors, the Recorder (`latest`) and PeerWatch
/// (`samples`) publish, and the rest the status document shows.
fn observe(node: &NodeHandle, latest: &Latest, samples: &Samples) -> (NodeObs, Seen) {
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
    let peak_rss = node
        .resources
        .borrow()
        .as_ref()
        .map(|r| r.peak_memory_bytes);
    let logs = *node.log_counts.borrow();
    (obs, (node.info(), status, logs, spec.prune, peak_rss))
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
        };
        let (forget, forgets) = channel();
        let (mut doc, _raised) = spawn(config, sources, forgets);
        // The first tick publishes its document after its step.
        doc.changed().await.expect("the task runs");
        forget
            .send(Forget::Data(node.clone()))
            .await
            .expect("the task listens");
        let gone = async {
            while store::load(&paths.alerts_file())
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
        };
        let (raise, raises) = channel();
        let (mut doc, mut raised) = spawn(config, sources, raises);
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
        assert_eq!(store::load(&paths.alerts_file()).recent, [alert]);
    }
}
