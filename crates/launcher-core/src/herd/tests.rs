//! The agreement actors with scripted sources under a paused clock: over a simulated chain, and
//! over fake-zebrad's scripted chains (`bin/fake/chain.rs`) for the split check.

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_herd::herd::{Probe, ProbeResult, sim::SimChain};
use launcher_types::{
    Network, NodeId, NodeKind, NodeProgram, NodeStats, Phase, Status,
    herd::{BlockRef, HerdState, HerdView, Relation},
};
use tokio::sync::{mpsc, watch};

use super::{
    agreement::{HerdConfig, MemberInput, forward, spawn_with},
    tips::TipSource,
};
use crate::{
    nodes::{NodeLayout, NodeSpec},
    rpc::RpcClient,
};

const H: u32 = 3_551_204;

/// fake-zebrad's chain (S2), for its hashes.
#[path = "../bin/fake/chain.rs"]
mod fake_chain;

/// The chains the fixture's nodes are on: their tips and their answers to probes.
trait Chains: Clone + Send + Sync + 'static {
    fn tip(&self, node: &NodeId) -> Option<BlockRef>;
    fn answer(&self, probe: &Probe) -> ProbeResult;
}

impl Chains for SimChain {
    fn tip(&self, node: &NodeId) -> Option<BlockRef> {
        self.position(node).map(|_| SimChain::tip(self, node))
    }

    fn answer(&self, probe: &Probe) -> ProbeResult {
        SimChain::answer(self, probe)
    }
}

/// Each node on a chain of fake-zebrad's, scripted as `FAKE_ZEBRAD_CHAIN` scripts it, at a
/// height: up to `fork_at` every seed's blocks are the same, above it the seed's own.
#[derive(Clone, Default)]
struct Fakes(BTreeMap<NodeId, (fake_chain::Chain, u32)>);

impl Fakes {
    /// Puts `node` at `height` on the chain `spec` scripts.
    fn put(&mut self, node: NodeId, spec: &str, height: u32) {
        let mut chain = fake_chain::Chain::default();
        chain.apply(spec).expect("a valid chain");
        self.0.insert(node, (chain, height));
    }

    fn hash(&self, node: &NodeId, height: u32) -> String {
        self.0[node].0.hash(u64::from(height))
    }
}

impl Chains for Fakes {
    fn tip(&self, node: &NodeId) -> Option<BlockRef> {
        let (chain, height) = self.0.get(node)?;
        Some(BlockRef {
            height: *height,
            hash: chain.hash(u64::from(*height)),
        })
    }

    fn answer(&self, probe: &Probe) -> ProbeResult {
        match self.0.get(&probe.node) {
            None => ProbeResult::Failed,
            Some((_, height)) if probe.height > *height => ProbeResult::AboveTip,
            Some((chain, _)) => ProbeResult::Hash(chain.hash(u64::from(probe.height))),
        }
    }
}

/// Answers from the shared chains, after `delay`, counting the probes asked and those in
/// flight.
#[derive(Clone)]
struct FakeTips<C> {
    node: NodeId,
    chain: watch::Receiver<C>,
    delay: Duration,
    asked: Arc<AtomicUsize>,
    in_flight: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
}

impl<C: Chains> TipSource for FakeTips<C> {
    async fn hash_at(&self, height: u32, _timeout: Duration) -> ProbeResult {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.chain.borrow().answer(&Probe {
            node: self.node.clone(),
            height,
        })
    }
}

struct Node {
    id: NodeId,
    spec: watch::Sender<NodeSpec>,
    status: watch::Sender<Status>,
    stats: watch::Sender<Option<NodeStats>>,
    rpc: watch::Sender<Option<RpcClient>>,
    /// The probes asked of it so far.
    asked: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
}

struct Fixture<C = SimChain> {
    chain: watch::Sender<C>,
    nodes: Vec<Node>,
    members: watch::Sender<Vec<MemberInput>>,
    /// The sources built so far.
    builds: Arc<AtomicUsize>,
    /// The runs started so far, each with a spawn time of its own.
    runs: AtomicU64,
    /// The actors' restarts after a panic ([`HerdConfig::restarts`]).
    restarts: Arc<AtomicU64>,
}

fn id(index: usize) -> NodeId {
    NodeId::new(format!("zebrad-node-{index}")).unwrap()
}

fn addr(index: usize) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 20_000 + index as u16))
}

/// A new run's client for the node at `index`, as its monitor makes one. The fixture's sources
/// answer instead of it, so it never calls the node.
fn client(index: usize) -> RpcClient {
    RpcClient::new(addr(index), PathBuf::from("/nonexistent/.cookie"))
}

/// The spawn time of the fixture's run number `run`, as the supervisor stamps a run.
fn spawned_at(run: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(run)
}

impl Fixture {
    /// `networks.len()` running zebrad nodes at `H` on the main chain; the node at `slow`
    /// answers after 10 s, past the probe timeout.
    fn start(networks: &[Network], slow: Option<usize>) -> (Self, super::HerdHandle) {
        Self::start_with(networks, slow, false)
    }

    /// [`Fixture::start`], where building the first source panics when `panic_once` is set.
    fn start_with(
        networks: &[Network],
        slow: Option<usize>,
        panic_once: bool,
    ) -> (Self, super::HerdHandle) {
        let mut chain = SimChain::new(9);
        for index in 0..networks.len() {
            chain.put(&id(index), 0, H);
        }
        Fixture::start_on(chain, networks, slow, panic_once)
    }
}

impl<C: Chains> Fixture<C> {
    /// Running zebrad nodes on `networks`, on `chain`.
    fn start_on(
        chain: C,
        networks: &[Network],
        slow: Option<usize>,
        panic_once: bool,
    ) -> (Self, super::HerdHandle) {
        let (chain_tx, chain_rx) = watch::channel(chain);
        let mut nodes = Vec::new();
        let mut members = Vec::new();
        let mut sources = BTreeMap::new();
        for (index, network) in networks.iter().enumerate() {
            let spec = NodeSpec {
                id: id(index),
                name: format!("Zebra {index}"),
                layout: NodeLayout::Folder,
                ..NodeSpec::first(*network)
            };
            let (spec_tx, spec_rx) = watch::channel(spec);
            let (status_tx, status_rx) = watch::channel(Status {
                phase: Phase::Running,
                // A fixture has a few nodes, so the index fits in a u64.
                started_at: Some(spawned_at(index as u64)),
                rpc_addr: Some(addr(index)),
                ..Status::default()
            });
            let (stats_tx, stats_rx) = watch::channel(None);
            let (rpc_tx, rpc_rx) = watch::channel(Some(client(index)));
            let asked = Arc::new(AtomicUsize::new(0));
            let most = Arc::new(AtomicUsize::new(0));
            sources.insert(
                addr(index),
                FakeTips {
                    node: id(index),
                    chain: chain_rx.clone(),
                    delay: if Some(index) == slow {
                        Duration::from_secs(10)
                    } else {
                        Duration::from_millis(20)
                    },
                    asked: asked.clone(),
                    in_flight: Arc::new(AtomicUsize::new(0)),
                    most: most.clone(),
                },
            );
            members.push(MemberInput {
                id: id(index),
                serial: index as u64,
                spec: spec_rx,
                status: status_rx,
                stats: stats_rx,
                details: watch::channel(None).1,
                rpc: rpc_rx,
            });
            nodes.push(Node {
                id: id(index),
                spec: spec_tx,
                status: status_tx,
                stats: stats_tx,
                rpc: rpc_tx,
                asked,
                most,
            });
        }
        let (members_tx, members_rx) = watch::channel(members);
        let builds = Arc::new(AtomicUsize::new(0));
        let config = HerdConfig::default();
        let fixture = Fixture {
            chain: chain_tx,
            nodes,
            members: members_tx,
            builds: builds.clone(),
            // A fixture has a few nodes, so their count fits in a u64.
            runs: AtomicU64::new(networks.len() as u64),
            restarts: config.restarts.clone(),
        };
        fixture.publish();
        let panicked = AtomicBool::new(false);
        let handle = spawn_with(members_rx, config, move |client| {
            if panic_once && !panicked.swap(true, Ordering::SeqCst) {
                panic!("a source that fails once");
            }
            builds.fetch_add(1, Ordering::SeqCst);
            sources
                .get(&client.addr())
                .cloned()
                .expect("every node's address has a source")
        });
        (fixture, handle)
    }

    /// Every node's statistics from the chain, as the monitor publishes them, from a zebrad
    /// running its spec's network.
    fn publish(&self) {
        let chain = self.chain.borrow();
        for node in &self.nodes {
            let Some(tip) = chain.tip(&node.id) else {
                continue;
            };
            node.stats.send_replace(Some(NodeStats {
                height: u64::from(tip.height),
                estimated_height: u64::from(tip.height),
                best: Some(tip),
                verification_progress: 1.0,
                peers: 8,
                mempool_transactions: 0,
                chain: match node.spec.borrow().network {
                    Network::Mainnet => "main".into(),
                    Network::Testnet => "test".into(),
                },
                zebrad_version: "7.0.0".into(),
                warning: None,
                ready: None,
                eos: None,
                updated_at: SystemTime::now(),
            }));
        }
    }

    /// The node at `index` reports a sync half done, as a node still syncing does.
    fn syncing(&self, index: usize) {
        self.nodes[index].stats.send_modify(|stats| {
            if let Some(stats) = stats {
                stats.verification_progress = 0.5;
            }
        });
    }

    /// The node at `index` stops, and its monitor drops the run's client.
    fn stop(&self, index: usize) {
        self.nodes[index].status.send_modify(|status| {
            status.phase = Phase::Stopped;
            status.started_at = None;
            status.rpc_addr = None;
        });
        self.nodes[index].rpc.send_replace(None);
    }

    /// The node at `index` runs again, with a new run's spawn time and client.
    fn run(&self, index: usize) {
        let run = self.runs.fetch_add(1, Ordering::SeqCst);
        self.nodes[index].status.send_modify(|status| {
            status.phase = Phase::Running;
            status.started_at = Some(spawned_at(run));
            status.rpc_addr = Some(addr(index));
        });
        self.nodes[index].rpc.send_replace(Some(client(index)));
    }

    /// The probes asked of every node so far.
    fn asked(&self) -> usize {
        self.nodes
            .iter()
            .map(|node| node.asked.load(Ordering::SeqCst))
            .sum()
    }
}

/// The seconds on the paused clock, from now, at which `view` showed a new round over the
/// next `span`. Every round publishes the view with its own time, so the view changes at
/// each round even when nothing else does. It looks every second, half a second off the
/// rounds' grid, so it never races a round for the same instant.
async fn rounds_seen(view: &watch::Receiver<HerdView>, span: Duration) -> Vec<u64> {
    let start = tokio::time::Instant::now();
    let mut last = view.borrow().updated_at;
    let mut seen = Vec::new();
    tokio::time::sleep(Duration::from_millis(500)).await;
    while start.elapsed() < span {
        let now = view.borrow().updated_at;
        if now != last {
            last = now;
            seen.push(start.elapsed().as_secs());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    seen
}

async fn until(
    view: &mut watch::Receiver<HerdView>,
    what: &str,
    done: impl Fn(&HerdView) -> bool,
) -> HerdView {
    tokio::time::timeout(Duration::from_secs(600), async {
        loop {
            if done(&view.borrow_and_update()) {
                return view.borrow().clone();
            }
            view.changed().await.expect("the actor runs");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} in time: {:?}", view.borrow()))
}

#[tokio::test(start_paused = true)]
async fn nodes_agree_and_a_fork_is_found_through_their_probes() {
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 3], None);
    let mut view = herd.watch(Network::Mainnet);
    let agreed = until(&mut view, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    assert_eq!(
        agreed.headline,
        "Your 3 Mainnet nodes agree on block 3,551,204"
    );
    // The third node goes its own way from H - 2 and builds on it.
    fixture.chain.send_modify(|chain| {
        let branch = chain.branch(H - 2);
        chain.put(&id(2), branch, H + 1);
        chain.put(&id(0), 0, H + 1);
        chain.put(&id(1), 0, H + 1);
    });
    fixture.publish();
    let split = until(&mut view, "the split", |view| {
        view.state == HerdState::Split
    })
    .await;
    assert_eq!(split.branches[1].fork_at, Some(H - 2));
    assert!(matches!(
        split.node(&id(2)).unwrap().relation,
        Relation::Forked { at, .. } if at == H - 2
    ));
    assert!(
        split
            .headline
            .starts_with("Zebra 2 is on a different chain since block 3,551,202"),
        "{}",
        split.headline
    );
    // The snapshot has both networks, the Testnet one without a herd.
    let views = herd.views();
    assert_eq!(views.len(), 2);
    assert_eq!(views[1].network, Network::Testnet);
    assert_eq!(views[1].state, HerdState::Off);
}

#[tokio::test(start_paused = true)]
async fn probes_are_two_at_a_time_per_node() {
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 4], None);
    let mut view = herd.watch(Network::Mainnet);
    until(&mut view, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    // Three nodes on deep branches of their own: many probes to the main node at once.
    fixture.chain.send_modify(|chain| {
        for index in 1..4 {
            let branch = chain.branch(H - 700 - index as u32 * 40);
            chain.put(&id(index), branch, H);
        }
    });
    fixture.publish();
    let split = until(&mut view, "the forks", |view| {
        view.state == HerdState::Split
            && view.branches.len() == 4
            && view.branches[1..].iter().all(|b| b.fork_at.is_some())
    })
    .await;
    assert!(split.branches[1..].iter().all(|branch| !branch.deep));
    for node in &fixture.nodes {
        assert!(
            node.most.load(Ordering::SeqCst) <= 2,
            "{} had {} probes in flight",
            node.id,
            node.most.load(Ordering::SeqCst)
        );
    }
    assert_eq!(fixture.nodes[0].most.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_node_that_does_not_answer_holds_up_no_one() {
    // The highest node answers after 10 s, past the 3 s timeout: every other tip is asked of
    // it, fails, and after two rounds it is set aside.
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 4], Some(3));
    fixture
        .chain
        .send_modify(|chain| chain.put(&id(3), 0, H + 1));
    fixture.publish();
    let mut view = herd.watch(Network::Mainnet);
    let view = until(&mut view, "the others agree", |view| {
        view.state == HerdState::Degraded
            && view.node(&id(3)).map(|node| &node.relation) == Some(&Relation::Unknown)
    })
    .await;
    assert_eq!(
        view.headline,
        "3 of your 4 Mainnet nodes agree on block 3,551,204; Zebra 3 is not answering"
    );
}

/// A node is named by the program its run executes, which names its build in a split: a
/// program saved since runs from its next spawn only.
#[tokio::test(start_paused = true)]
async fn a_node_is_named_by_the_program_its_run_executes() {
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 2], None);
    fixture.nodes[0]
        .status
        .send_modify(|status| status.program = Some(NodeProgram::Bundled));
    fixture.nodes[0].spec.send_modify(|spec| {
        spec.program = NodeProgram::File {
            path: "/home/me/zebrad".into(),
        }
    });
    let mut view = herd.watch(Network::Mainnet);
    let view = until(&mut view, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    assert_eq!(
        view.node(&id(0)).map(|node| node.program.clone()),
        Some(NodeProgram::Bundled.label(NodeKind::Zebrad))
    );
}

#[tokio::test(start_paused = true)]
async fn each_network_has_its_own_herd_and_follows_the_node_list() {
    let (fixture, herd) = Fixture::start(
        &[Network::Mainnet, Network::Mainnet, Network::Testnet],
        None,
    );
    let mut mainnet = herd.watch(Network::Mainnet);
    let view = until(&mut mainnet, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    assert_eq!(
        view.nodes.len(),
        2,
        "the Testnet node is not in the Mainnet herd"
    );
    assert_eq!(herd.watch(Network::Testnet).borrow().state, HerdState::Off);
    // A stopped node leaves one running: nothing to compare.
    fixture.stop(1);
    let view = until(&mut mainnet, "the stop", |view| {
        view.state == HerdState::Off
    })
    .await;
    assert!(view.nodes.is_empty(), "{view:?}");
    // A node moved to Testnet joins that herd; the Mainnet one has a single node left.
    fixture.nodes[1]
        .spec
        .send_modify(|spec| spec.network = Network::Testnet);
    fixture.run(1);
    fixture.publish();
    let mut testnet = herd.watch(Network::Testnet);
    until(&mut testnet, "a Testnet herd", |view| {
        view.state == HerdState::Agreed && view.nodes.len() == 2
    })
    .await;
    until(&mut mainnet, "no Mainnet herd", |view| {
        view.state == HerdState::Off
    })
    .await;
    // A node that leaves the list leaves its herd, here with one node: no herd.
    fixture
        .members
        .send_modify(|members| members.retain(|member| member.id != id(2)));
    until(&mut testnet, "the removal", |view| {
        view.state == HerdState::Off
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_actor_that_panics_is_started_again() {
    // The Mainnet actor panics in its first round, when it builds its first source.
    let (fixture, herd) = Fixture::start_with(&[Network::Mainnet; 3], None, true);
    let mut view = herd.watch(Network::Mainnet);
    let agreed = until(&mut view, "agreement after the restart", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    assert_eq!(
        agreed.headline,
        "Your 3 Mainnet nodes agree on block 3,551,204"
    );
    // The restart counts for ZEAL ERROR.
    assert_eq!(fixture.restarts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_nodes_source_is_built_once_for_each_client_its_monitor_makes() {
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 2], None);
    let mut view = herd.watch(Network::Mainnet);
    until(&mut view, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    assert_eq!(fixture.builds.load(Ordering::SeqCst), 2);
    // Rounds every 10 s with the same clients build nothing.
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(fixture.builds.load(Ordering::SeqCst), 2);
    // A new run of the second node: its monitor makes a new client, on the same address. The
    // next round, within 10 s, builds its source.
    fixture.nodes[1].rpc.send_replace(Some(client(1)));
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(fixture.builds.load(Ordering::SeqCst), 3);
    assert_eq!(view.borrow().state, HerdState::Agreed);
}

#[tokio::test(start_paused = true)]
async fn one_running_node_gets_no_probes_and_an_off_view() {
    // Two Mainnet nodes, one of them stopped: nothing to compare.
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 2], None);
    fixture.stop(1);
    let view = herd.watch(Network::Mainnet);
    tokio::time::sleep(Duration::from_secs(1)).await;
    // No rounds: the view keeps the time it was published at.
    let rounds = rounds_seen(&view, Duration::from_secs(60)).await;
    assert!(rounds.is_empty(), "rounds at {rounds:?} s");
    let shown = view.borrow().clone();
    assert_eq!(
        shown,
        HerdView::off(Network::Mainnet, shown.updated_at),
        "a network with one running node shows no herd"
    );
    assert_eq!(fixture.asked(), 0);
    assert_eq!(
        fixture.builds.load(Ordering::SeqCst),
        0,
        "no source is even built"
    );
}

#[tokio::test(start_paused = true)]
async fn a_second_running_node_starts_the_rounds() {
    // The second node, one block behind on the same chain, is stopped: the first runs alone.
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 2], None);
    fixture.stop(1);
    fixture
        .chain
        .send_modify(|chain| chain.put(&id(1), 0, H - 1));
    fixture.publish();
    let mut view = herd.watch(Network::Mainnet);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(view.borrow().state, HerdState::Off);
    assert_eq!(fixture.asked(), 0);
    // It starts: the rounds begin, and place its tip with a probe of the first node.
    fixture.run(1);
    let agreed = until(&mut view, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    assert_eq!(agreed.nodes.len(), 2);
    assert!(fixture.nodes[0].asked.load(Ordering::SeqCst) > 0);
    // It stops again: no herd, and no more rounds.
    fixture.stop(1);
    until(&mut view, "no herd", |view| view.state == HerdState::Off).await;
    let asked = fixture.asked();
    let rounds = rounds_seen(&view, Duration::from_secs(60)).await;
    assert!(rounds.is_empty(), "rounds at {rounds:?} s");
    assert_eq!(fixture.asked(), asked);
}

#[tokio::test(start_paused = true)]
async fn a_quick_restart_finds_the_herd_where_it_left_it() {
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 2], None);
    let mut view = herd.watch(Network::Mainnet);
    until(&mut view, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    // The second node restarts: no herd while it is down.
    fixture.stop(1);
    until(&mut view, "no herd", |view| view.state == HerdState::Off).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    fixture.run(1);
    let mut states = vec![view.borrow_and_update().state];
    while states.last() != Some(&HerdState::Agreed) {
        tokio::time::timeout(Duration::from_secs(600), view.changed())
            .await
            .expect("agreement again in time")
            .expect("the actor runs");
        let state = view.borrow_and_update().state;
        if states.last() != Some(&state) {
            states.push(state);
        }
    }
    // The first node is still through its probation, so one node checks the chain at once,
    // not "checking" again; the herd saw the second stop, so it goes through its own first.
    assert_eq!(
        states,
        [HerdState::Off, HerdState::Single, HerdState::Agreed]
    );
}

#[tokio::test(start_paused = true)]
async fn a_node_that_stops_and_starts_while_the_herd_is_off_is_checked_again() {
    let (fixture, herd) = Fixture::start(&[Network::Mainnet; 2], None);
    let mut view = herd.watch(Network::Mainnet);
    until(&mut view, "agreement", |view| {
        view.state == HerdState::Agreed
    })
    .await;
    // The second node stops, and the herd's last round sees it go. Then the first stops too,
    // with no round to see it, and both stay stopped for an hour.
    fixture.stop(1);
    until(&mut view, "no herd", |view| view.state == HerdState::Off).await;
    fixture.stop(0);
    tokio::time::sleep(Duration::from_secs(3_600)).await;
    // The first starts again far behind and syncing, alone: still no herd.
    fixture
        .chain
        .send_modify(|chain| chain.put(&id(0), 0, H - 5_000));
    fixture.run(0);
    fixture.publish();
    fixture.nodes[0].stats.send_modify(|stats| {
        if let Some(stats) = stats {
            stats.verification_progress = 0.5;
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(view.borrow_and_update().state, HerdState::Off);
    // The second starts: the first round knows the first node's run is a new one, so it is
    // catching up, not one node checking the chain at its old height.
    fixture.run(1);
    let back = until(&mut view, "a herd again", |view| {
        view.state != HerdState::Off
    })
    .await;
    assert!(
        matches!(
            back.node(&id(0)).map(|node| &node.relation),
            Some(Relation::CatchingUp { .. })
        ),
        "{back:?}"
    );
    assert_eq!(back.state, HerdState::Checking, "{}", back.headline);
}

#[tokio::test(start_paused = true)]
async fn a_forwarder_says_when_a_phase_changed_before_its_task_first_ran() {
    // The actor decides whether to compare right after it spawns a member's forwarder, and
    // waits with no timer when it does not: a change between the two must still wake it.
    let (fixture, _herd) = Fixture::start(&[Network::Mainnet; 2], None);
    fixture.stop(1);
    let member = fixture.members.borrow()[1].clone();
    let (ticks_tx, mut ticks_rx) = mpsc::channel(1);
    let forwarder = forward(member, Network::Mainnet, ticks_tx);
    fixture.run(1);
    tokio::spawn(forwarder);
    tokio::time::timeout(Duration::from_secs(1), ticks_rx.recv())
        .await
        .expect("the start is said")
        .expect("the forwarder runs");
}

#[tokio::test(start_paused = true)]
async fn rounds_run_every_ten_seconds() {
    // Two running nodes that agree, and no tip that moves: only the timer starts rounds.
    let (_fixture, herd) = Fixture::start(&[Network::Mainnet; 2], None);
    let view = herd.watch(Network::Mainnet);
    assert_eq!(
        rounds_seen(&view, Duration::from_secs(60)).await,
        vec![0, 10, 20, 30, 40, 50]
    );
}

/// Three nodes on fake-zebrad's chains: the first two on its own, the third from `third` at
/// `height`, syncing when `syncing` is set.
fn three_fakes(third: &str, height: u32, syncing: bool) -> (Fixture<Fakes>, super::HerdHandle) {
    let mut fakes = Fakes::default();
    fakes.put(id(0), "", H);
    fakes.put(id(1), "", H);
    fakes.put(id(2), third, height);
    let (fixture, herd) = Fixture::start_on(fakes, &[Network::Mainnet; 3], None, false);
    if syncing {
        fixture.syncing(2);
    }
    (fixture, herd)
}

/// fake-zebrad's `fork_at` with a seed of its own is a split, with the last block every seed
/// shares as the last common block and both seeds' next blocks as the first divergent ones.
#[tokio::test(start_paused = true)]
async fn a_fake_forked_at_a_height_is_a_split_with_its_last_common_block() {
    let fork_at = H - 10;
    let (fixture, herd) = three_fakes(&format!("fork_at={fork_at},fork_seed=7"), H, false);
    let mut view = herd.watch(Network::Mainnet);
    let view = until(&mut view, "the split", |view| !view.splits.is_empty()).await;
    let [split] = &view.splits[..] else {
        panic!("one split: {:?}", view.splits);
    };
    let fakes = fixture.chain.borrow();
    assert_eq!(
        (&split.a[..], &split.b[..]),
        (&[id(0), id(1)][..], &[id(2)][..])
    );
    assert_eq!(
        split.last_common,
        Some(BlockRef {
            height: fork_at,
            hash: fake_chain::block_hash(u64::from(fork_at)),
        })
    );
    assert_eq!(
        split.first_divergent,
        (
            fork_at + 1,
            fakes.hash(&id(0), fork_at + 1),
            fakes.hash(&id(2), fork_at + 1)
        )
    );
    assert_ne!(split.first_divergent.1, split.first_divergent.2);
    assert_eq!(
        (&split.tip_a, &split.tip_b),
        (&fakes.tip(&id(0)).unwrap(), &fakes.tip(&id(2)).unwrap())
    );
    assert!(!split.past_rollback);
}

/// A fake syncing on a seed of its own 2,000 blocks below the others (the path of seed 24) is
/// still checked, while its tip climbs; past the rollback window it says so.
#[tokio::test(start_paused = true)]
async fn a_fake_syncing_on_its_own_branch_2_000_blocks_behind_is_still_checked() {
    for (fork_at, past_rollback) in [(H - 2_500, false), (H - 3_500, true)] {
        let spec = format!("fork_at={fork_at},fork_seed=24");
        let (fixture, herd) = three_fakes(&spec, H - 2_000, true);
        let mut view = herd.watch(Network::Mainnet);
        for _ in 0..12 {
            tokio::time::sleep(Duration::from_secs(10)).await;
            fixture.chain.send_modify(|fakes| {
                if let Some((_, height)) = fakes.0.get_mut(&id(2)) {
                    *height += 10;
                }
            });
            fixture.publish();
            fixture.syncing(2);
        }
        let view = until(&mut view, "the split", |view| !view.splits.is_empty()).await;
        assert!(
            matches!(
                view.node(&id(2)).map(|node| &node.relation),
                Some(Relation::CatchingUp { .. })
            ),
            "{view:?}"
        );
        let [split] = &view.splits[..] else {
            panic!("one split: {:?}", view.splits);
        };
        assert_eq!(split.b, [id(2)]);
        assert_eq!(
            split.last_common.as_ref().map(|block| block.height),
            Some(fork_at)
        );
        assert_eq!(split.first_divergent.0, fork_at + 1);
        assert_eq!(
            split.past_rollback,
            past_rollback,
            "a fork at H - {}",
            H - fork_at
        );
    }
}

/// A fake behind on the others' chain, synced or syncing, is no split.
#[tokio::test(start_paused = true)]
async fn a_fake_lagging_on_the_same_chain_is_no_split() {
    for (behind, syncing) in [(50, false), (2_000, true)] {
        let (_fixture, herd) = three_fakes("", H - behind, syncing);
        let mut view = herd.watch(Network::Mainnet);
        until(&mut view, "the herd", |view| {
            view.nodes.len() == 3 && view.state != HerdState::Checking
        })
        .await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        let view = view.borrow();
        assert!(view.splits.is_empty(), "{behind} behind: {:?}", view.splits);
        assert_eq!(view.branches.len(), 1);
    }
}
