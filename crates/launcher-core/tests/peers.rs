//! PeerWatch against fake-zebrads, polled every second. One node with the canned `getpeerinfo`
//! (8 peers, 3 inbound): one poll per interval, `get_node_peers` answered without asking the
//! node, and a stopped node with no list. Five nodes whose peers files (`FAKE_ZEBRAD_PEERS`)
//! script their peers: zebrad with `getnodeaddresses`, zebrad refusing `verbose`, zebrad
//! ignoring it, zebrad without the method, and Zakura; their churn reaches the Recorder, their
//! sets the reports and, once a GeoIP table comes, the map, and their lists the own nodes that
//! PeerWatch publishes. And address books at the 4 MiB cap.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    geo::{GeoTable, GeoView, Limits, table::build},
    monitor::Cadence,
    net::PeerAddr,
    nodes::{NodeLayout, NodeSpec},
    p2p::OwnNet,
    paths::Paths,
    peers::{self, PeerWatchHandle, Samples},
    recorder::{self, Latest, RecorderConfig, RecorderHandle, Sources, store::SeriesFiles},
    registry::{self, NodeHandle, RegistryConfig, RegistryHandle},
    rpc::BOOK_BODY_CAP,
    settings::{SettingsHandle, SettingsStore},
    supervisor::StartOptions,
};
use launcher_types::{
    Network, NodeId, NodeKind, NodePort, NodeProgram, Phase, RpcProblemKind,
    map::{GeoState, Seen},
    peers::{
        BookState, NodePeers, PeerGauges, PeerSetKind, PeersQuery, PeersReport, SetSource, project,
    },
};
use serde_json::{Value, json};
use tokio::sync::watch;

#[path = "support/helpers.rs"]
mod support;
use support::{LIMIT, fake_zebrad, free_ports, within};

/// PeerWatch's interval in these tests.
const EVERY: Duration = Duration::from_secs(1);
/// The Recorder's.
const TICK: Duration = Duration::from_millis(100);

struct Fixture {
    dir: tempfile::TempDir,
    paths: Paths,
    settings: SettingsHandle,
    /// Its nodes stop when it goes.
    registry: RegistryHandle,
    nodes: Vec<NodeHandle>,
    peers: PeerWatchHandle,
    /// PeerWatch's GeoIP view, with no table at first.
    geo: watch::Sender<GeoView>,
}

impl Fixture {
    /// Node `i`'s peers file.
    fn file(&self, i: usize) -> PathBuf {
        peers_file(self.dir.path(), &self.nodes[i].id)
    }

    /// Starts node `i` and waits until it runs.
    async fn start(&self, i: usize) {
        let node = &self.nodes[i];
        within(node.start(&self.settings.current(), StartOptions::default()))
            .await
            .expect("fake-zebrad starts");
        support::wait_status(&node.supervisor, LIMIT, "Running", |status| {
            status.phase == Phase::Running
        })
        .await;
    }

    /// A Recorder of the fixture's nodes and PeerWatch, writing at every tick.
    fn recorder(&self) -> RecorderHandle {
        let config = RecorderConfig {
            every: TICK,
            flush_ticks: 1,
            ..RecorderConfig::new(self.paths.clone())
        };
        let machine = watch::channel(None).1;
        let sources = Sources::of(
            &self.registry,
            machine,
            self.peers.samples.clone(),
            Arc::default(),
        );
        recorder::spawn(config, recorder::channel(), sources).expect("the Recorder's thread")
    }

    /// A report on the Mainnet nodes' `set`, once each node's book came or its fetch failed.
    async fn report(&self, set: PeerSetKind) -> PeersReport {
        let query = PeersQuery {
            network: Network::Mainnet,
            set,
            map: false,
        };
        let settled =
            |node: &NodePeers| node.source != SetSource::Waiting || node.problem.is_some();
        within(async {
            loop {
                let report = self
                    .peers
                    .report(query)
                    .await
                    .expect("an answer within 5 s");
                if report.nodes.iter().all(settled) {
                    return report;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
    }

    /// Writes `peers` as node 0's connected list.
    fn list(&self, peers: Connected) {
        let read = fs::read(self.file(0)).expect("the peers file");
        let mut file: Value = serde_json::from_slice(&read).expect("JSON");
        file["peers"] = connected(peers);
        write(&self.file(0), &file);
    }

    /// Waits until PeerWatch counted `churn` for node 0's run.
    async fn counted(&self, churn: [u32; 4]) {
        let id = &self.nodes[0].id;
        let counted = |samples: &Samples| {
            let sample = samples.get(id);
            sample.is_some_and(|sample| sample.churn == churn)
        };
        let mut samples = self.peers.samples.clone();
        within(samples.wait_for(counted))
            .await
            .expect("PeerWatch runs");
    }
}

fn peers_file(dir: &Path, id: &NodeId) -> PathBuf {
    dir.join(format!("{id}.peers.json"))
}

/// Writes `peers` to `path` in one step, so the fake reads either the old file or the new.
fn write(path: &Path, peers: &Value) {
    let draft = path.with_extension("draft");
    fs::write(&draft, serde_json::to_vec(peers).expect("JSON")).expect("the draft");
    fs::rename(&draft, path).expect("the peers file");
}

/// Mainnet nodes of `nodes`' ids and kinds, Running, and PeerWatch polling them every
/// [`EVERY`]. A node with a peers file runs with it in `FAKE_ZEBRAD_PEERS`; one without
/// answers `getpeerinfo` with the fake's 8 canned peers.
async fn running(nodes: &[(&str, NodeKind, Option<Value>)]) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("the launcher's folders");
    let settings = SettingsStore::open(&paths).expect("settings");
    let mut files = BTreeMap::new();
    let mut specs = Vec::new();
    for (id, kind, peers) in nodes {
        let id = NodeId::new(*id).expect("a valid id");
        if let Some(peers) = peers {
            let file = peers_file(dir.path(), &id);
            write(&file, peers);
            files.insert(id.clone(), file);
        }
        let ports = kind.default_ports(Network::Mainnet);
        let free = free_ports(ports.len()).into_iter();
        let ports =
            (ports.into_iter().zip(free)).map(|(port, free)| NodePort { port: free, ..port });
        // A Zakura has no bundled program; the registry runs the fake whatever a node names.
        let program = match kind {
            NodeKind::Zakura => NodeProgram::File {
                path: fake_zebrad().display().to_string(),
            },
            NodeKind::Zebrad => NodeProgram::Bundled,
        };
        specs.push(NodeSpec {
            id: id.clone(),
            name: id.to_string(),
            kind: *kind,
            program,
            ports: ports.collect(),
            layout: NodeLayout::Folder,
            ..NodeSpec::first(Network::Mainnet)
        });
    }
    within(settings.save_nodes(specs)).await.expect("the nodes");
    within(settings.update(|settings| settings.first_run_done = true))
        .await
        .expect("first run done");
    let mut config = RegistryConfig::new(paths.clone(), fake_zebrad());
    config.customize = Some(Arc::new(move |spec, supervisor| {
        let mut env = vec![("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "60000".into())];
        if let Some(file) = files.get(&spec.id) {
            env.push(("FAKE_ZEBRAD_PEERS".into(), file.as_os_str().to_owned()));
        }
        if spec.kind == NodeKind::Zakura {
            env.push(("FAKE_ZEBRAD_IMPL".into(), "zakura".into()));
        }
        supervisor.command.env = env;
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    let fast = Duration::from_millis(200);
    config.monitor_cadence = Cadence::uniform(fast);
    (config.metrics_interval, config.resource_interval) = (fast, fast);
    let registry = registry::spawn(config, settings.clone()).expect("the registry");
    let (geo, view) = watch::channel(GeoView {
        state: GeoState::Absent,
        table: None,
    });
    let peers = peers::spawn(&registry, EVERY, view, Arc::default());
    let fx = Fixture {
        nodes: registry.nodes().to_vec(),
        dir,
        paths,
        settings,
        registry,
        peers,
        geo,
    };
    for i in 0..fx.nodes.len() {
        fx.start(i).await;
    }
    // The first poll comes within an interval.
    let mut samples = fx.peers.samples.clone();
    let polled = |samples: &Samples| fx.nodes.iter().all(|node| samples.contains_key(&node.id));
    within(samples.wait_for(polled))
        .await
        .expect("PeerWatch runs");
    fx
}

/// The `getpeerinfo` calls fake-zebrad received; `fakegetcallcounts` itself is not counted.
async fn polls(node: &NodeHandle) -> u64 {
    let client = node.rpc.borrow().clone().expect("a running node's client");
    let counts: Value = within(client.call("fakegetcallcounts", json!([])))
        .await
        .expect("call counts");
    counts["getpeerinfo"].as_u64().expect("a count")
}

/// A node is polled once an interval, `get_node_peers` asks it nothing, and once it stops it has
/// no list and no sample.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_is_polled_once_an_interval_and_asks_add_no_poll() {
    let fx = running(&[("zebrad-mainnet", NodeKind::Zebrad, None)]).await;
    let node = &fx.nodes[0];
    let (start, first) = (Instant::now(), polls(node).await);
    let sample = fx.peers.samples.borrow()[&node.id].clone();
    // The 5 outbound peers are all in 192.0.0.0/16.
    let sizes = (sample.inbound, sample.outbound, sample.out_top_group);
    assert_eq!(sizes, (3, 5, 5));
    assert_eq!(sample.run, node.supervisor.status().run);
    let mut asks = 0;
    while start.elapsed() < 4 * EVERY {
        let list = within(fx.peers.node_peers(&node.id))
            .await
            .expect("an answer within 5 s")
            .expect("a Running node's list");
        assert_eq!(list.len(), 8);
        asks += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let polled = polls(node).await.saturating_sub(first);
    // One poll per interval, give or take one at either end of the window; each ask would
    // have added one.
    let intervals = start.elapsed().as_millis() / EVERY.as_millis();
    assert!(asks > 20, "{asks} asks");
    assert!(
        (intervals.saturating_sub(1)..=intervals + 1).contains(&u128::from(polled)),
        "{polled} polls in {intervals} intervals"
    );
    // The same 8 peers each time: nobody joined or left.
    let sample = fx.peers.samples.borrow()[&node.id].clone();
    assert_eq!((sample.churn, sample.stale), ([0; 4], false));

    within(node.supervisor.stop())
        .await
        .expect("fake-zebrad stops");
    let answer = within(fx.peers.node_peers(&node.id))
        .await
        .expect("an answer within 5 s");
    assert_eq!(answer, None);
    let mut samples = fx.peers.samples.clone();
    within(samples.wait_for(|samples| samples.is_empty()))
        .await
        .expect("the sample goes with the run");
}

/// A connected list: `192.0.2.<host>`, inbound or not. An inbound peer has a port of its own,
/// an outbound one the network's.
type Connected = &'static [(u8, bool)];

/// The scripted node's connected lists, each seen by a poll: in its first run, then in its
/// second, after the Recorder started again.
const RUN_1: [Connected; 3] = [
    &[(1, true), (2, true), (3, false), (4, false)],
    // 5 and 6 join, 1 leaves.
    &[(2, true), (3, false), (4, false), (5, true), (6, false)],
    // 7 joins, 3 and 5 leave.
    &[(2, true), (4, false), (6, false), (7, false)],
];
const RUN_2: [Connected; 2] = [
    &[(2, true), (4, false), (6, false), (7, false)],
    // 8 joins, 4 leaves.
    &[(2, true), (6, false), (7, false), (8, true)],
];

/// The other nodes' connected lists, which do not change.
const OTHERS: [Connected; 4] = [
    &[(2, true), (4, false), (10, false)],
    &[(4, false), (10, false), (11, false)],
    &[(2, false), (11, false)],
    &[(2, false), (12, false)],
];

/// A book entry: `203.0.113.<host>`, its state as zebrad names it, whether an inbound
/// connection made it, and how many seconds ago its last message came (0: none).
type Entry = (u8, &'static str, bool, u64);

/// The full book, each entry with the state Zeal reads for it; the last in a state Zeal does
/// not know.
const FULL: [(Entry, BookState); 8] = [
    ((1, "connected", false, 10), BookState::Live),
    ((2, "connected", false, 1_000), BookState::Stale),
    ((3, "connecting", false, 0), BookState::Pending),
    ((4, "never_connected", false, 0), BookState::New),
    ((5, "failed", true, 300), BookState::Failed),
    ((6, "failed", false, 0), BookState::Failed),
    ((7, "connected", true, 5), BookState::Live),
    ((8, "banned", false, 0), BookState::Other),
];

/// The other nodes' books. The refusing and the ignoring node gossip their entries that are
/// not inbound; the node without the method and Zakura list none.
const BOOKS: [&[Entry]; 4] = [
    &[
        (1, "connected", false, 10),
        (4, "failed", false, 0),
        (8, "never_connected", false, 0),
        (9, "failed", true, 9),
    ],
    &[
        (2, "connected", false, 10),
        (4, "connected", false, 10),
        (9, "never_connected", false, 0),
        (10, "failed", true, 9),
    ],
    &[(1, "connected", false, 10)],
    &[(1, "connected", false, 10)],
];

/// The book states in [`launcher_types::peers::BookCounts::states`]' order.
const STATES: [BookState; 6] = [
    BookState::Live,
    BookState::Stale,
    BookState::Pending,
    BookState::New,
    BookState::Failed,
    BookState::Other,
];

/// The port of a peer at `host`: its own when it connected to the node, the network's else.
fn port(host: u8, inbound: bool) -> u16 {
    if inbound {
        40_000 + u16::from(host)
    } else {
        8233
    }
}

/// A connected list as `getpeerinfo` answers it.
fn connected(peers: Connected) -> Value {
    let peer = |&(host, inbound): &(u8, bool)| {
        let port = port(host, inbound);
        json!({"addr": format!("192.0.2.{host}:{port}"), "inbound": inbound,
               "connection_state": "connected", "subver": "/Zebra:7.3.0/", "version": 170_140})
    };
    peers.iter().map(peer).collect()
}

/// Book entries as `getnodeaddresses` answers them with `verbose`, fetched at about `now`.
fn book(entries: impl IntoIterator<Item = Entry>, now: u64) -> Value {
    let entry = |(host, state, inbound, age): Entry| {
        let port = port(host, inbound);
        let mut entry = json!({"time": now, "services": 1, "address": format!("203.0.113.{host}"),
                               "port": port, "network": "ipv4", "connection_state": state,
                               "inbound": inbound, "subver": "/Zebra:7.3.0/", "version": 170_140});
        if age > 0 {
            entry["last_response"] = json!(now - age);
        }
        entry
    };
    entries.into_iter().map(entry).collect()
}

/// The IPs of a connected list.
fn connected_ips(peers: Connected) -> Vec<IpAddr> {
    let ip = |&(host, _): &(u8, bool)| IpAddr::from([192, 0, 2, host]);
    peers.iter().map(ip).collect()
}

/// The IPs of book entries.
fn book_ips<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<IpAddr> {
    let ip = |&(host, ..): &Entry| IpAddr::from([203, 0, 113, host]);
    entries.into_iter().map(ip).collect()
}

/// A GeoIP table that places 192.0.2.0/24 in Germany, and its file.
fn geoip() -> (tempfile::NamedTempFile, Arc<GeoTable>) {
    let csv = "192.0.2.0,192.0.2.255,EU,DE,Berlin,Berlin,52.52,13.4\n\
               2001:db8::,2001:db8::ffff,EU,DE,Berlin,Berlin,52.52,13.4\n";
    let mut file = tempfile::NamedTempFile::new().expect("a temporary file");
    let limits = Limits {
        rows: 10,
        bytes: 1 << 10,
        countries: 1,
    };
    build(
        csv.as_bytes(),
        file.as_file_mut(),
        "2026-12",
        &limits,
        |_| true,
    )
    .expect("a CSV");
    let table = GeoTable::open(file.path(), |_| true).expect("the table just built");
    (file, Arc::new(table))
}

/// A report's masks over `sets`, node `i`'s IPs as bit `i`.
fn masks(sets: &[Vec<IpAddr>]) -> Vec<(u8, u32)> {
    let mut of: BTreeMap<IpAddr, u8> = BTreeMap::new();
    for (bit, set) in sets.iter().enumerate() {
        for ip in set {
            *of.entry(*ip).or_default() |= 1 << bit;
        }
    }
    let each: Vec<(u8, u32)> = of.into_values().map(|mask| (mask, 1)).collect();
    project(&each, u8::MAX)
}

/// The joins and leaves across `lists`, seen in turn: `[joined in, joined out, left in, left
/// out]`, as the Recorder's `pc` counts them.
fn churn(lists: &[Connected]) -> [u32; 4] {
    let mut counts = [0u32; 4];
    for pair in lists.windows(2) {
        let (old, new): (BTreeSet<_>, BTreeSet<_>) =
            (pair[0].iter().collect(), pair[1].iter().collect());
        let joined = new.difference(&old).map(|peer| (0, peer));
        for (slot, &&(_, inbound)) in joined.chain(old.difference(&new).map(|peer| (2, peer))) {
            counts[slot + usize::from(!inbound)] += 1;
        }
    }
    counts
}

/// Waits until `recorder`'s row of `node` carries `churn`.
async fn recorded(recorder: &RecorderHandle, node: &NodeId, churn: [u32; 4]) {
    let mut latest = recorder.latest();
    let carries = |latest: &Arc<Latest>| {
        latest
            .get(node.as_str())
            .and_then(|recent| recent.now.churn)
            == Some(churn)
    };
    within(latest.wait_for(carries))
        .await
        .expect("the Recorder runs");
}

/// Five Mainnet nodes: zebrad with `getnodeaddresses`, zebrad refusing `verbose`, zebrad
/// ignoring it, zebrad without the method, and Zakura. The first's list follows a script of
/// joins and leaves, which the Recorder stores and counts on from after it starts again; the
/// node stopped in the middle of its run counts no departures. The reports compare the
/// connected sets, and the books under All and under each state; each node's book is what its
/// RPC allows, and each metrics page gives the file's gauges.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_nodes_churn_compare_and_list_their_books_as_their_rpc_allows() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let gauges = |n: u16| [10 + n, 200 + n, 1 + n, 3_000 + n, 1_500 + n];
    let full = book(FULL.map(|(entry, _)| entry), now);
    let mut nodes = vec![(
        "rpc",
        NodeKind::Zebrad,
        Some(json!({"peers": connected(RUN_1[0]), "book": full, "gauges": gauges(0)})),
    )];
    let switches = [
        ("refuses", Some("refuse")),
        ("ignores", Some("ignore")),
        ("without", Some("absent")),
        ("zakura", None),
    ];
    for (n, ((id, switch), (peers, entries))) in
        (1..).zip(switches.into_iter().zip(OTHERS.into_iter().zip(BOOKS)))
    {
        let book = book(entries.iter().copied(), now);
        let mut file =
            json!({"peers": connected(peers), "book": book, "gauges": gauges(n), "v2": 3});
        let kind = match switch {
            Some(switch) => {
                file["verbose"] = json!(switch);
                NodeKind::Zebrad
            }
            None => NodeKind::Zakura,
        };
        nodes.push((id, kind, Some(file)));
    }
    let fx = running(&nodes).await;
    let id = fx.nodes[0].id.clone();

    // Each metrics page gives its file's book gauges, and Zakura's its P2P v2 connections.
    for (n, node) in (0..).zip(&fx.nodes) {
        let v2 = (node.spec().kind == NodeKind::Zakura).then_some(3);
        let want = Some(PeerGauges {
            book: gauges(n),
            v2,
        });
        let mut metrics = node.metrics.clone();
        let read = metrics.wait_for(|page| page.as_ref().and_then(|page| page.peers) == want);
        within(read).await.expect("the metrics poller runs");
    }

    // The script's first run, stored by the Recorder.
    let first = fx.recorder();
    for seen in 2..=RUN_1.len() {
        fx.list(RUN_1[seen - 1]);
        fx.counted(churn(&RUN_1[..seen])).await;
    }
    let run_1 = churn(&RUN_1);
    recorded(&first, &id, run_1).await;

    // The connected sets: the scripted node's last list and the others'.
    let mut sets = vec![connected_ips(RUN_1[2])];
    sets.extend(OTHERS.map(connected_ips));
    let report = fx.report(PeerSetKind::Connected).await;
    assert_eq!(report.masks, masks(&sets));

    // The own nodes: every IP of the lists, the Zebra peers they dialled, and the fake's
    // protocol version. An IP several nodes list comes once from each.
    let mut own = fx.peers.own.clone();
    let versioned = |own: &Arc<OwnNet>| own.version.is_some();
    let own = within(own.wait_for(versioned))
        .await
        .expect("PeerWatch runs")
        .clone();
    let mainnet = &own;
    let ips: BTreeSet<IpAddr> = sets.iter().flatten().copied().collect();
    let connected: BTreeSet<IpAddr> = mainnet.connected.iter().copied().collect();
    assert_eq!(
        (connected, mainnet.connected.len()),
        (ips, sets.iter().flatten().count())
    );
    let dialled: BTreeSet<_> = [&RUN_1[2], &OTHERS[0], &OTHERS[1], &OTHERS[2], &OTHERS[3]]
        .into_iter()
        .flat_map(|list| list.iter().filter(|(_, inbound)| !inbound))
        .map(|&(host, _)| {
            (
                PeerAddr::new([192, 0, 2, host].into(), 8233).expect("usable"),
                0,
            )
        })
        .collect();
    let outbound: BTreeSet<_> = mainnet.outbound.iter().copied().collect();
    assert_eq!(outbound, dialled);
    assert_eq!(mainnet.version, Some(170_140));
    assert!(!format!("{own:?}").contains("192.0."), "{own:?}");

    // Once a GeoIP table comes, the map places every connected IP, seen now, under the
    // report's masks.
    let (_file, table) = geoip();
    fx.geo.send_replace(GeoView {
        state: GeoState::Ready { newer: false },
        table: Some(table),
    });
    let query = PeersQuery {
        network: Network::Mainnet,
        set: PeerSetKind::Connected,
        map: true,
    };
    let (masked, map) = within(async {
        loop {
            let report = fx.peers.report(query).await.expect("an answer within 5 s");
            let map = report.map.expect("asked for");
            if map.unplaced == 0 {
                return (report.masks, map);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    let mut by_mask: BTreeMap<u8, u32> = BTreeMap::new();
    for count in &map.peers {
        assert_eq!(
            (count.seen, String::from(count.place.country)),
            (Seen::Now, "DE".into())
        );
        *by_mask.entry(count.mask).or_default() += count.count;
    }
    let by_mask: Vec<(u8, u32)> = by_mask.into_iter().collect();
    assert_eq!(
        (project(&by_mask, u8::MAX), map.month.as_deref()),
        (masked, Some("2026-12"))
    );

    // The books: the full one, the gossiped sets of the refusing and the ignoring node, and
    // none of the node without the method and of Zakura.
    let report = fx.report(PeerSetKind::Book { state: None }).await;
    let sources: Vec<SetSource> = report.nodes.iter().map(|node| node.source).collect();
    assert!(
        matches!(
            sources[..],
            [
                SetSource::Book { .. },
                SetSource::Gossiped { refused: true, .. },
                SetSource::Gossiped { refused: false, .. },
                SetSource::NoBook,
                SetSource::NoBook,
            ]
        ),
        "{sources:?}"
    );
    let mut states = [[0u32; 2]; 6];
    for ((.., inbound, _), state) in FULL {
        let i = STATES.iter().position(|of| *of == state).expect("a state");
        states[i][usize::from(inbound)] += 1;
    }
    let books: Vec<_> = (report.nodes.iter())
        .map(|node| node.book.map(|book| book.states))
        .collect();
    assert_eq!(books, [Some(states), None, None, None, None]);
    let gossiped = |entries: &[Entry]| book_ips(entries.iter().filter(|(.., inbound, _)| !inbound));
    let all = [
        book_ips(FULL.iter().map(|(entry, _)| entry)),
        gossiped(BOOKS[0]),
        gossiped(BOOKS[1]),
    ];
    assert_eq!(report.masks, masks(&all));
    for state in STATES {
        let report = fx.report(PeerSetKind::Book { state: Some(state) }).await;
        let entries = FULL.iter().filter(|(_, of)| *of == state);
        let set = book_ips(entries.map(|(entry, _)| entry));
        assert_eq!(report.masks, masks(&[set]), "{state:?}");
    }

    // The scripted node stops in the middle of its run: its list goes without departures, and
    // the run's counts are what the Recorder stores as it closes the run.
    within(fx.nodes[0].supervisor.stop())
        .await
        .expect("fake-zebrad stops");
    let mut samples = fx.peers.samples.clone();
    within(samples.wait_for(|samples| !samples.contains_key(&id)))
        .await
        .expect("the sample goes with the run");
    let mut latest = first.latest();
    latest.mark_unchanged();
    for _ in 0..3 {
        within(latest.changed()).await.expect("the Recorder ticks");
    }
    recorded(&first, &id, run_1).await;
    assert!(first.flush().await, "the Recorder writes its files");
    let files = SeriesFiles::node(&fx.nodes[0].paths);
    let stored = fs::read(files.node_json).expect("node.json");
    let stored: Value = serde_json::from_slice(&stored).expect("JSON");
    assert_eq!(stored["base"]["pc"], json!(run_1), "{stored}");

    // The Recorder starts again and counts on from what it stored, through the node's next run,
    // whose first list joins none.
    let second = fx.recorder();
    recorded(&second, &id, run_1).await;
    fx.list(RUN_2[0]);
    fx.start(0).await;
    fx.counted([0; 4]).await;
    fx.list(RUN_2[1]);
    let run_2 = churn(&RUN_2);
    fx.counted(run_2).await;
    recorded(&second, &id, [0, 1, 2, 3].map(|i| run_1[i] + run_2[i])).await;
    assert!(second.flush().await, "the Recorder writes its files");
    within(fx.registry.shutdown()).await;
}

/// The widest verbose entry Zebra answers, at `2001:db8:ffff:ffff:ffff:ffff:ffff:<0x1000 + i>`,
/// with an agent of `agent` bytes that zebrad's cleaning keeps: letters, digits and `/:.`.
fn widest(i: u16, agent: usize, now: u64) -> Value {
    let agent = format!("/Zebra:7.3.0/{}", "a".repeat(agent - 13));
    json!({"time": now, "services": u64::MAX,
           "address": format!("2001:db8:ffff:ffff:ffff:ffff:ffff:{:04x}", 0x1000 + i),
           "port": 65_535, "network": "ipv6", "connection_state": "never_connected",
           "inbound": false, "source": "gossiped", "last_response": now,
           "untrusted_last_seen": now, "last_attempt": now, "last_failure": now,
           "subver": agent, "version": u32::MAX})
}

/// The largest book zebrad answers, 5,000 entries of 607 B with cleaned 256-byte agents, is read
/// within the 4 MiB cap; a book over 5 MiB is refused unread, and its node shows why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_book_of_3_mb_is_read_and_one_of_5_mib_refused() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let largest: Value = (0..5_000).map(|i| widest(i, 256, now)).collect();
    let over: Value = (0..5_000).map(|i| widest(i, 700, now)).collect();
    let size = |book: &Value| serde_json::to_string(book).expect("JSON").len();
    assert!(
        (3_000_000..BOOK_BODY_CAP).contains(&size(&largest)),
        "{}",
        size(&largest)
    );
    assert!(size(&over) > 5 << 20, "{}", size(&over));
    let fx = running(&[
        ("largest", NodeKind::Zebrad, Some(json!({"book": largest}))),
        ("over", NodeKind::Zebrad, Some(json!({"book": over}))),
    ])
    .await;

    let report = fx.report(PeerSetKind::Book { state: None }).await;
    let [read, refused] = &report.nodes[..] else {
        panic!("two nodes: {:?}", report.nodes)
    };
    assert!(matches!(read.source, SetSource::Book { .. }), "{read:?}");
    let new = read.book.map(|book| book.states[3]);
    assert_eq!(
        (new, read.problem, read.truncated),
        (Some([5_000, 0]), None, false)
    );
    assert_eq!(read.counts.total, 5_000);
    let refused = (refused.source, refused.problem, refused.book);
    assert_eq!(
        refused,
        (SetSource::Waiting, Some(RpcProblemKind::TooLarge), None)
    );
    within(fx.registry.shutdown()).await;
}
