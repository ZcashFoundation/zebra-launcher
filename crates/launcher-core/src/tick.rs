//! Builds one coalesced [`Tick`] of what changed in the nodes' values (their log counts among
//! them), the computer's resources and Zeal's own row, from the watches that publish them. Each consumer (the
//! desktop bridge, and later the web feed) owns a [`TickBuilder`], so each sees every change
//! once, and sends what [`emit_every`] builds every [`TICK_INTERVAL`] while the desktop UI is
//! shown ([`Visibility`]).

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    LogCounts, MachineResources, MetricsSnapshot, NodeDetails, NodeId, NodeResources, NodeStats,
    NodeTick, RpcProblem, Tick,
};
use tokio::{sync::watch, time::MissedTickBehavior};

use crate::{registry::NodeHandle, stream::sender_gone};

/// How often a tick is built: the resources are sampled every 5 s too.
pub const TICK_INTERVAL: Duration = Duration::from_secs(5);

/// Whether the desktop UI is shown. A hidden UI shows nothing, so while it is hidden
/// [`emit_every`] builds no tick, [`throttle`](crate::stream::throttle) holds the herd's
/// changes and [`pump_logs`](crate::stream::pump_logs) holds back the log lines it would send;
/// once it is shown again they send what it missed at once, the log pump the held-back lines
/// its node's ring still keeps.
/// The UI sets it from its `visibilitychange` events and once as it starts; Zeal sets it too
/// when it hides or shows its window itself, since a webview may not report that. Shown at
/// start: the window opens shown.
#[derive(Clone, Debug)]
pub struct Visibility(watch::Sender<bool>);

impl Default for Visibility {
    fn default() -> Self {
        Visibility(watch::Sender::new(true))
    }
}

impl Visibility {
    /// Notes that the UI is shown or hidden. Every call that says shown brings a full tick at
    /// once, even when the UI was shown already: a UI that starts, or loads its page again, has
    /// none of the values.
    pub fn set(&self, visible: bool) {
        self.0.send_replace(visible);
    }

    /// Whether the UI is shown now.
    pub fn is_visible(&self) -> bool {
        *self.0.borrow()
    }

    /// The receiver [`emit_every`], [`throttle`](crate::stream::throttle) and
    /// [`pump_logs`](crate::stream::pump_logs) follow: it changes on every [`set`](Self::set),
    /// whether or not the value does.
    pub fn watch(&self) -> watch::Receiver<bool> {
        self.0.subscribe()
    }
}

/// The watches of the values a tick carries for one node, from one published handle.
#[derive(Clone, Debug)]
pub struct NodeWatches {
    /// The node's id in that handle.
    pub id: NodeId,
    /// The handle's [`NodeHandle::serial`]: a node removed and added again, or given a new
    /// id, gets a new one.
    pub serial: u64,
    /// [`NodeHandle::stats`].
    pub stats: watch::Receiver<Option<NodeStats>>,
    /// [`NodeHandle::details`].
    pub details: watch::Receiver<Option<NodeDetails>>,
    /// [`NodeHandle::rpc_error`].
    pub rpc_error: watch::Receiver<Option<RpcProblem>>,
    /// [`NodeHandle::metrics`].
    pub metrics: watch::Receiver<Option<MetricsSnapshot>>,
    /// [`NodeHandle::resources`].
    pub resources: watch::Receiver<Option<NodeResources>>,
    /// [`NodeHandle::ended`].
    pub ended: watch::Receiver<Option<NodeResources>>,
    /// [`NodeHandle::log_counts`].
    pub logs: watch::Receiver<LogCounts>,
}

impl From<&NodeHandle> for NodeWatches {
    fn from(node: &NodeHandle) -> Self {
        NodeWatches {
            id: node.id.clone(),
            serial: node.serial,
            stats: node.stats.clone(),
            details: node.details.clone(),
            rpc_error: node.rpc_error.clone(),
            metrics: node.metrics.clone(),
            resources: node.resources.clone(),
            ended: node.ended.clone(),
            logs: node.log_counts.clone(),
        }
    }
}

impl NodeWatches {
    /// These watches, with every value marked unseen.
    fn all_unseen(mut self) -> Self {
        self.stats.mark_changed();
        self.details.mark_changed();
        self.rpc_error.mark_changed();
        self.metrics.mark_changed();
        self.resources.mark_changed();
        self.ended.mark_changed();
        self.logs.mark_changed();
        self
    }

    /// The node's values that changed since the last take, or all of them when `full`; `None`
    /// when none did.
    ///
    /// `ended` is read after `resources`: the hub publishes a run's last sample there before
    /// it withdraws the run's sample, so a take that finds the withdrawal, or the next run's
    /// sample, finds that last sample too.
    fn take(&mut self, full: bool) -> Option<NodeTick> {
        let stats = take(&mut self.stats, full);
        let details = take(&mut self.details, full);
        let rpc_error = take(&mut self.rpc_error, full);
        let metrics = take(&mut self.metrics, full);
        let resources = take(&mut self.resources, full);
        let ended = take(&mut self.ended, full);
        let logs = take(&mut self.logs, full);
        if stats.is_none()
            && details.is_none()
            && rpc_error.is_none()
            && metrics.is_none()
            && resources.is_none()
            && ended.is_none()
            && logs.is_none()
        {
            return None;
        }
        Some(NodeTick {
            id: self.id.clone(),
            stats,
            details,
            rpc_error,
            metrics,
            resources,
            ended,
            logs,
        })
    }
}

/// Builds [`Tick`]s from the registry's node list ([`RegistryHandle::watch_nodes`]), the
/// computer's resources and Zeal's own row ([`HubHandle::zeal`]). A tick carries a value
/// only when its watch changed since this builder's previous tick, and every value of a node
/// new to the builder. A node that left the list is dropped: a tick says nothing of it.
///
/// [`RegistryHandle::watch_nodes`]: crate::registry::RegistryHandle::watch_nodes
/// [`HubHandle::zeal`]: crate::resources::HubHandle::zeal
#[derive(Debug)]
pub struct TickBuilder<N = NodeHandle> {
    nodes: watch::Receiver<Arc<Vec<N>>>,
    machine: watch::Receiver<Option<MachineResources>>,
    zeal: watch::Receiver<Option<NodeResources>>,
    /// The nodes of the list as last seen, in its order.
    followed: Vec<NodeWatches>,
}

impl<N> TickBuilder<N>
where
    for<'a> NodeWatches: From<&'a N>,
{
    /// A builder whose first tick carries every value: everything is new to it.
    pub fn new(
        mut nodes: watch::Receiver<Arc<Vec<N>>>,
        mut machine: watch::Receiver<Option<MachineResources>>,
        mut zeal: watch::Receiver<Option<NodeResources>>,
    ) -> Self {
        nodes.mark_changed();
        machine.mark_changed();
        zeal.mark_changed();
        TickBuilder {
            nodes,
            machine,
            zeal,
            followed: Vec::new(),
        }
    }

    /// What changed since the previous tick, or every current value when `full` (the desktop
    /// UI shows again after being hidden); `None` when nothing changed. `at_ms` is now.
    ///
    /// A full tick marks every value seen for this builder, so a builder shared by several
    /// viewers must not build one for a single viewer: the web feed gives a joining viewer
    /// its full state from its `Model`, not from this builder.
    ///
    /// A value is carried when its watch got a value since the previous tick, even an equal
    /// one, and even when its sender is gone since: the last value before a watch closed is
    /// carried once.
    pub fn build(&mut self, full: bool) -> Option<Tick> {
        self.follow_nodes();
        let nodes: Vec<NodeTick> = self
            .followed
            .iter_mut()
            .filter_map(|node| node.take(full))
            .collect();
        let machine = take(&mut self.machine, full);
        let zeal = take(&mut self.zeal, full);
        if nodes.is_empty() && machine.is_none() && zeal.is_none() {
            return None;
        }
        Some(Tick {
            at_ms: unix_ms(SystemTime::now()),
            nodes,
            machine,
            zeal,
        })
    }

    /// Whether the node list's sender is gone: the registry ended, and no node changes any
    /// more.
    fn closed(&self) -> bool {
        self.nodes.has_changed().is_err()
    }

    /// Follows the node list as it is now, when it changed: a handle already followed keeps
    /// its watches and what they have seen, a new one has every value unseen, and one that
    /// left is dropped.
    fn follow_nodes(&mut self) {
        let list = {
            let list = self.nodes.borrow_and_update();
            if !list.has_changed() {
                return;
            }
            Arc::clone(&list)
        };
        let mut before = std::mem::take(&mut self.followed);
        self.followed = list
            .iter()
            .map(NodeWatches::from)
            .map(
                |node| match before.iter().position(|seen| seen.serial == node.serial) {
                    Some(index) => before.swap_remove(index),
                    None => node.all_unseen(),
                },
            )
            .collect();
    }
}

/// Builds a tick every `every`, the first at once, and hands each one that carries something
/// to `emit`, while `visible` ([`Visibility::watch`]) says the UI is shown. Changes within one
/// interval go out together, each value as it is at the build.
///
/// While the UI is hidden nothing is built. Each time it is said to be shown, a full tick goes
/// out at once and the interval starts again from it. Once `visible`'s sender is gone, its last
/// value holds.
///
/// Ends after the first build that finds the node list's sender gone, or as soon as it is gone
/// while the UI is hidden.
pub async fn emit_every<N>(
    mut builder: TickBuilder<N>,
    every: Duration,
    mut visible: watch::Receiver<bool>,
    mut emit: impl FnMut(Tick),
) where
    for<'a> NodeWatches: From<&'a N>,
{
    let mut timer = tokio::time::interval(every);
    // After a suspend, one tick carries what changed, rather than a burst of them.
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Waited on for the list's end while hidden: a clone, so the wait marks nothing seen for
    // the builder.
    let mut list = builder.nodes.clone();
    // Whether `visible`'s sender is still there.
    let mut told = true;
    // Whether the next build carries every value: the UI was said to be shown since the last.
    let mut full = false;
    loop {
        let shown = *visible.borrow_and_update();
        tokio::select! {
            _ = timer.tick(), if shown => {
                if let Some(tick) = builder.build(std::mem::take(&mut full)) {
                    emit(tick);
                }
                if builder.closed() {
                    return;
                }
            }
            said = visible.changed(), if told => match said {
                // Said to be shown, the UI gets everything at once; said to be hidden, it
                // gets everything once it is shown again.
                Ok(()) => {
                    full = true;
                    timer.reset_immediately();
                }
                Err(_) => told = false,
            },
            () = sender_gone(&mut list), if !shown => return,
        }
    }
}

/// The watch's value when it changed since the last take, or always when `full`. Either way
/// the value is marked seen.
fn take<T: Clone>(rx: &mut watch::Receiver<T>, full: bool) -> Option<T> {
    let value = rx.borrow_and_update();
    (full || value.has_changed()).then(|| T::clone(&value))
}

/// `at` in milliseconds since the Unix epoch; 0 before it.
fn unix_ms(at: SystemTime) -> u64 {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    // u64 milliseconds reach 584 million years past the epoch.
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use launcher_types::Platform;

    use super::*;

    /// A node the tests publish values for.
    struct Node {
        stats: watch::Sender<Option<NodeStats>>,
        details: watch::Sender<Option<NodeDetails>>,
        rpc_error: watch::Sender<Option<RpcProblem>>,
        metrics: watch::Sender<Option<MetricsSnapshot>>,
        resources: watch::Sender<Option<NodeResources>>,
        ended: watch::Sender<Option<NodeResources>>,
        logs: watch::Sender<LogCounts>,
        watches: NodeWatches,
    }

    /// What the tests put in the node list: [`NodeHandle`] needs a running registry.
    struct Listed(NodeWatches);

    impl From<&Listed> for NodeWatches {
        fn from(node: &Listed) -> Self {
            node.0.clone()
        }
    }

    fn id(name: &str) -> NodeId {
        NodeId::new(name).expect("the test's ids are valid")
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// A node with every value set, its height `height`.
    fn node(name: &str, serial: u64, height: u64) -> Node {
        let (stats, stats_rx) = watch::channel(Some(stats(height)));
        let (details, details_rx) = watch::channel(Some(details(height)));
        let (rpc_error, rpc_error_rx) = watch::channel(None);
        let (metrics, metrics_rx) = watch::channel(Some(metrics(height)));
        let (resources, resources_rx) = watch::channel(Some(resources(height)));
        let (ended, ended_rx) = watch::channel(None);
        let (logs, logs_rx) = watch::channel(LogCounts::new(1));
        Node {
            stats,
            details,
            rpc_error,
            metrics,
            resources,
            ended,
            logs,
            watches: NodeWatches {
                id: id(name),
                serial,
                stats: stats_rx,
                details: details_rx,
                rpc_error: rpc_error_rx,
                metrics: metrics_rx,
                resources: resources_rx,
                ended: ended_rx,
                logs: logs_rx,
            },
        }
    }

    fn list(nodes: &[&Node]) -> Arc<Vec<Listed>> {
        Arc::new(
            nodes
                .iter()
                .map(|node| Listed(node.watches.clone()))
                .collect(),
        )
    }

    fn stats(height: u64) -> NodeStats {
        NodeStats {
            height,
            estimated_height: height,
            best: None,
            verification_progress: 1.0,
            peers: 8,
            mempool_transactions: 3,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: at(height),
        }
    }

    fn details(height: u64) -> NodeDetails {
        NodeDetails {
            best_block_hash: None,
            headers: Some(height),
            difficulty: None,
            size_on_disk: None,
            chain_supply_zec: None,
            value_pools: Vec::new(),
            active_upgrade: None,
            subversion: None,
            protocol_version: None,
            mempool_bytes: None,
            mempool_usage: None,
            updated_at: at(height),
        }
    }

    fn problem() -> RpcProblem {
        RpcProblem {
            message: "RPC request failed: connection refused".into(),
            since: at(1_800_000_000),
            failures: 2,
            kind: launcher_types::RpcProblemKind::Refused,
        }
    }

    fn metrics(secs: u64) -> MetricsSnapshot {
        MetricsSnapshot {
            at: at(secs),
            families: Vec::new(),
        }
    }

    fn resources(run: u64) -> NodeResources {
        NodeResources {
            run,
            at: at(1_800_000_000),
            spawned_at: at(1_799_999_000),
            run_secs: 1_000.0,
            platform: Platform::Linux,
            cpu_secs: 10.0,
            cpu_cores: Some(0.5),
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

    fn machine(secs: u64) -> MachineResources {
        MachineResources {
            at: at(secs),
            logical_cpus: 8,
            cpu_busy_cores: Some(1.5),
            memory_total_bytes: 16_000_000_000,
            memory_available_bytes: Some(8_000_000_000),
            swap_total_bytes: None,
            swap_used_bytes: None,
            commit_bytes: None,
            commit_limit_bytes: None,
            pressure: None,
            volumes: Vec::new(),
        }
    }

    /// A node's tick with every value as `node` holds it now.
    fn whole(node: &Node) -> NodeTick {
        NodeTick {
            id: node.watches.id.clone(),
            stats: Some(node.stats.borrow().clone()),
            details: Some(node.details.borrow().clone()),
            rpc_error: Some(node.rpc_error.borrow().clone()),
            metrics: Some(node.metrics.borrow().clone()),
            resources: Some(node.resources.borrow().clone()),
            ended: Some(node.ended.borrow().clone()),
            logs: Some(*node.logs.borrow()),
        }
    }

    /// A node's tick that carries nothing yet.
    fn unchanged(node: &Node) -> NodeTick {
        NodeTick {
            id: node.watches.id.clone(),
            stats: None,
            details: None,
            rpc_error: None,
            metrics: None,
            resources: None,
            ended: None,
            logs: None,
        }
    }

    /// The machine's and Zeal's senders, and a builder over `nodes` and them.
    fn with_nodes(
        nodes: watch::Receiver<Arc<Vec<Listed>>>,
    ) -> (
        watch::Sender<Option<MachineResources>>,
        watch::Sender<Option<NodeResources>>,
        TickBuilder<Listed>,
    ) {
        let (machine, machine_rx) = watch::channel(Some(machine(1)));
        let (zeal, zeal_rx) = watch::channel(Some(resources(0)));
        let builder = TickBuilder::new(nodes, machine_rx, zeal_rx);
        (machine, zeal, builder)
    }

    #[test]
    fn only_changed_values_are_carried() {
        let a = node("zebrad-mainnet", 1, 100);
        let b = node("zakura", 2, 200);
        let (_list, nodes) = watch::channel(list(&[&a, &b]));
        let (machine_tx, zeal_tx, mut builder) = with_nodes(nodes);
        builder
            .build(false)
            .expect("the first tick carries everything");

        a.stats.send_replace(Some(stats(101)));
        a.metrics.send_replace(None);
        b.resources.send_replace(None);
        b.rpc_error.send_replace(Some(problem()));
        machine_tx.send_replace(Some(machine(2)));
        let tick = builder.build(false).expect("values changed");
        assert_eq!(
            tick.nodes,
            vec![
                NodeTick {
                    stats: Some(Some(stats(101))),
                    metrics: Some(None),
                    ..unchanged(&a)
                },
                NodeTick {
                    resources: Some(None),
                    rpc_error: Some(Some(problem())),
                    ..unchanged(&b)
                },
            ]
        );
        assert_eq!(tick.machine, Some(Some(machine(2))));
        assert_eq!(tick.zeal, None, "Zeal's row did not change");

        // A value sent again counts, equal or not: its watch changed.
        b.details.send_replace(Some(details(200)));
        let tick = builder.build(false).expect("a value was sent");
        assert_eq!(
            tick.nodes,
            vec![NodeTick {
                details: Some(Some(details(200))),
                ..unchanged(&b)
            }]
        );
        assert_eq!((tick.machine, tick.zeal), (None, None));

        // The hub publishes `None` for Zeal's row as it ends: the last value is carried.
        zeal_tx.send_replace(None);
        drop(zeal_tx);
        let tick = builder
            .build(false)
            .expect("Zeal's row changed before it closed");
        assert_eq!(tick.zeal, Some(None));
        assert!(tick.nodes.is_empty());
        assert_eq!(builder.build(false), None, "a closed watch has nothing new");
    }

    /// The hub publishes a run's final reading, then the run's last sample, then the run's
    /// `None`, within milliseconds: all between two builds. The next tick's `resources` holds
    /// only the `None`, and `ended` the final reading.
    #[test]
    fn a_runs_last_sample_withdrawn_within_an_interval_is_carried() {
        let a = node("zebrad-mainnet", 1, 100);
        let (_list, nodes) = watch::channel(list(&[&a]));
        let (_machine, _zeal, mut builder) = with_nodes(nodes);
        builder
            .build(false)
            .expect("the first tick carries everything");

        let last = resources(101);
        a.resources.send_replace(Some(last.clone()));
        a.ended.send_replace(Some(last.clone()));
        a.resources.send_replace(None);
        let tick = builder.build(false).expect("the run ended");
        assert_eq!(
            tick.nodes,
            vec![NodeTick {
                resources: Some(None),
                ended: Some(Some(last.clone())),
                ..unchanged(&a)
            }]
        );

        // Carried once, and again by a full tick.
        assert_eq!(builder.build(false), None);
        let tick = builder.build(true).expect("a full tick is never empty");
        assert_eq!(tick.nodes[0].ended, Some(Some(last)));
    }

    /// The supervisor publishes a run's counts at most every 5 s: each publish rides on the next
    /// tick, a new run's counts from 0 included, and a full tick carries them again.
    #[test]
    fn log_counts_ride_on_the_tick() {
        let a = node("zebrad-mainnet", 1, 100);
        let b = node("zakura", 2, 200);
        let (_list, nodes) = watch::channel(list(&[&a, &b]));
        let (_machine, _zeal, mut builder) = with_nodes(nodes);
        let first = builder
            .build(false)
            .expect("the first tick carries everything");
        assert_eq!(first.nodes[0].logs, Some(LogCounts::new(1)));

        let counts = LogCounts {
            warn: 3,
            error: 1,
            stderr: 2,
            ..LogCounts::new(1)
        };
        a.logs.send_replace(counts);
        let tick = builder.build(false).expect("the counts moved");
        assert_eq!(
            tick.nodes,
            vec![NodeTick {
                logs: Some(counts),
                ..unchanged(&a)
            }],
            "only `a`'s counts"
        );
        let json = serde_json::to_value(&tick).expect("a tick serializes");
        assert_eq!(json["nodes"][0]["logs"]["warn"], 3);
        assert!(
            json["nodes"][0].get("stats").is_none(),
            "unchanged has no key: {json}"
        );
        assert_eq!(builder.build(false), None, "carried once");

        // A new run counts from 0 again.
        b.logs.send_replace(LogCounts::new(2));
        let tick = builder.build(false).expect("a new run");
        assert_eq!(
            tick.nodes,
            vec![NodeTick {
                logs: Some(LogCounts::new(2)),
                ..unchanged(&b)
            }]
        );

        let full = builder.build(true).expect("a full tick is never empty");
        assert_eq!(full.nodes[0].logs, Some(counts));
        assert_eq!(full.nodes[1].logs, Some(LogCounts::new(2)));
    }

    #[test]
    fn a_full_tick_carries_every_current_value() {
        let a = node("zebrad-mainnet", 1, 100);
        let b = node("zakura", 2, 200);
        let (_list, nodes) = watch::channel(list(&[&a, &b]));
        let (machine_tx, zeal_tx, mut builder) = with_nodes(nodes);
        builder
            .build(false)
            .expect("the first tick carries everything");
        a.details.send_replace(None);
        zeal_tx.send_replace(None);
        builder.build(false).expect("values changed");

        // Nothing changed since, and a full tick still carries every value, `None`s included.
        let tick = builder.build(true).expect("a full tick is never empty");
        assert_eq!(tick.nodes, vec![whole(&a), whole(&b)]);
        assert_eq!(tick.nodes[0].details, Some(None));
        assert_eq!(tick.machine, Some(Some(machine(1))));
        assert_eq!(tick.zeal, Some(None));

        // A full tick marks what it carried seen.
        assert_eq!(builder.build(false), None);
        drop((machine_tx, zeal_tx));
        // With every watch closed, a full tick still carries the last values.
        let tick = builder.build(true).expect("a full tick is never empty");
        assert_eq!(tick.machine, Some(Some(machine(1))));
        assert_eq!(tick.zeal, Some(None));
    }

    #[test]
    fn a_new_node_is_carried_whole_and_a_removed_one_dropped() {
        let a = node("zebrad-mainnet", 1, 100);
        let b = node("zakura", 2, 200);
        let (list_tx, nodes) = watch::channel(list(&[&a, &b]));
        let (_machine, _zeal, mut builder) = with_nodes(nodes);
        let first = builder
            .build(false)
            .expect("the first tick carries everything");
        assert_eq!(first.nodes, vec![whole(&a), whole(&b)]);
        assert!(first.machine.is_some() && first.zeal.is_some());

        // `b` leaves and `c` comes, with nothing changed on `a`.
        let c = node("zebrad-testnet", 3, 300);
        list_tx.send_replace(list(&[&a, &c]));
        let tick = builder.build(false).expect("a node came");
        assert_eq!(tick.nodes, vec![whole(&c)]);
        assert_eq!((tick.machine, tick.zeal), (None, None));

        // A removed node's values are no longer followed.
        b.stats.send_replace(Some(stats(201)));
        assert_eq!(builder.build(false), None);

        // The first run gives `a` its network's id: a new handle on the same watches, whole
        // under its new id.
        let renamed = Listed(NodeWatches {
            id: id("zebrad-testnet-2"),
            serial: 4,
            ..a.watches.clone()
        });
        list_tx.send_replace(Arc::new(vec![renamed, Listed(c.watches.clone())]));
        let tick = builder.build(false).expect("a handle came");
        assert_eq!(
            tick.nodes,
            vec![NodeTick {
                id: id("zebrad-testnet-2"),
                ..whole(&a)
            }]
        );

        // A node removed and added again under its id is a new handle: whole again.
        list_tx.send_replace(list(&[&c]));
        assert_eq!(
            builder.build(false),
            None,
            "a node that left carries nothing"
        );
        let c_again = Node {
            watches: NodeWatches {
                serial: 5,
                ..c.watches.clone()
            },
            ..c
        };
        list_tx.send_replace(list(&[&c_again]));
        let tick = builder.build(false).expect("a handle came");
        assert_eq!(tick.nodes, vec![whole(&c_again)]);
    }

    #[test]
    fn nothing_changed_builds_no_tick() {
        let a = node("zebrad-mainnet", 1, 100);
        let (list_tx, nodes) = watch::channel(list(&[&a]));
        let (_machine, _zeal, mut builder) = with_nodes(nodes);
        builder
            .build(false)
            .expect("the first tick carries everything");
        assert_eq!(builder.build(false), None);

        // The list published again with the same handle is no change either.
        list_tx.send_replace(list(&[&a]));
        assert_eq!(builder.build(false), None);

        // Nor is a node that left.
        list_tx.send_replace(list(&[]));
        assert_eq!(builder.build(false), None);

        // With no node at all, nothing to carry still builds nothing.
        let (_list, empty) = watch::channel(list(&[]));
        let (_machine, _zeal, mut builder) = with_nodes(empty);
        let first = builder.build(false).expect("the machine and Zeal are new");
        assert!(first.nodes.is_empty());
        assert_eq!(builder.build(false), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tick_goes_out_every_interval_with_what_changed_until_the_list_ends() {
        let a = node("zebrad-mainnet", 1, 100);
        let (list_tx, nodes) = watch::channel(list(&[&a]));
        let (machine_tx, _zeal_tx, builder) = with_nodes(nodes);
        let (sent_tx, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let start = tokio::time::Instant::now();
        // Its sender gone, the visibility stays as it was: shown.
        let visible = Visibility::default().watch();
        let task = tokio::spawn(emit_every(builder, TICK_INTERVAL, visible, move |tick| {
            sent_tx.send(tick).expect("the test still receives");
        }));

        // The first tick goes out at once, with everything.
        let first = sent.recv().await.expect("the first tick");
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(first.nodes, vec![whole(&a)]);
        assert_eq!(first.machine, Some(Some(machine(1))));

        // Nothing changed by the next build: nothing goes out.
        tokio::time::sleep(TICK_INTERVAL + Duration::from_millis(1)).await;
        assert!(sent.try_recv().is_err(), "an empty tick is not sent");

        // Changes within one interval go out together at the next build, with the newest values.
        a.stats.send_replace(Some(stats(101)));
        a.stats.send_replace(Some(stats(102)));
        machine_tx.send_replace(Some(machine(2)));
        let tick = sent.recv().await.expect("a tick with the changes");
        assert_eq!(start.elapsed(), TICK_INTERVAL * 2);
        assert_eq!(
            tick.nodes,
            vec![NodeTick {
                stats: Some(Some(stats(102))),
                ..unchanged(&a)
            }]
        );
        assert_eq!(tick.machine, Some(Some(machine(2))));
        assert_eq!(tick.zeal, None);

        // The registry ends: the last change still goes out, then the loop ends.
        a.stats.send_replace(None);
        drop(list_tx);
        let last = sent.recv().await.expect("the last change");
        assert_eq!(start.elapsed(), TICK_INTERVAL * 3);
        assert_eq!(last.nodes[0].stats, Some(None));
        tokio::time::timeout(TICK_INTERVAL * 2, task)
            .await
            .expect("the loop ends with the list")
            .expect("the loop ends without a panic");
        assert!(sent.recv().await.is_none(), "nothing after the end");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hidden_window_gets_no_tick_and_a_full_one_on_show() {
        let a = node("zebrad-mainnet", 1, 100);
        let (list_tx, nodes) = watch::channel(list(&[&a]));
        let (machine_tx, _zeal_tx, builder) = with_nodes(nodes);
        let visibility = Visibility::default();
        assert!(visibility.is_visible(), "the window opens shown");
        let (sent_tx, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(emit_every(
            builder,
            TICK_INTERVAL,
            visibility.watch(),
            move |tick| {
                sent_tx.send(tick).expect("the test still receives");
            },
        ));
        sent.recv().await.expect("the first tick, while shown");

        // Hidden: the values change on, and no tick goes out, however long it stays hidden.
        visibility.set(false);
        assert!(!visibility.is_visible());
        a.stats.send_replace(Some(stats(101)));
        machine_tx.send_replace(Some(machine(2)));
        tokio::time::sleep(TICK_INTERVAL * 4).await;
        a.stats.send_replace(Some(stats(102)));
        tokio::time::sleep(TICK_INTERVAL * 4).await;
        assert!(sent.try_recv().is_err(), "a hidden window gets no tick");

        // Shown: a full tick at once, with every current value, the unchanged ones too.
        let shown_at = start.elapsed();
        visibility.set(true);
        let full = sent.recv().await.expect("a full tick on show");
        assert_eq!(start.elapsed(), shown_at, "at once");
        assert_eq!(full.nodes, vec![whole(&a)]);
        assert_eq!(full.nodes[0].stats, Some(Some(stats(102))));
        assert_eq!(full.machine, Some(Some(machine(2))));
        assert_eq!(
            full.zeal,
            Some(Some(resources(0))),
            "unchanged, and carried"
        );

        // Then the interval runs again from the show, with what changed.
        a.stats.send_replace(Some(stats(103)));
        let tick = sent.recv().await.expect("the next tick");
        assert_eq!(start.elapsed(), shown_at + TICK_INTERVAL);
        assert_eq!(
            tick.nodes,
            vec![NodeTick {
                stats: Some(Some(stats(103))),
                ..unchanged(&a)
            }]
        );
        assert_eq!((tick.machine, tick.zeal), (None, None));

        // The UI says it is shown while it is: it starts, or loaded its page again, and gets
        // everything at once too.
        tokio::time::sleep(TICK_INTERVAL / 2).await;
        let asked_at = start.elapsed();
        visibility.set(true);
        let full = sent.recv().await.expect("a full tick when the UI asks");
        assert_eq!(start.elapsed(), asked_at);
        assert_eq!(full.nodes, vec![whole(&a)]);

        // A hide said twice is still a hide, and the registry ending while hidden ends the
        // loop with nothing sent.
        visibility.set(false);
        visibility.set(false);
        a.stats.send_replace(None);
        tokio::time::sleep(TICK_INTERVAL * 2).await;
        drop(list_tx);
        tokio::time::timeout(TICK_INTERVAL, task)
            .await
            .expect("the loop ends with the list, hidden or not")
            .expect("the loop ends without a panic");
        assert!(sent.recv().await.is_none(), "nothing went out while hidden");
    }

    #[test]
    fn at_ms_is_the_build_time() {
        let (_list, nodes) = watch::channel(list(&[]));
        let (_machine, _zeal, mut builder) = with_nodes(nodes);
        let mut last = 0;
        for _ in 0..2 {
            let before = unix_ms(SystemTime::now());
            let tick = builder.build(true).expect("a full tick is never empty");
            let after = unix_ms(SystemTime::now());
            assert!(
                (before..=after).contains(&tick.at_ms),
                "{before} <= {} <= {after}",
                tick.at_ms
            );
            assert!(tick.at_ms > last, "each tick has its own time");
            last = tick.at_ms;
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(unix_ms(UNIX_EPOCH + Duration::from_millis(1_234)), 1_234);
        assert_eq!(unix_ms(UNIX_EPOCH - Duration::from_secs(1)), 0);
    }
}
