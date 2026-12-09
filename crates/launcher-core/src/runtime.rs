//! One node's runtime: its files brought up to date, then the zebrad
//! supervisor, the RPC monitor and the metrics poller that run it, and its
//! track on the ResourceHub, which samples its process tree and takes each
//! run's final reading when the supervisor asks.

use std::{
    io,
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use launcher_types::{MetricsSnapshot, NodeDetails, NodeResources, NodeStats, RpcProblem};
use tokio::sync::watch;

use crate::{
    config,
    log_span::{self, LogSpan},
    logfile::RotatingLogConfig,
    metrics::poller::MetricsPoller,
    monitor::{Monitor, MonitorConfig, MonitorOutput},
    nodes::NodeSpec,
    paths::Paths,
    process::{Spawner, ZebradCommand},
    registry::RegistryConfig,
    resources::HubHandle,
    rpc::RpcClient,
    supervisor::{self, Listener, SupervisorConfig, SupervisorHandle},
};

/// What [`spawn`] starts for a node.
#[derive(Debug)]
pub struct NodeActors {
    /// The zebrad supervisor.
    pub supervisor: SupervisorHandle,
    /// The latest RPC poll, `None` while zebrad is not running.
    pub stats: watch::Receiver<Option<NodeStats>>,
    /// The details behind `stats`, from the same polls.
    pub details: watch::Receiver<Option<NodeDetails>>,
    /// Zeal's RPC calls to the node are failing: from the first failure,
    /// until the tip answers again.
    pub rpc_error: watch::Receiver<Option<RpcProblem>>,
    /// The RPC client the monitor made for the current run, `None` while
    /// zebrad is not running: the node's other callers use its clones.
    pub rpc: watch::Receiver<Option<RpcClient>>,
    /// Every request Zeal sent to the node since this runtime started, over
    /// RPC and to its metrics page.
    pub requests: Arc<AtomicU64>,
    /// The latest read of zebrad's Prometheus metrics page, `None` while
    /// zebrad is not running or the page stopped answering.
    pub metrics: watch::Receiver<Option<MetricsSnapshot>>,
    /// The newest sample of the node's process tree from the hub, `None`
    /// while it has no run or on a platform that is not measured yet.
    pub resources: watch::Receiver<Option<NodeResources>>,
    /// The last sample of the node's newest run whose sample the hub
    /// withdrew ([`Registration::ended`](crate::resources::Registration::ended)).
    pub ended: watch::Receiver<Option<NodeResources>>,
}

/// Rolls back an interrupted configuration change of `spec`'s node, then
/// creates its folders and brings the managed keys of its `zebrad.toml` up
/// to date. What fails is logged.
pub fn prepare_files(paths: &Paths, spec: &NodeSpec) {
    let files = spec.paths(paths);
    match config::recover(&files) {
        Ok(Some(recovered)) => tracing::warn!(node = %spec.id, "{recovered}"),
        Ok(None) => {}
        Err(err) => tracing::error!(
            node = %spec.id,
            %err,
            "could not check for an interrupted configuration change"
        ),
    }
    // A broken zebrad.toml is not fatal: zebrad reports it, and the user can
    // fix it in the editor.
    if let Err(err) = files
        .ensure_dirs()
        .map_err(config::ConfigError::from)
        .and_then(|()| config::ensure(&files, &spec.managed_keys(paths)))
    {
        tracing::error!(node = %spec.id, %err, "could not update the managed keys in zebrad.toml");
    }
}

/// Starts the actors of the node whose spec `spec` follows, as `config` says:
/// its supervisor, which runs the zebrad in `config` from `spawner`'s thread,
/// checks `listeners` before every start and kills zebrad when a stop takes
/// longer than the node's stop grace, its RPC monitor and its metrics poller,
/// which count their requests on one counter for the node; and tracks the
/// node on `hub`, which reads the process tree of each of the supervisor's
/// runs. The node is registered on the hub before its supervisor exists, so
/// the supervisor asks the hub for each run's final reading. Fails only when
/// the supervisor cannot start.
///
/// The actors log in the node's span, so what they log goes to this node's
/// log, not only to the launcher's. Each of them, and the hub, builds that span
/// from `spec` when the node's id changed, so its lines name the node's id
/// as it is then: the first run renames the first node and keeps its runtime.
pub fn spawn(
    config: &RegistryConfig,
    hub: &HubHandle,
    spawner: &Spawner,
    spec: watch::Receiver<NodeSpec>,
    listeners: watch::Receiver<Vec<Listener>>,
) -> io::Result<NodeActors> {
    let current = spec.borrow().clone();
    // What is logged before this returns is about the node as it is now.
    let _entered = log_span::node_span(&current.id).entered();
    let log_span = LogSpan::Node(spec.clone());
    let node = current.paths(&config.paths);
    let zebrad = config.zebrad_for(&current.program)?;
    let command = ZebradCommand::new(zebrad, node.zebrad_config());
    let mut supervisor_config = SupervisorConfig::new(command);
    supervisor_config.stop_grace = Duration::from_secs(current.stop_grace_secs);
    supervisor_config.pidfile = Some(node.pidfile());
    supervisor_config.log_file = Some(RotatingLogConfig::new(node.zebrad_log()));
    supervisor_config.listeners = listeners;
    supervisor_config.log_span = log_span.clone();
    let registration = hub.register(spec);
    supervisor_config.final_readings = Some(registration.final_readings());
    supervisor_config.spawner = Some(spawner.clone());
    if let Some(customize) = &config.customize {
        customize(&current, &mut supervisor_config);
    }
    let supervisor = supervisor::spawn(supervisor_config)?;

    let requests = Arc::new(AtomicU64::new(0));
    let MonitorOutput {
        stats,
        details,
        rpc_error,
        rpc,
    } = Monitor::spawn_in(
        supervisor.watch_status(),
        MonitorConfig {
            requests: Arc::clone(&requests),
            ..MonitorConfig::new(node.rpc_cookie_file(), config.monitor_cadence)
        },
        log_span.clone(),
    );
    let metrics = MetricsPoller::spawn_in(
        supervisor.watch_status(),
        config.metrics_interval,
        log_span,
        Arc::clone(&requests),
    );
    let ended = registration.ended();
    let resources = registration.track(supervisor.watch_probe());
    Ok(NodeActors {
        supervisor,
        stats,
        details,
        rpc_error,
        rpc,
        requests,
        metrics,
        resources,
        ended,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        net::{Ipv4Addr, SocketAddr, TcpListener},
        sync::Arc,
    };

    use launcher_types::{LogLevel, Network, NodeId, Phase, Status};
    use tokio::sync::mpsc;
    use tracing::{
        Event, Subscriber,
        field::{Field, Visit},
        span,
    };
    use tracing_subscriber::{
        Layer,
        layer::{Context, SubscriberExt},
        registry::LookupSpan,
    };

    use super::*;
    use crate::{monitor::Cadence, resources};

    /// An event: its message and the node of the span it is in, if any.
    #[derive(Debug)]
    struct Seen {
        message: String,
        node: Option<String>,
    }

    /// Sends every event with the `node` field of its innermost span that has
    /// one, the way the app's log routing finds the node an event is about.
    struct NodeOfEvents(mpsc::UnboundedSender<Seen>);

    /// A span's `node` field.
    struct NodeField(String);

    #[derive(Default)]
    struct Fields {
        message: Option<String>,
        node: Option<String>,
    }

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.record_str(field, &format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            match field.name() {
                "message" => self.message = Some(value.to_string()),
                "node" => self.node = Some(value.to_string()),
                _ => {}
            }
        }
    }

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for NodeOfEvents {
        fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
            let mut fields = Fields::default();
            attrs.record(&mut fields);
            if let (Some(node), Some(span)) = (fields.node, ctx.span(id)) {
                span.extensions_mut().insert(NodeField(node));
            }
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            let node = ctx.event_scope(event).and_then(|mut scope| {
                scope.find_map(|span| span.extensions().get::<NodeField>().map(|n| n.0.clone()))
            });
            let _ = self.0.send(Seen {
                message: fields.message.unwrap_or_default(),
                node,
            });
        }
    }

    /// Waits until an event whose message contains each of `needles` was
    /// seen, and returns those events in the same order.
    async fn wait_for(events: &mut mpsc::UnboundedReceiver<Seen>, needles: &[&str]) -> Vec<Seen> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut found: Vec<Option<Seen>> = needles.iter().map(|_| None).collect();
        while found.iter().any(Option::is_none) {
            let seen = tokio::time::timeout_at(deadline, events.recv())
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| panic!("not all of {needles:?} were logged: {found:?}"));
            if let Some(i) = needles.iter().position(|n| seen.message.contains(n))
                && found[i].is_none()
            {
                found[i] = Some(seen);
            }
        }
        found.into_iter().flatten().collect()
    }

    /// A loopback address nothing listens on.
    fn closed_port() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        listener.local_addr().expect("addr")
    }

    /// With several nodes, a warning that is not in its node's span goes to
    /// every node's log, and none of these warnings names the node. The
    /// span names the node's id as it is when they log: the first run renames
    /// the first node and keeps its runtime (bugs-deferred row 22).
    #[tokio::test]
    async fn the_supervisor_and_its_log_writer_log_in_the_span_of_the_nodes_id_now() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path().join("app"));
        let mut config = RegistryConfig::new(paths, dir.path().join("no-zebrad"));
        // A pid file that is a directory cannot be read.
        let pidfile = dir.path().join("pid");
        fs::create_dir(&pidfile).expect("mkdir");
        // The second line cannot rotate over a non-empty directory.
        let log = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 1,
            keep: 1,
        };
        let blocker = dir.path().join("zebrad.log.1");
        fs::create_dir(&blocker).expect("mkdir");
        fs::write(blocker.join("inner"), b"x").expect("write inner");
        config.customize = Some(Arc::new(move |_, supervisor| {
            supervisor.pidfile = Some(pidfile.clone());
            supervisor.log_file = Some(log.clone());
        }));
        let spec = NodeSpec::first(Network::Mainnet);

        let (tx, mut events) = mpsc::unbounded_channel();
        let _default =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(NodeOfEvents(tx)));
        let (_listeners, listeners) = watch::channel(Vec::new());
        let hub = resources::spawn_hub(Arc::clone(&config.reader), config.resource_interval);
        let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("a spawner");
        let (spec_tx, spec_rx) = watch::channel(spec.clone());
        let actors = spawn(&config, &hub, &spawner, spec_rx, listeners).expect("spawn");
        spec_tx.send_replace(NodeSpec {
            id: NodeId::new("zebrad-testnet").expect("a valid id"),
            ..spec
        });
        let _ = actors.supervisor.start().await;
        actors.supervisor.note(LogLevel::Info, "test", "one");
        actors.supervisor.note(LogLevel::Info, "test", "two");

        for seen in wait_for(
            &mut events,
            &[
                "could not read the zebrad pid file",
                "could not rotate the zebrad log file",
            ],
        )
        .await
        {
            assert_eq!(seen.node.as_deref(), Some("zebrad-testnet"), "{seen:?}");
        }
    }

    /// The RPC monitor and the metrics poller log in the span they were
    /// started in, so a node's log only gets what is about that node.
    #[tokio::test]
    async fn the_monitor_and_the_metrics_poller_log_in_the_span_they_start_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut events) = mpsc::unbounded_channel();
        let _default =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(NodeOfEvents(tx)));
        let (_status, status) = watch::channel(Status {
            phase: Phase::Running,
            rpc_addr: Some(closed_port()),
            metrics_addr: Some(closed_port()),
            ..Status::default()
        });
        let interval = Duration::from_millis(10);
        let span = tracing::info_span!("node", node = "zebrad-mainnet");
        let _stats = span.in_scope(|| {
            Monitor::spawn_with(
                status.clone(),
                MonitorConfig::new(dir.path().join(".cookie"), Cadence::uniform(interval)),
            )
        });
        let _metrics = span.in_scope(|| MetricsPoller::spawn_with(status, interval));

        for seen in wait_for(
            &mut events,
            &["polling zebrad failed", "reading zebrad's metrics failed"],
        )
        .await
        {
            assert_eq!(seen.node.as_deref(), Some("zebrad-mainnet"), "{seen:?}");
        }
    }

    /// Given the node's spec, as [`spawn`] gives it, the RPC monitor and the
    /// metrics poller log in the span of the node's id as it is when they
    /// log: the first run renames the first node and keeps its runtime
    /// (bugs-deferred row 22).
    #[tokio::test]
    async fn the_monitor_and_the_metrics_poller_log_under_a_renamed_nodes_new_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut events) = mpsc::unbounded_channel();
        let _default =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(NodeOfEvents(tx)));
        let (_status, status) = watch::channel(Status {
            phase: Phase::Running,
            rpc_addr: Some(closed_port()),
            metrics_addr: Some(closed_port()),
            ..Status::default()
        });
        let first = NodeSpec::first(Network::Mainnet);
        let (spec_tx, spec) = watch::channel(first.clone());
        let interval = Duration::from_millis(10);
        let _stats = Monitor::spawn_in(
            status.clone(),
            MonitorConfig::new(dir.path().join(".cookie"), Cadence::uniform(interval)),
            LogSpan::Node(spec.clone()),
        );
        let _metrics =
            MetricsPoller::spawn_in(status, interval, LogSpan::Node(spec), Arc::default());
        let needles = ["polling zebrad failed", "reading zebrad's metrics failed"];
        for seen in wait_for(&mut events, &needles).await {
            assert_eq!(seen.node.as_deref(), Some("zebrad-mainnet"), "{seen:?}");
        }

        spec_tx.send_replace(NodeSpec {
            id: NodeId::new("zebrad-testnet").expect("a valid id"),
            ..first
        });
        // The runtime has one thread, and nothing ran since the last await:
        // every queued event is from before the rename.
        while events.try_recv().is_ok() {}
        for seen in wait_for(&mut events, &needles).await {
            assert_eq!(seen.node.as_deref(), Some("zebrad-testnet"), "{seen:?}");
        }
    }
}
