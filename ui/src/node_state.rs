//! One node's state in the UI: what the backend reports about the node and what the UI keeps
//! about it (the histories, the log analysis). The shell holds one per node in
//! [`AppState::nodes`](crate::app::AppState::nodes); the node pages read the selected one
//! through [`AppState::node`](crate::app::AppState::node).

use std::time::SystemTime;

use launcher_types::{
    DEFAULT_STOP_GRACE_SECS, LogCounts, LogLine, MetricsSnapshot, Network, NodeDetails, NodeId,
    NodeInfo, NodeKind, NodeProgram, NodeResources, NodeStats, NodeTick, PeerInfo, Phase,
    RpcProblem, StaleProcessInfo, Status,
};
use leptos::prelude::*;

use crate::{
    api, clock,
    insights::{Insights, RunEvent, events::status_events},
    log_view::{LogBuffer, gap_start},
    metrics_history::MetricsHistory,
    resource_history::{RATE_WINDOW, ResourceHistory},
    stats_history::StatsHistory,
};

/// Which of a node's values have arrived in a `status` event or a tick: a snapshot fetched
/// while one was on its way is older than it, so it is not applied over it
/// ([`NodeState::apply_snapshot`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub status: bool,
    pub stats: bool,
    pub details: bool,
    pub metrics: bool,
    pub resources: bool,
}

/// Where the Dashboard's asks for a node's peer list stand. The node keeps it, not the page:
/// the Dashboard is mounted only while it is shown, and an ask and a failure streak outlive a
/// switch of tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerAsk {
    /// An ask is out: one at a time per node, so the node's answers land in the order they
    /// were asked for, whichever visit of the page asked.
    pub out: bool,
    /// The last ask failed: only the first failure of a streak goes to the banner, however
    /// often the page is left and shown again meanwhile.
    pub failing: bool,
}

/// One node's signals. `Copy`, like [`AppState`](crate::app::AppState): every field is a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeState {
    /// Who the node is: id, name, kind, network, folder, ports.
    pub info: RwSignal<NodeInfo>,
    /// The values that have arrived for the node in events and ticks, for its snapshots.
    pub seen: StoredValue<Seen>,
    pub status: RwSignal<Status>,
    /// Whether a status has arrived from the backend: until then `status` is the default
    /// (Stopped) and the dashboard is still connecting.
    pub status_loaded: RwSignal<bool>,
    pub stats: RwSignal<Option<NodeStats>>,
    /// The details behind `stats` (the best block, the chain's supply and pools), from the same
    /// polls; `None` whenever `stats` is.
    pub details: RwSignal<Option<NodeDetails>>,
    /// The newest details the node published, kept once `details` goes (it stopped or failed,
    /// and while its next run has published none), so the Dashboard's Chain card keeps its last
    /// values, as the hero keeps the history's last sample. The node keeps them, not the page:
    /// the Dashboard is mounted only while it is shown, and they outlive a switch of tabs.
    pub last_details: RwSignal<Option<NodeDetails>>,
    /// The node's newest peer list, which the Dashboard asks for while it shows the node
    /// ([`NodeState::record_peers`]); `None` before the first answer and while the node is not
    /// running. Its counts by direction also go into `history`.
    pub peers: RwSignal<Option<Vec<PeerInfo>>>,
    /// Where the Dashboard's asks for `peers` stand: one out, the last one failed.
    pub peer_ask: StoredValue<PeerAsk>,
    /// Why Zeal's calls to the node's RPC are failing, while they are; `None` once the tip
    /// answers or the node stops. Only ticks bring it: the full tick the UI asks for as it
    /// starts (`set_ui_visible`) seeds it, and every failed call changes it.
    pub rpc_error: RwSignal<Option<RpcProblem>>,
    /// The node's log lines the UI received: kept while another node is shown, and filled in
    /// as its next subscription replays what the backend keeps.
    pub logs: RwSignal<LogBuffer>,
    /// What the log stream says about the node, folded in as batches arrive, and kept while
    /// another node is shown.
    pub insights: RwSignal<Insights>,
    /// Whether the UI streams the node's log: its Dashboard or Logs page is shown and
    /// `api::subscribe_logs` answered. Its badge then counts the problems in the streamed
    /// lines, the backend's counts too once lines were left out, and otherwise the backend's
    /// counts ([`NodeState::unseen_problems`]).
    pub streams_logs: RwSignal<bool>,
    /// How many WARN, ERROR and stderr lines the node's current run logged, and the warnings and
    /// errors of all its runs, from the ticks: the backend counts every line, streamed or not.
    pub log_counts: RwSignal<LogCounts>,
    /// [`NodeState::log_counts`] as they were when the node's Logs page was last looked at
    /// ([`NodeState::mark_problems_seen`]).
    pub log_counts_seen: RwSignal<LogCounts>,
    /// The node statistics published since the launcher opened, for charts and rates.
    pub history: RwSignal<StatsHistory>,
    /// The newest reading of the node's metrics page, `None` while it does not run.
    pub metrics: RwSignal<Option<MetricsSnapshot>>,
    /// The metrics snapshots since the launcher opened.
    pub metrics_history: RwSignal<MetricsHistory>,
    /// The newest sample of the node's process tree, `None` while it has no run.
    pub resources: RwSignal<Option<NodeResources>>,
    /// The resource samples since the launcher opened.
    pub resource_history: RwSignal<ResourceHistory>,
    /// Since when the node's phase is what it is, for the verdict's "stop requested N s ago"
    /// and "for N min": kept by [`NodeState::record_status`] for every node, selected or not
    /// ([`next_phase_since`]).
    pub phase_since: RwSignal<SystemTime>,
    /// Bumped whenever the node's config file was replaced outside the Configure page's own
    /// save (a `reset_config` from any page), so the Configure page (always mounted) re-reads
    /// it.
    pub config_changed: RwSignal<u64>,
    /// The reactive owner of the signals above, and of what the shell makes for the node under
    /// it ([`NodeState::within`]: its effect and its snapshot reads), which go with the node
    /// when it leaves the list ([`NodeState::dispose`]). Kept here, inside it: an owner that is
    /// dropped disposes of what it owns.
    owner: StoredValue<Owner>,
}

/// One of the snapshots a node new to the UI reads: what the backend holds now, for each value
/// that otherwise comes only when it changes.
#[derive(Clone, Debug, PartialEq)]
pub enum Snapshot {
    Status(Status),
    Stats(Option<NodeStats>),
    Details(Option<NodeDetails>),
    Metrics(Option<MetricsSnapshot>),
    Resources(Option<NodeResources>),
}

impl NodeState {
    /// A node nothing has been heard about yet.
    pub fn new(info: NodeInfo) -> Self {
        Self::new_at(info, clock::now())
    }

    /// [`NodeState::new`] at `now`: the clock reads JavaScript's, which a native test has not.
    /// Its signals get an owner of their own, a root, whatever owner is current: the shell
    /// makes nodes in Tauri event callbacks and tasks, where none is, but a Leptos `on:`
    /// handler runs under its view's owner, and a child of that would go with the view (a
    /// dialog that closes) while the list still holds the node. Only [`NodeState::dispose`]
    /// takes it.
    pub(crate) fn new_at(info: NodeInfo, now: SystemTime) -> Self {
        let owner = Owner::default();
        owner.with(|| NodeState {
            owner: StoredValue::new(owner.clone()),
            info: RwSignal::new(info),
            seen: StoredValue::new(Seen::default()),
            status: RwSignal::new(Status::default()),
            status_loaded: RwSignal::new(false),
            stats: RwSignal::new(None),
            details: RwSignal::new(None),
            last_details: RwSignal::new(None),
            peers: RwSignal::new(None),
            peer_ask: StoredValue::new(PeerAsk::default()),
            rpc_error: RwSignal::new(None),
            logs: RwSignal::new(LogBuffer::default()),
            insights: RwSignal::new(Insights::default()),
            streams_logs: RwSignal::new(false),
            log_counts: RwSignal::new(LogCounts::default()),
            log_counts_seen: RwSignal::new(LogCounts::default()),
            history: RwSignal::new(StatsHistory::default()),
            metrics: RwSignal::new(None),
            metrics_history: RwSignal::new(MetricsHistory::default()),
            resources: RwSignal::new(None),
            resource_history: RwSignal::new(ResourceHistory::default()),
            phase_since: RwSignal::new(now),
            config_changed: RwSignal::new(0),
        })
    }

    /// Runs `make` under the node's owner, so the effects and tasks it makes go with the node
    /// ([`NodeState::dispose`]). Nothing runs for a node already disposed of.
    pub fn within(&self, make: impl FnOnce()) {
        if let Some(owner) = self.owner.try_get_value() {
            owner.with(make);
        }
    }

    /// Disposes of the node's state: its signals, and the effects and tasks made under its
    /// owner ([`NodeState::within`]). The shell calls it once the node left the list and no
    /// list, selection or page names it any more. A read of its signals after that panics
    /// unless it is a `try_` read; a write is dropped.
    pub fn dispose(self) {
        if let Some(owner) = self.owner.try_get_value() {
            owner.cleanup();
        }
    }

    /// Whether the node was disposed of ([`NodeState::dispose`]): it left the list.
    pub fn is_disposed(&self) -> bool {
        self.info.is_disposed()
    }

    /// Applies the node's part of a tick: each value it carries is marked seen, so a snapshot
    /// read before it is not applied over it, and recorded. A value it leaves out is unchanged.
    /// The last sample of a run that ended goes into the history before the newest sample: it
    /// is older, and usually the run's final reading, which the newest (`None`) replaced
    /// within the tick's interval.
    pub fn apply_tick(&self, tick: NodeTick) {
        let NodeTick {
            id: _,
            stats,
            details,
            rpc_error,
            metrics,
            resources,
            ended,
            logs,
        } = tick;
        if let Some(Some(last)) = ended {
            self.resource_history
                .update(|history| history.push_ended(&last));
        }
        if let Some(stats) = stats {
            self.mark_seen(|seen| &mut seen.stats);
            self.record_stats(stats);
        }
        if let Some(details) = details {
            self.mark_seen(|seen| &mut seen.details);
            self.record_details(details);
        }
        if let Some(problem) = rpc_error {
            self.rpc_error.set(problem);
        }
        if let Some(metrics) = metrics {
            self.mark_seen(|seen| &mut seen.metrics);
            self.record_metrics(metrics);
        }
        if let Some(resources) = resources {
            self.mark_seen(|seen| &mut seen.resources);
            self.record_resources(resources);
        }
        if let Some(counts) = logs
            && self.log_counts.get_untracked() != counts
        {
            self.log_counts.set(counts);
        }
    }

    /// Applies a snapshot, unless a value of its kind arrived since its read was sent (a
    /// `status` event, or a tick): that value is newer.
    pub fn apply_snapshot(&self, snapshot: Snapshot) {
        let seen = self.seen.get_value();
        match snapshot {
            Snapshot::Status(status) if !seen.status => self.record_status(status),
            Snapshot::Stats(stats) if !seen.stats => self.record_stats(stats),
            Snapshot::Details(details) if !seen.details => self.record_details(details),
            Snapshot::Metrics(metrics) if !seen.metrics => self.record_metrics(metrics),
            Snapshot::Resources(sample) if !seen.resources => self.record_resources(sample),
            _ => {}
        }
    }

    /// Publishes a status, turning what changed since the last one into session events
    /// ([`status_events`]). The first status is the baseline: it says where the node is, not
    /// that anything happened. Each status moves `phase_since` ([`next_phase_since`]). A node
    /// that is not running has no peers: its list goes.
    pub fn record_status(&self, status: Status) {
        self.record_status_at(status, clock::now());
    }

    /// [`NodeState::record_status`] at `now`, for native tests.
    pub(crate) fn record_status_at(&self, status: Status, now: SystemTime) {
        let previous = self.status.get_untracked();
        let loaded = self.status_loaded.get_untracked();
        if loaded {
            for event in status_events(&previous, &status, now) {
                self.record_event(event);
            }
        } else {
            self.status_loaded.set(true);
        }
        let since = self.phase_since.get_untracked();
        let next = next_phase_since(loaded.then_some(&previous), &status, since, now);
        if next != since {
            self.phase_since.set(next);
        }
        if status.phase != Phase::Running && self.peers.with_untracked(Option::is_some) {
            self.peers.set(None);
        }
        // A run the log may not bring: the status counts it ([`Insights::run_spawned`]).
        if let Some(spawned) = status.started_at
            && previous.started_at != Some(spawned)
        {
            self.insights
                .update(|insights| insights.run_spawned(spawned));
        }
        self.status.set(status);
    }

    /// The backend found a zebrad from an earlier launcher run: a status change too.
    pub fn record_stale(&self, stale: StaleProcessInfo) {
        let status = Status {
            stale: Some(stale),
            ..self.status.get_untracked()
        };
        self.record_status(status);
    }

    /// Keeps an event the UI observed, for the dashboard's timeline ([`Insights::events`]
    /// merges it with what the log says).
    pub fn record_event(&self, event: RunEvent) {
        self.insights
            .update(|insights| insights.record_session_event(event));
    }

    /// Publishes new node statistics and keeps them in the history.
    pub fn record_stats(&self, stats: Option<NodeStats>) {
        if let Some(stats) = &stats {
            self.history.update(|history| history.push(stats));
        }
        self.stats.set(stats);
    }

    /// Publishes the details behind the statistics, and keeps the ones it has as the node's
    /// last details: `None` leaves those.
    pub fn record_details(&self, details: Option<NodeDetails>) {
        if let Some(details) = &details {
            self.last_details.set(Some(details.clone()));
        }
        self.details.set(details);
    }

    /// Publishes the peer list asked for at `at` (`None`: the node does not run) and keeps its
    /// counts by direction in the history. A list that lands once the node is no longer running
    /// is dropped: the node has no peers then.
    pub fn record_peers(&self, at: SystemTime, peers: Option<Vec<PeerInfo>>) {
        let running = self
            .status
            .with_untracked(|status| status.phase == Phase::Running);
        let peers = peers.filter(|_| running);
        if let Some(peers) = &peers {
            self.history
                .update(|history| history.record_peers(at, peers));
        }
        self.peers.set(peers);
    }

    /// Publishes a metrics reading and keeps it in the history.
    pub fn record_metrics(&self, snapshot: Option<MetricsSnapshot>) {
        if let Some(snapshot) = &snapshot {
            self.metrics_history
                .update(|history| history.push(snapshot));
        }
        self.metrics.set(snapshot);
    }

    /// Its processes' mean memory over the last minute of samples, tracked: what decides which
    /// node carries the memory verdict ([`crate::health::memory_carrier`]). `None` while it
    /// has no run.
    pub fn memory_figure(&self) -> Option<u64> {
        if self.resources.with(Option::is_none) {
            return None;
        }
        self.resource_history
            .with(|history| history.memory_mean(RATE_WINDOW))
    }

    /// Publishes a sample of the node's process tree and keeps it in the history.
    pub fn record_resources(&self, sample: Option<NodeResources>) {
        if let Some(sample) = &sample {
            self.resource_history.update(|history| history.push(sample));
        }
        self.resources.set(sample);
    }

    /// Folds a streamed batch of log lines into the insights and the log buffer, and returns
    /// where `log_history` starts to fill the gaps its markers stand for, if it has any
    /// ([`gap_start`]). The insights take in only the lines after the last one they took in
    /// ([`Insights::ingest`]), so the replay of a new subscription counts no line twice.
    /// Problems that arrive while the user is looking at this node's Logs page
    /// (`on_logs_page`) are seen as they come, at `now`.
    pub fn record_logs_at(
        &self,
        batch: Vec<LogLine>,
        on_logs_page: bool,
        now: SystemTime,
    ) -> Option<u64> {
        self.insights.update(|insights| {
            insights.ingest(&batch, now);
            if on_logs_page {
                insights.mark_seen();
            }
        });
        let gap = gap_start(&batch);
        self.logs.update(|logs| logs.merge(batch));
        gap
    }

    /// Places the lines `log_history` returned for a gap in the log buffer
    /// ([`LogBuffer::merge`]). The insights took in the lines after the gap already, so these
    /// come too late for them.
    pub fn fill_gap(&self, lines: Vec<LogLine>) {
        if !lines.is_empty() {
            self.logs.update(|logs| logs.merge(lines));
        }
    }

    /// The count on the node's log badges, tracked: the problems that came since its Logs page
    /// was looked at. While the UI streams the node's log, its WARN, ERROR and stderr lines as
    /// the insights count them; otherwise the warnings and errors of the backend's counts
    /// ([`unseen_since`]). Once the insights left lines out since the look
    /// ([`Insights::missed_unseen`]: a gap marker, or lines the backend no longer kept when the
    /// window came back or the node was shown again), the larger of the two, so the problems in
    /// those lines stay on the badge.
    pub fn unseen_problems(&self) -> u32 {
        let backend = || {
            let counts = self.log_counts.get();
            self.log_counts_seen
                .with(|seen| unseen_since(counts, *seen))
        };
        if !self.streams_logs.get() {
            return backend();
        }
        let (streamed, missed) = self
            .insights
            .with(|insights| (insights.unseen_problems(), insights.missed_unseen()));
        if missed {
            streamed.max(backend())
        } else {
            streamed
        }
    }

    /// Clears the node's count of unseen problems, the backend's counts included: the user is
    /// looking at its Logs page. Reads the counts tracked, so an effect that calls it while the
    /// page is shown runs again as they move, and what comes meanwhile is seen as it comes.
    pub fn mark_problems_seen(&self) {
        let counts = self.log_counts.get();
        if self.log_counts_seen.get_untracked() != counts {
            self.log_counts_seen.set(counts);
        }
        if self
            .insights
            .with_untracked(|insights| insights.unseen_problems() > 0)
        {
            self.insights.update(Insights::mark_seen);
        }
    }
}

/// The warnings and errors in `counts` that came after `seen` was taken, whatever run logged
/// them: the growth of [`LogCounts::problems_total`], which a new run carries on, so the
/// problems of a run that ended since stay counted even when its last counts never arrived.
/// Counts that went back (a run id or a total below the seen one: a new supervisor, whose runs
/// count from 1 and its total from 0) are all unseen. A count past `u32::MAX` shows as that.
pub fn unseen_since(counts: LogCounts, seen: LogCounts) -> u32 {
    let unseen = match counts.problems_total.checked_sub(seen.problems_total) {
        Some(new) if counts.run >= seen.run => new,
        _ => counts.problems_total,
    };
    u32::try_from(unseen).unwrap_or(u32::MAX)
}

/// A node's `phase_since` once `next` arrives after `previous` (`None` for the first status),
/// given its value `since` and the time `now`: the first status seeds it, from `started_at`
/// while the node is starting or running (the launcher may have been opened long after it
/// started) and from now otherwise; a change of phase sets it to now.
pub fn next_phase_since(
    previous: Option<&Status>,
    next: &Status,
    since: SystemTime,
    now: SystemTime,
) -> SystemTime {
    match previous {
        None => match next.phase {
            Phase::Starting | Phase::Running => next.started_at.unwrap_or(now),
            _ => now,
        },
        Some(previous) if previous.phase != next.phase => now,
        Some(_) => since,
    }
}

/// The first node as the UI expects it before the backend's list arrives: the bundled zebrad
/// on Mainnet with zebrad's default ports.
pub fn placeholder() -> NodeInfo {
    let (kind, network) = (NodeKind::Zebrad, Network::Mainnet);
    NodeInfo {
        id: NodeId::suggest(kind, network, &Vec::new()),
        name: NodeInfo::default_name(kind, network),
        kind,
        network,
        depends_on: None,
        data_dir: String::new(),
        own_folder: None,
        ports: kind.default_ports(network),
        program: NodeProgram::Bundled,
        autostart: true,
        stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
    }
}

impl NodeState {
    /// The node's id, untracked.
    pub fn id(&self) -> NodeId {
        self.info.with_untracked(|info| info.id.clone())
    }

    pub async fn start(self) -> api::ApiResult<()> {
        api::start_node(&self.id()).await
    }

    pub async fn stop(self) -> api::ApiResult<()> {
        api::stop_node(&self.id()).await
    }

    pub async fn restart(self) -> api::ApiResult<()> {
        api::restart_node(&self.id()).await
    }

    /// Notes that a value of the kind `pick` names arrived in an event or a tick.
    pub fn mark_seen(&self, pick: fn(&mut Seen) -> &mut bool) {
        self.seen.update_value(|seen| *pick(seen) = true);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use launcher_types::{LogLevel, LogStream, Platform};

    use super::*;
    use crate::{
        insights::MinuteBucket,
        log_view::{LogEntry, LogFilter},
    };

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    const ID: &str = "zebrad-mainnet";

    fn node() -> NodeState {
        let info = NodeInfo {
            id: NodeId::new(ID).expect("a valid id"),
            ..placeholder()
        };
        NodeState::new_at(info, at(0))
    }

    /// A tick for the node that carries nothing.
    fn unchanged() -> NodeTick {
        NodeTick {
            id: NodeId::new(ID).expect("a valid id"),
            stats: None,
            details: None,
            rpc_error: None,
            metrics: None,
            resources: None,
            ended: None,
            logs: None,
        }
    }

    fn stats(secs: u64, height: u64) -> NodeStats {
        NodeStats {
            height,
            estimated_height: 3_000_000,
            best: None,
            verification_progress: 0.5,
            peers: 8,
            mempool_transactions: 3,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: at(secs),
        }
    }

    fn details(secs: u64) -> NodeDetails {
        NodeDetails {
            best_block_hash: None,
            headers: Some(3_000_000),
            difficulty: None,
            size_on_disk: None,
            chain_supply_zec: None,
            value_pools: Vec::new(),
            active_upgrade: None,
            subversion: None,
            protocol_version: None,
            mempool_bytes: None,
            mempool_usage: None,
            updated_at: at(secs),
        }
    }

    fn metrics(secs: u64) -> MetricsSnapshot {
        MetricsSnapshot {
            at: at(secs),
            families: Vec::new(),
        }
    }

    fn resources(run_secs: u64) -> NodeResources {
        NodeResources {
            run: 1,
            at: at(1000 + run_secs),
            spawned_at: at(1000),
            run_secs: run_secs as f64,
            platform: Platform::Linux,
            cpu_secs: run_secs as f64,
            cpu_cores: Some(1.0),
            memory_bytes: 1_000_000,
            peak_memory_bytes: 2_000_000,
            committed_bytes: None,
            read_bytes: Some(1),
            written_bytes: Some(2),
            processes: 1,
            threads: Some(4),
            descriptors: Some(9),
            members: Vec::new(),
        }
    }

    #[test]
    fn a_tick_updates_only_the_fields_it_carries() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            node.apply_tick(NodeTick {
                stats: Some(Some(stats(10, 100))),
                ..unchanged()
            });
            assert_eq!(node.stats.get_untracked(), Some(stats(10, 100)));
            assert_eq!(
                node.history
                    .with_untracked(|h| h.latest().map(|s| s.height)),
                Some(100)
            );
            assert_eq!(node.details.get_untracked(), None);
            assert_eq!(node.metrics.get_untracked(), None);
            assert_eq!(node.resources.get_untracked(), None);
            assert_eq!(
                node.seen.get_value(),
                Seen {
                    stats: true,
                    ..Seen::default()
                },
                "only what the tick carried is seen"
            );

            let problem = RpcProblem {
                message: "RPC request failed".into(),
                since: at(9),
                failures: 1,
                kind: launcher_types::RpcProblemKind::Timeout,
            };
            node.apply_tick(NodeTick {
                details: Some(Some(details(10))),
                rpc_error: Some(Some(problem.clone())),
                metrics: Some(Some(metrics(10))),
                resources: Some(Some(resources(10))),
                ..unchanged()
            });
            assert_eq!(node.stats.get_untracked(), Some(stats(10, 100)));
            assert_eq!(node.details.get_untracked(), Some(details(10)));
            assert_eq!(node.rpc_error.get_untracked(), Some(problem.clone()));
            assert_eq!(node.metrics.get_untracked(), Some(metrics(10)));
            assert_eq!(node.resources.get_untracked(), Some(resources(10)));
            assert!(
                node.metrics_history
                    .with_untracked(|h| h.latest().is_some())
            );
            assert!(
                node.resource_history
                    .with_untracked(|h| h.latest().is_some())
            );

            // A `None` is a change: the node stopped publishing them.
            node.apply_tick(NodeTick {
                metrics: Some(None),
                resources: Some(None),
                ..unchanged()
            });
            assert_eq!(node.metrics.get_untracked(), None);
            assert_eq!(node.resources.get_untracked(), None);
            assert_eq!(node.rpc_error.get_untracked(), Some(problem));
            node.apply_tick(NodeTick {
                rpc_error: Some(None),
                ..unchanged()
            });
            assert_eq!(node.rpc_error.get_untracked(), None);
            assert_eq!(node.stats.get_untracked(), Some(stats(10, 100)));
            assert_eq!(node.details.get_untracked(), Some(details(10)));

            // A tick that carries nothing for the node changes nothing.
            node.apply_tick(unchanged());
            assert_eq!(node.stats.get_untracked(), Some(stats(10, 100)));
            assert_eq!(node.details.get_untracked(), Some(details(10)));
        });
    }

    /// A run's final reading and the run's end fall within one tick: the tick's `resources` is
    /// `None`, and `ended` the final reading, from which the card's `last run:` line is built.
    #[test]
    fn a_runs_final_reading_withdrawn_within_a_tick_is_its_last_run() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            let last_run = || {
                node.resource_history
                    .with_untracked(ResourceHistory::last_run)
                    .expect("a run")
            };
            node.apply_tick(NodeTick {
                resources: Some(Some(resources(10))),
                ..unchanged()
            });
            // Run 1's last 2 s burned 3 cores and wrote 1 MB.
            let last = NodeResources {
                at: at(1012),
                run_secs: 12.0,
                cpu_secs: 16.0,
                written_bytes: Some(1_000_002),
                ..resources(10)
            };
            node.apply_tick(NodeTick {
                resources: Some(None),
                ended: Some(Some(last)),
                ..unchanged()
            });
            assert_eq!(node.resources.get_untracked(), None);
            let summary = last_run();
            assert_eq!(summary.run, 1);
            assert_eq!(summary.written, Some(1_000_002), "the final reading's");
            assert_eq!(summary.avg_cores, Some(16.0 / 12.0));

            // Run 2 lasts 1 s, within one tick, which brings only its last sample.
            let short = NodeResources {
                run: 2,
                spawned_at: at(2000),
                at: at(2001),
                run_secs: 1.0,
                cpu_secs: 0.5,
                written_bytes: Some(7),
                ..resources(1)
            };
            node.apply_tick(NodeTick {
                resources: Some(None),
                ended: Some(Some(short.clone())),
                ..unchanged()
            });
            let summary = last_run();
            assert_eq!(
                (summary.run, summary.written),
                (2, Some(7)),
                "run 2, not run 1's figures"
            );

            // Run 3 goes on, and a tick with every value carries run 2's last again: it is not
            // filed after run 3's samples.
            let run3 = NodeResources {
                run: 3,
                spawned_at: at(3000),
                at: at(3005),
                ..resources(5)
            };
            node.apply_tick(NodeTick {
                resources: Some(Some(run3.clone())),
                ..unchanged()
            });
            let before = node.resource_history.get_untracked();
            node.apply_tick(NodeTick {
                resources: Some(Some(run3)),
                ended: Some(Some(short)),
                ..unchanged()
            });
            assert_eq!(node.resource_history.get_untracked(), before);
            assert_eq!(last_run().run, 3);
        });
    }

    #[test]
    fn a_snapshot_fetched_after_a_tick_is_not_applied_over_it() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            // The snapshot reads are on their way when a tick brings newer values.
            node.apply_tick(NodeTick {
                stats: Some(Some(stats(20, 200))),
                resources: Some(Some(resources(20))),
                ..unchanged()
            });
            // They answer with what the backend held before the tick: not applied.
            node.apply_snapshot(Snapshot::Stats(Some(stats(15, 150))));
            node.apply_snapshot(Snapshot::Resources(None));
            assert_eq!(node.stats.get_untracked(), Some(stats(20, 200)));
            assert_eq!(
                node.history
                    .with_untracked(|h| h.latest().map(|s| s.height)),
                Some(200),
                "the older statistics are not filed either"
            );
            assert_eq!(node.resources.get_untracked(), Some(resources(20)));

            // The kinds the tick did not carry take their snapshots.
            node.apply_snapshot(Snapshot::Details(Some(details(15))));
            node.apply_snapshot(Snapshot::Metrics(Some(metrics(15))));
            assert_eq!(node.details.get_untracked(), Some(details(15)));
            assert_eq!(node.metrics.get_untracked(), Some(metrics(15)));

            // A status event counts the same way for the status snapshot.
            node.mark_seen(|seen| &mut seen.status);
            node.apply_snapshot(Snapshot::Status(status(Phase::Running, Some(0))));
            assert!(!node.status_loaded.get_untracked());
        });
    }

    fn counts(run: u64, warn: u64, error: u64, stderr: u64, problems_total: u64) -> LogCounts {
        LogCounts {
            run,
            warn,
            error,
            stderr,
            problems_total,
        }
    }

    /// A node whose log the UI does not stream takes its badge from the backend's counts: the
    /// warnings and errors that came since its Logs page was looked at.
    #[test]
    fn an_unshown_nodes_badge_counts_what_came_since_it_was_looked_at() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            let badge = || untrack(|| node.unseen_problems());
            let tick = |logs| {
                node.apply_tick(NodeTick {
                    logs: Some(logs),
                    ..unchanged()
                })
            };
            assert!(!node.streams_logs.get_untracked());
            assert_eq!(badge(), 0);

            tick(counts(1, 3, 1, 5, 4));
            assert_eq!(node.log_counts.get_untracked(), counts(1, 3, 1, 5, 4));
            assert_eq!(badge(), 4, "warnings and errors, not stderr lines");

            // Looking at its Logs page sees them; what comes after is new.
            node.mark_problems_seen();
            assert_eq!(badge(), 0);
            tick(counts(1, 5, 2, 9, 7));
            assert_eq!(badge(), 3);
            // A tick that leaves the counts out changes nothing.
            node.apply_tick(unchanged());
            assert_eq!(badge(), 3);

            // Run 1 logs 2 more errors, then crashes, while the window is hidden: its last
            // counts never arrive. Run 2's counts start from 0 but carry the total on, so the
            // badge keeps run 1's 5 unlooked-at problems and adds run 2's warning.
            tick(counts(2, 1, 0, 0, 10));
            assert_eq!(badge(), 6, "a new run adds to the unseen problems");
            node.mark_problems_seen();
            assert_eq!(badge(), 0);
            // Ticks that do arrive at each run's end count the same way.
            tick(counts(2, 2, 1, 0, 12));
            tick(counts(3, 0, 1, 0, 13));
            assert_eq!(badge(), 3);
            node.mark_problems_seen();
            assert_eq!(badge(), 0);

            // While its log is streamed, the badge counts the streamed problems instead.
            let line = |seq, stream, level| LogLine {
                seq,
                stream,
                timestamp: None,
                level,
                spans: None,
                target: None,
                message: "something happened".into(),
                dropped: None,
            };
            node.streams_logs.set(true);
            let batch = vec![
                line(0, LogStream::Stdout, Some(LogLevel::Warn)),
                line(1, LogStream::Stderr, None),
            ];
            // What `record_logs_at` does to the insights.
            node.insights
                .update(|insights| insights.ingest(&batch, at(10)));
            tick(counts(3, 9, 9, 9, 31));
            assert_eq!(badge(), 2, "the streamed WARN and stderr lines");
            node.mark_problems_seen();
            assert_eq!(badge(), 0);
            // Looked at while streamed, the counts are seen too.
            node.streams_logs.set(false);
            assert_eq!(badge(), 0);
        });
    }

    /// A node first shown after it logged more than the backend keeps keeps the backend's count
    /// on its badge: the replay is the ring's newest lines, which may hold none of the
    /// problems, and the analysis took in nothing before it.
    #[test]
    fn a_node_first_shown_after_its_ring_moved_on_keeps_its_badge() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            let badge = || untrack(|| node.unseen_problems());
            // Another node's page is shown while this one logs 5 warnings, then 3,000 lines.
            node.apply_tick(NodeTick {
                logs: Some(counts(1, 5, 0, 0, 5)),
                ..unchanged()
            });
            assert_eq!(badge(), 5, "the backend's count");

            // Its Dashboard subscribes it: the replay is the ring's 2,000 lines, past the
            // warnings, lines 0 to 4.
            node.streams_logs.set(true);
            let replay = (1005..3005)
                .map(|seq| logged(seq, LogLevel::Info))
                .collect();
            node.record_logs_at(replay, false, at(20));
            assert_eq!(node.insights.with_untracked(Insights::unseen_problems), 0);
            assert_eq!(badge(), 5, "the warnings stay on the badge");
            // The badge reads the same on whichever page.
            node.streams_logs.set(false);
            assert_eq!(badge(), 5);
            node.streams_logs.set(true);

            // Looked at: both counts are seen.
            node.mark_problems_seen();
            assert_eq!(badge(), 0);
            node.record_logs_at(vec![logged(3005, LogLevel::Warn)], false, at(30));
            assert_eq!(badge(), 1);
        });
    }

    /// A streamed node whose insights left lines out since the look (the backend no longer
    /// kept them when the window came back, or a gap marker) keeps the backend's count of their
    /// problems on its badge, where the insights alone would show only those they took in.
    #[test]
    fn a_streamed_nodes_badge_keeps_the_problems_of_lines_left_out() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            let badge = || untrack(|| node.unseen_problems());
            let tick = |logs| {
                node.apply_tick(NodeTick {
                    logs: Some(logs),
                    ..unchanged()
                })
            };
            node.streams_logs.set(true);
            tick(counts(1, 0, 0, 0, 0));
            node.record_logs_at(
                vec![logged(0, LogLevel::Info), logged(1, LogLevel::Warn)],
                false,
                at(10),
            );
            tick(counts(1, 1, 0, 0, 1));
            assert_eq!(badge(), 1, "the streamed WARN line");
            node.mark_problems_seen();
            assert_eq!(badge(), 0);

            // The window is hidden while the node logs 3,000 lines, 40 of them warnings. The
            // replay on show is the ring's 2,000 lines, past lines 2 to 1001, and holds 5 of the
            // warnings; the backend counted all 40.
            tick(counts(1, 41, 0, 0, 41));
            let replay: Vec<LogLine> = (1002..3002)
                .map(|seq| {
                    let level = if seq % 400 == 0 {
                        LogLevel::Warn
                    } else {
                        LogLevel::Info
                    };
                    logged(seq, level)
                })
                .collect();
            node.record_logs_at(replay, false, at(20));
            assert_eq!(
                node.insights.with_untracked(Insights::unseen_problems),
                5,
                "the insights took in what the ring kept"
            );
            assert_eq!(badge(), 40, "the backend's count of every warning");

            // Looked at, the badge counts the streamed lines again.
            node.mark_problems_seen();
            assert_eq!(badge(), 0);
            node.record_logs_at(vec![logged(3002, LogLevel::Error)], false, at(30));
            assert_eq!(badge(), 1);
            tick(counts(1, 41, 1, 0, 42));
            assert_eq!(badge(), 1);

            // A gap marker leaves lines out the same way: the larger count wins, either way.
            node.record_logs_at(
                vec![LogLine::gap_marker(6, 3008), logged(3009, LogLevel::Warn)],
                false,
                at(40),
            );
            tick(counts(1, 45, 1, 0, 46));
            assert_eq!(badge(), 5, "the error and 4 warnings, 3 of them in the gap");
            node.record_logs_at(
                (3010..3020)
                    .map(|seq| logged(seq, LogLevel::Warn))
                    .collect(),
                false,
                at(50),
            );
            assert_eq!(badge(), 12, "the streamed lines, ahead of the next tick");
        });
    }

    /// A zebrad line at `level`, stamped by the time it is folded in.
    fn logged(seq: u64, level: LogLevel) -> LogLine {
        LogLine {
            seq,
            stream: LogStream::Stdout,
            timestamp: None,
            level: Some(level),
            spans: None,
            target: Some("zebrad::components::sync".into()),
            message: format!("line {seq}"),
            dropped: None,
        }
    }

    /// The seqs the node's Logs page lists, and the lines its gaps stand for.
    fn listed(node: &NodeState) -> (Vec<u64>, u64) {
        let entries = node
            .logs
            .with_untracked(|logs| logs.entries(&LogFilter::default()));
        entries
            .iter()
            .fold((Vec::new(), 0), |(mut seqs, gaps), entry| match entry {
                LogEntry::Line(line) => {
                    seqs.push(line.seq);
                    (seqs, gaps)
                }
                LogEntry::Gap { dropped, .. } => (seqs, gaps + dropped),
            })
    }

    /// Seed 30: the bridge fell behind and sent a gap marker. The UI asks `log_history` for the
    /// lines from the first one it stands for, and the lines the backend still keeps take their
    /// places.
    #[test]
    fn a_gap_marker_asks_log_history_for_its_lines() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            // The supervisor's ring.
            let ring: Vec<LogLine> = (0..12).map(|seq| logged(seq, LogLevel::Info)).collect();
            assert_eq!(node.record_logs_at(ring[..3].to_vec(), false, at(10)), None);

            // Lines 3 to 6 were dropped: the marker takes the seq of the last of them.
            let batch = vec![LogLine::gap_marker(4, 6), ring[7].clone()];
            let since = node.record_logs_at(batch, false, at(11));
            assert_eq!(since, Some(3), "from the first line the marker stands for");
            assert_eq!(listed(&node), (vec![0, 1, 2, 7], 4));
            // `log_history(since)` brings every line kept from there, 7 again included.
            node.fill_gap(ring[3..8].to_vec());
            assert_eq!(listed(&node), ((0..8).collect(), 0));

            // Two markers in one batch make one call, from the earlier one; lines the ring no
            // longer keeps stay a gap.
            let batch = vec![
                LogLine::gap_marker(1, 8),
                ring[9].clone(),
                LogLine::gap_marker(1, 10),
                ring[11].clone(),
            ];
            assert_eq!(node.record_logs_at(batch, false, at(12)), Some(8));
            node.fill_gap(ring[9..].to_vec());
            assert_eq!(listed(&node), (vec![0, 1, 2, 3, 4, 5, 6, 7, 9, 10, 11], 1));

            // A marker sent alone, as the window is shown again, asks for its lines too.
            let alone = LogLine::gap_marker(5, 16);
            assert_eq!(node.record_logs_at(vec![alone], false, at(13)), Some(12));
        });
    }

    /// The window subscribes a node again each time its page is shown, and the subscription
    /// replays the lines the backend keeps: the analysis takes in only the lines after the last
    /// one it took in, so the replay counts no line twice, and the log lists each line once.
    #[test]
    fn replayed_lines_are_not_ingested_twice() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            let level = |seq| match seq {
                2 | 6 => LogLevel::Warn,
                7 => LogLevel::Error,
                _ => LogLevel::Info,
            };
            let lines = |seqs: std::ops::Range<u64>| -> Vec<LogLine> {
                seqs.map(|seq| logged(seq, level(seq))).collect()
            };
            node.record_logs_at(lines(0..5), false, at(60));
            assert_eq!(node.insights.with_untracked(Insights::unseen_problems), 1);

            // Switched away and back: the replay repeats lines 0 to 4 and brings 5 to 7.
            node.record_logs_at(lines(0..8), false, at(70));
            let counted: u32 = node.insights.with_untracked(|insights| {
                insights
                    .activity(at(70))
                    .iter()
                    .map(MinuteBucket::total)
                    .sum()
            });
            assert_eq!(counted, 8, "each line once");
            assert_eq!(
                node.insights.with_untracked(Insights::unseen_problems),
                3,
                "the warning before the switch, and the two after it"
            );
            assert_eq!(listed(&node), ((0..8).collect(), 0));
        });
    }

    #[test]
    fn unseen_counts_are_the_problems_since_the_seen_ones() {
        assert_eq!(
            unseen_since(counts(1, 4, 2, 7, 6), counts(1, 1, 1, 0, 2)),
            4
        );
        // Across runs: run 1's last 3 problems after the look, and run 2's 2.
        assert_eq!(
            unseen_since(counts(2, 1, 1, 0, 23), counts(1, 9, 9, 0, 18)),
            5
        );
        // Counts that went back come from a new supervisor: all of them are unseen.
        assert_eq!(
            unseen_since(counts(1, 2, 0, 0, 2), counts(3, 9, 9, 0, 18)),
            2
        );
        assert_eq!(
            unseen_since(counts(1, 30, 0, 0, 30), counts(3, 9, 9, 0, 18)),
            30
        );
        // Never past what a badge shows.
        assert_eq!(
            unseen_since(counts(1, u64::MAX, 0, 0, u64::MAX), LogCounts::default()),
            u32::MAX
        );
    }

    fn peer(inbound: bool) -> PeerInfo {
        PeerInfo {
            addr: "192.0.2.1:8233".into(),
            inbound,
            user_agent: None,
            protocol_version: None,
            state: None,
            last_seen: None,
            ping_secs: None,
        }
    }

    /// The Dashboard's list is the node's while it runs: its counts go into the history, and it
    /// goes when the node stops, as does one that lands after the stop.
    #[test]
    fn a_running_nodes_peer_list_is_kept_and_goes_with_the_run() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            let list = vec![peer(true), peer(false), peer(false)];
            node.record_peers(at(5), Some(list.clone()));
            assert_eq!(node.peers.get_untracked(), None, "not running yet");

            node.record_status_at(status(Phase::Running, Some(0)), at(1));
            node.record_peers(at(5), Some(list.clone()));
            assert_eq!(node.peers.get_untracked(), Some(list.clone()));
            node.record_stats(Some(stats(10, 100)));
            assert_eq!(
                node.history
                    .with_untracked(|h| h.latest().and_then(|s| s.peer_split())),
                Some((1, 2)),
                "the sample after the list takes its counts"
            );
            node.record_peers(at(20), None);
            assert_eq!(node.peers.get_untracked(), None);

            node.record_peers(at(25), Some(list.clone()));
            node.record_status_at(status(Phase::Stopping, Some(0)), at(26));
            assert_eq!(node.peers.get_untracked(), None, "a stopping node has none");
            node.record_peers(at(30), Some(list));
            assert_eq!(node.peers.get_untracked(), None, "landed after the stop");
        });
    }

    /// Review of S33 (43d1c4d): the node keeps its last details for the Chain card, which the
    /// Dashboard kept before and lost on every switch of tabs once it was mounted only while
    /// shown. Details that go (a tick, a snapshot) leave them; newer ones replace them, and a
    /// new run keeps them until its first.
    #[test]
    fn the_last_details_stay_once_the_details_go() {
        let owner = Owner::new();
        owner.with(|| {
            let node = node();
            node.record_details(Some(details(10)));
            node.record_details(None);
            assert_eq!(node.details.get_untracked(), None);
            assert_eq!(node.last_details.get_untracked(), Some(details(10)));

            let tick = |details| {
                node.apply_tick(NodeTick {
                    details: Some(details),
                    ..unchanged()
                })
            };
            tick(Some(details(20)));
            assert_eq!(node.last_details.get_untracked(), Some(details(20)));
            tick(None);
            assert_eq!(node.details.get_untracked(), None);
            assert_eq!(node.last_details.get_untracked(), Some(details(20)));

            let fresh = NodeState::new_at(node.info.get_untracked(), at(0));
            fresh.apply_snapshot(Snapshot::Details(None));
            assert_eq!(fresh.last_details.get_untracked(), None, "none yet");
            fresh.apply_snapshot(Snapshot::Details(Some(details(30))));
            assert_eq!(fresh.last_details.get_untracked(), Some(details(30)));

            node.record_status_at(status(Phase::Starting, Some(40)), at(40));
            assert_eq!(
                node.last_details.get_untracked(),
                Some(details(20)),
                "until the new run's first"
            );
            tick(Some(details(50)));
            assert_eq!(node.last_details.get_untracked(), Some(details(50)));
        });
    }

    fn status(phase: Phase, started_at: Option<u64>) -> Status {
        Status {
            phase,
            started_at: started_at.map(at),
            ..Status::default()
        }
    }

    #[test]
    fn phase_since_follows_each_nodes_own_phase() {
        // The first status: a running node counts from its start, which may be long before the
        // launcher opened; any other phase from now.
        let running = status(Phase::Running, Some(0));
        assert_eq!(
            next_phase_since(None, &running, at(10_800), at(10_800)),
            at(0)
        );
        let stopped = status(Phase::Stopped, None);
        assert_eq!(
            next_phase_since(None, &stopped, at(0), at(10_800)),
            at(10_800)
        );
        // Stopped from the overview while another node is selected, 3 h after its start: the
        // stop counts from when the node went Stopping, not from the start.
        let stopping = status(Phase::Stopping, Some(0));
        assert_eq!(
            next_phase_since(Some(&running), &stopping, at(0), at(10_800)),
            at(10_800)
        );
        // Another status in the same phase keeps the time.
        assert_eq!(
            next_phase_since(Some(&stopping), &stopping, at(10_800), at(10_820)),
            at(10_800)
        );
        let failed = status(
            Phase::Failed {
                class: launcher_types::ExitClass::Crash,
            },
            None,
        );
        assert_eq!(
            next_phase_since(Some(&stopping), &failed, at(10_800), at(10_830)),
            at(10_830)
        );
    }
}
