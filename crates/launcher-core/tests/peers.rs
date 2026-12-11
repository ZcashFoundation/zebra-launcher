//! PeerWatch against fake-zebrad, whose `getpeerinfo` lists 8 peers (3 inbound), polled every
//! second: one poll per interval, `get_node_peers` answered without asking the node, and a
//! stopped node with no list.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use launcher_core::{
    monitor::Cadence,
    nodes::NodeSpec,
    paths::Paths,
    peers::{self, PeerWatchConfig, PeerWatchHandle},
    registry::{self, NodeHandle, RegistryConfig, RegistryHandle},
    settings::SettingsStore,
    supervisor::StartOptions,
};
use launcher_types::{Network, NodePort, Phase, PortRole};
use serde_json::{Value, json};

#[path = "support/helpers.rs"]
mod support;
use support::{LIMIT, fake_zebrad, free_ports, within};

/// PeerWatch's interval in these tests.
const EVERY: Duration = Duration::from_secs(1);

struct Fixture {
    _dir: tempfile::TempDir,
    /// Its nodes stop when it goes.
    _registry: RegistryHandle,
    node: NodeHandle,
    peers: PeerWatchHandle,
}

/// One fake-zebrad on Mainnet, Running, and PeerWatch polling it every [`EVERY`].
async fn running() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("the launcher's folders");
    let settings = SettingsStore::open(&paths).expect("settings");
    let roles = [
        PortRole::P2p,
        PortRole::Rpc,
        PortRole::Metrics,
        PortRole::Health,
    ];
    let ports = roles.into_iter().zip(free_ports(roles.len()));
    let spec = NodeSpec {
        ports: ports.map(|(role, port)| NodePort { role, port }).collect(),
        ..NodeSpec::first(Network::Mainnet)
    };
    within(settings.save_nodes(vec![spec]))
        .await
        .expect("the node");
    within(settings.update(|settings| settings.first_run_done = true))
        .await
        .expect("first run done");
    let mut config = RegistryConfig::new(paths, fake_zebrad());
    config.customize = Some(Arc::new(|_, supervisor| {
        supervisor.command.env = vec![("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "60000".into())];
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    config.monitor_cadence = Cadence::uniform(Duration::from_millis(200));
    let registry = registry::spawn(config, settings.clone()).expect("the registry");
    let node = registry.nodes().first().cloned().expect("the node");
    within(node.start(&settings.current(), StartOptions::default()))
        .await
        .expect("fake-zebrad starts");
    support::wait_status(&node.supervisor, LIMIT, "Running", |status| {
        status.phase == Phase::Running
    })
    .await;
    let peers = peers::spawn(&registry, PeerWatchConfig { every: EVERY });
    // The first poll comes within an interval.
    let mut samples = peers.samples.clone();
    within(samples.wait_for(|samples| samples.contains_key(&node.id)))
        .await
        .expect("PeerWatch runs");
    Fixture {
        _dir: dir,
        _registry: registry,
        node,
        peers,
    }
}

/// The `getpeerinfo` calls fake-zebrad received; `fakegetcallcounts` itself is not counted.
async fn polls(node: &NodeHandle) -> u64 {
    let client = node.rpc.borrow().clone().expect("a running node's client");
    let counts: Value = within(client.call("fakegetcallcounts", json!([])))
        .await
        .expect("call counts");
    counts["getpeerinfo"].as_u64().expect("a count")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_is_polled_once_an_interval_and_asks_add_no_poll() {
    let fx = running().await;
    let (start, first) = (Instant::now(), polls(&fx.node).await);
    let sample = fx.peers.samples.borrow()[&fx.node.id].clone();
    assert_eq!((sample.inbound, sample.outbound), (3, 5));
    assert_eq!(sample.run, fx.node.supervisor.status().run);
    let mut asks = 0;
    while start.elapsed() < 4 * EVERY {
        let list = within(fx.peers.node_peers(&fx.node.id))
            .await
            .expect("an answer within 5 s")
            .expect("a Running node's list");
        assert_eq!(list.len(), 8);
        asks += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let polled = polls(&fx.node).await.saturating_sub(first);
    // One poll per interval, give or take one at either end of the window; each ask would
    // have added one.
    let intervals = start.elapsed().as_millis() / EVERY.as_millis();
    assert!(asks > 20, "{asks} asks");
    assert!(
        (intervals.saturating_sub(1)..=intervals + 1).contains(&u128::from(polled)),
        "{polled} polls in {intervals} intervals"
    );
    // The same 8 peers each time: nobody joined or left.
    let sample = fx.peers.samples.borrow()[&fx.node.id].clone();
    assert_eq!(
        (sample.joined, sample.left, sample.stale),
        ([0; 2], [0; 2], false)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_node_answers_none() {
    let fx = running().await;
    within(fx.node.supervisor.stop())
        .await
        .expect("fake-zebrad stops");
    let answer = within(fx.peers.node_peers(&fx.node.id))
        .await
        .expect("an answer within 5 s");
    assert_eq!(answer, None);
    let mut samples = fx.peers.samples.clone();
    within(samples.wait_for(|samples| samples.is_empty()))
        .await
        .expect("the sample goes with the run");
}
