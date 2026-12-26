//! The node registry against the `fake-zebrad` binary: several nodes at once,
//! commands routed by id, adding and removing nodes, port conflicts, the
//! node list on disk, and the gates of a node's config apply.
//!
//! The nodes get ports that were free a moment before (bound and released),
//! so the tests run beside each other and beside a real zebrad; no port is
//! handed out twice. Every await is bounded by [`within`].

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_core::{
    apply, config, impls,
    monitor::Cadence,
    nodes::{NodeError, NodeLayout, NodeSpec, PeerCache},
    paths::Paths,
    peers::Samples,
    pidfile,
    policy::{RestartPolicy, RevivePolicy},
    process::{InheritNone, TreeProbe},
    recorder::{
        self, Latest, RecorderConfig, Sources,
        store::{self, ClosedRun, Counters, OpenRun, SeriesFiles, SeriesStore, Tier},
    },
    registry::{self, NodeHandle, RegistryConfig, RegistryHandle, StartError},
    resources,
    settings::{SettingsHandle, SettingsStore},
    stream::pump_logs,
    supervisor::{BeforeSpawn, Note, Refusal, StartOptions, SupervisorError},
    updates::EosStats,
};
use launcher_types::{
    ApplyError, ApplyErrorKind, ApplyOutcome, ExitClass, LogLevel, LogLine, MAX_NODES, Network,
    NodeDraft, NodeId, NodeKind, NodePort, NodeProgram, NodeUpdate, Phase, PortRole, Settings,
    ZebradChannel,
};
use tokio::sync::{mpsc, watch};
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

#[path = "support/helpers.rs"]
mod support;
use support::{LIMIT, Line, Lines, contains, fake_zebrad, free_ports, messages, within};

/// A zebrad node's four ports, free a moment ago.
fn zebrad_ports() -> Vec<NodePort> {
    let roles = [
        PortRole::P2p,
        PortRole::Rpc,
        PortRole::Metrics,
        PortRole::Health,
    ];
    let ports = roles.into_iter().zip(free_ports(roles.len()));
    ports.map(|(role, port)| NodePort { role, port }).collect()
}

struct Fixture {
    dir: tempfile::TempDir,
    paths: Paths,
    settings: SettingsHandle,
    registry: RegistryHandle,
}

/// The registry's configuration for fake-zebrad: a 50 ms heartbeat, fast
/// stops and restarts, fast polls, and no port counted as in use elsewhere
/// unless `in_use` says so.
fn config(paths: &Paths, in_use: fn(PortRole, u16) -> bool) -> RegistryConfig {
    config_with_modes(paths, in_use, |_| "ok")
}

/// [`config`], with the fake's mode for each node picked by `mode`.
fn config_with_modes(
    paths: &Paths,
    in_use: fn(PortRole, u16) -> bool,
    mode: fn(&NodeSpec) -> &'static str,
) -> RegistryConfig {
    configure_fake(
        RegistryConfig::new(paths.clone(), fake_zebrad()),
        in_use,
        mode,
    )
}

fn configure_fake(
    mut config: RegistryConfig,
    in_use: fn(PortRole, u16) -> bool,
    mode: fn(&NodeSpec) -> &'static str,
) -> RegistryConfig {
    config.customize = Some(Arc::new(move |spec, supervisor| {
        supervisor.command.env = vec![
            ("FAKE_ZEBRAD_MODE".into(), mode(spec).into()),
            ("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "50".into()),
            ("FAKE_ZEBRAD_IMPL".into(), spec.kind.slug().into()),
        ];
        supervisor.stop_grace = Duration::from_secs(3);
        supervisor.exit_drain = Duration::from_millis(500);
        supervisor.restart = RestartPolicy {
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(200),
            window: Duration::from_secs(60),
            max_crashes: 3,
        };
    }));
    config.monitor_cadence = Cadence::uniform(Duration::from_millis(200));
    config.metrics_interval = Duration::from_millis(200);
    config.port_in_use = Arc::new(move |role, port| in_use(role, port).then_some(Refusal::InUse));
    config
}

fn nothing_in_use(_: PortRole, _: u16) -> bool {
    false
}

/// A launcher in a temporary directory whose first node, on Mainnet, has
/// free ports; the first run is done unless `first_run` says otherwise.
async fn fixture_with(first_run_done: bool, in_use: fn(PortRole, u16) -> bool) -> Fixture {
    fixture_from(first_run_done, |paths| config(paths, in_use)).await
}

/// [`fixture_with`] for the registry `config` gives.
async fn fixture_from(
    first_run_done: bool,
    config: impl FnOnce(&Paths) -> RegistryConfig,
) -> Fixture {
    fixture_stored(first_run_done, Vec::new(), config).await
}

/// [`fixture_from`], with `stored` in `launcher.json` after the first node before the registry
/// starts: nodes an earlier run added.
async fn fixture_stored(
    first_run_done: bool,
    stored: Vec<NodeSpec>,
    config: impl FnOnce(&Paths) -> RegistryConfig,
) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    let first = NodeSpec {
        ports: zebrad_ports(),
        ..NodeSpec::first(Network::Mainnet)
    };
    within(settings.save_nodes(std::iter::once(first).chain(stored).collect()))
        .await
        .expect("the first node");
    within(settings.update(move |s| s.first_run_done = first_run_done))
        .await
        .expect("first run");
    let registry = registry::spawn(config(&paths), settings.clone()).expect("registry");
    Fixture {
        dir,
        paths,
        settings,
        registry,
    }
}

async fn fixture() -> Fixture {
    fixture_with(true, nothing_in_use).await
}

fn draft(network: Network, name: &str) -> NodeDraft {
    NodeDraft {
        kind: NodeKind::Zebrad,
        network,
        name: name.into(),
        id: None,
        ports: Some(zebrad_ports()),
        data_dir: None,
        program: NodeProgram::Bundled,
        autostart: true,
        prune: false,
    }
}

fn id(text: &str) -> NodeId {
    NodeId::new(text).expect("a valid id")
}

fn done() -> Settings {
    Settings {
        first_run_done: true,
        ..Settings::default()
    }
}

/// Waits until `node`'s status satisfies `predicate`.
async fn wait_for(
    registry: &RegistryHandle,
    node: &NodeId,
    what: &str,
    predicate: impl FnMut(&launcher_types::Status) -> bool,
) -> launcher_types::Status {
    let handle = registry.node(node).expect("the node exists");
    support::wait_status(&handle.supervisor, LIMIT, what, predicate).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_bundled_channel_resolves_and_starts_its_own_zebrad() {
    let others = [
        (ZebradChannel::Beta, Network::Testnet, "Zebra Beta"),
        (ZebradChannel::Nightly, Network::Mainnet, "Zebra Nightly"),
    ];
    // A channel the pins make unavailable (Beta or Nightly, while its pin is not newer than
    // stable) is not offered to a new node, but a node added while it was offered still runs it:
    // such a node is stored before the registry starts.
    let stored_id = |channel: ZebradChannel| id(&format!("zebrad-{}", channel.as_str()));
    let stored = others
        .iter()
        .filter(|(channel, ..)| !channel.is_available())
        .map(|&(channel, network, name)| NodeSpec {
            id: stored_id(channel),
            name: name.into(),
            program: NodeProgram::from_channel(channel),
            ports: zebrad_ports(),
            layout: NodeLayout::Folder,
            ..NodeSpec::first(network)
        })
        .collect();
    let fx = fixture_stored(true, stored, |paths| {
        let source = fake_zebrad();
        let file_name = source
            .file_name()
            .expect("fake-zebrad file name")
            .to_owned();
        let binaries: Vec<_> = ZebradChannel::ALL
            .into_iter()
            .map(|channel| {
                let dir = paths.config_dir().join("bundled").join(channel.as_str());
                fs::create_dir_all(&dir).expect("channel directory");
                let binary = dir.join(&file_name);
                fs::copy(&source, &binary).expect("copy fake-zebrad");
                (channel, binary)
            })
            .collect();
        let config = RegistryConfig::with_resolver(paths.clone(), move |spec| {
            registry::resolve_program(spec, |channel| {
                binaries
                    .iter()
                    .find(|(candidate, _)| *candidate == channel)
                    .map(|(_, binary)| binary.clone())
                    .expect("every channel has a fake-zebrad")
            })
        });
        let mut config = configure_fake(config, nothing_in_use, |_| "ok");
        let fast = config.customize.take().expect("fake-zebrad customization");
        config.customize = Some(Arc::new(move |spec, supervisor| {
            fast(spec, supervisor);
            let channel = spec.program.channel().expect("a bundled channel");
            let version = format!("{}+{}", channel.version(), channel.as_str());
            supervisor
                .command
                .env
                .push(("FAKE_ZEBRAD_VERSION".into(), version.into()));
        }));
        config
    })
    .await;

    let first = fx.registry.first().expect("the stable node");
    let mut nodes = vec![(ZebradChannel::Stable, first)];
    for (channel, network, name) in others {
        let requested = NodeDraft {
            program: NodeProgram::from_channel(channel),
            ..draft(network, name)
        };
        let added = within(fx.registry.add(requested)).await;
        let node = if channel.is_available() {
            let info = added.expect("add channel node");
            fx.registry.node(&info.id).expect("channel node handle")
        } else {
            assert_eq!(added, Err(NodeError::ProgramUnavailable(channel)));
            fx.registry
                .node(&stored_id(channel))
                .expect("the stored channel node")
        };
        nodes.push((channel, node));
    }

    for (channel, node) in nodes {
        within(node.start(&done(), StartOptions::default()))
            .await
            .expect("start channel node");
        let mut stats = node.stats.clone();
        let stats = within(stats.wait_for(Option::is_some))
            .await
            .expect("channel stats")
            .clone()
            .expect("channel stats");
        let reported = format!("{}+{}", channel.version(), channel.as_str());
        assert_eq!(stats.zebrad_version, reported);
        assert!(channel.version_matches(&stats.zebrad_version));
        assert_eq!(node.spec().program, NodeProgram::from_channel(channel));
        // The pid file names the binary that runs: the channel's own.
        let pid_file = fs::read_to_string(node.paths.pidfile()).expect("the pid file");
        let binary = fx.paths.config_dir().join("bundled").join(channel.as_str());
        assert!(
            pid_file.contains(&binary.display().to_string()),
            "{pid_file}"
        );
    }
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_nodes_run_side_by_side_on_their_own_ports_folders_and_cookies() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("the first node");
    let testnet = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add a Testnet node");
    assert_eq!(testnet.id.as_str(), "zebrad-testnet");
    assert_eq!(fx.registry.infos().len(), 2);
    let second = fx.registry.node(&testnet.id).expect("lookup by id");

    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("start the first node");
    within(second.start(&done(), StartOptions::default()))
        .await
        .expect("start the second node");
    let a = wait_for(&fx.registry, &first.id, "the first node's RPC", |s| {
        s.rpc_addr.is_some() && s.metrics_addr.is_some()
    })
    .await;
    let b = wait_for(&fx.registry, &second.id, "the second node's RPC", |s| {
        s.rpc_addr.is_some() && s.metrics_addr.is_some()
    })
    .await;
    // Each zebrad listens on its own node's ports.
    let port = |spec: &NodeSpec, role| spec.port(role).expect("a port");
    assert_eq!(
        a.rpc_addr.unwrap().port(),
        port(&first.spec(), PortRole::Rpc)
    );
    assert_eq!(
        b.rpc_addr.unwrap().port(),
        port(&second.spec(), PortRole::Rpc)
    );
    assert_eq!(
        b.metrics_addr.unwrap().port(),
        port(&second.spec(), PortRole::Metrics)
    );
    assert_eq!(
        b.health_addr.map(|addr| addr.port()),
        Some(port(&second.spec(), PortRole::Health))
    );
    assert_ne!(a.pid, b.pid);

    // Each has its own files: zebrad.toml, cookie, state folder.
    let folder = fx.paths.nodes_dir().join("zebrad-testnet");
    assert_eq!(second.paths.zebrad_config(), folder.join("zebrad.toml"));
    let toml = fs::read_to_string(second.paths.zebrad_config()).expect("its zebrad.toml");
    for needle in [
        "network = \"Testnet\"".to_string(),
        format!(
            "listen_addr = \"127.0.0.1:{}\"",
            port(&second.spec(), PortRole::Rpc)
        ),
        format!(
            "listen_addr = \"[::]:{}\"",
            port(&second.spec(), PortRole::P2p)
        ),
        format!(
            "endpoint_addr = \"127.0.0.1:{}\"",
            port(&second.spec(), PortRole::Metrics)
        ),
    ] {
        assert!(toml.contains(&needle), "{needle} missing from:\n{toml}");
    }
    assert!(
        toml.contains(&*folder.join("rpc").to_string_lossy()),
        "{toml}"
    );
    assert!(
        toml.contains(&*folder.join("state").to_string_lossy()),
        "{toml}"
    );
    // And a peer cache of its own: zebrad keeps it in <folder>/network/testnet.peers.
    assert_eq!(
        launcher_core::config::read_peer_cache(&second.paths).expect("readable"),
        launcher_core::config::PeerCacheKey::Custom(folder.to_string_lossy().into_owned())
    );
    assert_eq!(
        first.paths,
        fx.paths.launcher_node(),
        "the first node keeps its files"
    );
    let cookie_a = fs::read_to_string(first.paths.rpc_cookie_file()).expect("first cookie");
    let cookie_b = fs::read_to_string(second.paths.rpc_cookie_file()).expect("second cookie");
    assert_ne!(cookie_a, cookie_b, "two cookies");

    // Each node's monitor reads its own zebrad.
    let mut stats_a = first.stats.clone();
    let mut stats_b = second.stats.clone();
    within(stats_a.wait_for(Option::is_some))
        .await
        .expect("first stats");
    within(stats_b.wait_for(Option::is_some))
        .await
        .expect("second stats");

    // Commands reach the node they name: stopping one leaves the other.
    let lookup = fx.registry.node(&first.id).expect("lookup");
    within(lookup.supervisor.stop())
        .await
        .expect("stop the first");
    assert_eq!(first.supervisor.status().phase, Phase::Stopped);
    assert_eq!(second.supervisor.status().phase, Phase::Running);
    let history_a = within(first.supervisor.history_since(0))
        .await
        .expect("history");
    let history_b = within(second.supervisor.history_since(0))
        .await
        .expect("history");
    let started = |pid: Option<u32>| format!("zebrad started (pid {})", pid.expect("a pid"));
    assert!(
        contains(&history_a, &started(a.pid)),
        "{:#?}",
        messages(&history_a)
    );
    assert!(!contains(&history_a, &started(b.pid)), "a log of its own");
    assert!(contains(&history_b, &started(b.pid)));
    assert!(matches!(
        fx.registry.node(&id("zebrad-nowhere")),
        Err(NodeError::NotFound(_))
    ));

    within(fx.registry.shutdown()).await;
    assert_eq!(second.supervisor.status().phase, Phase::Stopped);
    drop(fx.dir);
}

/// Every node's zebrad is spawned by the registry's one spawner thread, the thread each
/// node's parent-death signal follows on Linux. It lives as long as the registry: a node
/// removed takes nothing of it, and the next run of another node is spawned there too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_registrys_nodes_spawn_through_one_thread() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("the first node");
    let testnet = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add a Testnet node");
    let second = fx.registry.node(&testnet.id).expect("lookup by id");
    assert_eq!(fx.registry.spawner().spawned(), 0, "no node runs yet");

    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("start the first node");
    within(second.start(&done(), StartOptions::default()))
        .await
        .expect("start the second node");
    assert_eq!(
        fx.registry.spawner().spawned(),
        2,
        "both zebrads came from the registry's thread"
    );

    assert_eq!(within(fx.registry.remove(&second.id, false)).await, Ok(0));
    within(first.restart(&done())).await.expect("restart");
    assert_eq!(first.supervisor.status().phase, Phase::Running);
    assert_eq!(fx.registry.spawner().spawned(), 3);

    within(fx.registry.shutdown()).await;
}

/// Bugs-deferred row 1: a start waited, with no time limit, for zebrad's `Starting zebrad`
/// line, holding the node's start permit, so a zebrad that logs no INFO line and whose RPC
/// does not answer yet held the start IPC and the permit for good. The start now returns
/// after its wait with the node still Starting, and the permit is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_whose_rpc_never_answers_returns_and_frees_the_permit() {
    let fx = fixture_from(true, |paths| {
        let mut config = config_with_modes(paths, nothing_in_use, |_| "filter-warn");
        let fake = config.customize.take().expect("the fake's settings");
        config.customize = Some(Arc::new(move |spec, supervisor| {
            fake(spec, supervisor);
            // The fake opens its RPC endpoint only after this delay.
            supervisor
                .command
                .env
                .push(("FAKE_ZEBRAD_STARTUP_DELAY_MS".into(), "600000".into()));
            supervisor.start_reply_wait = Duration::from_secs(1);
        }));
        config
    })
    .await;
    let node = fx.registry.first().expect("the first node");
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("the start returns");
    assert_eq!(node.supervisor.status().phase, Phase::Starting);
    assert!(!node.gates.start_in_flight(), "the start permit is free");
    within(fx.registry.shutdown()).await;
}

/// S04 review: a stop sent while a start waits for zebrad's RPC ends that start at once, and
/// not as a failure: the stop is the last command, and the status shows it. Before, the start
/// waited out the whole stop (here zebrad ignores it until the 3 s grace ends in a kill), then
/// failed as "zebrad exited while starting (Clean)", which the UI showed as an error.
// Unix: a stop on Windows ends zebrad's job at once, so no node ignores it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_during_a_start_ends_the_start_without_an_error() {
    let fx = fixture_from(true, |paths| {
        let mut config = config_with_modes(paths, nothing_in_use, |_| "hang-on-signal");
        let fake = config.customize.take().expect("the fake's settings");
        config.customize = Some(Arc::new(move |spec, supervisor| {
            fake(spec, supervisor);
            // The fake opens its RPC endpoint only after this delay.
            supervisor
                .command
                .env
                .push(("FAKE_ZEBRAD_STARTUP_DELAY_MS".into(), "600000".into()));
        }));
        config
    })
    .await;
    let node = fx.registry.first().expect("the first node");
    let mut logs = within(node.supervisor.subscribe())
        .await
        .expect("the supervisor runs");
    let start = tokio::spawn({
        let node = node.clone();
        async move { node.start(&done(), StartOptions::default()).await }
    });
    // The stop waits for the fake's first line, as its signal handlers are up before it: a
    // SIGTERM sent sooner ends it at once, and the stop could then end before the start's return
    // is seen here.
    while within(logs.live.recv()).await.expect("a live line").stream
        == launcher_types::LogStream::Launcher
    {}
    assert_eq!(node.supervisor.status().phase, Phase::Starting);
    let stop = tokio::spawn({
        let node = node.clone();
        async move { node.supervisor.stop().await }
    });

    let started = within(start).await.expect("the start task");
    assert!(started.is_ok(), "{started:?}");
    assert_eq!(
        node.supervisor.status().phase,
        Phase::Stopping,
        "the start returned before the stop ended"
    );
    assert!(!node.gates.start_in_flight(), "the start permit is free");
    within(stop)
        .await
        .expect("the stop task")
        .expect("the stop");
    within(fx.registry.shutdown()).await;
}

/// Each node's process tree is sampled on its own, by the registry's one hub:
/// the second node's fake zebrad holds 128 MiB, which shows in its samples
/// only, and each node's samples name its own zebrad. A node that stops has no
/// sample while the other's go on. On the platforms with resource readers.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_node_samples_its_own_process_tree() {
    let fx = fixture_from(true, |paths| {
        let mut config = config(paths, nothing_in_use);
        let fake = config.customize.take().expect("the fake's settings");
        config.customize = Some(Arc::new(move |spec, supervisor| {
            fake(spec, supervisor);
            if spec.network == Network::Testnet {
                supervisor
                    .command
                    .env
                    .push(("FAKE_ZEBRAD_ALLOC_MB".into(), "128".into()));
            }
        }));
        config.resource_interval = Duration::from_millis(200);
        config
    })
    .await;
    let first = fx.registry.first().expect("the first node");
    let testnet = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add a Testnet node");
    let second = fx.registry.node(&testnet.id).expect("lookup by id");
    assert_eq!(*first.resources.borrow(), None, "no run, no sample");

    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("start the first node");
    within(second.start(&done(), StartOptions::default()))
        .await
        .expect("start the second node");
    let pid_a = first.supervisor.status().pid.expect("the first node's pid");
    let pid_b = second
        .supervisor
        .status()
        .pid
        .expect("the second node's pid");

    let mut samples_b = second.resources.clone();
    let big = within(samples_b.wait_for(|sample| {
        sample
            .as_ref()
            .is_some_and(|sample| sample.memory_bytes >= 100 << 20)
    }))
    .await
    .expect("the hub runs while it tracks the node")
    .clone()
    .expect("a sample");
    assert_eq!(big.members[0].pid, pid_b, "{big:?}");
    let mut samples_a = first.resources.clone();
    let small = within(samples_a.wait_for(Option::is_some))
        .await
        .expect("the hub runs while it tracks the node")
        .clone()
        .expect("a sample");
    assert_eq!(small.members[0].pid, pid_a, "{small:?}");
    // On Windows a console host may share zebrad's job (tests/resources.rs).
    let processes = small
        .members
        .iter()
        .filter(|member| !member.name.eq_ignore_ascii_case("conhost.exe"))
        .count();
    assert_eq!(processes, 1, "{small:?}");
    assert!(
        small.memory_bytes < 100 << 20,
        "the other node's memory is not in this one's: {small:?}"
    );

    // Stopping the first node ends its samples; the second's go on.
    within(first.supervisor.stop())
        .await
        .expect("stop the first");
    within(samples_a.wait_for(Option::is_none))
        .await
        .expect("the hub runs while it tracks the node");
    let seen = samples_b
        .borrow_and_update()
        .as_ref()
        .expect("a sample")
        .run_secs;
    let later = within(
        samples_b.wait_for(|sample| sample.as_ref().is_some_and(|sample| sample.run_secs > seen)),
    )
    .await
    .expect("the hub runs while it tracks the node")
    .clone()
    .expect("a sample");
    assert_eq!(later.members[0].pid, pid_b);

    within(fx.registry.shutdown()).await;
    drop(fx.dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adding_refuses_a_draft_that_breaks_a_rule_and_leaves_nothing_behind() {
    fn held(_: PortRole, port: u16) -> bool {
        port == 1
    }
    let fx = fixture_with(true, held).await;
    let first = fx.registry.first().expect("first").spec();
    let before = fs::read(fx.paths.settings_file()).expect("launcher.json");
    let refused = async |draft: NodeDraft| {
        within(fx.registry.add(draft))
            .await
            .expect_err("the draft is refused")
    };

    assert_eq!(
        refused(NodeDraft {
            kind: NodeKind::Zakura,
            ..draft(Network::Mainnet, "Zakura")
        })
        .await,
        NodeError::NotBundled(NodeKind::Zakura)
    );
    assert_eq!(
        refused(draft(Network::Testnet, &first.name)).await,
        NodeError::NameTaken(first.name.clone())
    );
    assert_eq!(
        refused(NodeDraft {
            id: Some(first.id.clone()),
            ..draft(Network::Mainnet, "Again")
        })
        .await,
        NodeError::IdTaken(first.id.clone())
    );
    // A port of the first node's, and a port another program holds.
    let mut ports = zebrad_ports();
    ports[1].port = first.port(PortRole::Rpc).unwrap();
    assert!(matches!(
        refused(NodeDraft {
            ports: Some(ports.clone()),
            ..draft(Network::Testnet, "Zebra · Testnet")
        })
        .await,
        NodeError::PortTaken { role: PortRole::Rpc, holder, .. } if holder == first.name
    ));
    ports[1].port = 1;
    assert_eq!(
        refused(NodeDraft {
            ports: Some(ports),
            ..draft(Network::Testnet, "Zebra · Testnet")
        })
        .await,
        NodeError::PortInUse {
            role: PortRole::Rpc,
            port: 1
        }
    );
    // The first node's data folder.
    assert!(matches!(
        refused(NodeDraft {
            data_dir: Some(fx.paths.data_dir().display().to_string()),
            ..draft(Network::Testnet, "Zebra · Testnet")
        })
        .await,
        NodeError::DataDirTaken { .. }
    ));
    // Nothing was written for any of them.
    assert!(!fx.paths.nodes_dir().exists());
    assert_eq!(
        fs::read(fx.paths.settings_file()).expect("launcher.json"),
        before
    );

    // Up to eight nodes; the ninth is refused.
    for n in 2..=MAX_NODES {
        within(
            fx.registry
                .add(draft(Network::Testnet, &format!("Node {n}"))),
        )
        .await
        .unwrap_or_else(|err| panic!("node {n}: {err}"));
    }
    assert_eq!(fx.registry.infos().len(), MAX_NODES);
    assert_eq!(
        refused(draft(Network::Testnet, "One more")).await,
        NodeError::TooMany
    );
    let ids: Vec<String> = fx
        .registry
        .infos()
        .into_iter()
        .map(|info| info.id.to_string())
        .collect();
    assert_eq!(ids[1], "zebrad-testnet");
    assert_eq!(ids[2], "zebrad-testnet-2");
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_whose_list_cannot_be_saved_leaves_the_list_as_it_was() {
    let fx = fixture().await;
    let settings_file = fx.paths.settings_file();
    fs::remove_file(&settings_file).expect("remove launcher.json");
    fs::create_dir_all(settings_file.join("in-the-way")).expect("a folder in its place");
    let err = within(fx.registry.add(draft(Network::Testnet, "Unsaved")))
        .await
        .expect_err("the list cannot be saved");
    assert!(matches!(err, NodeError::Failed(_)), "{err}");
    assert_eq!(fx.registry.infos().len(), 1);
    assert!(
        !fx.paths
            .node_folder(&id("zebrad-testnet"))
            .data_dir()
            .exists()
    );
    fs::remove_dir_all(&settings_file).expect("out of the way");
    let added = within(fx.registry.add(draft(Network::Testnet, "Stable")))
        .await
        .expect("add");
    assert_eq!(added.id.as_str(), "zebrad-testnet");
    within(fx.registry.shutdown()).await;
}

/// `zeal-headless`'s add on SIGHUP: a config file's node whose folder holds the chain it kept
/// keeps it, also when the add fails; the ports it lacks are given, and its id is not given twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_nodes_add_keeps_its_folder_and_gives_the_ports_it_lacks() {
    let fx = fixture().await;
    let kept = id("kept");
    let p2p = NodePort {
        role: PortRole::P2p,
        port: free_ports(1)[0],
    };
    let spec = NodeSpec {
        id: kept.clone(),
        name: "kept".into(),
        ports: vec![p2p],
        layout: NodeLayout::Folder,
        from_file: true,
        ..NodeSpec::first(Network::Testnet)
    };
    let chain = fx.paths.node_folder(&kept).data_dir().join("state/chain");
    fs::create_dir_all(chain.parent().expect("a parent")).expect("a state folder");
    fs::write(&chain, "blocks").expect("a chain");

    let settings_file = fx.paths.settings_file();
    fs::remove_file(&settings_file).expect("remove launcher.json");
    fs::create_dir_all(settings_file.join("in-the-way")).expect("a folder in its place");
    let err = within(fx.registry.add_spec(spec.clone()))
        .await
        .expect_err("the list cannot be saved");
    assert!(matches!(err, NodeError::Failed(_)), "{err}");
    assert!(chain.exists(), "a failed add leaves the kept chain");
    fs::remove_dir_all(&settings_file).expect("out of the way");

    within(fx.registry.add_spec(spec.clone()))
        .await
        .expect("added");
    assert!(chain.exists());
    let saved = fx.settings.nodes();
    let saved = saved.iter().find(|node| node.id == kept).expect("saved");
    assert!(saved.from_file && saved.ports.contains(&p2p), "{saved:?}");
    assert_eq!(saved.ports.len(), 4, "{saved:?}");
    let err = within(fx.registry.add_spec(spec))
        .await
        .expect_err("the id is taken");
    assert!(err.to_string().contains("kept"), "{err}");
    within(fx.registry.shutdown()).await;
}

// Linux only: macOS refuses to create a folder whose name is not UTF-8
// (EILSEQ), so there a zebrad.toml can never fail this way.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_whose_zebrad_toml_cannot_be_written_leaves_no_folder_behind() {
    use std::os::unix::ffi::OsStrExt;

    // zebrad.toml holds its paths as text, so under a launcher folder whose
    // name is not UTF-8 it cannot be written, after the node's folder is made.
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path().join(std::ffi::OsStr::from_bytes(b"zeal-\xff")));
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    within(settings.save_nodes(vec![NodeSpec {
        ports: zebrad_ports(),
        ..NodeSpec::first(Network::Mainnet)
    }]))
    .await
    .expect("the first node");
    let registry =
        registry::spawn(config(&paths, nothing_in_use), settings.clone()).expect("registry");
    let testnet = draft(Network::Testnet, "Testnet");
    let err = within(registry.add(testnet.clone()))
        .await
        .expect_err("zebrad.toml cannot be written");
    assert!(
        err.to_string()
            .contains("could not create the node's files"),
        "{err}"
    );
    assert_eq!(settings.nodes().len(), 1);
    assert!(
        !paths.node_folder(&id("zebrad-testnet")).data_dir().exists(),
        "its folder is gone again"
    );
    let planned =
        launcher_core::nodes::plan_new_node(&testnet, &settings.nodes(), &paths, &nothing_in_use)
            .expect("plan");
    assert_eq!(planned.id.as_str(), "zebrad-testnet", "so its id is free");
    within(registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_node_can_keep_its_chain_in_a_folder_of_the_users_choosing() {
    let fx = fixture().await;
    let big = fx.dir.path().join("big-disk");
    let added = within(fx.registry.add(NodeDraft {
        data_dir: Some(big.display().to_string()),
        ..draft(Network::Testnet, "Zebra · Testnet")
    }))
    .await
    .expect("add");
    assert_eq!(added.data_dir, big.display().to_string());
    let node = fx.registry.node(&added.id).expect("lookup");
    assert_eq!(node.state_dir(), big.join("state"));
    assert!(big.is_dir(), "the folder is created");
    let toml = fs::read_to_string(node.paths.zebrad_config()).expect("zebrad.toml");
    assert!(
        toml.contains(&*big.join("state").to_string_lossy()),
        "{toml}"
    );

    // A folder Zeal cannot write to is refused, and nothing is added.
    let file = fx.dir.path().join("a-file");
    fs::write(&file, b"").expect("a file");
    let err = within(fx.registry.add(NodeDraft {
        data_dir: Some(file.join("inside").display().to_string()),
        ..draft(Network::Testnet, "Elsewhere")
    }))
    .await
    .expect_err("not a folder");
    assert!(err.to_string().contains("as the data folder"), "{err}");
    assert_eq!(fx.registry.infos().len(), 2);

    // The node's own folder, chosen by hand, is its default.
    let own = fx.paths.nodes_dir().join("zebrad-testnet-2");
    let added = within(fx.registry.add(NodeDraft {
        data_dir: Some(own.display().to_string()),
        ..draft(Network::Testnet, "Own")
    }))
    .await
    .expect("add");
    assert_eq!(added.id.as_str(), "zebrad-testnet-2");
    assert_eq!(fx.settings.nodes()[2].data_dir, None);
    within(fx.registry.shutdown()).await;
}

/// A folder whose write probe blocks until [`HungFolder::release`], as a dead network
/// mount does: the probe file Zeal writes there is a FIFO, whose opening for writing waits
/// for a reader. Released on drop too, so a failed test does not leave a blocked thread.
#[cfg(unix)]
struct HungFolder {
    dir: std::path::PathBuf,
    probe: std::path::PathBuf,
    released: bool,
}

#[cfg(unix)]
impl HungFolder {
    fn new(dir: std::path::PathBuf) -> Self {
        fs::create_dir_all(&dir).expect("the folder");
        let probe = dir.join(format!(".zeal-probe-{}", std::process::id()));
        nix::unistd::mkfifo(&probe, nix::sys::stat::Mode::S_IRWXU).expect("a FIFO");
        Self {
            dir,
            probe,
            released: false,
        }
    }

    /// Lets the probe write through: a reader takes what it writes.
    fn release(&mut self) {
        if !self.released {
            self.released = true;
            let probe = self.probe.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                if let Ok(mut fifo) = fs::File::open(probe) {
                    let _ = fifo.read_to_end(&mut Vec::new());
                }
            });
        }
    }
}

#[cfg(unix)]
impl Drop for HungFolder {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_folder_that_hangs_holds_up_only_the_add_that_chose_it() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    let soon = Duration::from_secs(3);
    let mut hung = HungFolder::new(fx.dir.path().join("hung-mount"));
    let registry = fx.registry.clone();
    let chosen = hung.dir.display().to_string();
    let add = tokio::spawn(async move {
        registry
            .add(NodeDraft {
                data_dir: Some(chosen),
                ..draft(Network::Testnet, "Hung")
            })
            .await
    });
    // The add is waiting on the folder.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!add.is_finished());

    // Every other change goes on, and the node being added keeps its name.
    let renamed = support::within_limit(
        soon,
        "a rename",
        fx.registry.update(
            &first.id,
            NodeUpdate {
                name: Some("Main".into()),
                ..NodeUpdate::default()
            },
        ),
    )
    .await
    .expect("a rename");
    assert_eq!(renamed.name, "Main");
    let err = support::within_limit(
        soon,
        "a second add",
        fx.registry.add(draft(Network::Testnet, "hung")),
    )
    .await
    .expect_err("the name is the one being added's");
    assert_eq!(err, NodeError::NameTaken("hung".into()));

    // Once the folder answers, the node is added.
    hung.release();
    let added = within(add).await.expect("the add task").expect("added");
    assert_eq!(added.name, "Hung");
    assert_eq!(added.data_dir, hung.dir.display().to_string());
    assert_eq!(fx.registry.infos().len(), 2);
    assert_eq!(fx.settings.nodes().len(), 2);

    // At quit, an add waiting on its folder does not hold up the shutdown.
    let mut hung = HungFolder::new(fx.dir.path().join("hung-again"));
    let registry = fx.registry.clone();
    let chosen = hung.dir.display().to_string();
    let add = tokio::spawn(async move {
        registry
            .add(NodeDraft {
                data_dir: Some(chosen),
                ..draft(Network::Testnet, "Hung again")
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    support::within_limit(soon, "the shutdown", fx.registry.shutdown()).await;
    hung.release();
    assert_eq!(
        within(add).await.expect("the add task"),
        Err(NodeError::Closed)
    );
    assert_eq!(fx.settings.nodes().len(), 2, "nothing more was saved");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_folder_reached_through_a_link_is_the_folder_it_leads_to() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    // `zcash` leads to `big`, as a folder picker hands back the path the user went
    // through.
    let big = fx.dir.path().join("big");
    let zcash = fx.dir.path().join("zcash");
    fs::create_dir_all(&big).expect("big");
    std::os::unix::fs::symlink(&big, &zcash).expect("a link");
    let b = within(fx.registry.add(NodeDraft {
        data_dir: Some(big.join("zebra-b").display().to_string()),
        ..draft(Network::Testnet, "B")
    }))
    .await
    .expect("B on the big disk");
    let refused = |dir: std::path::PathBuf, name: &'static str| {
        let registry = fx.registry.clone();
        async move {
            within(registry.add(NodeDraft {
                data_dir: Some(dir.display().to_string()),
                ..draft(Network::Mainnet, name)
            }))
            .await
            .expect_err("the folder is another node's")
        }
    };
    // B's folder through the link, and a folder in B's chain state.
    let err = refused(zcash.join("zebra-b"), "A").await;
    assert!(
        matches!(&err, NodeError::DataDirTaken { holder, .. } if holder == "B"),
        "{err}"
    );
    let err = refused(zcash.join("zebra-b").join("state").join("state"), "A").await;
    assert!(
        matches!(&err, NodeError::DataDirTaken { holder, .. } if holder == "B"),
        "{err}"
    );
    // The first node's folder, the launcher's data folder, through a link.
    let launcher = fx.dir.path().join("launcher-link");
    std::os::unix::fs::symlink(fx.dir.path(), &launcher).expect("a link");
    let err = refused(launcher.join("data"), "A").await;
    assert!(
        matches!(&err, NodeError::DataDirTaken { holder, .. } if holder == &first.info().name),
        "{err}"
    );
    // Moving the first node there is refused as well.
    let err = within(
        fx.registry
            .choose_data_dir(&first.id, &zcash.join("zebra-b").display().to_string()),
    )
    .await
    .expect_err("B's folder");
    assert!(
        matches!(&err, NodeError::DataDirTaken { holder, .. } if holder == "B"),
        "{err}"
    );
    assert_eq!(first.data_dir(), fx.paths.data_dir());
    assert_eq!(fx.registry.infos().len(), 2);
    // A folder of its own through the link is fine.
    let a = within(fx.registry.add(NodeDraft {
        data_dir: Some(zcash.join("zebra-a").display().to_string()),
        ..draft(Network::Mainnet, "A")
    }))
    .await
    .expect("A beside B");
    assert_ne!(a.data_dir, b.data_dir);
    within(fx.registry.shutdown()).await;
}

/// Makes every read of a folder under a `dropped-mount` folder, with links resolved, block
/// while set, as a network mount that dropped does. Cleared on drop, so the blocked threads
/// end with the test.
struct DroppedMount(Arc<AtomicBool>);

impl DroppedMount {
    /// The registry's configuration for fake-zebrad, resolving folders through `self` and
    /// giving up on one after 300 ms.
    fn config(&self, paths: &Paths) -> RegistryConfig {
        let dropped = self.0.clone();
        let mut config = config(paths, nothing_in_use);
        config.resolve_links = Arc::new(move |path| {
            if path.iter().any(|part| part == "dropped-mount") {
                while dropped.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            launcher_core::firstrun::resolve(path)
        });
        config.folder_read_limit = Duration::from_millis(300);
        config
    }
}

impl Drop for DroppedMount {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_nodes_folder_on_a_dropped_mount_holds_up_a_folder_choice_only_for_a_moment() {
    let mount = DroppedMount(Arc::new(AtomicBool::new(false)));
    let fx = fixture_from(true, |paths| mount.config(paths)).await;
    let first = fx.registry.first().expect("first");
    let soon = Duration::from_secs(3);
    let b_dir = fx.dir.path().join("dropped-mount").join("zebra-b");
    within(fx.registry.add(NodeDraft {
        data_dir: Some(b_dir.display().to_string()),
        ..draft(Network::Testnet, "B")
    }))
    .await
    .expect("B on the mount while it answers");
    mount.0.store(true, Ordering::SeqCst);
    let healthy = fx.dir.path().join("healthy");
    let b_named = b_dir.display().to_string();
    let names_b = |err: &NodeError| matches!(err, NodeError::Failed(why) if why.contains(&b_named));

    // Moving the first node to a healthy folder is refused, naming B's folder...
    let err = support::within_limit(
        soon,
        "a data folder choice",
        fx.registry
            .choose_data_dir(&first.id, &healthy.join("first").display().to_string()),
    )
    .await
    .expect_err("B's folder does not answer");
    assert!(names_b(&err), "{err}");
    assert_eq!(first.data_dir(), fx.paths.data_dir());
    // ...and the first node's permits are free again.
    support::within_limit(soon, "a reset", fx.registry.reset_config(&first.id))
        .await
        .expect("the node's data and config permits are free");

    // An add on a healthy folder is refused the same way, and frees its name.
    let err = support::within_limit(
        soon,
        "an add",
        fx.registry.add(NodeDraft {
            data_dir: Some(healthy.join("c").display().to_string()),
            ..draft(Network::Mainnet, "C")
        }),
    )
    .await
    .expect_err("B's folder does not answer");
    assert!(names_b(&err), "{err}");
    support::within_limit(
        soon,
        "an add in the default folder",
        fx.registry.add(draft(Network::Mainnet, "C")),
    )
    .await
    .expect("the name is free again");
    assert_eq!(fx.registry.infos().len(), 3);

    drop(mount);
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_data_folders_follow_the_nodes() {
    let fx = fixture().await;
    let mut dirs = fx.registry.watch_data_dirs();
    let first = fx.registry.infos()[0].clone();
    let listed = |dirs: &[resources::DataDir]| -> Vec<(String, String)> {
        dirs.iter()
            .map(|dir| (dir.node.to_string(), dir.path.display().to_string()))
            .collect()
    };
    // The folder a node's chain database is in: `state` in its state folder.
    let chain = |data_dir: &std::path::Path| data_dir.join("state").join("state");
    assert_eq!(
        listed(&dirs.borrow_and_update()),
        vec![(
            first.id.to_string(),
            chain(first.data_dir.as_ref()).display().to_string()
        )]
    );
    // A node added on a disk of its own comes next.
    let big = fx.dir.path().join("big-disk");
    let added = within(fx.registry.add(NodeDraft {
        data_dir: Some(big.display().to_string()),
        ..draft(Network::Testnet, "Zebra · Testnet")
    }))
    .await
    .expect("add");
    within(dirs.wait_for(|dirs| dirs.len() == 2))
        .await
        .expect("the registry runs");
    assert_eq!(
        listed(&dirs.borrow_and_update())[1],
        (added.id.to_string(), chain(&big).display().to_string())
    );
    // Another folder for it, then its removal.
    let other = fx.dir.path().join("other-disk");
    within(
        fx.registry
            .choose_data_dir(&added.id, &other.display().to_string()),
    )
    .await
    .expect("another folder");
    within(dirs.wait_for(|dirs| dirs.get(1).is_some_and(|dir| dir.path == chain(&other))))
        .await
        .expect("the registry runs");
    within(fx.registry.remove(&added.id, false))
        .await
        .expect("removed");
    within(dirs.wait_for(|dirs| dirs.len() == 1))
        .await
        .expect("the registry runs");
    within(fx.registry.shutdown()).await;
}

/// The folder whose volume `firstrun::volume_within` measures for `path`: the nearest of `path`
/// and its ancestors that is a folder, with links resolved.
#[cfg(unix)]
fn measured(path: &std::path::Path) -> std::path::PathBuf {
    path.ancestors()
        .find(|dir| dir.is_dir())
        .expect("the test's temp folder exists")
        .canonicalize()
        .expect("a folder that exists resolves")
}

/// A user who keeps the chain on another disk through a link at `<data folder>/state`, or
/// who moved a linked `state` to `<data folder>/state/state` by hand: the machine sampler
/// reads the volume the chain is on, not the data folder's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_volume_read_for_a_node_is_the_one_its_chain_state_is_on() {
    use std::os::unix::fs::symlink;

    let fx = fixture().await;
    let mut dirs = fx.registry.watch_data_dirs();
    let root = fx.dir.path();
    let (linked, linked_disk) = (root.join("linked"), root.join("big-disk"));
    fs::create_dir_all(&linked).expect("data folder");
    fs::create_dir_all(&linked_disk).expect("other disk");
    symlink(&linked_disk, linked.join("state")).expect("link the state folder");
    let (imported, imported_disk) = (root.join("imported"), root.join("old-disk"));
    fs::create_dir_all(imported.join("state")).expect("state folder");
    fs::create_dir_all(&imported_disk).expect("other disk");
    symlink(&imported_disk, imported.join("state/state")).expect("link the imported state");
    let fresh = root.join("fresh");
    for (name, dir) in [
        ("Linked", &linked),
        ("Imported", &imported),
        ("Fresh", &fresh),
    ] {
        within(fx.registry.add(NodeDraft {
            data_dir: Some(dir.display().to_string()),
            ..draft(Network::Testnet, name)
        }))
        .await
        .expect("add");
    }
    within(dirs.wait_for(|dirs| dirs.len() == 4))
        .await
        .expect("the registry runs");
    let read = dirs.borrow_and_update().clone();
    assert_eq!(measured(&read[1].path), measured(&linked_disk), "{read:?}");
    assert_eq!(
        measured(&read[2].path),
        measured(&imported_disk),
        "{read:?}"
    );
    // A node that has no chain state yet is measured at its data folder, and never above it.
    assert_eq!(measured(&read[3].path), measured(&fresh), "{read:?}");
    assert_eq!(read[3].data_dir, fresh, "{read:?}");
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_the_node_list_could_not_keep_leaves_zebrad_toml_as_it_was() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    let before = fs::read_to_string(first.paths.zebrad_config()).expect("zebrad.toml");
    let old_state = first.state_dir();
    assert!(before.contains(&*old_state.to_string_lossy()), "{before}");
    // launcher.json cannot be replaced: a folder that is not empty is in its place.
    let settings_file = fx.paths.settings_file();
    fs::remove_file(&settings_file).expect("remove launcher.json");
    fs::create_dir_all(settings_file.join("in-the-way")).expect("a folder in its place");

    let other = fx.dir.path().join("other-disk");
    let err = within(
        fx.registry
            .choose_data_dir(&first.id, &other.display().to_string()),
    )
    .await
    .expect_err("the list cannot be saved");
    assert!(matches!(err, NodeError::Failed(_)), "{err}");
    assert_eq!(first.state_dir(), old_state);
    let after = fs::read_to_string(first.paths.zebrad_config()).expect("zebrad.toml");
    assert!(after.contains(&*old_state.to_string_lossy()), "{after}");
    assert!(
        !after.contains(&*other.to_string_lossy()),
        "zebrad would sync into the folder Zeal did not save: {after}"
    );

    let err = within(fx.registry.update(
        &first.id,
        NodeUpdate {
            network: Some(Network::Testnet),
            ..NodeUpdate::default()
        },
    ))
    .await
    .expect_err("the list cannot be saved");
    assert!(matches!(err, NodeError::Failed(_)), "{err}");
    assert_eq!(first.info().network, Network::Mainnet);
    let after = fs::read_to_string(first.paths.zebrad_config()).expect("zebrad.toml");
    assert!(after.contains("network = \"Mainnet\""), "{after}");
    let rpc = first.spec().port(PortRole::Rpc).expect("an RPC port");
    assert!(
        after.contains(&format!("listen_addr = \"127.0.0.1:{rpc}\"")),
        "{after}"
    );
    within(fx.registry.shutdown()).await;
}

/// A picked data folder whose name ends in whitespace (Linux and macOS allow such names;
/// Windows strips trailing spaces) is the node's data folder as picked, not the folder of the
/// same name without it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_folder_whose_name_ends_in_whitespace_is_kept_as_picked() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    let picked = fx.dir.path().join("zcash ");
    fs::create_dir(&picked).expect("a folder whose name ends in a space");

    let (info, _) = within(
        fx.registry
            .choose_data_dir(&first.id, &picked.display().to_string()),
    )
    .await
    .expect("the picked folder");
    assert_eq!(info.data_dir, picked.display().to_string());
    assert_eq!(first.state_dir(), picked.join("state"));
    let toml = fs::read_to_string(first.paths.zebrad_config()).expect("zebrad.toml");
    assert!(
        toml.contains(&*picked.join("state").to_string_lossy()),
        "{toml}"
    );
    assert!(
        !fx.dir.path().join("zcash").exists(),
        "a folder the user did not pick was created"
    );
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_port_another_program_holds_fails_the_start_as_port_in_use() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    let rpc = first.spec().port(PortRole::Rpc).unwrap();
    let holder = std::net::TcpListener::bind(("127.0.0.1", rpc)).expect("hold the RPC port");
    let err = within(first.start(&done(), StartOptions::default()))
        .await
        .expect_err("the port is taken");
    assert!(
        matches!(err, StartError::Supervisor(SupervisorError::PortInUse(_))),
        "{err}"
    );
    assert_eq!(
        first.supervisor.status().phase,
        Phase::Failed {
            class: ExitClass::PortInUse
        }
    );
    drop(holder);
    within(fx.registry.shutdown()).await;
}

/// bugs-deferred row 2 / seed 1: a fresh install's first node took 8233, 8232, 9999 and 8080
/// without asking the OS, so with another program on 8233 every start failed as `PortInUse`,
/// for good. While the first run is not done, the registry gives the first node probed ports
/// as it opens, and saves them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fresh_installs_first_node_moves_off_a_taken_port_and_starts() {
    // Another program holds Mainnet's P2P port, unless one on this computer does already.
    let _holder = std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, 8233)).ok();
    let in_use = |role, port| registry::port_refusal(role, port).is_some();
    assert!(in_use(PortRole::P2p, 8233));
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("a fresh install");
    assert!(!settings.current().first_run_done);
    let registry = registry::spawn(config(&paths, in_use), settings.clone()).expect("registry");
    let first = registry.first().expect("the first node");
    let ports = first.spec().ports;
    assert_ne!(first.spec().port(PortRole::P2p), Some(8233), "{ports:?}");
    within(async {
        while settings.nodes()[0].ports != ports {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("the first node starts");
    within(registry.shutdown()).await;
}

/// bugs-deferred row 20: the probe bound a P2P port on 0.0.0.0 only, so a program listening on
/// `[::]` alone (IPv6 only, as Windows sockets are by default) left the port reading free,
/// while zebrad listens for peers on `[::]`.
#[cfg(target_os = "linux")]
#[test]
fn an_ipv6_only_listener_holds_a_p2p_port() {
    use socket2::{Domain, Socket, Type};
    let any = std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0));
    let listener = Socket::new(Domain::IPV6, Type::STREAM, None).and_then(|socket| {
        socket.set_only_v6(true)?;
        socket.bind(&any.into())?;
        socket.listen(1)?;
        Ok(socket)
    });
    let Ok(listener) = listener else {
        eprintln!("skipped: this host has no IPv6");
        return;
    };
    let port = listener
        .local_addr()
        .expect("its address")
        .as_socket()
        .expect("an IP address")
        .port();
    assert!(registry::port_refusal(PortRole::P2p, port).is_some());
}

/// Seed 1: a node's ports were fixed once it was added. An edit is checked as an add is, with
/// the real probe: a port another program holds is refused, while the ports the running node
/// holds are not probed, nor, when an edit is undone before a restart, the one its zebrad still
/// listens on, which was refused as in use. The run and its zebrad.toml keep the port it started
/// with: the next spawn writes the new one and records it from the same reading of the node. The
/// edit wrote the file at once and the spec only after the save, so a spawn meanwhile (a crash
/// restart) ran the new file and recorded the old port.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_port_edit_to_a_port_in_use_is_refused_and_a_free_one_applies_at_the_next_start() {
    let fx = fixture_from(true, |paths| {
        let mut config = config(paths, nothing_in_use);
        config.port_in_use = Arc::new(registry::port_refusal);
        config
    })
    .await;
    let node = fx.registry.first().expect("the first node");
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    let running = wait_for(&fx.registry, &node.id, "running", |s| {
        s.phase == Phase::Running
    })
    .await;
    let with_rpc = |rpc: u16| {
        let mut ports = node.spec().ports;
        for port in ports.iter_mut().filter(|port| port.role == PortRole::Rpc) {
            port.port = rpc;
        }
        NodeUpdate {
            ports: Some(ports),
            ..NodeUpdate::default()
        }
    };
    let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("a port another program holds");
    let held = holder.local_addr().expect("its address").port();
    let err = within(fx.registry.update(&node.id, with_rpc(held)))
        .await
        .expect_err("the port is in use");
    assert_eq!(
        err,
        NodeError::PortInUse {
            role: PortRole::Rpc,
            port: held
        }
    );
    // M4 review: a port below 1024, which a user may not bind on Unix, was said to be in use
    // by another program. Root may bind it, and a sandboxed user namespace may report it as in
    // use, so the check runs where the bind is refused with PermissionDenied.
    #[cfg(unix)]
    if std::net::TcpListener::bind("127.0.0.1:1")
        .is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
    {
        let err = within(fx.registry.update(&node.id, with_rpc(1)))
            .await
            .expect_err("the system keeps port 1");
        let denied = NodeError::PortDenied {
            role: PortRole::Rpc,
            port: 1,
        };
        assert_eq!(err, denied);
    }

    let rpc = free_ports(1)[0];
    let info = within(fx.registry.update(&node.id, with_rpc(rpc)))
        .await
        .expect("a free port, beside the ones the node holds");
    assert_eq!(info.port(PortRole::Rpc), Some(rpc));
    assert_eq!(fx.settings.nodes()[0].port(PortRole::Rpc), Some(rpc));
    let rpc_key = |addr: String| format!("listen_addr = \"{addr}\"");
    let toml = || fs::read_to_string(node.paths.zebrad_config()).expect("zebrad.toml");
    let old = running.rpc_addr.expect("the run's RPC address").to_string();
    assert!(toml().contains(&rpc_key(old)), "{}", toml());
    assert_eq!(node.supervisor.status().rpc_addr, running.rpc_addr);
    let own = running.rpc_addr.expect("the run's RPC address").port();
    within(fx.registry.update(&node.id, with_rpc(own)))
        .await
        .expect("the port the run holds, undoing the edit");
    within(fx.registry.update(&node.id, with_rpc(rpc)))
        .await
        .expect("and the free one again");

    within(node.supervisor.stop()).await.expect("stop");
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start again");
    let again = wait_for(&fx.registry, &node.id, "running again", |s| {
        s.run > running.run && s.phase == Phase::Running
    })
    .await;
    assert_eq!(again.rpc_addr.map(|addr| addr.port()), Some(rpc));
    let new = format!("127.0.0.1:{rpc}");
    assert!(toml().contains(&rpc_key(new)), "{}", toml());
    drop(holder);
    within(fx.registry.shutdown()).await;
}

/// Seed 5: the managed keys were written only when Zeal opened or a node changed, so an edit on
/// disk to one (here the RPC address) ran with every start, beside a port check of the spec's.
/// Every spawn writes them again: a start, and a crash restart after an edit made while zebrad
/// ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_managed_key_edited_on_disk_is_rewritten_at_the_next_start() {
    let fx = fixture().await;
    let node = fx.registry.first().expect("the first node");
    let rpc = format!("127.0.0.1:{}", node.spec().port(PortRole::Rpc).unwrap());
    let file = node.paths.zebrad_config();
    let text = fs::read_to_string(&file).expect("zebrad.toml");
    assert!(text.contains(&rpc), "{text}");
    let edited = format!("127.0.0.1:{}", free_ports(1)[0]);
    fs::write(&file, text.replace(&rpc, &edited)).expect("edit zebrad.toml");

    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    let status = wait_for(&fx.registry, &node.id, "the RPC address", |s| {
        s.rpc_addr.is_some()
    })
    .await;
    assert_eq!(
        status.rpc_addr.map(|addr| addr.to_string()),
        Some(rpc.clone())
    );
    assert_eq!(fs::read_to_string(&file).expect("zebrad.toml"), text);

    // Edited again while zebrad runs, then zebrad dies: the crash restart runs the managed
    // address, so its RPC answers where the monitor asks and the run gets to Running.
    #[cfg(unix)]
    {
        let first = wait_for(&fx.registry, &node.id, "running", |s| {
            s.phase == Phase::Running
        })
        .await;
        fs::write(&file, text.replace(&rpc, &edited)).expect("edit zebrad.toml again");
        let pid = first.pid.expect("zebrad runs");
        let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).expect("kill zebrad");
        wait_for(&fx.registry, &node.id, "the crash restart", |s| {
            s.run > first.run
        })
        .await;
        assert_eq!(fs::read_to_string(&file).expect("zebrad.toml"), text);
        wait_for(&fx.registry, &node.id, "the restart running", |s| {
            s.run > first.run && s.phase == Phase::Running
        })
        .await;
    }
    within(fx.registry.shutdown()).await;
}

/// A node whose program is a release Zeal has not downloaded: Zeal opens, as the program is
/// resolved at each start, not when the node's runtime is made, and the start fails before
/// anything runs, saying why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_not_downloaded_fails_its_start_before_anything_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    let release = NodeSpec {
        program: NodeProgram::Release {
            tag: "v7.3.0".into(),
        },
        ports: zebrad_ports(),
        ..NodeSpec::first(Network::Mainnet)
    };
    within(settings.save_nodes(vec![release]))
        .await
        .expect("the node list");
    let config = RegistryConfig::with_resolver(paths.clone(), |spec| {
        registry::resolve_program(spec, |_| fake_zebrad())
    });
    let config = configure_fake(config, nothing_in_use, |_| "ok");
    let registry = registry::spawn(config, settings).expect("Zeal opens");
    let node = registry.first().expect("the node");

    let err = within(node.start(&done(), StartOptions::default()))
        .await
        .expect_err("nothing to run");
    assert!(
        matches!(err, StartError::Supervisor(SupervisorError::Spawn(_))),
        "{err}"
    );
    let status = node.supervisor.status();
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::SpawnFailed
        }
    );
    let exit = status.last_exit.expect("the refusal");
    assert!(!exit.spawned);
    assert_eq!(
        exit.detail.as_deref(),
        Some("release not downloaded: Zebra and Zakura publish Linux binaries only")
    );
    within(registry.shutdown()).await;
}

/// S10 review: a revive (headless) spawned the program its supervisor had, so a program that
/// did not resolve at the give-up failed every revive, and while it spawned the status read
/// failed with no revive to come, so the node data could change underneath it. A revive now
/// starts through the node, as a start does: it resolves the program again, and holds a start
/// permit while it spawns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revive_resolves_the_program_again_and_holds_the_node_while_it_spawns() {
    let resolves = Arc::new(AtomicBool::new(false));
    let held = Arc::new(AtomicBool::new(true));
    let (spawning, mut spawns) = mpsc::unbounded_channel();
    let fx = fixture_from(true, |paths| {
        let (resolves, held) = (resolves.clone(), held.clone());
        let config = RegistryConfig::with_resolver(paths.clone(), move |_| {
            match resolves.load(Ordering::SeqCst) {
                true => Ok(fake_zebrad()),
                false => Err(std::io::Error::other("not there yet")),
            }
        });
        let mut config = configure_fake(config, nothing_in_use, |_| "ok");
        let fake = config.customize.take().expect("the fake's settings");
        config.customize = Some(Arc::new(move |spec, supervisor| {
            fake(spec, supervisor);
            let step = supervisor.before_spawn.take().expect("the node's step");
            let (held, spawning) = (held.clone(), spawning.clone());
            supervisor.before_spawn = Some(BeforeSpawn(Arc::new(move |options| {
                let _ = spawning.send(());
                while held.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                (step.0)(options)
            })));
        }));
        let second = Duration::from_secs(1);
        config.revive = Some(RevivePolicy {
            first: second,
            max: second,
        });
        config
    })
    .await;
    let node = fx.registry.first().expect("the first node");
    let refused = within(node.start(&done(), StartOptions::default())).await;
    assert!(refused.is_err(), "{refused:?}");
    let failed = node.supervisor.status();
    let class = ExitClass::SpawnFailed;
    assert_eq!(failed.phase, Phase::Failed { class });
    assert!(failed.revive_at.is_some(), "{failed:?}");
    // It runs again without the user: an update stops it and brings it back.
    assert_eq!(fx.registry.running_nodes(), std::slice::from_ref(&node.id));

    resolves.store(true, Ordering::SeqCst);
    within(spawns.recv()).await.expect("the revive spawns");
    let spawning = node.supervisor.status();
    assert!(spawning.revive_at.is_some(), "{spawning:?}");
    let refused = node.gates.data_change_permit();
    assert!(refused.is_err(), "the data changed under a revive");
    assert_eq!(fx.registry.running_nodes(), std::slice::from_ref(&node.id));

    held.store(false, Ordering::SeqCst);
    let running = wait_for(&fx.registry, &node.id, "revived", |s| {
        s.phase == Phase::Running
    })
    .await;
    assert_eq!((running.restarts, running.revive_at), (1, None));
    within(fx.registry.shutdown()).await;
}

/// `apply::apply_gated` on `node` with an edit of its `zebrad.toml` as it is now: the file it
/// read, and the outcome.
async fn apply_edit(node: &NodeHandle) -> (String, Result<ApplyOutcome, ApplyError>) {
    let read = config::read(&node.paths).expect("the node's zebrad.toml");
    let edited = format!("{}\n[mempool]\ntx_cost_limit = 1000\n", read.text);
    let applied = within(apply::apply_gated(node.clone(), edited, read.token)).await;
    (read.text, applied)
}

/// [`apply_edit`], refused (`what` says why): its error, once the file is checked to be as it
/// was, with no change begun (no pending marker, no backup).
async fn refused_edit(node: &NodeHandle, what: &str) -> ApplyError {
    let (before, applied) = apply_edit(node).await;
    let err = applied.expect_err(what);
    let after = fs::read_to_string(node.paths.zebrad_config()).expect("zebrad.toml");
    assert_eq!(after, before, "{what}: {err}");
    assert!(!node.paths.pending_apply_marker().exists(), "{what}: {err}");
    assert!(!node.paths.zebrad_config_backup().exists(), "{what}: {err}");
    err
}

/// M8 review: the app's `apply_config` (and the website's) is `apply::apply_gated`, whose
/// refusals come before anything is written, in this order: another apply holding the node's
/// config gate (`ApplyInProgress`), the node data being changed (`Busy`), and a running node
/// whose program cannot be had (`Busy`, with the reason, saying nothing was saved). Each leaves
/// `zebrad.toml` and zebrad as they were, and the same edit is applied once nothing refuses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gated_config_apply_refuses_in_order_before_it_writes() {
    let resolves = Arc::new(AtomicBool::new(true));
    let fx = fixture_from(true, |paths| {
        let resolves = resolves.clone();
        let config = RegistryConfig::with_resolver(paths.clone(), move |_| {
            match resolves.load(Ordering::SeqCst) {
                true => Ok(fake_zebrad()),
                false => Err(std::io::Error::other("not there yet")),
            }
        });
        configure_fake(config, nothing_in_use, |_| "ok")
    })
    .await;
    let node = fx.registry.first().expect("the first node");
    let data_busy =
        "the node data is being changed; apply the configuration when that has finished";

    // Another apply runs while the data is being changed too: the config gate refuses first.
    let config_gate = node.gates.try_config_permit().expect("no apply runs");
    let data_change = node.gates.data_change_permit().expect("zebrad is stopped");
    let err = refused_edit(&node, "another apply runs").await;
    assert_eq!(err.kind, ApplyErrorKind::ApplyInProgress, "{err}");
    drop(config_gate);
    let err = refused_edit(&node, "the node data is being changed").await;
    assert_eq!(err.kind, ApplyErrorKind::Busy, "{err}");
    assert_eq!(err.message, data_busy);
    drop(data_change);
    let config_gate = node.gates.try_config_permit();
    assert!(config_gate.is_ok(), "the refusal kept the config gate");
    drop(config_gate);

    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("it runs");
    let running = wait_for(&fx.registry, &node.id, "running", |s| {
        s.phase == Phase::Running
    })
    .await;
    // The program saved for the restart cannot be had now, and starts are blocked too: the
    // start permit is asked for before the program.
    resolves.store(false, Ordering::SeqCst);
    let blocked = node.gates.block_starts().expect("no start runs");
    let err = refused_edit(&node, "the node data is being changed").await;
    assert_eq!(err.kind, ApplyErrorKind::Busy, "{err}");
    assert_eq!(err.message, data_busy);
    drop(blocked);
    let err = refused_edit(&node, "the program cannot be had").await;
    assert_eq!(err.kind, ApplyErrorKind::Busy, "{err}");
    assert_eq!(
        err.message,
        "the node's program is not ready, so nothing was saved: not there yet"
    );
    let status = node.supervisor.status();
    assert_eq!((status.phase, status.pid), (Phase::Running, running.pid));

    resolves.store(true, Ordering::SeqCst);
    let (_, applied) = apply_edit(&node).await;
    assert_eq!(applied, Ok(ApplyOutcome::Applied { restarted: true }));
    let after = fs::read_to_string(node.paths.zebrad_config()).expect("zebrad.toml");
    assert!(after.contains("tx_cost_limit = 1000"), "{after}");
    assert_ne!(node.supervisor.status().pid, running.pid, "restarted");
    within(fx.registry.shutdown()).await;
}

/// fake-zebrad under the file name `name`, linked into a folder of its own next to it: named
/// `zakurad` it plays Zakura, and named `…-hangs` it never answers `--version`.
fn fake_named(name: &str) -> (tempfile::TempDir, PathBuf) {
    let fake = fake_zebrad();
    let dir = tempfile::tempdir_in(fake.parent().expect("the fake is in a folder")).expect("dir");
    let path = dir
        .path()
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    fs::hard_link(&fake, &path)
        .or_else(|_| fs::copy(&fake, &path).map(drop))
        .expect("the fake under another name");
    (dir, path)
}

/// §3.6: a picked file runs with `--version` before a node takes it. The right kind gives its
/// version; the wrong kind, a folder, a file that may not run, a script, another computer's
/// binary and an answer that never comes are each refused with their sentence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_program_is_checked_before_it_is_accepted() {
    let check = async |kind, path: &Path| {
        within(impls::check_program(
            kind,
            path.to_path_buf(),
            impls::VERSION_LIMIT,
        ))
        .await
    };
    let (_link, zakurad) = fake_named("zakurad");
    assert_eq!(check(NodeKind::Zakura, &zakurad).await, Ok("1.9.1".into()));
    let stable = ZebradChannel::Stable.version().trim();
    assert_eq!(
        check(NodeKind::Zebrad, &fake_zebrad()).await,
        Ok(stable.into())
    );
    let refused = |why: &str| Err::<String, String>(why.into());
    assert_eq!(
        check(NodeKind::Zakura, &fake_zebrad()).await,
        refused("this is zebrad, not zakurad")
    );
    let dir = tempfile::tempdir().expect("tempdir");
    assert_eq!(
        check(NodeKind::Zebrad, dir.path()).await,
        refused("this is a folder, not a program")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = |name: &str, text: &[u8], mode: u32| {
            let path = dir.path().join(name);
            fs::write(&path, text).expect("write the file");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("its mode");
            path
        };
        let elf = b"\x7fELF\x02\x01\x01";
        let unrunnable = file("zebrad", elf, 0o644);
        assert_eq!(
            check(NodeKind::Zebrad, &unrunnable).await,
            refused("this file is not executable")
        );
        let script = file("script", b"#!/bin/sh\necho zebrad 7.0.0\n", 0o755);
        assert_eq!(
            check(NodeKind::Zebrad, &script).await,
            refused("this is a script, not a binary")
        );
        let (foreign, sentence) = if cfg!(target_os = "macos") {
            (&elf[..], "this is a Linux binary")
        } else {
            (
                &[0xcf, 0xfa, 0xed, 0xfe, 0x07][..],
                "this is a macOS binary",
            )
        };
        let foreign = file("foreign", foreign, 0o755);
        assert_eq!(check(NodeKind::Zebrad, &foreign).await, refused(sentence));
    }
    // An answer that never comes: refused once the limit passes.
    let (_link, hangs) = fake_named("zebrad-hangs");
    let limit = Duration::from_millis(500);
    let refusal = within(impls::check_program(NodeKind::Zebrad, hangs, limit))
        .await
        .expect_err("no answer");
    assert_eq!(refusal, "it did not answer --version within 500ms");
}

/// §3.6: a Zakura node added with a zakurad the user picked runs it; the bundled zebrad Zeal
/// finds does not exist. A picked zebrad is refused for it, added or as an update, and leaves
/// nothing behind. Row 3 / seed 6: the node's kind is honoured, so it runs with
/// `-c <node>/zakura.toml`, where every node ran with `zebrad.toml` as zebrad.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zakura_node_added_with_a_picked_zakurad_runs_it() {
    let fx = fixture_from(true, |paths| {
        let config = RegistryConfig::with_resolver(paths.clone(), |spec| {
            registry::resolve_program(spec, |_| "/nonexistent/bundled-zebrad".into())
        });
        configure_fake(config, nothing_in_use, |_| "ok")
    })
    .await;
    let picked = |path: &Path| NodeProgram::File {
        path: path.display().to_string(),
    };
    let mut ports = zebrad_ports();
    ports.push(NodePort {
        role: PortRole::Quic,
        port: free_ports(1)[0],
    });
    let zakura = |program| NodeDraft {
        kind: NodeKind::Zakura,
        ports: Some(ports.clone()),
        program,
        ..draft(Network::Mainnet, "Zakura")
    };
    let err = within(fx.registry.add(zakura(picked(&fake_zebrad()))))
        .await
        .expect_err("a zebrad is no zakurad");
    assert_eq!(
        err,
        NodeError::ProgramRefused("this is zebrad, not zakurad".into())
    );
    assert_eq!(fx.settings.nodes().len(), 1, "nothing added");

    let (_link, zakurad) = fake_named("zakurad");
    let info = within(fx.registry.add(zakura(picked(&zakurad))))
        .await
        .expect("the picked zakurad is accepted");
    assert_eq!(info.program, picked(&zakurad));
    let update = NodeUpdate {
        program: Some(picked(&fake_zebrad())),
        ..NodeUpdate::default()
    };
    let err = within(fx.registry.update(&info.id, update))
        .await
        .expect_err("a zebrad is no zakurad");
    assert_eq!(
        err,
        NodeError::ProgramRefused("this is zebrad, not zakurad".into())
    );
    let node = fx.registry.node(&info.id).expect("the node");
    assert_eq!(node.spec().program, picked(&zakurad), "the program stays");
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("the picked zakurad runs");
    assert_eq!(node.supervisor.status().phase, Phase::Running);
    let config_file = fx
        .paths
        .node_folder(&info.id)
        .data_dir()
        .join("zakura.toml");
    let history = within(node.supervisor.history_since(0))
        .await
        .expect("history");
    let used = format!(
        "Using config file at: {:?}",
        config_file.display().to_string()
    );
    assert!(contains(&history, &used), "{:#?}", messages(&history));
    within(fx.registry.shutdown()).await;
}

/// A new program is given to the node's supervisor as it is saved, so a crash restart of the
/// running node runs it: here a picked zebrad that reports the Beta version. Until then the
/// run's status names the program it was spawned with, which the herd and `runs.jsonl` read.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_program_runs_from_the_next_spawn_a_crash_restart_too() {
    let fx = fixture_from(true, |paths| {
        let config = RegistryConfig::with_resolver(paths.clone(), |spec| {
            registry::resolve_program(spec, |_| fake_zebrad())
        });
        configure_fake(config, nothing_in_use, |_| "ok")
    })
    .await;
    let node = fx.registry.first().expect("the node");
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    let first = node.supervisor.status();
    // The fake reports the Beta pin under a Beta sidecar's name.
    let (_link, beta) = fake_named("zeal-zebrad-beta-build");
    let program = NodeProgram::File {
        path: beta.display().to_string(),
    };
    let update = NodeUpdate {
        program: Some(program.clone()),
        ..NodeUpdate::default()
    };
    let info = within(fx.registry.update(&node.id, update))
        .await
        .expect("the picked zebrad is accepted");
    assert_eq!(info.program, program);
    assert_eq!(first.program, Some(NodeProgram::Bundled));
    assert_eq!(
        node.supervisor.status().program,
        first.program,
        "the running zebrad is the bundled one until it spawns again"
    );
    let pid = first.pid.expect("zebrad runs");
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).expect("kill zebrad");
    let restarted = wait_for(&fx.registry, &node.id, "the crash restart running", |s| {
        s.run > first.run && s.phase == Phase::Running
    })
    .await;
    assert_eq!(restarted.program, Some(program));
    let history = within(node.supervisor.history_since(0))
        .await
        .expect("history");
    let beta = format!("version: {}+fake", ZebradChannel::Beta.version().trim());
    assert!(contains(&history, &beta), "{:#?}", messages(&history));
    within(fx.registry.shutdown()).await;
}

/// A start resolves the node's program on the blocking pool. A new program saved while that
/// resolve is under way is the one the start runs, although the start sends the program it
/// resolved last: the bundled zebrad there would run until the next start of the user's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_saved_while_a_start_resolves_the_old_one_is_the_one_it_runs() {
    let hold = Arc::new(AtomicBool::new(false));
    let held = Arc::new(AtomicBool::new(false));
    let fx = fixture_from(true, |paths| {
        let (hold, held) = (Arc::clone(&hold), Arc::clone(&held));
        let config = RegistryConfig::with_resolver(paths.clone(), move |spec| {
            registry::resolve_program(spec, |_| {
                while hold.load(Ordering::SeqCst) {
                    held.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(10));
                }
                fake_zebrad()
            })
        });
        configure_fake(config, nothing_in_use, |_| "ok")
    })
    .await;
    let node = fx.registry.first().expect("the node");
    hold.store(true, Ordering::SeqCst);
    let start = tokio::spawn({
        let node = node.clone();
        async move { node.start(&done(), StartOptions::default()).await }
    });
    within(async {
        while !held.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // The fake reports the Beta pin under a Beta sidecar's name.
    let (_link, beta) = fake_named("zeal-zebrad-beta-build");
    let update = NodeUpdate {
        program: Some(NodeProgram::File {
            path: beta.display().to_string(),
        }),
        ..NodeUpdate::default()
    };
    within(fx.registry.update(&node.id, update))
        .await
        .expect("the picked zebrad is accepted");
    hold.store(false, Ordering::SeqCst);
    within(start).await.expect("the start task").expect("start");
    let history = within(node.supervisor.history_since(0))
        .await
        .expect("history");
    let beta = format!("version: {}+fake", ZebradChannel::Beta.version().trim());
    assert!(contains(&history, &beta), "{:#?}", messages(&history));
    within(fx.registry.shutdown()).await;
}

/// Zakura renames a zebrad database it finds in its chain state (`state/v26` to `v30`) into its
/// own format, so a Zakura node is kept off a folder that holds one: added there or, as here,
/// moved there. A folder with Zakura 1.9's own database (`v32`) is accepted. M4 review: a zebrad
/// 8 database (`v30`) was taken for Zakura 1.8's and accepted, so Zakura would convert it. Sweep
/// 4 (V20): zebrad 1.9 to 2.3's `v26` was accepted, and Zakura 1.9.1 walks down to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zakura_node_is_kept_off_a_folder_with_a_zebrad_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    let zakura = NodeSpec {
        id: id("zakura-mainnet"),
        name: "Zakura · Mainnet".into(),
        kind: NodeKind::Zakura,
        program: NodeProgram::File {
            path: fake_zebrad().display().to_string(),
        },
        ports: zebrad_ports(),
        layout: NodeLayout::Folder,
        ..NodeSpec::first(Network::Mainnet)
    };
    within(settings.save_nodes(vec![zakura.clone()]))
        .await
        .expect("the node list");
    let registry = registry::spawn(config(&paths, nothing_in_use), settings).expect("registry");
    let own = dir.path().join("zakura-1.9");
    fs::create_dir_all(own.join("state/state/v32/mainnet")).expect("a Zakura 1.9 database");
    within(registry.choose_data_dir(&zakura.id, &own.display().to_string()))
        .await
        .expect("Zakura's own database");
    for (folder, version) in [("chain-2.3", "v26"), ("chain-7", "v29"), ("chain-8", "v30")] {
        let chain = dir.path().join(folder);
        let zebrads = chain.join("state").join("state").join(version);
        fs::create_dir_all(zebrads.join("mainnet")).expect("a zebrad database");
        let err = within(registry.choose_data_dir(&zakura.id, &chain.display().to_string()))
            .await
            .expect_err("Zakura would take it over");
        assert_eq!(err, NodeError::ZebradState(zebrads.display().to_string()));
    }
    within(registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_stops_the_node_and_keeps_or_deletes_its_data() {
    let fx = fixture().await;
    let kept = within(fx.registry.add(draft(Network::Testnet, "Kept")))
        .await
        .expect("add");
    let kept = fx.registry.node(&kept.id).expect("lookup");
    within(kept.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    let chain = kept.state_dir().join("v29").join("testnet");
    fs::create_dir_all(&chain).expect("a chain");
    fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");

    // Removed with its data kept: stopped, gone from the list, files stay.
    assert_eq!(within(fx.registry.remove(&kept.id, false)).await, Ok(0));
    assert_eq!(kept.supervisor.status().phase, Phase::Stopped);
    assert!(matches!(
        within(kept.supervisor.start()).await,
        Err(SupervisorError::Closed)
    ));
    assert!(fx.registry.node(&kept.id).is_err());
    assert_eq!(fx.settings.nodes().len(), 1, "launcher.json lists one node");
    assert!(chain.join("000001.sst").exists(), "the data stays");
    // Its id is not reused while its folder is there.
    let next = within(fx.registry.add(draft(Network::Testnet, "Next")))
        .await
        .expect("add");
    assert_eq!(next.id.as_str(), "zebrad-testnet-2");

    // Removed with its data deleted: the state and the node's folder go.
    let next = fx.registry.node(&next.id).expect("lookup");
    let state = next.state_dir();
    fs::create_dir_all(state.join("v29")).expect("a chain");
    within(fx.registry.remove(&next.id, true))
        .await
        .expect("remove and delete");
    assert!(!state.exists(), "the chain state is deleted");
    assert!(
        !next.paths.data_dir().exists(),
        "and so is the node's folder"
    );
    assert!(
        fx.paths.launcher_node().zebrad_config().exists(),
        "the first node's stay"
    );

    // The last node cannot go.
    let first = fx.registry.first().expect("first");
    assert!(matches!(
        within(fx.registry.remove(&first.id, false)).await,
        Err(NodeError::LastNode(_))
    ));
    within(fx.registry.shutdown()).await;
}

/// The first node's data folder is the launcher's own, which stays when the
/// node is removed with its data: its stored history goes on its own, so it
/// neither stays there for good nor counts on in a first node made again
/// later. Zeal's and the computer's histories, and the other node's, stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_the_first_node_with_its_data_deletes_its_history() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    let other = within(fx.registry.add(draft(Network::Testnet, "Other")))
        .await
        .expect("add");
    let other = fx.registry.node(&other.id).expect("lookup");
    let write = |dir: &std::path::Path, files: [std::path::PathBuf; 2]| {
        fs::create_dir_all(dir).expect("a history folder");
        fs::write(dir.join("10s-2026-12-09.jsonl"), b"{}\n").expect("a tier file");
        for file in files {
            fs::write(file, b"{}\n").expect("node.json or runs.jsonl");
        }
    };
    for node in [&first, &other] {
        write(
            &node.paths.history_dir(),
            [node.paths.node_json(), node.paths.runs_jsonl()],
        );
    }
    for dir in [fx.paths.zeal_history_dir(), fx.paths.machine_history_dir()] {
        write(&dir, [dir.join("node.json"), dir.join("runs.jsonl")]);
    }
    let chain = first.state_dir().join("v29").join("mainnet");
    fs::create_dir_all(&chain).expect("a chain");
    fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");

    within(fx.registry.remove(&first.id, true))
        .await
        .expect("remove and delete");

    for gone in [
        first.state_dir(),
        first.paths.history_dir(),
        first.paths.node_json(),
        first.paths.runs_jsonl(),
    ] {
        assert!(fs::symlink_metadata(&gone).is_err(), "{gone:?} stays");
    }
    assert!(
        first.paths.zebrad_config().exists(),
        "its zebrad.toml stays"
    );
    assert!(
        fx.paths.data_dir().is_dir(),
        "and the launcher's data folder"
    );
    for kept in [
        other.paths.history_dir().join("10s-2026-12-09.jsonl"),
        other.paths.node_json(),
        other.paths.runs_jsonl(),
        fx.paths.zeal_history_dir().join("node.json"),
        fx.paths.machine_history_dir().join("runs.jsonl"),
    ] {
        assert!(kept.is_file(), "{kept:?} is gone");
    }
    within(fx.registry.shutdown()).await;
}

/// The CPU-seconds an earlier session of Zeal counted for each node in
/// [`deleting_a_nodes_data_forgets_its_history`].
const EARLIER_CPU: f64 = 100.0;

/// Writes the history an earlier session of Zeal left for a node: one run of
/// [`EARLIER_CPU`] CPU-seconds in `runs.jsonl` and `node.json`'s base, and a
/// row in the 10 s tier.
fn earlier_history(files: SeriesFiles) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let (mut stored, _) = SeriesStore::open(files, now).expect("the history opens");
    stored
        .start_run(OpenRun {
            started_at: now - 120,
            h0: None,
        })
        .expect("node.json");
    let totals = Counters {
        cpu_secs: EARLIER_CPU,
        up_secs: 60,
        zeal_requests: 12,
        ..Counters::default()
    };
    stored
        .end_run(ClosedRun {
            ended: now - 60,
            class: None,
            code: None,
            h1: Some(10),
            totals,
            exact: true,
            build: store::RunBuild::default(),
        })
        .expect("runs.jsonl");
    let mut row = launcher_types::history::Row {
        t: now - 60,
        up: false,
        height: Some(10),
        cpu_secs: totals.cpu_secs,
        up_secs: totals.up_secs,
        zeal_requests: totals.zeal_requests,
        ..Default::default()
    };
    stored.append(&row);
    row.t = now - 50;
    stored.append(&row);
    stored.close().expect("the rows are written");
}

/// The rows a node's history holds in its 10 s tier.
fn stored_rows(files: &SeriesFiles) -> Vec<launcher_types::history::Row> {
    store::tier_files(&files.dir, Tier::TenSeconds)
        .unwrap_or_default()
        .iter()
        .flat_map(|file| store::read_rows(file).unwrap_or_default())
        .collect()
}

/// Waits until the Recorder published a row of `node` that `done` accepts.
async fn recorded(
    latest: &mut watch::Receiver<Arc<Latest>>,
    node: &NodeId,
    what: &str,
    done: impl Fn(&launcher_types::history::Row) -> bool,
) {
    support::within_limit(LIMIT, what, async {
        latest
            .wait_for(|latest| {
                latest
                    .get(node.as_str())
                    .is_some_and(|recent| done(&recent.now))
            })
            .await
            .expect("the recorder publishes");
    })
    .await;
}

/// Deleting a node's chain state has the Recorder forget its history: its
/// rows, `runs.jsonl` and the lifetime counters `node.json` holds. The node
/// counts from 0 again. Removing the first node with its data, whose data
/// folder is the launcher's and stays, deletes its new history, and the
/// Recorder, which had it open, does not write it back. The other node's
/// history stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_nodes_data_forgets_its_history() {
    let (tx, rx) = recorder::channel();
    let sender = tx.clone();
    let fx = fixture_from(true, move |paths| {
        let mut config = config(paths, nothing_in_use);
        config.recorder = Some(sender);
        config
    })
    .await;
    let first = fx.registry.first().expect("first");
    let other = within(fx.registry.add(draft(Network::Testnet, "Other")))
        .await
        .expect("add");
    let other = fx.registry.node(&other.id).expect("lookup");
    for node in [&first, &other] {
        earlier_history(SeriesFiles::node(&node.paths));
    }
    let chain = first.state_dir().join("v29").join("mainnet");
    fs::create_dir_all(&chain).expect("a chain");
    fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");

    let config = RecorderConfig {
        every: Duration::from_millis(50),
        flush_ticks: 1,
        ..RecorderConfig::new(fx.paths.clone())
    };
    let machine = watch::Sender::new(None);
    let recorder = recorder::spawn(
        config,
        (tx, rx),
        Sources::of(
            &fx.registry,
            machine.subscribe(),
            watch::channel(Samples::default()).1,
            Arc::default(),
        ),
    )
    .expect("the recorder's thread");
    let mut latest = recorder.latest();
    for node in [&first.id, &other.id] {
        recorded(&mut latest, node, "a row from the earlier history", |row| {
            row.cpu_secs == EARLIER_CPU
        })
        .await;
    }

    within(fx.registry.delete_data(&first.id))
        .await
        .expect("the chain state is deleted");
    assert!(!first.state_dir().exists(), "the chain state is gone");
    recorded(&mut latest, &first.id, "a row that counts from 0", |row| {
        row.cpu_secs == 0.0 && row.up_secs == 0 && row.zeal_requests == 0
    })
    .await;
    let files = SeriesFiles::node(&first.paths);
    support::within_limit(LIMIT, "the new history on disk", async {
        while stored_rows(&files).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let rows = stored_rows(&files);
    assert!(
        rows.iter()
            .all(|row| row.cpu_secs == 0.0 && row.zeal_requests == 0),
        "no row of the earlier history stays: {rows:?}"
    );
    let runs: Vec<store::RunRecord> = store::read_jsonl(&files.runs_jsonl).expect("runs.jsonl");
    assert_eq!(runs, Vec::new(), "no run of the earlier history stays");
    // The new series writes node.json at its first run; until then it has none.
    let base = match fs::read(&files.node_json) {
        Ok(bytes) => {
            serde_json::from_slice::<store::NodeJson>(&bytes)
                .expect("node.json parses")
                .base
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Counters::default(),
        Err(err) => panic!("node.json: {err}"),
    };
    assert_eq!(base, Counters::default(), "node.json counts from 0");
    let kept = latest
        .borrow()
        .get(other.id.as_str())
        .map(|recent| recent.now.cpu_secs);
    assert_eq!(kept, Some(EARLIER_CPU), "the other node's history stays");

    // The first node's data folder stays when it is removed with its data; the
    // history the Recorder was writing there does not.
    within(fx.registry.remove(&first.id, true))
        .await
        .expect("remove and delete");
    support::within_limit(LIMIT, "two more ticks", async {
        for _ in 0..2 {
            latest.changed().await.expect("the recorder publishes");
        }
    })
    .await;
    for gone in [&files.dir, &files.node_json, &files.runs_jsonl] {
        assert!(fs::symlink_metadata(gone).is_err(), "{gone:?} stays");
    }
    assert!(
        fx.paths.data_dir().is_dir(),
        "the launcher's data folder stays"
    );
    let other_files = SeriesFiles::node(&other.paths);
    assert!(
        stored_rows(&other_files)
            .iter()
            .any(|row| row.cpu_secs == EARLIER_CPU),
        "the other node's rows stay"
    );
    assert!(recorder.flush().await, "the recorder writes its files");
    within(fx.registry.shutdown()).await;
}

/// A deletion of the chain state cut short after the state was moved aside (a
/// folder in it whose files cannot be removed) fails, but the chain is gone:
/// zebrad makes a new one at its next start, so the node's history is
/// forgotten all the same and its rows count from 0. A removal of the first
/// node with its data, cut short the same way, leaves none of its history.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chain_state_deletion_cut_short_still_forgets_the_history() {
    use std::{os::unix::fs::PermissionsExt, path::Path};

    use launcher_core::firstrun;

    /// The folder of the chain in `state` that [`lock_a_chain`] locks.
    fn chain(state: &Path) -> std::path::PathBuf {
        state.join("v29").join("mainnet")
    }
    /// Writes a chain into `state` whose folder's files cannot be removed.
    /// False when permissions do not bind this user (root).
    fn lock_a_chain(state: &Path) -> bool {
        let locked = chain(state);
        fs::create_dir_all(&locked).expect("a chain");
        fs::write(locked.join("000001.sst"), b"blocks").expect("a block file");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("lock it");
        let binds = fs::write(locked.join("probe"), b"").is_err();
        if !binds {
            unlock(state);
        }
        binds
    }
    /// Unlocks the chain [`lock_a_chain`] wrote, now in `state`.
    fn unlock(state: &Path) {
        fs::set_permissions(chain(state), fs::Permissions::from_mode(0o700)).expect("unlock");
    }

    let (tx, rx) = recorder::channel();
    let sender = tx.clone();
    let fx = fixture_from(true, move |paths| {
        let mut config = config(paths, nothing_in_use);
        config.recorder = Some(sender);
        config
    })
    .await;
    let first = fx.registry.first().expect("first");
    // The first node is not the last, so it can be removed.
    within(fx.registry.add(draft(Network::Testnet, "Other")))
        .await
        .expect("add");
    earlier_history(SeriesFiles::node(&first.paths));
    let state = first.state_dir();
    let trash = firstrun::trash_dir(&state);
    if !lock_a_chain(&state) {
        within(fx.registry.shutdown()).await;
        return;
    }

    let config = RecorderConfig {
        every: Duration::from_millis(50),
        flush_ticks: 1,
        ..RecorderConfig::new(fx.paths.clone())
    };
    let machine = watch::Sender::new(None);
    let recorder = recorder::spawn(
        config,
        (tx, rx),
        Sources::of(
            &fx.registry,
            machine.subscribe(),
            watch::channel(Samples::default()).1,
            Arc::default(),
        ),
    )
    .expect("the recorder's thread");
    let mut latest = recorder.latest();
    recorded(
        &mut latest,
        &first.id,
        "a row from the earlier history",
        |row| row.cpu_secs == EARLIER_CPU,
    )
    .await;

    let err = within(fx.registry.delete_data(&first.id))
        .await
        .expect_err("the locked folder stays");
    unlock(&trash);
    assert!(matches!(&err, NodeError::Failed(_)), "{err}");
    assert!(
        fs::symlink_metadata(&state).is_err(),
        "the chain state was moved aside"
    );
    assert!(trash.is_dir(), "the rest of it waits in the trash");
    recorded(&mut latest, &first.id, "a row that counts from 0", |row| {
        row.cpu_secs == 0.0 && row.up_secs == 0 && row.zeal_requests == 0
    })
    .await;
    let files = SeriesFiles::node(&first.paths);
    let runs: Vec<store::RunRecord> = store::read_jsonl(&files.runs_jsonl).expect("runs.jsonl");
    assert_eq!(runs, Vec::new(), "no run of the earlier history stays");

    // The node's removal with its data stops at a locked folder too, once the
    // chain state is in the trash.
    assert!(lock_a_chain(&state), "permissions bind this user");
    support::within_limit(LIMIT, "the new history on disk", async {
        while stored_rows(&files).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let err = within(fx.registry.remove(&first.id, true))
        .await
        .expect_err("the locked folder stays");
    unlock(&trash);
    assert!(
        matches!(
            &err,
            NodeError::LeftBehind { path, .. } if *path == trash.display().to_string()
        ),
        "{err}"
    );
    support::within_limit(LIMIT, "two more ticks", async {
        for _ in 0..2 {
            latest.changed().await.expect("the recorder publishes");
        }
    })
    .await;
    for gone in [&files.dir, &files.node_json, &files.runs_jsonl] {
        assert!(fs::symlink_metadata(gone).is_err(), "{gone:?} stays");
    }
    assert!(recorder.flush().await, "the recorder writes its files");
    within(fx.registry.shutdown()).await;
}

/// Delete node data on a node whose data folder is missing (its disk
/// unplugged, or the mount it is in not mounted) deletes nothing and says
/// so: the chain on that disk and the node's history stay. A removal with
/// the data takes the node off the list and names the chain state it could
/// not delete, and stops there: the node's own folder stays too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_the_data_of_a_node_whose_data_folder_is_missing_deletes_nothing() {
    let fx = fixture().await;
    let usb = fx.dir.path().join("usb");
    let added = within(fx.registry.add(NodeDraft {
        data_dir: Some(usb.join("zcash").display().to_string()),
        ..draft(Network::Testnet, "On the SSD")
    }))
    .await
    .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    let chain = node.state_dir().join("v27").join("testnet");
    fs::create_dir_all(&chain).expect("a chain");
    let block = chain.join("000001.sst");
    fs::write(&block, b"blocks").expect("a block file");
    earlier_history(SeriesFiles::node(&node.paths));
    let files = SeriesFiles::node(&node.paths);
    let away = fx.dir.path().join("usb-away");
    fs::rename(&usb, &away).expect("the disk is unplugged");

    let err = within(fx.registry.delete_data(&added.id))
        .await
        .expect_err("nothing was deleted");
    assert!(
        err.to_string()
            .contains(&node.data_dir().display().to_string()),
        "{err}"
    );
    for kept in [&files.dir, &files.node_json, &files.runs_jsonl] {
        assert!(kept.exists(), "{kept:?} is kept");
    }

    let err = within(fx.registry.remove(&added.id, true))
        .await
        .expect_err("the chain stays on the disk");
    assert!(
        matches!(
            &err,
            NodeError::LeftBehind { path, .. } if *path == node.state_dir().display().to_string()
        ),
        "{err}"
    );
    assert!(
        fx.registry.node(&added.id).is_err(),
        "the node left the list"
    );
    assert!(node.paths.data_dir().exists(), "its folder stays");
    for kept in [&files.dir, &files.node_json, &files.runs_jsonl] {
        assert!(kept.exists(), "{kept:?} is kept");
    }
    fs::rename(&away, &usb).expect("the disk is back");
    assert!(block.exists(), "the chain is still on the disk");
    within(fx.registry.shutdown()).await;
}

/// A removal saves the list before it deletes anything, so what cannot be
/// deleted leaves the node off the list, named in the error, with its
/// folder keeping its id from a new node.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_leaves_the_list_first_and_names_what_it_could_not_delete() {
    use std::os::unix::fs::PermissionsExt;

    use launcher_core::firstrun;

    let fx = fixture().await;
    let added = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    // A folder in the chain state whose files cannot be removed.
    let locked = node.state_dir().join("v29").join("testnet");
    fs::create_dir_all(&locked).expect("a chain");
    fs::write(locked.join("000001.sst"), b"blocks").expect("a block file");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("lock it");
    if fs::write(locked.join("probe"), b"").is_ok() {
        // Permissions do not bind this user (root): nothing to test.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");
        within(fx.registry.shutdown()).await;
        return;
    }

    let err = within(fx.registry.remove(&added.id, true))
        .await
        .expect_err("the locked folder stays");
    // The chain state was moved aside before it was deleted.
    let trash = firstrun::trash_dir(&node.state_dir());
    fs::set_permissions(
        trash.join("v29").join("testnet"),
        fs::Permissions::from_mode(0o700),
    )
    .expect("unlock");
    assert!(
        matches!(
            &err,
            NodeError::LeftBehind { name, path, .. }
                if name == "Zebra · Testnet" && *path == trash.display().to_string()
        ),
        "{err}"
    );
    assert!(!node.state_dir().exists());
    assert!(
        fx.registry.node(&added.id).is_err(),
        "the node left the list"
    );
    assert_eq!(fx.settings.nodes().len(), 1, "and launcher.json");
    assert!(node.paths.data_dir().exists(), "its folder stays");
    let next = within(fx.registry.add(draft(Network::Testnet, "Next")))
        .await
        .expect("add");
    assert_eq!(
        next.id.as_str(),
        "zebrad-testnet-2",
        "the folder keeps its id"
    );

    // What an earlier deletion of the next node's state left cannot be
    // removed either, and zebrad made a new state since: the deletion stops
    // at the leftover, so the whole state stays, and the error names it.
    let state = fx.registry.node(&next.id).expect("lookup").state_dir();
    let leftover = firstrun::trash_dir(&state).join("v29").join("testnet");
    fs::create_dir_all(&leftover).expect("a leftover");
    fs::write(leftover.join("000001.sst"), b"blocks").expect("a block file");
    fs::set_permissions(&leftover, fs::Permissions::from_mode(0o500)).expect("lock it");
    fs::create_dir_all(state.join("v29")).expect("a new state");
    let err = within(fx.registry.remove(&next.id, true))
        .await
        .expect_err("the leftover stays");
    fs::set_permissions(&leftover, fs::Permissions::from_mode(0o700)).expect("unlock");
    assert!(
        matches!(
            &err,
            NodeError::LeftBehind { name, path, why }
                if name == "Next"
                    && *path == state.display().to_string()
                    && why.contains("state.deleting")
        ),
        "{err}"
    );
    assert!(state.join("v29").is_dir(), "the new state stays");
    within(fx.registry.shutdown()).await;
}

/// What deletions of chain states that a quit cut short left in
/// `state.deleting` goes at the next launch, in the background: next to a
/// listed node's state, next to the launcher's own (a removed first node's)
/// and in a removed node's folder, which no listed node owns. The new state
/// and the rest of the folders stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_deletes_what_a_cut_short_deletion_left() {
    use launcher_core::firstrun;

    let fx = fixture().await;
    let added = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    let first = fx.registry.first().expect("first");
    within(fx.registry.shutdown()).await;
    drop(fx.registry);
    drop(fx.settings);

    let removed = fx.paths.nodes_dir().join("zebrad-testnet-7");
    let trashes: Vec<_> = [node.state_dir(), first.state_dir(), removed.join("state")]
        .iter()
        .map(|state| firstrun::trash_dir(state))
        .collect();
    for trash in &trashes {
        let chain = trash.join("v27").join("testnet");
        fs::create_dir_all(&chain).expect("a leftover");
        fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");
    }
    // zebrad made a new state next to the leftover.
    fs::create_dir_all(node.state_dir().join("v27")).expect("a new state");
    fs::write(removed.join("zebrad.toml"), b"").expect("a removed node's config");

    let settings = SettingsStore::open(&fx.paths).expect("reopen");
    let registry =
        registry::spawn(config(&fx.paths, nothing_in_use), settings.clone()).expect("Zeal opens");
    within(async {
        while trashes
            .iter()
            .any(|trash| fs::symlink_metadata(trash).is_ok())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(node.state_dir().join("v27").is_dir(), "the new state stays");
    assert!(
        removed.join("zebrad.toml").exists(),
        "and the removed node's folder"
    );
    within(registry.shutdown()).await;
}

/// Sweep 5 W21: a removal with data of a node in a chosen data folder, cut
/// short once its chain state was moved aside, leaves `state.deleting` in that
/// folder, which no listed node names. The next launch deletes it all the same.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_deletes_what_a_cut_short_removal_left_in_a_chosen_folder() {
    use std::os::unix::fs::PermissionsExt;

    use launcher_core::firstrun;

    let fx = fixture().await;
    let big = fx.dir.path().join("big-disk");
    let added = within(fx.registry.add(NodeDraft {
        data_dir: Some(big.display().to_string()),
        ..draft(Network::Testnet, "Old")
    }))
    .await
    .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    // A folder in the chain state whose files cannot be removed: the deletion
    // stops once the state was moved aside, as a quit there would.
    let locked = node.state_dir().join("v29").join("testnet");
    fs::create_dir_all(&locked).expect("a chain");
    fs::write(locked.join("000001.sst"), b"blocks").expect("a block file");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("lock it");
    if fs::write(locked.join("probe"), b"").is_ok() {
        // Permissions do not bind this user (root): nothing to test.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");
        within(fx.registry.shutdown()).await;
        return;
    }
    let err = within(fx.registry.remove(&added.id, true))
        .await
        .expect_err("the locked folder stays");
    assert!(matches!(&err, NodeError::LeftBehind { .. }), "{err}");
    let trash = firstrun::trash_dir(&node.state_dir());
    fs::set_permissions(
        trash.join("v29").join("testnet"),
        fs::Permissions::from_mode(0o700),
    )
    .expect("unlock");
    within(fx.registry.shutdown()).await;
    drop(fx.registry);
    drop(fx.settings);

    let settings = SettingsStore::open(&fx.paths).expect("reopen");
    let registry =
        registry::spawn(config(&fx.paths, nothing_in_use), settings.clone()).expect("Zeal opens");
    within(async {
        while fs::symlink_metadata(&trash).is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(big.exists(), "the chosen folder stays");
    // Its entry leaves `deleting.json` once the trash is empty.
    within(async {
        while fs::read_to_string(fx.paths.deleting_file()).is_ok_and(|json| json.trim() != "[]") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    within(registry.shutdown()).await;
}

/// Sweep 5 W21: a launch while the chosen data folder of a cut-short removal is
/// missing (its disk unplugged, or the mount it is in not mounted) keeps that
/// removal in `deleting.json`: its trash is still on that disk. The launch once
/// the folder is back deletes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_keeps_a_removal_whose_chosen_folder_is_missing() {
    use launcher_core::firstrun;

    let fx = fixture().await;
    within(fx.registry.shutdown()).await;
    drop(fx.registry);
    drop(fx.settings);
    let away = fx.dir.path().join("unplugged");
    let here = fx.dir.path().join("plugged");
    let state = |folder: &Path| folder.join("state");
    let entry = |folder: &Path| serde_json::json!({ "state": state(folder), "roots": [folder] });
    fs::create_dir_all(firstrun::trash_dir(&state(&here)).join("v29")).expect("trash here");
    fs::create_dir_all(fx.paths.deleting_file().parent().expect("in a folder")).expect("folder");
    fs::write(
        fx.paths.deleting_file(),
        serde_json::to_vec(&[entry(&away), entry(&here)]).expect("json"),
    )
    .expect("deleting.json");
    let saved = || fs::read_to_string(fx.paths.deleting_file()).expect("deleting.json reads");
    // Compares parsed paths: JSON doubles every backslash of a Windows path.
    let noted = |folder: &Path| {
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(&saved()).expect("deleting.json parses");
        entries
            .iter()
            .any(|e| e["state"] == serde_json::json!(state(folder)))
    };

    let settings = SettingsStore::open(&fx.paths).expect("reopen");
    let registry =
        registry::spawn(config(&fx.paths, nothing_in_use), settings.clone()).expect("Zeal opens");
    // The sweep took out the entry it emptied.
    within(async {
        while noted(&here) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        noted(&away),
        "the removal on the missing disk stays noted: {}",
        saved()
    );
    within(registry.shutdown()).await;
    drop(registry);
    drop(settings);

    // The disk is back.
    let trash = firstrun::trash_dir(&state(&away));
    fs::create_dir_all(trash.join("v29")).expect("trash on the disk");
    let settings = SettingsStore::open(&fx.paths).expect("reopen");
    let registry =
        registry::spawn(config(&fx.paths, nothing_in_use), settings.clone()).expect("Zeal opens");
    within(async {
        while fs::symlink_metadata(&trash).is_ok() || saved().trim() != "[]" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    within(registry.shutdown()).await;
}

/// A `state` link whose folder was deleted by hand does not keep its node's
/// folder, and so its id, from going with the node.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_deletes_a_state_link_that_leads_nowhere() {
    let fx = fixture().await;
    let added = within(fx.registry.add(draft(Network::Testnet, "Linked")))
        .await
        .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    let state = node.state_dir();
    let _ = fs::remove_dir_all(&state);
    std::os::unix::fs::symlink(node.paths.data_dir().join("chains/testnet"), &state)
        .expect("a link to a folder that is gone");

    assert_eq!(within(fx.registry.remove(&added.id, true)).await, Ok(0));
    assert!(
        !node.paths.data_dir().exists(),
        "the node's folder goes with the link"
    );
    let next = within(fx.registry.add(draft(Network::Testnet, "Next")))
        .await
        .expect("add");
    assert_eq!(next.id, added.id, "and frees its id");
    within(fx.registry.shutdown()).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_folder_stays_out_of_reach_while_a_removal_deletes_it() {
    use std::os::unix::fs::PermissionsExt;

    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    let big = fx.dir.path().join("big-disk");
    let added = within(fx.registry.add(NodeDraft {
        data_dir: Some(big.display().to_string()),
        ..draft(Network::Testnet, "Old")
    }))
    .await
    .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    let chain = big.join("state").join("state").join("v29").join("testnet");
    fs::create_dir_all(&chain).expect("a chain");
    fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");
    // The deletion takes a while: the node's own folder holds a folder whose files
    // cannot be removed, which the removal retries for a moment before it reports it.
    let locked = node.paths.data_dir().join("locked");
    fs::create_dir_all(&locked).expect("a folder");
    fs::write(locked.join("file"), b"").expect("a file");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("lock it");
    if fs::write(locked.join("probe"), b"").is_ok() {
        // Permissions do not bind this user (root): nothing to test.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");
        within(fx.registry.shutdown()).await;
        return;
    }

    let mut nodes = fx.registry.watch_nodes();
    let registry = fx.registry.clone();
    let id = added.id.clone();
    let removal = tokio::spawn(async move { registry.remove(&id, true).await });
    within(nodes.wait_for(|nodes| nodes.len() == 1))
        .await
        .expect("the node left the list");
    // Its files are being deleted: its data folder is no other node's yet.
    let err = within(fx.registry.add(NodeDraft {
        data_dir: Some(big.display().to_string()),
        ..draft(Network::Testnet, "New")
    }))
    .await
    .expect_err("the old node's data is being deleted there");
    assert!(!removal.is_finished(), "the deletion still runs");
    assert!(
        matches!(&err, NodeError::DataDirDeleting { holder, .. } if holder == "Old"),
        "{err}"
    );
    let err = within(
        fx.registry
            .choose_data_dir(&first.id, &big.display().to_string()),
    )
    .await
    .expect_err("the old node's data is being deleted there");
    assert!(
        matches!(&err, NodeError::DataDirDeleting { holder, .. } if holder == "Old"),
        "{err}"
    );

    // Once the removal has ended, the folder is free.
    let removed = within(removal).await.expect("the removal task");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");
    assert!(
        matches!(&removed, Err(NodeError::LeftBehind { .. })),
        "{removed:?}"
    );
    assert!(!big.join("state").exists(), "the old chain is gone");
    within(fx.registry.add(NodeDraft {
        data_dir: Some(big.display().to_string()),
        ..draft(Network::Testnet, "New")
    }))
    .await
    .expect("the folder is free again");
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zebrad_left_by_an_earlier_launcher_run_keeps_its_node_from_being_removed() {
    let fx = fixture().await;
    let added = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    let chain = node.state_dir().join("v29").join("testnet");
    fs::create_dir_all(&chain).expect("a chain");
    fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");
    // A zebrad "left behind" by an earlier run: started outside the
    // supervisor, with the node's pid file naming it.
    let mut orphan = std::process::Command::new(fake_zebrad())
        .args([
            "-c",
            &node.paths.zebrad_config().display().to_string(),
            "start",
        ])
        .env("FAKE_ZEBRAD_MODE", "ok")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn the orphan");
    pidfile::write(&node.paths.pidfile(), orphan.id(), &fake_zebrad()).expect("pid file");

    let refused = within(fx.registry.remove(&added.id, true))
        .await
        .expect_err("the orphan is still running");
    assert!(
        refused
            .to_string()
            .contains(&format!("(pid {})", orphan.id())),
        "{refused}"
    );
    assert!(fx.registry.node(&added.id).is_ok(), "the node stays listed");
    assert_eq!(fx.settings.nodes().len(), 2);
    assert!(chain.join("000001.sst").exists(), "with its data");

    // Once it is gone, the node can go.
    orphan.kill().expect("kill the orphan");
    orphan.wait().expect("reap the orphan");
    within(fx.registry.remove(&added.id, true))
        .await
        .expect("removed");
    assert!(!chain.exists());
    within(fx.registry.shutdown()).await;
}

/// Sweep 4 V3: on macOS a zebrad outlives a force-quit Zeal and keeps the
/// chain open. Delete node data looked only at the phase, which reads
/// Stopped, so it deleted the chain and the history and said so, while that
/// zebrad kept the files' space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zebrad_left_by_an_earlier_launcher_run_keeps_its_node_data_from_being_deleted() {
    let fx = fixture().await;
    let added = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    let chain = node.state_dir().join("v29").join("testnet");
    fs::create_dir_all(&chain).expect("a chain");
    fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");
    fs::write(node.paths.runs_jsonl(), b"").expect("a history");
    let mut orphan = std::process::Command::new(fake_zebrad())
        .args([
            "-c",
            &node.paths.zebrad_config().display().to_string(),
            "start",
        ])
        .env("FAKE_ZEBRAD_MODE", "ok")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn the orphan");
    pidfile::write(&node.paths.pidfile(), orphan.id(), &fake_zebrad()).expect("pid file");

    let refused = within(fx.registry.delete_data(&added.id)).await;
    orphan.kill().expect("kill the orphan");
    orphan.wait().expect("reap the orphan");
    let refused = refused.expect_err("the orphan was still running");
    assert!(
        refused
            .to_string()
            .contains(&format!("(pid {})", orphan.id())),
        "{refused}"
    );
    assert!(chain.join("000001.sst").exists(), "the chain stays");
    assert!(node.paths.runs_jsonl().exists(), "and its history");

    // Once it is gone, the data can go.
    within(fx.registry.delete_data(&added.id))
        .await
        .expect("deleted");
    assert!(!chain.exists());
    assert!(!node.paths.runs_jsonl().exists());
    within(fx.registry.shutdown()).await;
}

/// V3 review: the refusals of Delete node data and Remove named "a zebrad" for every node, so a
/// zakurad left by an earlier run was one the user could not find under that name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zakurad_left_by_an_earlier_launcher_run_is_named_as_zakurad() {
    let fx = fixture().await;
    let (_link, zakurad) = fake_named("zakurad");
    let mut ports = zebrad_ports();
    ports.push(NodePort {
        role: PortRole::Quic,
        port: free_ports(1)[0],
    });
    let added = within(fx.registry.add(NodeDraft {
        kind: NodeKind::Zakura,
        ports: Some(ports),
        program: NodeProgram::File {
            path: zakurad.display().to_string(),
        },
        ..draft(Network::Mainnet, "Zakura · Mainnet")
    }))
    .await
    .expect("add");
    let node = fx.registry.node(&added.id).expect("lookup");
    let mut orphan = std::process::Command::new(&zakurad)
        .args([
            "-c",
            &node.paths.zebrad_config().display().to_string(),
            "start",
        ])
        .env("FAKE_ZEBRAD_MODE", "ok")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn the orphan");
    pidfile::write(&node.paths.pidfile(), orphan.id(), &zakurad).expect("pid file");

    let deleting = within(fx.registry.delete_data(&added.id)).await;
    let removing = within(fx.registry.remove(&added.id, true)).await;
    orphan.kill().expect("kill the orphan");
    orphan.wait().expect("reap the orphan");
    let expected = format!(
        "a zakurad from an earlier launcher run is still running (pid {})",
        orphan.id()
    );
    for refused in [
        deleting.expect_err("the orphan was still running"),
        removing.expect_err("the orphan was still running"),
    ] {
        let refused = refused.to_string();
        assert!(refused.contains(&expected), "{refused}");
        assert!(!refused.contains("zebrad"), "{refused}");
    }
    within(fx.registry.shutdown()).await;
}

/// Sweep 4 V1: a start refused because a zebrad from an earlier launcher
/// run still holds the node leaves it stopped, and the list the tray reads
/// had only the phase: it counted the node as stopped and offered Start all,
/// which was refused again without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_list_shows_a_zebrad_left_by_an_earlier_launcher_run() {
    let fx = fixture().await;
    let node = fx.registry.first().expect("the first node");
    let mut orphan = std::process::Command::new(fake_zebrad())
        .args([
            "-c",
            &node.paths.zebrad_config().display().to_string(),
            "start",
        ])
        .env("FAKE_ZEBRAD_MODE", "ok")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn the orphan");
    pidfile::write(&node.paths.pidfile(), orphan.id(), &fake_zebrad()).expect("pid file");

    let refused = within(node.start(&done(), StartOptions::default()))
        .await
        .expect_err("the orphan is still running");
    assert!(
        refused
            .to_string()
            .contains(&format!("(pid {})", orphan.id())),
        "{refused}"
    );
    let mut summaries = fx.registry.watch_summaries();
    let stale = |stale: bool| {
        let id = node.id.clone();
        move |all: &Vec<registry::NodeSummary>| {
            (all.iter()).any(|s| s.info.id == id && s.phase == Phase::Stopped && s.stale == stale)
        }
    };
    within(summaries.wait_for(stale(true)))
        .await
        .expect("the registry runs");

    // Once it is gone, the node is stopped and nothing more.
    orphan.kill().expect("kill the orphan");
    orphan.wait().expect("reap the orphan");
    within(summaries.wait_for(stale(false)))
        .await
        .expect("the registry runs");
    within(fx.registry.shutdown()).await;
}

/// Pids are reused: the pid an earlier launcher run recorded for one node
/// can belong to the zebrad this launcher now runs for another node, from
/// the same binary (nodes on one channel share it). That zebrad is no
/// leftover: the node starts and can be removed, and the other node's
/// zebrad is never terminated for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_nodes_zebrad_on_a_recorded_pid_is_not_a_leftover() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("the first node");
    let added = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let second = fx.registry.node(&added.id).expect("lookup");
    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("start the first node");
    let pid = first
        .supervisor
        .status()
        .pid
        .expect("the first node's zebrad");
    // The second node's pid file, left by an earlier run an hour ago, names
    // the first node's zebrad now.
    let recorded = || {
        let path = second.paths.pidfile();
        pidfile::write(&path, pid, &fake_zebrad()).expect("pid file");
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(3600)))
            .expect("backdate the pid file");
    };
    let first_still_runs = |when: &str| {
        let status = first.supervisor.status();
        assert_eq!(status.phase, Phase::Running, "{when}");
        assert_eq!(status.pid, Some(pid), "{when}");
        assert!(pidfile::is_alive(pid), "{when}");
    };

    recorded();
    within(second.start(&done(), StartOptions::default()))
        .await
        .expect("the second node starts");
    assert_eq!(second.supervisor.status().stale, None);
    first_still_runs("after a plain start");
    within(second.supervisor.stop())
        .await
        .expect("stop the second node");

    recorded();
    within(second.start(
        &done(),
        StartOptions {
            kill_stale: true,
            ..StartOptions::default()
        },
    ))
    .await
    .expect("the second node starts");
    first_still_runs("after a start that terminates a leftover");
    within(second.supervisor.stop())
        .await
        .expect("stop the second node");

    recorded();
    within(fx.registry.remove(&added.id, true))
        .await
        .expect("the second node is removed");
    first_still_runs("after the removal");
    within(fx.registry.shutdown()).await;
}

// Unix: a stop on Windows ends zebrad's job at once, so no node ignores it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_being_removed_does_not_count_as_the_one_that_stays() {
    // The node called "Slow" ignores the stop request: its removal waits out
    // the stop grace before the kill.
    let fx = fixture_from(true, |paths| {
        config_with_modes(paths, nothing_in_use, |spec| {
            if spec.name == "Slow" {
                "hang-on-signal"
            } else {
                "ok"
            }
        })
    })
    .await;
    let first = fx.registry.first().expect("first");
    let chain = first.state_dir().join("v29").join("mainnet");
    fs::create_dir_all(&chain).expect("a chain");
    fs::write(chain.join("000001.sst"), b"blocks").expect("a block file");
    let slow = within(fx.registry.add(draft(Network::Testnet, "Slow")))
        .await
        .expect("add");
    within(
        fx.registry
            .node(&slow.id)
            .expect("lookup")
            .start(&done(), StartOptions::default()),
    )
    .await
    .expect("start");
    let removal = tokio::spawn({
        let registry = fx.registry.clone();
        let id = slow.id.clone();
        async move { registry.remove(&id, true).await }
    });
    wait_for(&fx.registry, &slow.id, "the removal's stop", |s| {
        s.phase == Phase::Stopping
    })
    .await;

    // The other node is the one that stays: it cannot go as well.
    assert_eq!(
        within(fx.registry.remove(&first.id, true)).await,
        Err(NodeError::LastNode(first.spec().name))
    );
    assert!(chain.join("000001.sst").exists(), "its data is untouched");
    within(removal)
        .await
        .expect("join")
        .expect("the slow node is removed");
    assert_eq!(fx.registry.infos(), vec![first.info()]);
    assert_eq!(fx.settings.nodes().len(), 1);
    assert!(chain.join("000001.sst").exists());
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_run_gives_the_first_node_its_networks_id_and_ports() {
    let fx = fixture_with(false, nothing_in_use).await;
    let first = fx.registry.first().expect("first");
    assert_eq!(first.id.as_str(), "zebrad-mainnet");
    let to_testnet = NodeUpdate {
        network: Some(Network::Testnet),
        ..NodeUpdate::default()
    };
    let info = within(fx.registry.update(&first.id, to_testnet))
        .await
        .expect("the first run picks Testnet");
    assert_eq!(info.id.as_str(), "zebrad-testnet");
    assert_eq!(info.name, "Zebra · Testnet");
    assert_eq!(info.ports, NodeKind::Zebrad.default_ports(Network::Testnet));
    let renamed = fx.registry.node(&info.id).expect("the new id");
    assert_ne!(renamed.serial, first.serial, "a new handle");
    assert!(fx.registry.node(&first.id).is_err());
    let toml = fs::read_to_string(renamed.paths.zebrad_config()).expect("zebrad.toml");
    assert!(toml.contains("network = \"Testnet\""), "{toml}");
    assert!(toml.contains("listen_addr = \"127.0.0.1:18232\""), "{toml}");
    assert_eq!(
        config::read_p2p_port(&renamed.paths, Network::Testnet),
        18233,
        "{toml}"
    );

    // Once the first run is done the id stays.
    within(fx.settings.update(|s| s.first_run_done = true))
        .await
        .expect("first run done");
    let back = within(fx.registry.update(
        &info.id,
        NodeUpdate {
            network: Some(Network::Mainnet),
            ..NodeUpdate::default()
        },
    ))
    .await
    .expect("back to Mainnet");
    assert_eq!(back.id.as_str(), "zebrad-testnet");
    assert_eq!(back.network, Network::Mainnet);
    assert_eq!(back.name, "Zebra · Mainnet");
    within(fx.registry.shutdown()).await;
}

/// A tree reader whose every read fails, as on malformed `/proc` text.
struct Unreadable;

impl resources::Reader for Unreadable {
    fn tree(
        &self,
        _probe: &TreeProbe,
        _sticky: &[resources::Identity],
    ) -> std::io::Result<resources::TreeReading> {
        Err(std::io::Error::other("malformed /proc text"))
    }
}

/// bugs-deferred rows 21 and 22: the first run's switch to Testnet renames the first node from
/// zebrad-mainnet to zebrad-testnet, and the node keeps its runtime: the ResourceHub's watch of
/// it, its supervisor, the supervisor's log-file writer, its RPC monitor and its metrics poller.
/// What they log then names zebrad-testnet: the app routes a line naming zebrad-mainnet to no
/// node, so it never reaches the renamed node's log, and once a Mainnet node is added under that
/// id it lands in that node's log and counts as its problem. Here the reader fails, and the pid
/// file is a directory, which can be neither read nor written nor removed: each start and stop
/// warns, in the hub and in the supervisor.
#[tokio::test]
async fn a_renamed_first_nodes_warnings_name_its_new_id() {
    // The runtime has one thread, so this subscriber sees what every task logs.
    let (tx, mut warnings) = mpsc::unbounded_channel();
    let _default = tracing::subscriber::set_default(tracing_subscriber::registry().with(Lines {
        target: "launcher_core",
        level: Level::WARN,
        tx,
    }));
    let files = tempfile::tempdir().expect("tempdir");
    let pidfile = files.path().join("pid");
    fs::create_dir(&pidfile).expect("mkdir");
    let fx = fixture_from(false, move |paths| {
        let mut config = config(paths, nothing_in_use);
        config.reader = Arc::new(Unreadable);
        let fake = config.customize.take().expect("the fake's settings");
        config.customize = Some(Arc::new(move |spec, supervisor| {
            fake(spec, supervisor);
            // Testnet's default ports may be another program's: the fake waits before it binds
            // any, and the supervisor checks none.
            supervisor
                .command
                .env
                .push(("FAKE_ZEBRAD_PRE_HANDLER_DELAY_MS".into(), "60000".into()));
            let step = supervisor.before_spawn.take().expect("the node's step");
            supervisor.before_spawn = Some(BeforeSpawn(Arc::new(move |options| {
                (step.0)(options);
                Vec::new()
            })));
            supervisor.pidfile = Some(pidfile.clone());
        }));
        config
    })
    .await;
    let first = fx.registry.first().expect("the first node");
    assert_eq!(first.id.as_str(), "zebrad-mainnet");
    let to_testnet = NodeUpdate {
        network: Some(Network::Testnet),
        ..NodeUpdate::default()
    };
    let info = within(fx.registry.update(&first.id, to_testnet))
        .await
        .expect("the first run picks Testnet");
    assert_eq!(info.id.as_str(), "zebrad-testnet");
    let node = fx.registry.node(&info.id).expect("the new id");

    // The hub's warnings about a node's process tree, and the supervisor's.
    let in_hub = |line: &Line| line.target.starts_with("launcher_core::resources");
    let in_supervisor = |line: &Line| line.target.starts_with("launcher_core::supervisor");
    let both = |seen: &[Line]| {
        seen.iter().any(|line| in_hub(line) && line.node.is_some())
            && seen
                .iter()
                .any(|line| line.message.contains("could not read the zebrad pid file"))
    };
    // Other tests log from the same callsites on other threads, and one that registers a
    // callsite while this subscriber is being set can leave it out of the callsite's interest:
    // the line is lost. So the cache is rebuilt, and up to 3 runs are tried.
    let mut seen = Vec::new();
    // Started on the supervisor, not through the node: the program the node would resolve.
    within(
        node.supervisor
            .set_command(Ok((fake_zebrad(), NodeProgram::Bundled)), None),
    )
    .await
    .expect("the program is set");
    for _ in 0..3 {
        tracing::callsite::rebuild_interest_cache();
        // The fake waits, so the run never reaches Running: the start is sent, not awaited.
        // The pid file warns before the launch, and the run's first read fails after it.
        drop(
            within(node.supervisor.send_start(StartOptions::default()))
                .await
                .expect("the start is sent"),
        );
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while !both(&seen) {
                seen.push(warnings.recv().await.expect("the layer is alive"));
            }
        })
        .await;
        within(node.supervisor.stop()).await.expect("stop");
        seen.extend(std::iter::from_fn(|| warnings.try_recv().ok()));
        if both(&seen) {
            break;
        }
    }
    assert!(both(&seen), "{seen:?}");
    assert!(
        seen.iter()
            .any(|line| in_hub(line) && line.node.as_deref() == Some("zebrad-testnet")),
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|line| in_hub(line) && line.node.as_deref() == Some("zebrad-mainnet")),
        "a hub warning names the node's old id: {seen:?}"
    );
    for line in seen.iter().filter(|line| in_supervisor(line)) {
        assert_eq!(
            line.node.as_deref(),
            Some("zebrad-testnet"),
            "a supervisor warning names the node's old id, or none: {seen:?}"
        );
    }
    within(fx.registry.shutdown()).await;
}

/// The first run's switch to Testnet renames the first node, and the launcher's line that
/// says so is about the node, under its new id: a line about no node reaches no node's log,
/// and one naming zebrad-mainnet would reach that of a Mainnet node added under the old id.
#[tokio::test]
async fn the_first_nodes_rename_is_logged_about_its_new_id() {
    // The runtime has one thread, so this subscriber sees what the registry's actor logs.
    let (tx, mut lines) = mpsc::unbounded_channel();
    let _default = tracing::subscriber::set_default(tracing_subscriber::registry().with(Lines {
        target: "launcher_core::registry",
        level: Level::INFO,
        tx,
    }));
    // With one dispatcher registered, tracing-core asks only the default of the thread that
    // first reaches a callsite whether it is interested, and keeps the answer. With a second
    // dispatcher, idle, it asks every one registered.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let fx = fixture_from(false, |paths| config(paths, nothing_in_use)).await;
    let first = fx.registry.first().expect("the first node");
    let to_testnet = NodeUpdate {
        network: Some(Network::Testnet),
        ..NodeUpdate::default()
    };
    let info = within(fx.registry.update(&first.id, to_testnet))
        .await
        .expect("the first run picks Testnet");
    assert_eq!(info.id.as_str(), "zebrad-testnet");
    let renamed: Vec<Line> = std::iter::from_fn(|| lines.try_recv().ok())
        .filter(|line| line.message.contains("takes its network's id"))
        .collect();
    assert_eq!(renamed.len(), 1, "{renamed:?}");
    assert_eq!(renamed[0].node.as_deref(), Some("zebrad-testnet"));
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_node_keeps_its_network_until_it_is_stopped() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    let mut eos = fx.registry.eos_stats();
    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    within(eos.wait_for(|eos| matches!(eos, EosStats::Mainnet(Some(_)))))
        .await
        .expect("the Mainnet node's statistics");
    let to_testnet = NodeUpdate {
        network: Some(Network::Testnet),
        ..NodeUpdate::default()
    };
    let err = within(fx.registry.update(&first.id, to_testnet.clone()))
        .await
        .expect_err("zebrad runs Mainnet");
    assert!(err.to_string().contains("stop the node first"), "{err}");
    // Nothing changed: the node, its zebrad.toml, its herd and the end of support it reports.
    let info = first.info();
    assert_eq!(info.network, Network::Mainnet);
    assert_eq!(info.name, "Zebra · Mainnet");
    assert_eq!(fx.settings.nodes()[0].network, Network::Mainnet);
    let toml = fs::read_to_string(first.paths.zebrad_config()).expect("zebrad.toml");
    assert!(toml.contains("network = \"Mainnet\""), "{toml}");
    assert!(
        matches!(*eos.borrow(), EosStats::Mainnet(Some(_))),
        "the end of support stays known"
    );
    // Other changes do not wait for a stop.
    let renamed = within(fx.registry.update(
        &first.id,
        NodeUpdate {
            name: Some("Main".into()),
            ..NodeUpdate::default()
        },
    ))
    .await
    .expect("a new name");
    assert_eq!(renamed.name, "Main");

    // Stopped, it moves.
    within(first.supervisor.stop()).await.expect("stop");
    let moved = within(fx.registry.update(&first.id, to_testnet))
        .await
        .expect("a stopped node moves");
    assert_eq!(moved.network, Network::Testnet);
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_whose_log_file_cannot_be_opened_does_not_keep_zeal_from_opening() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    let first = NodeSpec {
        ports: zebrad_ports(),
        ..NodeSpec::first(Network::Mainnet)
    };
    let second = NodeSpec {
        id: id("zebrad-testnet"),
        layout: NodeLayout::Folder,
        ports: zebrad_ports(),
        ..NodeSpec::first(Network::Testnet)
    };
    within(settings.save_nodes(vec![first.clone(), second.clone()]))
        .await
        .expect("two nodes");
    within(settings.update(|s| s.first_run_done = true))
        .await
        .expect("first run");
    // The second node's zebrad.log cannot be opened for appending (as when a run as
    // root left it root's): here a folder is in its place.
    let log = paths.node_folder(&second.id).zebrad_log();
    fs::create_dir_all(&log).expect("a folder in its place");

    let registry =
        registry::spawn(config(&paths, nothing_in_use), settings.clone()).expect("Zeal opens");
    assert_eq!(registry.infos().len(), 2);
    // The node says why its output is not on disk, and runs.
    let node = registry.node(&second.id).expect("the second node");
    let history = within(node.supervisor.history_since(0))
        .await
        .expect("the supervisor runs");
    assert!(
        contains(&history, &log.display().to_string()),
        "{:#?}",
        messages(&history)
    );
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("it starts");
    let first = registry.node(&first.id).expect("the first node");
    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("so does the first");
    within(registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_list_and_its_changes_survive_a_restart() {
    let fx = fixture().await;
    let added = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let renamed = within(fx.registry.update(
        &added.id,
        NodeUpdate {
            name: Some("Test bench".into()),
            autostart: Some(false),
            ..NodeUpdate::default()
        },
    ))
    .await
    .expect("update");
    assert_eq!(renamed.name, "Test bench");
    assert!(!renamed.autostart);
    within(fx.registry.shutdown()).await;
    drop(fx.registry);
    drop(fx.settings);

    let settings = SettingsStore::open(&fx.paths).expect("reopen");
    let registry =
        registry::spawn(config(&fx.paths, nothing_in_use), settings.clone()).expect("registry");
    let infos = registry.infos();
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[1], renamed);
    assert_eq!(settings.nodes()[1].layout, NodeLayout::Folder);
    within(registry.shutdown()).await;
}

/// A node saved before Zeal gave nodes a health port gets one at the registry's start, probed
/// and out of every other node's way, and the list is saved with it once: the next start
/// finds nothing to give and leaves launcher.json as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_saved_without_a_health_port_gets_a_probed_one_saved_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    let without_health = || {
        let mut ports = zebrad_ports();
        ports.retain(|port| port.role != PortRole::Health);
        ports
    };
    let second = NodeSpec {
        id: id("zebrad-mainnet-2"),
        name: "Zebra · Mainnet 2".into(),
        layout: NodeLayout::Folder,
        ports: without_health(),
        ..NodeSpec::first(Network::Mainnet)
    };
    let first = NodeSpec {
        ports: without_health(),
        ..NodeSpec::first(Network::Mainnet)
    };
    within(settings.save_nodes(vec![first, second]))
        .await
        .expect("two nodes without a health port");
    // Another program holds the default, 8080.
    let in_use: fn(PortRole, u16) -> bool = |role, port| role == PortRole::Health && port == 8080;
    let registry = registry::spawn(config(&paths, in_use), settings.clone()).expect("registry");
    let specs: Vec<NodeSpec> = registry.nodes().iter().map(|node| node.spec()).collect();
    let health: Vec<u16> = specs
        .iter()
        .map(|spec| spec.port(PortRole::Health).expect("a health port"))
        .collect();
    assert!(!health.contains(&8080), "probed: {health:?}");
    let all: Vec<u16> = specs
        .iter()
        .flat_map(|spec| spec.ports.iter().map(|port| port.port))
        .collect();
    for port in &health {
        assert_eq!(all.iter().filter(|&p| p == port).count(), 1, "{all:?}");
    }
    within(async {
        while settings.nodes() != specs {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    within(registry.shutdown()).await;
    drop((registry, settings));

    let saved = || {
        let file = paths.settings_file();
        let modified = fs::metadata(&file).and_then(|meta| meta.modified());
        (
            fs::read(&file).expect("launcher.json"),
            modified.expect("a time"),
        )
    };
    let settings = SettingsStore::open(&paths).expect("reopen");
    let before = saved();
    let registry = registry::spawn(config(&paths, in_use), settings.clone()).expect("registry");
    assert_eq!(settings.nodes(), specs, "the ports stay");
    // Anything the start sent the actor is done once it answers this.
    within(registry.take_stopped_for_update()).await;
    within(registry.shutdown()).await;
    assert!(saved() == before, "the second start saved nothing");
}

/// A node stopping on its way to a start (a restart, a config apply) runs
/// again without the user: an update that stops it must bring it back. A
/// node the user stops is left stopped.
// Unix: a stop on Windows ends zebrad's job at once, so no node ignores it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_brings_back_a_node_it_stops_halfway_through_a_restart() {
    // zebrad ignores the stop request, so the node stays Stopping until the
    // supervisor kills it after the grace period (3 s).
    let fx = fixture_from(true, |paths| {
        config_with_modes(paths, nothing_in_use, |_| "hang-on-signal")
    })
    .await;
    let node = fx.registry.first().expect("first");
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start");

    let restart = tokio::spawn({
        let node = node.clone();
        async move { node.restart(&done()).await }
    });
    wait_for(&fx.registry, &node.id, "stopping", |status| {
        status.phase == Phase::Stopping
    })
    .await;
    assert_eq!(
        fx.registry.running_nodes(),
        std::slice::from_ref(&node.id),
        "what the marker lists: the restart starts it again"
    );
    within(fx.registry.stop_for_update())
        .await
        .expect("stop for the update");
    assert_eq!(
        within(fx.registry.take_stopped_for_update()).await,
        std::slice::from_ref(&node.id),
        "a failed install brings it back"
    );
    within(restart)
        .await
        .expect("the restart task")
        .expect("a stop ends a restart, which did not fail");
    // The update's stop came last, so the restart did not start zebrad during the install.
    assert_eq!(node.supervisor.status().phase, Phase::Stopped);
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start");

    // Stopped by the user: not brought back.
    let stop = tokio::spawn({
        let node = node.clone();
        async move { node.supervisor.stop().await }
    });
    wait_for(&fx.registry, &node.id, "stopping", |status| {
        status.phase == Phase::Stopping
    })
    .await;
    assert!(fx.registry.running_nodes().is_empty());
    within(fx.registry.stop_for_update())
        .await
        .expect("stop for the update");
    assert!(
        within(fx.registry.take_stopped_for_update())
            .await
            .is_empty()
    );
    within(stop).await.expect("the stop task").expect("stopped");
    within(fx.registry.shutdown()).await;
}

/// While an update installs, no start (the tray's, the UI's) runs a node: on Windows the
/// installer could not replace a bundled zebrad that runs. A failed install lets starts again,
/// whether it brings nodes back or none ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_refuses_starts_until_its_install_ended() {
    let fx = fixture().await;
    let node = fx.registry.first().expect("first");
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    within(fx.registry.stop_for_update())
        .await
        .expect("stop for the update");
    let refused = within(node.start(&done(), StartOptions::default())).await;
    assert!(
        matches!(refused, Err(StartError::Refused(_))),
        "{refused:?}"
    );
    assert_eq!(node.supervisor.status().phase, Phase::Stopped);
    // The failed install brings the node back.
    within(fx.registry.take_stopped_for_update()).await;
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start after the failed install");

    // No node ran: the failed install only lets starts again.
    within(node.supervisor.stop()).await.expect("stop");
    within(fx.registry.stop_for_update())
        .await
        .expect("stop for the update");
    let refused = within(node.start(&done(), StartOptions::default())).await;
    assert!(
        matches!(refused, Err(StartError::Refused(_))),
        "{refused:?}"
    );
    within(fx.registry.allow_starts()).await;
    within(node.start(&done(), StartOptions::default()))
        .await
        .expect("start after the failed install");
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_stops_the_running_nodes_and_remembers_them_once() {
    let fx = fixture().await;
    let second = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let first = fx.registry.first().expect("first");
    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    assert_eq!(
        fx.registry.running_nodes(),
        std::slice::from_ref(&first.id),
        "what the marker lists"
    );
    within(fx.registry.stop_for_update())
        .await
        .expect("stop all");
    assert_eq!(first.supervisor.status().phase, Phase::Stopped);
    assert!(fx.registry.running_nodes().is_empty());
    let stopped = within(fx.registry.take_stopped_for_update()).await;
    assert_eq!(
        stopped,
        std::slice::from_ref(&first.id),
        "only the running node comes back"
    );
    assert!(
        within(fx.registry.take_stopped_for_update())
            .await
            .is_empty()
    );
    assert_eq!(
        fx.registry
            .node(&second.id)
            .unwrap()
            .supervisor
            .status()
            .phase,
        Phase::Stopped
    );

    // A node removed since its id was noted is not brought back.
    let noted = [second.id.clone(), first.id.clone()];
    let ids = |nodes: Vec<registry::NodeHandle>| -> Vec<NodeId> {
        nodes.into_iter().map(|node| node.id).collect()
    };
    assert_eq!(
        ids(fx.registry.nodes_of(&noted)),
        noted,
        "in the order noted"
    );
    within(fx.registry.remove(&second.id, false))
        .await
        .expect("remove");
    assert_eq!(
        ids(fx.registry.nodes_of(&noted)),
        std::slice::from_ref(&first.id)
    );
    within(fx.registry.shutdown()).await;
}

/// A launcher line, as the app's notes layer hands it to the registry.
fn launcher_note(message: &str) -> Note {
    Note {
        at: SystemTime::now(),
        level: LogLevel::Info,
        target: "zeal::test".into(),
        message: message.into(),
    }
}

/// `node`'s ring once it holds `needle`. A supervisor takes notes in the
/// order they were sent, so one sent before `needle` and missing by then
/// never comes.
async fn ring_once_noted(node: &registry::NodeHandle, needle: &str) -> Vec<Arc<LogLine>> {
    support::within_limit(LIMIT, needle, async {
        loop {
            let lines = node.supervisor.history_since(0).await.expect("history");
            if contains(&lines, needle) {
                return lines;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// `node`'s zebrad.log, once the registry's shutdown closed it.
fn log_file(node: &registry::NodeHandle) -> String {
    fs::read_to_string(node.paths.zebrad_log()).expect("the supervisor wrote its notes there")
}

/// A launcher note about a node reaches that node's log and no other, and one about no node,
/// about Zeal, reaches no node's log: the launcher log has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_for_a_node_reaches_only_its_log() {
    let fx = fixture().await;
    let second = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let first = fx.registry.first().expect("first");
    let second = fx.registry.node(&second.id).expect("lookup");
    // Sent before the first node's own note: by the time its ring holds that, it would hold
    // these too.
    fx.registry.note(None, launcher_note("about no node"));
    fx.registry
        .note(Some(&second.id), launcher_note("about the second node"));
    fx.registry
        .note(Some(&first.id), launcher_note("about the first node"));
    let ring = ring_once_noted(&first, "about the first node").await;
    for other in ["about the second node", "about no node"] {
        assert!(!contains(&ring, other), "{:#?}", messages(&ring));
    }
    let ring = ring_once_noted(&second, "about the second node").await;
    assert!(!contains(&ring, "about no node"), "{:#?}", messages(&ring));
    // The shutdown follows the notes, so the files hold every note they get.
    within(fx.registry.shutdown()).await;
    for (node, own, other) in [
        (&first, "about the first node", "about the second node"),
        (&second, "about the second node", "about the first node"),
    ] {
        let file = log_file(node);
        assert!(file.contains(own), "{}: {file}", node.id);
        for absent in [other, "about no node"] {
            assert!(!file.contains(absent), "{}: {file}", node.id);
        }
    }
}

/// The bridge's log forwarder for `node`, as `subscribe_logs` starts it in a new subscription
/// of the registry's: the messages of the lines it sends go to the receiver, and the task ends
/// with its pump.
fn forward_logs(
    registry: &RegistryHandle,
    node: &registry::NodeHandle,
) -> (mpsc::UnboundedReceiver<String>, tokio::task::JoinHandle<()>) {
    let turn = registry.new_log_subscription();
    let supervisor = node.supervisor.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let subscription = supervisor.subscribe().await.expect("the supervisor runs");
        let send =
            |batch: Vec<LogLine>| batch.into_iter().all(|line| tx.send(line.message).is_ok());
        let replaced = turn.clone().replaced();
        let current = move || turn.is_current();
        pump_logs(subscription, send, current, replaced).await;
    });
    (rx, task)
}

/// The messages a forwarder that ended sent and were not received yet.
async fn rest(lines: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
    let mut rest = Vec::new();
    // The forwarder's sender went with its task, so this ends once the queue is empty.
    while let Some(message) = lines.recv().await {
        rest.push(message);
    }
    rest
}

/// Waits until a line whose message contains `needle` comes out of a forwarder.
async fn received(lines: &mut mpsc::UnboundedReceiver<String>, needle: &str) {
    support::within_limit(LIMIT, needle, async {
        while let Some(message) = lines.recv().await {
            if message.contains(needle) {
                return;
            }
        }
        panic!("the forwarder ended before {needle:?}");
    })
    .await;
}

/// One window streams one node's log at a time (DESIGN-M3-M6 §2.4): a subscription to
/// another node ends the one before, which sends nothing more, and ending the subscriptions
/// ends the last one, each at once, though its node logs nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_subscription_ends_the_previous_one_for_another_node() {
    let fx = fixture().await;
    let second = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let first = fx.registry.first().expect("first");
    let second = fx.registry.node(&second.id).expect("lookup");

    let (mut first_lines, first_task) = forward_logs(&fx.registry, &first);
    fx.registry
        .note(Some(&first.id), launcher_note("first, while shown"));
    received(&mut first_lines, "first, while shown").await;

    let (mut second_lines, second_task) = forward_logs(&fx.registry, &second);
    // The first node logs nothing more: its forwarder ends anyway, and lets go of its channel
    // with nothing more sent.
    support::within_limit(LIMIT, "the first node's forwarder", first_task)
        .await
        .expect("the forwarder did not panic");
    assert_eq!(rest(&mut first_lines).await, Vec::<String>::new());
    fx.registry
        .note(Some(&second.id), launcher_note("second, while shown"));
    received(&mut second_lines, "second, while shown").await;
    assert!(
        !second_task.is_finished(),
        "the shown node's forwarder goes on"
    );

    // No node page is shown: the last subscription ends too, with no line from its node.
    fx.registry.end_log_subscription();
    support::within_limit(LIMIT, "the second node's forwarder", second_task)
        .await
        .expect("the forwarder did not panic");
    assert_eq!(rest(&mut second_lines).await, Vec::<String>::new());
    within(fx.registry.shutdown()).await;
}

// Unix: a stop on Windows ends zebrad's job at once, so no node ignores it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_support_follower_waits_once_the_mainnet_nodes_runtime_ended() {
    // The Testnet node ignores the stop request, so the shutdown waits out
    // its stop grace after the Mainnet node's runtime ended.
    let fx = fixture_from(true, |paths| {
        config_with_modes(paths, nothing_in_use, |spec| {
            if spec.network == Network::Testnet {
                "hang-on-signal"
            } else {
                "ok"
            }
        })
    })
    .await;
    let testnet = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let testnet = fx.registry.node(&testnet.id).expect("lookup");
    within(testnet.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    let first = fx.registry.first().expect("first");
    let mut eos = fx.registry.eos_stats();
    let shutdown = tokio::spawn({
        let registry = fx.registry.clone();
        async move { registry.shutdown().await }
    });
    // The Mainnet node's monitor ends with its runtime.
    support::within_limit(LIMIT, "the Mainnet node's monitor to end", async {
        while first.stats.has_changed().is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(
        testnet.supervisor.status().phase,
        Phase::Stopping,
        "the Testnet node is still stopping"
    );
    eos.borrow_and_update();
    let mut changes = 0;
    let quiet = tokio::time::Instant::now() + Duration::from_secs(1);
    while let Ok(Ok(())) = tokio::time::timeout_at(quiet, eos.changed()).await {
        changes += 1;
    }
    assert!(changes <= 1, "{changes} changes while nothing changed");
    assert_eq!(*eos.borrow(), EosStats::Mainnet(None));
    within(shutdown).await.expect("join");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_updater_follows_the_herd_and_the_mainnet_nodes_statistics() {
    let fx = fixture().await;
    let testnet = within(fx.registry.add(draft(Network::Testnet, "Zebra · Testnet")))
        .await
        .expect("add");
    let mut herd = fx.registry.watch_herd();
    let mut eos = fx.registry.eos_stats();
    assert_eq!(herd.borrow().phase, Phase::Stopped);

    // Only the Testnet node runs: the herd runs, but nothing reports an end of support.
    let testnet = fx.registry.node(&testnet.id).expect("lookup");
    within(testnet.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    within(herd.wait_for(|status| status.phase == Phase::Running))
        .await
        .expect("the herd runs");
    let mut testnet_stats = testnet.stats.clone();
    within(testnet_stats.wait_for(Option::is_some))
        .await
        .expect("Testnet stats");
    assert_eq!(
        *eos.borrow(),
        EosStats::Mainnet(None),
        "not the Testnet node's statistics"
    );

    // The Mainnet node's statistics are the ones.
    let first = fx.registry.first().expect("first");
    within(first.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    within(eos.wait_for(|eos| matches!(eos, EosStats::Mainnet(Some(_)))))
        .await
        .expect("the Mainnet node's statistics");
    within(fx.registry.stop_all()).await.expect("stop all");
    within(herd.wait_for(|status| status.phase == Phase::Stopped))
        .await
        .expect("the herd stops");
    within(eos.wait_for(|eos| *eos == EosStats::Mainnet(None)))
        .await
        .expect("no statistics while it is stopped");

    // Without a node on Mainnet, nothing has an end of support: the updater
    // drops the estimate it kept while the node was stopped.
    let network = |network| NodeUpdate {
        network: Some(network),
        ..NodeUpdate::default()
    };
    within(fx.registry.update(&first.id, network(Network::Testnet)))
        .await
        .expect("to Testnet");
    within(eos.wait_for(|eos| *eos == EosStats::NoMainnetNode))
        .await
        .expect("no Mainnet node");
    within(fx.registry.update(&first.id, network(Network::Mainnet)))
        .await
        .expect("back to Mainnet");
    within(eos.wait_for(|eos| *eos == EosStats::Mainnet(None)))
        .await
        .expect("a Mainnet node again");
    within(fx.registry.remove(&first.id, false))
        .await
        .expect("remove");
    within(eos.wait_for(|eos| *eos == EosStats::NoMainnetNode))
        .await
        .expect("no Mainnet node");
    within(fx.registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_updater_reads_the_end_of_support_of_a_mainnet_node_that_is_not_the_first() {
    let fx = fixture().await;
    // The first Mainnet node stays stopped; a second Mainnet node runs.
    let second = within(
        fx.registry
            .add(draft(Network::Mainnet, "Zebra · Mainnet 2")),
    )
    .await
    .expect("add");
    let second = fx.registry.node(&second.id).expect("lookup");
    let mut eos = fx.registry.eos_stats();
    within(second.start(&done(), StartOptions::default()))
        .await
        .expect("start");
    within(
        eos.wait_for(|eos| matches!(eos, EosStats::Mainnet(Some(stats)) if stats.eos.is_some())),
    )
    .await
    .expect("the running Mainnet node's end of support");
    within(fx.registry.shutdown()).await;
}

/// An apply whose rollback failed (a full disk, say) left the refused file
/// and its marker. Reset to managed defaults, the fix the dashboard offers
/// for the failed start, undoes that change first instead of being refused
/// as "still being applied" until Zeal is relaunched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resetting_the_config_after_a_failed_rollback_undoes_that_change_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    within(settings.save_nodes(vec![NodeSpec {
        ports: zebrad_ports(),
        ..NodeSpec::first(Network::Mainnet)
    }]))
    .await
    .expect("the first node");
    let registry =
        registry::spawn(config(&paths, nothing_in_use), settings.clone()).expect("registry");
    let first = registry.first().expect("first");
    let files = paths.launcher_node();
    let good = fs::read_to_string(files.zebrad_config()).expect("zebrad.toml");
    let refused = format!("{good}\n[mempool]\nbogus = 1\n");
    fs::write(files.zebrad_config_backup(), &good).expect("backup");
    fs::write(files.pending_apply_marker(), "").expect("marker");
    fs::write(files.zebrad_config(), &refused).expect("the refused file");

    let document = within(registry.reset_config(&first.id))
        .await
        .expect("reset");
    assert_eq!(document, config::read(&files).expect("read"));
    assert!(!files.pending_apply_marker().exists());
    assert_eq!(
        fs::read_to_string(files.zebrad_config_before_reset()).expect("kept"),
        good
    );
    assert_eq!(
        fs::read_to_string(files.zebrad_config_abandoned()).expect("abandoned"),
        refused
    );
    within(registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resetting_the_config_of_a_node_that_kept_its_peer_cache_gives_it_its_own() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    // A node saved before Zeal set the key, whose file had a folder of the user's.
    let files = paths.launcher_node();
    files.ensure_dirs().expect("node dirs");
    fs::write(
        files.zebrad_config(),
        "[network]\ncache_dir = \"/srv/peers\"\n",
    )
    .expect("zebrad.toml");
    let settings = SettingsStore::open(&paths).expect("settings");
    within(settings.save_nodes(vec![NodeSpec {
        ports: zebrad_ports(),
        peer_cache: PeerCache::Kept,
        ..NodeSpec::first(Network::Mainnet)
    }]))
    .await
    .expect("the first node");
    let registry =
        registry::spawn(config(&paths, nothing_in_use), settings.clone()).expect("registry");
    let first = registry.first().expect("first");
    assert_eq!(
        config::read_peer_cache(&files).expect("read"),
        config::PeerCacheKey::Custom("/srv/peers".into()),
        "a kept value is left alone"
    );

    let document = within(registry.reset_config(&first.id))
        .await
        .expect("reset");
    let own = paths.data_dir().display().to_string();
    assert_eq!(
        config::read_peer_cache(&files).expect("read"),
        config::PeerCacheKey::Custom(own.clone())
    );
    assert!(document.text.contains("cache_dir"), "{}", document.text);
    assert!(
        fs::read_to_string(files.zebrad_config_before_reset())
            .expect("kept")
            .contains("/srv/peers")
    );
    assert_eq!(settings.nodes()[0].peer_cache, PeerCache::Own);
    assert_eq!(first.spec().peer_cache, PeerCache::Own);
    assert_eq!(
        first.managed_keys().peer_cache_dir,
        Some(paths.data_dir().to_path_buf())
    );
    within(registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_all_cancels_a_start_whose_program_is_still_resolving() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(AtomicBool::new(false));
    let entered_resolver = Arc::clone(&entered);
    let release_resolver = Arc::clone(&release);
    let fx = fixture_from(true, move |paths| {
        let entered = Arc::clone(&entered_resolver);
        let release = Arc::clone(&release_resolver);
        let mut cfg = RegistryConfig::with_resolver(paths.clone(), move |_| {
            entered.notify_one();
            while !release.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(fake_zebrad())
        });
        cfg = configure_fake(cfg, nothing_in_use, |_| "ok");
        cfg
    })
    .await;
    let node = fx.registry.first().expect("first");
    let starting = tokio::spawn({
        let node = node.clone();
        async move { node.start(&done(), StartOptions::default()).await }
    });
    within(entered.notified()).await;

    within(fx.registry.stop_all()).await.expect("stop_all");
    release.store(true, Ordering::Release);
    within(starting)
        .await
        .expect("start task")
        .expect("a stop ends a start without an error");
    let status = node.supervisor.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.run, 0, "zebrad never spawned after stop_all");
    within(fx.registry.shutdown()).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_data_refuses_a_state_link_into_another_nodes_state() {
    let fx = fixture().await;
    let custom_a = tempfile::tempdir().expect("custom a");
    let custom_b = tempfile::tempdir().expect("custom b");

    let mut draft_a = draft(Network::Mainnet, "Node A");
    draft_a.data_dir = Some(custom_a.path().display().to_string());
    let a = within(fx.registry.add(draft_a)).await.expect("add a");
    let a = fx.registry.node(&a.id).expect("lookup a");

    let mut draft_b = draft(Network::Testnet, "Node B");
    draft_b.data_dir = Some(custom_b.path().display().to_string());
    let b = within(fx.registry.add(draft_b)).await.expect("add b");
    let b = fx.registry.node(&b.id).expect("lookup b");

    // A state folder inside Node A's allowed root (`custom_a`), so `check_delete_target`
    // alone would permit deleting it, while Node B's `state` link also resolves to it.
    let shared_state = custom_a.path().join("shared").join("state");
    fs::create_dir_all(&shared_state).expect("shared state");
    let sentinel = shared_state.join("keep");
    fs::write(&sentinel, "chain").expect("sentinel");

    for state in [a.state_dir(), b.state_dir()] {
        if state.exists() {
            fs::remove_dir_all(&state).expect("clear initial state");
        }
        std::os::unix::fs::symlink(&shared_state, &state).expect("symlink state");
    }

    let err = within(fx.registry.delete_data(&a.id))
        .await
        .expect_err("refused cross-node symlink deletion");
    assert!(
        err.to_string().contains("belongs to another node"),
        "unexpected error: {err}"
    );
    assert!(sentinel.exists(), "other node's state must survive");
    for state in [a.state_dir(), b.state_dir()] {
        fs::remove_file(&state).expect("clean symlink");
    }
    within(fx.registry.shutdown()).await;
}

/// The first node's data folder is the launcher's own, so a `state` link into Zeal's
/// folders there (its own files, the verified releases, a folder under `nodes` that no
/// node in the list owns) resolves inside the node's allowed root: only the forbidden
/// roots refuse it, and what the link leads to stays.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_data_refuses_a_first_node_state_link_into_zeals_own_folders() {
    let fx = fixture().await;
    let first = fx.registry.first().expect("first");
    assert_eq!(
        first.paths.data_dir(),
        fx.paths.data_dir(),
        "the launcher layout"
    );
    let zeal = fx.paths.data_dir().join("zeal");
    let program = fx.paths.programs_dir().join("zebrad").join("v9.9.9");
    let stray = fx.paths.nodes_dir().join("left-behind");
    let targets = [
        (
            zeal.clone(),
            vec![fx.paths.deleting_file(), fx.paths.alerts_file()],
        ),
        (program.clone(), vec![program.join("zebrad")]),
        (stray.clone(), vec![stray.join("zebrad.toml")]),
    ];
    for (target, files) in &targets {
        fs::create_dir_all(target).expect("target");
        for file in files {
            fs::write(file, "keep").expect("a file in the target");
        }
    }

    let state = first.state_dir();
    for (target, files) in &targets {
        match fs::symlink_metadata(&state) {
            Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(&state),
            Ok(_) => fs::remove_dir_all(&state),
            Err(_) => Ok(()),
        }
        .expect("clear the state");
        std::os::unix::fs::symlink(target, &state).expect("symlink state");

        let err = within(fx.registry.delete_data(&first.id))
            .await
            .expect_err("a link into Zeal's folders is refused");
        assert!(
            matches!(&err, NodeError::Failed(why) if why.contains("lies inside")),
            "{}: unexpected error: {err}",
            target.display()
        );
        for file in files {
            assert!(file.exists(), "{} must survive", file.display());
        }
        assert!(
            fs::symlink_metadata(&state)
                .expect("the link stays")
                .file_type()
                .is_symlink(),
            "a refused deletion leaves the link in place"
        );
    }
    fs::remove_file(&state).expect("clean symlink");
    within(fx.registry.shutdown()).await;
}
