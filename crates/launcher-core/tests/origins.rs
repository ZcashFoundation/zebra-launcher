//! Block origins end to end, on Linux, where every 127.x.y.z is loopback: two fake nodes
//! (`support/p2p.rs`) announce three blocks to the crawler's listener; the crawler's sightings
//! go to Origins, which asks a synced Running fake-zebrad's `getblock <hash> 2` for each (a benign
//! coinbase, a hostile one, and an answer over 1 MiB) and keeps each block with its place, tag
//! and template mark. A fourth hash, which the node does not have, is asked again 20 s after its
//! "not found", then skipped. The answer, serialized, holds no IP literal, and turning crawling
//! off drops it.

#![cfg(target_os = "linux")]

#[path = "../src/bin/fake/chain.rs"]
mod chain;
#[path = "support/p2p.rs"]
mod fake;
#[path = "support/helpers.rs"]
mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use fake::Script;
use launcher_core::geo::{GeoTable, GeoView, Limits as GeoLimits, table::build};
use launcher_core::monitor::Cadence;
use launcher_core::net::PeerAddr;
use launcher_core::nodes::{NodeLayout, NodeSpec};
use launcher_core::origins::{self, OriginsHandle};
use launcher_core::p2p::conn::{LIMITS, Limits};
use launcher_core::p2p::{self, OwnNet, OwnNets, P2pConfig, P2pInputs};
use launcher_core::paths::Paths;
use launcher_core::registry::{self, RegistryConfig};
use launcher_core::settings::SettingsStore;
use launcher_core::supervisor::StartOptions;
use launcher_types::map::{Country, GeoState, Origins, Place, cell};
use launcher_types::{Network, NodeKind, NodePort, Phase};
use support::{LIMIT, fake_zebrad, free_ports, within};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// 127.`x`.0.1:`port`.
fn at(x: u8, port: u16) -> SocketAddr {
    ([127, x, 0, 1], port).into()
}

/// The place of every loopback IP in [`table`].
fn place() -> Place {
    Place {
        cell: cell(52.52, 13.4),
        country: Country(*b"DE"),
    }
}

/// A GeoIP table that places 127.0.0.0/8 at [`place`], with a documentation range too.
fn table() -> GeoView {
    let csv = "127.0.0.0,127.255.255.255,EU,DE,Berlin,Berlin,52.52,13.4\n\
               2001:db8::,2001:db8::ffff,EU,DE,Berlin,Berlin,52.52,13.4\n";
    let mut file = tempfile::NamedTempFile::new().expect("a temporary file");
    let limits = GeoLimits {
        rows: 10,
        bytes: 1 << 10,
        countries: 1,
    };
    let csv = csv.as_bytes();
    build(csv, file.as_file_mut(), "2026-12", &limits, |_| true).expect("a CSV");
    let table = GeoTable::open(file.path(), |_| true).expect("the table just built");
    GeoView {
        state: GeoState::Ready { newer: false },
        table: Some(Arc::new(table)),
    }
}

/// The hash of block `first` of [`chain::BLOCKS`] in P2P order: RPC names it in reverse, so its
/// last byte comes first there.
fn hash(first: u8) -> [u8; 32] {
    let mut hash = [0x11; 32];
    (hash[0], hash[31]) = (0x07, first);
    hash
}

/// The IPv4 and IPv6 literals in `text`: 4 numbers joined by dots, or hex digits with 2 colons
/// or more.
fn ip_literals(text: &str) -> Vec<&str> {
    let v4 = text.split(|c: char| !(c.is_ascii_digit() || c == '.'));
    let v4 = v4.filter(|run| run.split('.').filter(|part| !part.is_empty()).count() >= 4);
    let v6 = text.split(|c: char| !(c.is_ascii_hexdigit() || c == ':'));
    v4.chain(v6.filter(|run| run.matches(':').count() >= 2))
        .collect()
}

/// A Running fake-zebrad on Mainnet, at the tip; it stops when the registry goes.
async fn node(dir: &tempfile::TempDir) -> registry::RegistryHandle {
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("the launcher's folders");
    let settings = SettingsStore::open(&paths).expect("settings");
    let ports = NodeKind::Zebrad.default_ports(Network::Mainnet);
    let free = free_ports(ports.len()).into_iter();
    let ports = (ports.into_iter().zip(free)).map(|(port, free)| NodePort { port: free, ..port });
    let spec = NodeSpec {
        ports: ports.collect(),
        layout: NodeLayout::Folder,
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
        supervisor.command.env = vec![
            ("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "60000".into()),
            ("FAKE_ZEBRAD_SYNCED".into(), "1".into()),
        ];
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    config.monitor_cadence = Cadence::uniform(ms(200));
    let registry = registry::spawn(config, settings.clone()).expect("the registry");
    let node = &registry.nodes()[0];
    within(node.start(&settings.current(), StartOptions::default()))
        .await
        .expect("fake-zebrad starts");
    support::wait_status(&node.supervisor, LIMIT, "Running", |status| {
        status.phase == Phase::Running
    })
    .await;
    let mut stats = node.stats.clone();
    within(stats.wait_for(Option::is_some))
        .await
        .expect("stats");
    registry
}

/// The `getblock` calls fake-zebrad received; `fakegetcallcounts` itself is not counted.
async fn getblocks(registry: &registry::RegistryHandle) -> u64 {
    let client = registry.nodes()[0].rpc.borrow().clone();
    let client = client.expect("a running node's client");
    let counts: serde_json::Value = within(client.call("fakegetcallcounts", serde_json::json!([])))
        .await
        .expect("call counts");
    counts["getblock"].as_u64().expect("a count")
}

/// Origins once `holds` it, moving the crawl's clock 10 s every 100 ms so sightings settle.
async fn settled(
    origins: &OriginsHandle,
    ahead: &AtomicU64,
    holds: impl Fn(&Origins) -> bool,
) -> Origins {
    for _ in 0..200 {
        ahead.fetch_add(10_000, Relaxed);
        sleep(ms(100)).await;
        let now = origins.view.borrow().origins(Network::Mainnet, 0);
        if holds(&now) {
            return now;
        }
    }
    panic!(
        "never held: {:?}",
        origins.view.borrow().origins(Network::Mainnet, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn announced_blocks_become_origins_with_their_place_tag_and_template() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = node(&dir).await;

    let zakura = || Script {
        agent: "/Zakura:1.9.1/",
        ..Script::default()
    };
    let a = fake::node(at(30, 0), zakura).await;
    let port = a.at.port();
    let zebra = || Script {
        agent: "/Zebra:7.3.0/",
        ..Script::default()
    };
    let b = fake::node(at(31, port), zebra).await;
    // With 7 own nodes' peers, 9 nodes are reachable: the listener's target is 2, A and B.
    let peers: Vec<SocketAddr> = (40..47).map(|x| at(x, port)).collect();
    let own = OwnNet {
        version: Some(170_200),
        tip: fake::HEIGHT,
        connected: peers.iter().map(SocketAddr::ip).collect(),
        outbound: (peers.iter())
            .map(|at| (PeerAddr::new(at.ip(), at.port()).expect("an address"), 1))
            .collect(),
    };
    let (crawling, on) = watch::channel(true);
    let (_own, own) = watch::channel(Arc::new(OwnNets(vec![(Network::Mainnet, own)])));
    let (_geo, geo) = watch::channel(table());
    let inputs = P2pInputs {
        on: on.clone(),
        own,
        geo,
        counters: Arc::default(),
    };
    let ahead = Arc::new(AtomicU64::new(0));
    let config = P2pConfig {
        seeders: vec![a.at.to_string(), b.at.to_string()],
        port,
        allow_loopback: true,
        limits: Limits {
            shake: ms(500),
            addr: ms(500),
            ..LIMITS
        },
        tick: ms(50),
        ahead: Arc::clone(&ahead),
    };
    let crawler = p2p::spawn(inputs, config);
    let origins = origins::spawn(&registry, on, crawler.heard);

    let listening = || [&a, &b].iter().all(|n| n.accepted() == 2 && n.open() == 1);
    let wait = async {
        while !listening() {
            ahead.fetch_add(10_000, Relaxed);
            sleep(ms(100)).await;
        }
    };
    timeout(LIMIT, wait)
        .await
        .expect("a listener connection to A and one to B");
    sleep(ms(200)).await;

    // A, a Zakura, announces each block first, and B 300 ms later; 0xc0 is no block's.
    let mut firsts: Vec<u8> = chain::BLOCKS.iter().map(|(first, _)| *first).collect();
    firsts.push(0xc0);
    let announced = Instant::now();
    for blocks in [&firsts[..2], &firsts[2..]] {
        let entries: Vec<_> = blocks.iter().map(|first| (2, hash(*first))).collect();
        let inv = fake::msg("inv", &fake::inventory(&entries));
        a.announce.send_replace(inv.clone());
        sleep(ms(300)).await;
        b.announce.send_replace(inv);
        sleep(ms(300)).await;
    }
    let got = settled(&origins, &ahead, |now| now.blocks.len() == 3).await;
    assert_eq!((got.skipped, got.stale, got.first_by), (0, 0, [0, 3, 0, 0]));
    let mut seen: Vec<_> = got
        .blocks
        .iter()
        .map(|o| (o.tag.as_deref(), o.template, o.height))
        .collect();
    seen.sort();
    let tip = u32::try_from(chain::TIP).expect("a u32 height");
    assert_eq!(
        seen,
        [
            (Some("Evil Pool [31m"), Some(NodeKind::Zakura), tip),
            (Some("Foundry USA"), Some(NodeKind::Zebrad), tip),
            (Some("too large to read"), None, 0),
        ]
    );
    for origin in &got.blocks {
        assert_eq!(
            (origin.place, origin.heard, origin.sampled),
            (Some(place()), 2, 2)
        );
        let lead = origin.lead_ms.expect("B announced it too");
        assert!((250..2_000).contains(&lead), "{lead} ms");
    }

    // The unknown hash: asked, asked again 20 s after its -5, then skipped, with no third call.
    let skipped = async {
        while origins.view.borrow().origins(Network::Mainnet, 0).skipped == 0 {
            sleep(ms(200)).await;
        }
    };
    timeout(Duration::from_secs(40), skipped)
        .await
        .expect("the unknown hash is skipped");
    assert!(announced.elapsed() >= Duration::from_secs(20), "after 20 s");
    let now = origins.view.borrow().origins(Network::Mainnet, 0);
    assert_eq!((now.blocks.len(), now.skipped, now.stale), (3, 1, 0));
    assert_eq!(
        getblocks(&registry).await,
        3 + 2,
        "two calls for the unknown hash"
    );

    let payload = serde_json::to_string(&got).expect("JSON");
    assert_eq!(ip_literals(&payload), Vec::<&str>::new(), "{payload}");
    let sample = "a 198.51.100.7 b 2001:db8::1 c 127.0.0.1:8233";
    assert_eq!(
        ip_literals(sample),
        ["198.51.100.7", "127.0.0.1", "2001:db8::1"]
    );

    // Crawling off drops the blocks and the counts; `at` still grows.
    let mut view = origins.view.clone();
    crawling.send_replace(false);
    let cleared = |view: &Arc<origins::OriginsView>| view.origins(Network::Mainnet, 0).skipped == 0;
    within(view.wait_for(cleared)).await.expect("Origins runs");
    let off = origins.view.borrow().origins(Network::Mainnet, 0);
    assert!(off.at > now.at, "{} after {}", off.at, now.at);
    let empty = Origins {
        at: off.at,
        ..Origins::default()
    };
    assert_eq!(off, empty);
}
