//! The RPC client and the monitor against fake-zebrad's JSON-RPC server.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, atomic::Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    herd::tips::{RpcTipSource, TipSource},
    monitor::{self, Cadence, Monitor, MonitorConfig, MonitorOutput},
    nodes::NodeSpec,
    paths::Paths,
    process::Spawner,
    registry::RegistryConfig,
    resources,
    rpc::{RpcClient, RpcError},
    runtime::{self, NodeActors},
};
use launcher_herd::herd::ProbeResult;
use launcher_types::{Network, NodePort, Phase, PortRole, RpcProblemKind, Status};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    runtime::Handle,
    sync::watch,
    time::timeout,
};

const T: Duration = Duration::from_secs(20);

/// How long after it is first asked fake-zebrad dates its end of support, as zebrad does from
/// its own tip: the target spacing of the blocks after its tip, 2,500,000, up to 3,706,000
/// (1,043,404 blocks up to 3,543,404 at 75 s, then 162,596 from NU7 at 25 s), less a day.
const TIP_TO_EOS: u64 = 1_043_404 * 75 + 162_596 * 25 - 86_400;

/// The same from the network's height, fake-zebrad's estimated height 3,000,000: 543,404 blocks
/// up to 3,543,404 at 75 s, then 162,596 from NU7 at 25 s, less a day. The halt comes this soon
/// once the node catches up, 500,000 blocks at 75 s sooner than zebrad's date.
const ESTIMATED_TO_EOS: u64 = 543_404 * 75 + 162_596 * 25 - 86_400;

/// The same from fake-zebrad's highest checkpoint, 2,900,000, which zebrad dates from before
/// its state has a block (`FAKE_ZEBRAD_NO_TIP_ANSWERS`): 643,404 blocks at 75 s, then 162,596
/// from NU7 at 25 s, less a day.
const CHECKPOINT_TO_EOS: u64 = 643_404 * 75 + 162_596 * 25 - 86_400;

/// Whether `date` is `secs` after a whole second from `before` to now: fake-zebrad dates its
/// end of support from the whole second of its first ask.
fn dated_from(date: SystemTime, before: SystemTime, secs: u64) -> bool {
    let whole = |at: SystemTime| {
        at.duration_since(UNIX_EPOCH)
            .expect("the clock is past 1970")
            .as_secs()
    };
    (whole(before) + secs..=whole(SystemTime::now()) + secs).contains(&whole(date))
}

/// A running fake-zebrad with its RPC server and metrics endpoint.
struct Fake {
    child: Child,
    addr: SocketAddr,
    metrics_addr: SocketAddr,
    cookie_file: PathBuf,
    dir: tempfile::TempDir,
}

async fn spawn_fake() -> Fake {
    spawn_fake_with(&[]).await
}

/// Like [`spawn_fake`], with extra environment variables for the fake.
async fn spawn_fake_with(env: &[(&str, &str)]) -> Fake {
    let dir = tempfile::tempdir().expect("tempdir");
    let any_port = SocketAddr::from(([127, 0, 0, 1], 0));
    let (child, addr, metrics_addr) = start_fake(dir.path(), any_port, env).await;
    Fake {
        child,
        addr,
        metrics_addr,
        cookie_file: dir.path().join("rpc").join(".cookie"),
        dir,
    }
}

/// Starts fake-zebrad with its configuration and its cookie folder (`rpc`) in `dir`, its RPC
/// server on `rpc_addr` and its metrics on any free port. Returns it and the addresses it
/// opened.
async fn start_fake(
    dir: &Path,
    rpc_addr: SocketAddr,
    env: &[(&str, &str)],
) -> (Child, SocketAddr, SocketAddr) {
    let cookie_dir = dir.join("rpc");
    let config = dir.join("zebrad.toml");
    let cookie_dir_toml = toml_edit::Value::from(cookie_dir.to_str().expect("utf-8 tempdir"));
    std::fs::write(
        &config,
        format!(
            "[rpc]\nlisten_addr = \"{rpc_addr}\"\ncookie_dir = {cookie_dir_toml}\n\n\
             [metrics]\nendpoint_addr = \"127.0.0.1:0\"\n"
        ),
    )
    .expect("write config");

    let mut child = Command::new(env!("CARGO_BIN_EXE_fake-zebrad"))
        .arg("-c")
        .arg(&config)
        .arg("start")
        .env("FAKE_ZEBRAD_HEARTBEAT_MS", "60000")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("fake-zebrad spawns");
    let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let (addr, metrics_addr) = timeout(T, async {
        let parse = |addr: &str| addr.trim().parse::<SocketAddr>().expect("a socket address");
        // The metrics line comes first.
        let mut metrics_addr = None;
        loop {
            let line = lines
                .next_line()
                .await
                .expect("stdout is readable")
                .expect("fake-zebrad printed the RPC line before exiting");
            if let Some((_, addr)) = line.split_once("Opened metrics endpoint at ") {
                metrics_addr = Some(parse(addr));
            }
            if let Some((_, addr)) = line.split_once("Opened RPC endpoint at ") {
                let metrics_addr =
                    metrics_addr.expect("the fake prints its metrics line before its RPC line");
                return (parse(addr), metrics_addr);
            }
        }
    })
    .await
    .expect("RPC endpoint opened in time");
    // Keep draining stdout so the fake never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

    assert_ne!(addr.port(), 0, "the bound port is printed");
    assert_ne!(metrics_addr.port(), 0, "the bound port is printed");
    (child, addr, metrics_addr)
}

#[tokio::test]
async fn rpc_client_calls_every_method() {
    let fake = spawn_fake().await;
    let cookie = std::fs::read_to_string(&fake.cookie_file).expect("cookie written");
    assert!(cookie.starts_with("__cookie__:"), "{cookie}");

    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    let chain = timeout(T, client.get_blockchain_info())
        .await
        .expect("in time")
        .expect("getblockchaininfo");
    assert_eq!(chain.blocks, 2_500_000);
    assert_eq!(chain.estimated_height, 3_000_000);
    assert_eq!(chain.verification_progress, 0.8333);
    assert_eq!(chain.chain, "main");
    assert_eq!(chain.headers, Some(2_500_001));
    assert_eq!(chain.difficulty, Some(123_456_789.5));
    assert_eq!(chain.size_on_disk, Some(321_000_000_000));
    assert_eq!(chain.best_block_hash.as_deref().map(str::len), Some(64));
    assert_eq!(
        chain.chain_supply.and_then(|pool| pool.chain_value_zat),
        Some(1_593_750_000_000_000)
    );
    assert_eq!(chain.value_pools.len(), 6);
    assert_eq!(chain.upgrades.len(), 5);

    let info = timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect("getinfo");
    assert_eq!(info.version, 7_000_050);
    assert_eq!(info.subversion, "/Zebra:7.0.0/");
    assert_eq!(info.protocol_version, Some(170_140));
    assert_eq!(info.connections, 8);
    assert_eq!(info.release(), "7.0.0");
    assert_eq!(info.last_error(), None);

    let mempool = timeout(T, client.get_mempool_info())
        .await
        .expect("in time")
        .expect("getmempoolinfo");
    assert_eq!(mempool.size, 42);
    assert_eq!(mempool.bytes, Some(32_500));
    assert_eq!(mempool.usage, Some(41_000));

    let peers = timeout(T, client.get_peer_info())
        .await
        .expect("in time")
        .expect("getpeerinfo");
    assert_eq!(peers.len(), 8);
    assert_eq!(peers[0].addr, "192.0.2.0:8233");
    assert!(peers[0].inbound);
    assert!(!peers[1].inbound);
    assert_eq!(peers[0].subver, "/Zebra:7.0.0/");
    assert_eq!(peers[1].subver, "/MagicBean:6.2.0/");
    assert_eq!(peers[0].version, 170_140);
    assert_eq!(peers[0].connection_state, "connected");
    assert_eq!(peers[0].lastrecv, 1_800_000_000);
    assert_eq!(peers[0].pingtime, Some(0.012));
    assert_eq!(peers[7].pingtime, None);

    let before = SystemTime::now();
    let eos = timeout(T, client.get_deprecation_info())
        .await
        .expect("in time")
        .expect("getdeprecationinfo")
        .end_of_service
        .expect("Mainnet reports end of service");
    assert_eq!(eos.block_height, 3_706_000);
    let date = UNIX_EPOCH
        + Duration::from_secs(u64::try_from(eos.estimated_time).expect("a time after 1970"));
    assert!(
        dated_from(date, before, TIP_TO_EOS),
        "zebrad dates it from its own tip: {date:?}"
    );

    let unknown = timeout(T, client.call::<Value>("nosuchmethod", json!([])))
        .await
        .expect("in time")
        .expect_err("unknown method");
    assert!(
        matches!(unknown, RpcError::Rpc { code: -32601, .. }),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn rpc_client_requires_the_cookie() {
    let fake = spawn_fake().await;
    let dir = tempfile::tempdir().expect("tempdir");

    let wrong_cookie = dir.path().join(".cookie");
    std::fs::write(&wrong_cookie, "__cookie__:not-the-cookie").expect("write");
    let client = RpcClient::new(fake.addr, wrong_cookie).expect("client");
    let err = timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect_err("wrong cookie");
    assert!(matches!(err, RpcError::Status(401)), "{err:?}");

    let client = RpcClient::new(fake.addr, dir.path().join("missing")).expect("client");
    let err = timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect_err("missing cookie");
    assert!(matches!(err, RpcError::Cookie { .. }), "{err:?}");
}

/// The monitor's polls, each four calls at once, and a herd probe through a clone of the
/// client the monitor published share one read of the cookie.
#[tokio::test]
async fn clones_of_a_client_read_the_cookie_once() {
    let fake = spawn_fake().await;
    let (_status_tx, MonitorOutput { mut stats, rpc, .. }) = monitor_for(&fake);
    let first = wait_for(&mut stats, "stats", Option::is_some)
        .await
        .expect("some");
    let mut seen = first.updated_at;
    for _ in 0..2 {
        let next = wait_for(&mut stats, "a newer poll", |s| {
            s.as_ref().is_some_and(|s| s.updated_at > seen)
        })
        .await
        .expect("some");
        seen = next.updated_at;
    }
    let client = rpc
        .borrow()
        .clone()
        .expect("the monitor publishes its client while zebrad runs");
    let probe = RpcTipSource::new(client.clone());
    assert_eq!(
        timeout(T, probe.hash_at(1, T)).await.expect("in time"),
        ProbeResult::Hash(chain::block_hash(1))
    );
    assert_eq!(client.cookie_reads(), 1);
    let counts = call_counts(&fake).await;
    assert_eq!(counts["unauthorized"], 0, "{counts}");
    assert_eq!(counts["getblockhash"], 1, "{counts}");
    assert!(
        counts["getblockchaininfo"].as_u64().expect("count") >= 3,
        "{counts}"
    );
}

/// Clones keep the cookie the client read, in spawned tasks that outlive the client and after
/// the file is gone.
#[tokio::test]
async fn clones_of_a_client_serve_spawned_tasks() {
    let fake = spawn_fake().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cookie_file = dir.path().join(".cookie");
    std::fs::copy(&fake.cookie_file, &cookie_file).expect("copy cookie");
    let client = RpcClient::new(fake.addr, cookie_file.clone()).expect("client");
    timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect("getinfo");
    std::fs::remove_file(&cookie_file).expect("remove cookie");
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.call::<Value>("getinfo", json!([])).await })
        })
        .collect();
    let reads = client.cookie_reads();
    drop(client);
    for task in tasks {
        let info = timeout(T, task)
            .await
            .expect("in time")
            .expect("the task did not panic")
            .expect("getinfo");
        assert_eq!(info["subversion"], "/Zebra:7.0.0/");
    }
    assert_eq!(reads, 1);
}

#[tokio::test]
async fn a_rejected_cookie_is_read_again_once() {
    let fake = spawn_fake().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cookie_file = dir.path().join(".cookie");
    std::fs::write(&cookie_file, "__cookie__:from-the-last-start").expect("write");
    let client = RpcClient::new(fake.addr, cookie_file.clone()).expect("client");

    // The file still holds the stale cookie: one attempt, a read again that finds the same
    // cookie, and the refusal.
    let err = timeout(T, client.call::<Value>("getinfo", json!([])))
        .await
        .expect("in time")
        .expect_err("stale cookie");
    assert!(matches!(err, RpcError::Status(401)), "{err:?}");
    assert_eq!(client.cookie_reads(), 2);

    // zebrad wrote a new cookie: the client reads it and carries on, and its clones keep it for
    // the next calls, even once the file is gone.
    std::fs::copy(&fake.cookie_file, &cookie_file).expect("copy cookie");
    let info: Value = timeout(T, client.call("getinfo", json!([])))
        .await
        .expect("in time")
        .expect("getinfo after a re-read");
    assert_eq!(info["subversion"], "/Zebra:7.0.0/");
    std::fs::remove_file(&cookie_file).expect("remove cookie");
    let clone = client.clone();
    let info: Value = timeout(T, clone.call("getinfo", json!([])))
        .await
        .expect("in time")
        .expect("getinfo with the kept cookie");
    assert_eq!(info["subversion"], "/Zebra:7.0.0/");
    assert_eq!(client.cookie_reads(), 3);
    let counts = call_counts(&fake).await;
    assert_eq!(counts["unauthorized"], 2, "{counts}");
}

/// zebrad restarts on the same address with a new cookie: the cookie the client kept is
/// refused with a `401`, the client reads the new one and the call succeeds with it.
#[tokio::test]
async fn a_new_cookie_is_read_after_a_refusal() {
    let mut fake = spawn_fake().await;
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect("getinfo");
    let before = std::fs::read_to_string(&fake.cookie_file).expect("the first cookie");

    fake.child.kill().await.expect("kill fake-zebrad");
    let (child, addr, _) = start_fake(fake.dir.path(), fake.addr, &[]).await;
    fake.child = child;
    assert_eq!(addr, fake.addr, "the fake restarts on the same address");
    let after = std::fs::read_to_string(&fake.cookie_file).expect("the new cookie");
    assert_ne!(before, after, "a restart writes a new cookie");

    let info = timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect("getinfo with the new cookie");
    assert_eq!(info.release(), "7.0.0");
    assert_eq!(client.cookie_reads(), 2);
    let counts = call_counts(&fake).await;
    assert_eq!(counts["unauthorized"], 1, "{counts}");
    assert_eq!(counts["getinfo"], 1, "{counts}");
}

/// A node's counter counts every request Zeal sends it: its monitor's polls, its metrics
/// poller's reads, and a herd probe and an ask for the peer list through the monitor's client.
/// With a poll and a read only when the run starts, the counts settle, and the counter equals
/// what fake-zebrad received.
#[tokio::test]
async fn the_request_counter_matches_what_the_fake_received() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path().join("app"));
    paths.ensure_dirs().expect("the launcher's folders");
    let mut config = RegistryConfig::new(paths.clone(), env!("CARGO_BIN_EXE_fake-zebrad"));
    config.monitor_cadence = Cadence::uniform(Duration::from_secs(3600));
    config.metrics_interval = Duration::from_secs(3600);
    config.customize = Some(Arc::new(|_, supervisor| {
        supervisor.command.env = vec![("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "60000".into())];
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    let spec = NodeSpec {
        ports: free_ports(),
        ..NodeSpec::first(Network::Mainnet)
    };
    runtime::prepare_files(&paths, &spec);
    let hub = resources::spawn_hub(Arc::clone(&config.reader), config.resource_interval);
    let spawner = Spawner::new(Handle::current()).expect("a spawner");
    let (_spec_tx, spec_rx) = watch::channel(spec.clone());
    let (_listeners_tx, listeners) = watch::channel(Vec::new());
    let NodeActors {
        supervisor,
        mut stats,
        mut metrics,
        rpc,
        requests,
        ..
    } = runtime::spawn(&config, &hub, &spawner, spec_rx, listeners).expect("the node's actors");
    timeout(T, supervisor.start())
        .await
        .expect("in time")
        .expect("fake-zebrad starts");
    wait_for(&mut stats, "stats", Option::is_some).await;
    wait_for(&mut metrics, "metrics", Option::is_some).await;
    let client = rpc
        .borrow()
        .clone()
        .expect("the monitor publishes its client while zebrad runs");
    assert_eq!(
        timeout(T, RpcTipSource::new(client).hash_at(1, T))
            .await
            .expect("in time"),
        ProbeResult::Hash(chain::block_hash(1))
    );
    let peers = timeout(T, monitor::peers(&supervisor.watch_status(), &rpc))
        .await
        .expect("in time")
        .expect("getpeerinfo")
        .expect("a running node's peers");
    assert_eq!(peers.len(), 8);

    // Asked through a client of the test's own, on a counter of its own; the fake does not
    // count `fakegetcallcounts` either.
    let addr = supervisor
        .status()
        .rpc_addr
        .expect("a running node's address");
    let counter = RpcClient::new(addr, spec.paths(&paths).rpc_cookie_file()).expect("client");
    let received = || async {
        let counts: Value = timeout(T, counter.call("fakegetcallcounts", json!([])))
            .await
            .expect("in time")
            .expect("call counts");
        let sum = counts
            .as_object()
            .expect("counts by name")
            .values()
            .map(|count| count.as_u64().expect("a count"))
            .sum::<u64>();
        (sum, counts)
    };
    // A request is counted as it is sent and received a moment later: wait for both to agree
    // twice in a row.
    let mut last = 0;
    let settled = timeout(T, async {
        let mut agreed = 0;
        loop {
            let (sum, counts) = received().await;
            last = sum;
            if sum == requests.load(Ordering::Relaxed) {
                agreed += 1;
                if agreed == 2 {
                    return counts;
                }
            } else {
                agreed = 0;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    let counts = settled.unwrap_or_else(|_| {
        panic!(
            "Zeal counted {} requests, the fake received {last}",
            requests.load(Ordering::Relaxed)
        )
    });
    for key in [
        "getblockchaininfo",
        "getinfo",
        "getmempoolinfo",
        "getdeprecationinfo",
        "metrics",
    ] {
        assert!(
            counts[key].as_u64().expect("a count") >= 1,
            "{key}: {counts}"
        );
    }
    assert_eq!(counts["getblockhash"], 1, "{counts}");
    assert_eq!(counts["getpeerinfo"], 1, "the ask's alone: {counts}");
    timeout(T, supervisor.stop())
        .await
        .expect("in time")
        .expect("fake-zebrad stops");
}

/// The peer list comes when it is asked for, through the client the monitor made for the run:
/// the fake's eight peers in the wire's shapes, each ask one `getpeerinfo`, counted on the
/// node's counter. A node that does not run has no list, and nothing is asked then.
#[tokio::test]
async fn node_peers_are_fetched_on_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path().join("app"));
    paths.ensure_dirs().expect("the launcher's folders");
    let mut config = RegistryConfig::new(paths.clone(), env!("CARGO_BIN_EXE_fake-zebrad"));
    config.monitor_cadence = Cadence::uniform(Duration::from_secs(3600));
    config.metrics_interval = Duration::from_secs(3600);
    config.customize = Some(Arc::new(|_, supervisor| {
        supervisor.command.env = vec![("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "60000".into())];
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    let spec = NodeSpec {
        ports: free_ports(),
        ..NodeSpec::first(Network::Mainnet)
    };
    runtime::prepare_files(&paths, &spec);
    let hub = resources::spawn_hub(Arc::clone(&config.reader), config.resource_interval);
    let spawner = Spawner::new(Handle::current()).expect("a spawner");
    let (_spec_tx, spec_rx) = watch::channel(spec.clone());
    let (_listeners_tx, listeners) = watch::channel(Vec::new());
    let NodeActors {
        supervisor,
        mut stats,
        rpc,
        requests,
        ..
    } = runtime::spawn(&config, &hub, &spawner, spec_rx, listeners).expect("the node's actors");
    let status = supervisor.watch_status();
    let ask = || async {
        timeout(T, monitor::peers(&status, &rpc))
            .await
            .expect("in time")
    };
    assert_eq!(ask().await.expect("nothing to call"), None, "not running");

    timeout(T, supervisor.start())
        .await
        .expect("in time")
        .expect("fake-zebrad starts");
    wait_for(&mut stats, "stats", Option::is_some).await;
    let counted = requests.load(Ordering::Relaxed);
    let peers = ask()
        .await
        .expect("getpeerinfo")
        .expect("a running node's peers");
    assert!(requests.load(Ordering::Relaxed) > counted, "counted");
    assert_eq!(peers.len(), 8);
    let peer = &peers[0];
    assert_eq!(peer.addr, "192.0.2.0:8233");
    assert!(peer.inbound);
    assert_eq!(peer.user_agent.as_deref(), Some("/Zebra:7.0.0/"));
    assert_eq!(peer.protocol_version, Some(170_140));
    assert_eq!(peer.state.as_deref(), Some("connected"));
    assert_eq!(
        peer.last_seen,
        Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000))
    );
    assert_eq!(peer.ping_secs, Some(0.012));
    assert!(!peers[1].inbound);
    assert_eq!(peers[1].user_agent.as_deref(), Some("/MagicBean:6.2.0/"));
    assert_eq!(peers[7].ping_secs, None);
    assert_eq!(
        peers[7].last_seen,
        Some(UNIX_EPOCH + Duration::from_secs(1_799_999_930))
    );

    // Each ask is one call. Asked through a client of the test's own, which the fake does not
    // count either.
    let addr = supervisor
        .status()
        .rpc_addr
        .expect("a running node's address");
    let counter = RpcClient::new(addr, spec.paths(&paths).rpc_cookie_file()).expect("client");
    let asked = || async {
        let counts: Value = timeout(T, counter.call("fakegetcallcounts", json!([])))
            .await
            .expect("in time")
            .expect("call counts");
        counts["getpeerinfo"].as_u64().expect("a count")
    };
    assert_eq!(asked().await, 1, "the monitor asks none of its own");
    ask().await.expect("getpeerinfo again");
    assert_eq!(asked().await, 2);

    timeout(T, supervisor.stop())
        .await
        .expect("in time")
        .expect("fake-zebrad stops");
    assert_eq!(ask().await.expect("nothing to call"), None, "stopped");
}

/// A node's P2P, RPC and metrics ports, free a moment ago.
fn free_ports() -> Vec<NodePort> {
    let held: Vec<_> = (0..3)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").expect("a free port"))
        .collect();
    [PortRole::P2p, PortRole::Rpc, PortRole::Metrics]
        .into_iter()
        .zip(&held)
        .map(|(role, listener)| NodePort {
            role,
            port: listener.local_addr().expect("a bound address").port(),
        })
        .collect()
}

async fn wait_for<T: Clone>(
    output: &mut watch::Receiver<Option<T>>,
    what: &str,
    predicate: impl FnMut(&Option<T>) -> bool,
) -> Option<T> {
    timeout(T, output.wait_for(predicate))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .expect("the monitor is running")
        .clone()
}

#[tokio::test]
async fn monitor_follows_the_supervisor_status() {
    let mut fake = spawn_fake().await;
    let (status_tx, status_rx) = watch::channel(Status::default());
    let MonitorOutput {
        mut stats,
        mut details,
        mut rpc_error,
        ..
    } = Monitor::spawn_with(
        status_rx,
        MonitorConfig::new(
            fake.cookie_file.clone(),
            Cadence::uniform(Duration::from_millis(100)),
        ),
    );
    assert_eq!(*stats.borrow(), None);
    assert_eq!(*details.borrow(), None);

    // Starting with an address is polled as Running is.
    let before = SystemTime::now();
    status_tx.send_modify(|s| {
        s.phase = Phase::Starting;
        s.rpc_addr = Some(fake.addr);
    });
    status_tx.send_modify(|s| s.phase = Phase::Running);
    // End of support comes with a call of its own, once the tip says Mainnet.
    let first = wait_for(&mut stats, "stats", |s| {
        s.as_ref().is_some_and(|s| s.eos.is_some())
    })
    .await
    .expect("some");
    assert_eq!(first.height, 2_500_000);
    assert_eq!(first.estimated_height, 3_000_000);
    assert_eq!(first.verification_progress, 0.8333);
    assert_eq!(first.peers, 8);
    assert_eq!(first.mempool_transactions, 42);
    assert_eq!(first.chain, "main");
    assert_eq!(first.zebrad_version, "7.0.0");
    assert_eq!(first.warning, None, "zebrad reports `no errors`");
    assert_eq!(first.ready, None, "the monitor does not ask `/ready`");
    // zebrad dates it from its own tip; the monitor moves it earlier by the node's lag, from
    // the first answer on.
    let eos = first.eos.clone().expect("end of service on Mainnet");
    assert_eq!(eos.block_height, 3_706_000);
    assert!(
        dated_from(eos.estimated_time, before, ESTIMATED_TO_EOS),
        "dated from the network's height: {:?}",
        eos.estimated_time
    );

    // The details come from the same poll, in the wire's shapes.
    let detail = wait_for(&mut details, "details", Option::is_some)
        .await
        .expect("some");
    assert!(detail.updated_at >= first.updated_at);
    assert_eq!(detail.best_block_hash.as_deref().map(str::len), Some(64));
    // The statistics carry the same best block, with its height.
    let best = first.best.clone().expect("the best block");
    assert_eq!(u64::from(best.height), first.height);
    assert_eq!(Some(best.hash), detail.best_block_hash);
    assert_eq!(detail.headers, Some(2_500_001));
    assert_eq!(detail.difficulty, Some(123_456_789.5));
    assert_eq!(detail.size_on_disk, Some(321_000_000_000));
    assert_eq!(detail.chain_supply_zec, Some(15_937_500.0));
    assert_eq!(detail.value_pools.len(), 6);
    assert_eq!(detail.value_pools[0].id, "transparent");
    assert_eq!(detail.value_pools[0].zec, 10_000_000.0);
    assert_eq!(detail.value_pools[4].id, "lockbox");
    assert_eq!(detail.value_pools[4].zec, 437_500.0);
    let pools: f64 = detail.value_pools.iter().map(|pool| pool.zec).sum();
    assert_eq!(
        Some(pools),
        detail.chain_supply_zec,
        "the pools add up to the supply"
    );
    assert_eq!(detail.active_upgrade.as_deref(), Some("NU6"));
    assert_eq!(detail.subversion.as_deref(), Some("/Zebra:7.0.0/"));
    assert_eq!(detail.protocol_version, Some(170_140));
    assert_eq!(detail.mempool_bytes, Some(32_500));
    assert_eq!(detail.mempool_usage, Some(41_000));

    // Several more polls, but only one end-of-support check per hour.
    let mut seen = first.updated_at;
    for _ in 0..3 {
        let next = wait_for(&mut stats, "a newer poll", |s| {
            s.as_ref().is_some_and(|s| s.updated_at > seen)
        })
        .await
        .expect("some");
        seen = next.updated_at;
    }
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    let counts: Value = timeout(T, client.call("fakegetcallcounts", json!([])))
        .await
        .expect("in time")
        .expect("call counts");
    assert_eq!(counts["getdeprecationinfo"], 1, "{counts}");
    assert!(counts["getinfo"].as_u64().expect("count") >= 4, "{counts}");

    assert_eq!(*rpc_error.borrow(), None, "every call answered");

    // RPC errors keep the last stats and record the problem: nothing listens any more. A call
    // in flight when the fake dies fails with a reset instead, so wait for a refused one.
    fake.child.kill().await.expect("kill fake-zebrad");
    wait_for(&mut rpc_error, "a refused call", |p| {
        p.as_ref()
            .is_some_and(|p| p.kind == RpcProblemKind::Refused)
    })
    .await;
    let kept = stats.borrow().clone().expect("stats are kept");
    assert_eq!(kept.height, 2_500_000);

    // Not running: every output is cleared.
    status_tx.send_modify(|s| {
        s.phase = Phase::Stopped;
        s.rpc_addr = None;
    });
    wait_for(&mut stats, "cleared stats", Option::is_none).await;
    wait_for(&mut details, "cleared details", Option::is_none).await;
    wait_for(&mut rpc_error, "a cleared problem", Option::is_none).await;

    // Dropping the status sender stops the monitor, which drops its sender.
    drop(status_tx);
    let closed = timeout(T, stats.changed()).await.expect("in time");
    assert!(closed.is_err(), "the monitor task ended");
}

/// What the fake counted so far (`fakegetcallcounts`).
async fn call_counts(fake: &Fake) -> Value {
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    timeout(T, client.call("fakegetcallcounts", json!([])))
        .await
        .expect("in time")
        .expect("call counts")
}

/// How often the fake answered `getdeprecationinfo`.
async fn deprecation_calls(fake: &Fake) -> u64 {
    call_counts(fake).await["getdeprecationinfo"]
        .as_u64()
        .expect("count")
}

/// Starts a monitor that polls every tier of `fake` every 100 ms, with hourly EOS checks.
fn monitor_for(fake: &Fake) -> (watch::Sender<Status>, MonitorOutput) {
    monitor_with(
        fake,
        fake.cookie_file.clone(),
        Cadence::uniform(Duration::from_millis(100)),
    )
}

/// Starts a monitor of the running `fake` that reads `cookie_file` and polls on `cadence`.
fn monitor_with(
    fake: &Fake,
    cookie_file: PathBuf,
    cadence: Cadence,
) -> (watch::Sender<Status>, MonitorOutput) {
    let (status_tx, status_rx) = watch::channel(Status::default());
    let output = Monitor::spawn_with(status_rx, MonitorConfig::new(cookie_file, cadence));
    status_tx.send_modify(|s| {
        s.phase = Phase::Running;
        s.rpc_addr = Some(fake.addr);
    });
    (status_tx, output)
}

#[tokio::test]
async fn a_transient_end_of_support_failure_is_retried_on_the_next_poll() {
    let fake = spawn_fake_with(&[("FAKE_ZEBRAD_DEPRECATION_FAILURES", "2")]).await;
    let (_status_tx, MonitorOutput { mut stats, .. }) = monitor_for(&fake);
    let stats = wait_for(&mut stats, "the end-of-support countdown", |s| {
        s.as_ref().is_some_and(|s| s.eos.is_some())
    })
    .await
    .expect("some");
    assert_eq!(stats.eos.expect("eos").block_height, 3_706_000);
    assert_eq!(deprecation_calls(&fake).await, 3);
}

#[tokio::test]
async fn a_zebrad_without_getdeprecationinfo_is_asked_once_per_interval() {
    let fake = spawn_fake_with(&[
        ("FAKE_ZEBRAD_DEPRECATION_FAILURES", "1000"),
        ("FAKE_ZEBRAD_DEPRECATION_ERROR_CODE", "-32601"),
    ])
    .await;
    let (_status_tx, MonitorOutput { mut stats, .. }) = monitor_for(&fake);
    let first = wait_for(&mut stats, "stats", Option::is_some)
        .await
        .expect("some");
    let mut seen = first.updated_at;
    for _ in 0..3 {
        let next = wait_for(&mut stats, "a newer poll", |s| {
            s.as_ref().is_some_and(|s| s.updated_at > seen)
        })
        .await
        .expect("some");
        assert_eq!(next.eos, None);
        seen = next.updated_at;
    }
    assert_eq!(deprecation_calls(&fake).await, 1);
}

/// A node with no tip yet, as on a first run before the syncer has genesis: zebrad dates its
/// end of support from its highest checkpoint then, and answers heights of 0, so its date
/// cannot be corrected by the node's lag. The first check, made with the tip's first answer,
/// finds no tip: it publishes no date and no problem, and is made again at the tip's cadence
/// rather than an hour later, until the fake has its tip (its 11th `getblockchaininfo`, about
/// 1 s on). The first date published is then dated from the network's height (bugs-deferred
/// row 15). Before, the checkpoint's date was kept for an hour as if it was corrected.
#[tokio::test]
async fn the_end_of_support_is_dated_once_the_node_has_a_tip() {
    let before = SystemTime::now();
    let fake = spawn_fake_with(&[("FAKE_ZEBRAD_NO_TIP_ANSWERS", "10")]).await;
    let (
        _status_tx,
        MonitorOutput {
            mut stats,
            rpc_error,
            ..
        },
    ) = monitor_for(&fake);
    let first = wait_for(&mut stats, "the end-of-support countdown", |s| {
        s.as_ref().is_some_and(|s| s.eos.is_some())
    })
    .await
    .expect("some");
    let eos = first.eos.expect("eos");
    assert_eq!(eos.block_height, 3_706_000);
    assert!(
        dated_from(eos.estimated_time, before, ESTIMATED_TO_EOS),
        "dated from the network's height, not from the checkpoint ({CHECKPOINT_TO_EOS} s on) \
         nor clamped to the answer: {:?}",
        eos.estimated_time
    );
    let counts = call_counts(&fake).await;
    assert!(
        counts["getblockchaininfo"].as_u64().expect("a count") > 10,
        "{counts}"
    );
    // zebrad was asked once, with its tip, so no other date was ever published.
    assert_eq!(counts["getdeprecationinfo"], 1, "{counts}");
    assert!(
        !rpc_error.has_changed().expect("the monitor runs"),
        "no RPC problem: {:?}",
        *rpc_error.borrow()
    );
}

/// zebrad's `getinfo.errors` is its own warning: the monitor carries it in `warning`, never as
/// an RPC problem (bugs-deferred row 6), and a poll that fails keeps it.
#[tokio::test]
async fn getinfo_errors_fill_the_warning() {
    const WARNING: &str = "Zebra could not find the peer list in its cache";
    let mut fake = spawn_fake_with(&[("FAKE_ZEBRAD_GETINFO_ERRORS", WARNING)]).await;

    // The fake answers in zebrad's shape, with the warning 3 hours old.
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    let info: Value = timeout(T, client.call("getinfo", json!([])))
        .await
        .expect("in time")
        .expect("getinfo");
    assert_eq!(info["errors"], WARNING);
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_secs();
    let at = info["errorstimestamp"]
        .as_u64()
        .expect("unix seconds, as zebrad");
    let age = now.saturating_sub(at);
    assert!((3 * 3600..3 * 3600 + 60).contains(&age), "{age} s old");

    let (
        _status_tx,
        MonitorOutput {
            mut stats,
            mut rpc_error,
            ..
        },
    ) = monitor_for(&fake);
    let first = wait_for(&mut stats, "stats", Option::is_some)
        .await
        .expect("some");
    assert_eq!(first.warning.as_deref(), Some(WARNING));
    assert_eq!(first.ready, None);
    assert_eq!(first.height, 2_500_000, "a warning does not fail the poll");
    assert_eq!(*rpc_error.borrow(), None, "a warning is not an RPC problem");

    // zebrad stops answering: the RPC problem does not replace zebrad's warning.
    fake.child.kill().await.expect("kill fake-zebrad");
    let problem = wait_for(&mut rpc_error, "the RPC problem", Option::is_some)
        .await
        .expect("some");
    assert!(!problem.message.contains(WARNING), "{problem:?}");
    let kept = stats.borrow().clone().expect("stats are kept");
    assert_eq!(kept.warning.as_deref(), Some(WARNING));
}

/// A slow call and a failing `getmempoolinfo` hold up nothing: the tip is published at once and
/// refreshed while the end of support is still on its way, and the failure is reported apart
/// (bugs-deferred row 4, whose slow call was `getpeerinfo`, which the monitor no longer makes).
/// Before the tiers, one failing call threw the whole poll away.
#[tokio::test]
async fn a_slow_call_and_a_failing_getmempoolinfo_still_publish_the_tip() {
    const SLOW: Duration = Duration::from_secs(8);
    let fake = spawn_fake_with(&[
        ("FAKE_ZEBRAD_SLOW_METHOD", "getdeprecationinfo:8000"),
        ("FAKE_ZEBRAD_FAIL_METHOD", "getmempoolinfo"),
    ])
    .await;
    // The mempool is asked between two tips, so its failure shows until the next tip.
    let cadence = Cadence {
        mempool: Duration::from_millis(50),
        ..Cadence::uniform(Duration::from_millis(200))
    };
    let started = std::time::Instant::now();
    let (
        _status_tx,
        MonitorOutput {
            mut stats,
            details,
            mut rpc_error,
            ..
        },
    ) = monitor_with(&fake, fake.cookie_file.clone(), cadence);
    let first = wait_for(&mut stats, "the tip", Option::is_some)
        .await
        .expect("some");
    assert_eq!(first.height, 2_500_000);
    assert_eq!(first.mempool_transactions, 0, "the mempool never answers");
    // Refreshed while the first getdeprecationinfo still waits for its answer.
    let mut seen = first.updated_at;
    for _ in 0..3 {
        seen = wait_for(&mut stats, "a newer tip", |s| {
            s.as_ref().is_some_and(|s| s.updated_at > seen)
        })
        .await
        .expect("some")
        .updated_at;
    }
    assert!(started.elapsed() < SLOW, "{:?}", started.elapsed());
    let latest = stats.borrow().clone().expect("some");
    assert_eq!(latest.peers, 8, "the peer count comes from getinfo");
    assert_eq!(latest.zebrad_version, "7.0.0");
    assert_eq!(latest.eos, None, "the end of support has not come yet");
    let detail = details.borrow().clone().expect("details come with the tip");
    assert_eq!(detail.headers, Some(2_500_001));
    assert_eq!(detail.mempool_bytes, None);

    let problem = wait_for(&mut rpc_error, "the mempool's failures", |p| {
        p.as_ref().is_some_and(|p| p.failures >= 2)
    })
    .await
    .expect("some");
    assert_eq!(problem.kind, RpcProblemKind::Rpc(-32000), "{problem:?}");
    assert!(started.elapsed() < SLOW, "{:?}", started.elapsed());
    // One getdeprecationinfo, still in flight: it is not asked again while it waits.
    let counts = call_counts(&fake).await;
    assert_eq!(counts["getdeprecationinfo"], 1, "{counts}");
}

/// The monitor never asks for the peer list, however many polls it makes: `getpeerinfo` comes
/// only on request, while the UI shows the node's peer table. Before, the monitor asked for it
/// every minute (every 5 s before the tiers) and sent the whole list in every tick.
#[tokio::test]
async fn the_monitor_never_calls_getpeerinfo() {
    let fake = spawn_fake().await;
    let (_status_tx, MonitorOutput { mut stats, .. }) = monitor_for(&fake);
    let mut seen = wait_for(&mut stats, "stats", Option::is_some)
        .await
        .expect("some")
        .updated_at;
    for _ in 0..10 {
        seen = wait_for(&mut stats, "a newer poll", |s| {
            s.as_ref().is_some_and(|s| s.updated_at > seen)
        })
        .await
        .expect("some")
        .updated_at;
    }
    let counts = call_counts(&fake).await;
    for method in ["getblockchaininfo", "getinfo", "getmempoolinfo"] {
        assert!(
            counts[method].as_u64().expect("a count") >= 5,
            "every tier but end of support is asked every 100 ms: {counts}"
        );
    }
    assert_eq!(counts["getpeerinfo"], 0, "{counts}");
}

/// zebrad has not written its cookie yet, or Zeal may not read it: the monitor says so from the
/// first failed call, before any statistics, and counts the failures on one problem
/// (bugs-deferred row 5). Before, such failures reached only a DEBUG line.
#[tokio::test]
async fn an_unreadable_cookie_shows_rpc_error_before_any_stats() {
    let fake = spawn_fake().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let (
        _status_tx,
        MonitorOutput {
            stats,
            details,
            mut rpc_error,
            rpc,
        },
    ) = monitor_with(
        &fake,
        dir.path().join(".cookie"),
        Cadence::uniform(Duration::from_millis(100)),
    );
    let first = wait_for(&mut rpc_error, "the first failure", Option::is_some)
        .await
        .expect("some");
    assert_eq!(first.kind, RpcProblemKind::Cookie, "{first:?}");
    assert!(first.message.contains(".cookie"), "{}", first.message);
    let later = wait_for(&mut rpc_error, "more failures", |p| {
        p.as_ref()
            .is_some_and(|p| p.failures >= first.failures.saturating_add(3))
    })
    .await
    .expect("some");
    assert_eq!(later.since, first.since, "one problem, counting up");
    assert_eq!(later.kind, RpcProblemKind::Cookie);
    assert_eq!(*stats.borrow(), None);
    assert_eq!(*details.borrow(), None);
    assert!(rpc.borrow().is_some(), "the run's client is published");
    let counts = call_counts(&fake).await;
    assert_eq!(
        counts["getblockchaininfo"], 0,
        "no cookie, no request: {counts}"
    );
}

/// The next answer of the tip clears the RPC problem; the answers of the other tiers do not.
#[tokio::test]
async fn a_tip_success_clears_the_rpc_error() {
    let fake = spawn_fake().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cookie_file = dir.path().join(".cookie");
    let (
        _status_tx,
        MonitorOutput {
            mut stats,
            mut rpc_error,
            ..
        },
    ) = monitor_with(
        &fake,
        cookie_file.clone(),
        Cadence::uniform(Duration::from_millis(100)),
    );
    wait_for(&mut rpc_error, "the cookie's problem", Option::is_some).await;

    // zebrad writes its cookie: the tip answers and the problem is gone.
    std::fs::copy(&fake.cookie_file, &cookie_file).expect("copy cookie");
    let first = wait_for(&mut stats, "stats", Option::is_some)
        .await
        .expect("some");
    assert_eq!(first.height, 2_500_000);
    wait_for(&mut rpc_error, "a cleared problem", Option::is_none).await;
    let answered = wait_for(&mut stats, "a later answer of the tip", |s| {
        s.as_ref().is_some_and(|s| s.updated_at > first.updated_at)
    })
    .await
    .expect("some");
    assert_eq!(answered.height, 2_500_000);

    // A tip that keeps failing while getinfo answers: one problem, never cleared, and no
    // statistics.
    let failing = spawn_fake_with(&[("FAKE_ZEBRAD_FAIL_METHOD", "getblockchaininfo")]).await;
    let (
        _status_tx,
        MonitorOutput {
            stats,
            mut rpc_error,
            ..
        },
    ) = monitor_for(&failing);
    let first = wait_for(&mut rpc_error, "the tip's failure", Option::is_some)
        .await
        .expect("some");
    let later = wait_for(&mut rpc_error, "more failures", |p| {
        p.as_ref()
            .is_some_and(|p| p.failures >= first.failures.saturating_add(6))
    })
    .await
    .expect("some");
    assert_eq!(later.since, first.since, "never cleared in between");
    assert_eq!(later.kind, RpcProblemKind::Rpc(-32000));
    let counts = call_counts(&failing).await;
    assert!(
        counts["getinfo"].as_u64().expect("a count") >= 3,
        "getinfo answered meanwhile: {counts}"
    );
    assert_eq!(*stats.borrow(), None);
}

/// At the production cadence, zebrad writes its cookie after the first calls failed: the first
/// statistics wait for `getinfo` and `getmempoolinfo`, asked again as soon as the tip answers.
/// Before, those early failures let the statistics out with 0 peers, no version and an empty
/// mempool until the next minute's calls.
#[tokio::test]
async fn a_cookie_written_late_gives_full_first_statistics() {
    let fake = spawn_fake().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cookie_file = dir.path().join(".cookie");
    let cadence = Cadence {
        tip: Duration::from_millis(100),
        ..Cadence::default()
    };
    assert_eq!(cadence.info, Duration::from_secs(60));
    assert_eq!(cadence.mempool, Duration::from_secs(60));
    let (
        _status_tx,
        MonitorOutput {
            mut stats,
            details,
            mut rpc_error,
            ..
        },
    ) = monitor_with(&fake, cookie_file.clone(), cadence);
    // The first calls of the tip, getinfo and getmempoolinfo all failed, and the tip failed
    // again since.
    wait_for(&mut rpc_error, "the first calls' failures", |p| {
        p.as_ref().is_some_and(|p| p.failures >= 5)
    })
    .await;

    // Written whole, as zebrad does.
    let written = dir.path().join(".cookie.tmp");
    std::fs::copy(&fake.cookie_file, &written).expect("copy cookie");
    std::fs::rename(&written, &cookie_file).expect("move cookie");
    let first = wait_for(&mut stats, "stats", Option::is_some)
        .await
        .expect("some");
    assert_eq!(first.peers, 8);
    assert_eq!(first.zebrad_version, "7.0.0");
    assert_eq!(first.mempool_transactions, 42);
    let detail = details
        .borrow()
        .clone()
        .expect("the details come with the statistics");
    assert_eq!(detail.mempool_bytes, Some(32_500));
    assert_eq!(detail.subversion.as_deref(), Some("/Zebra:7.0.0/"));
    let counts = call_counts(&fake).await;
    for method in ["getinfo", "getmempoolinfo"] {
        assert_eq!(
            counts[method], 1,
            "asked once the cookie was there: {counts}"
        );
    }
}

/// A tier that fails keeps what it last answered while the tip refreshes the rest; once the
/// tip fails too, the statistics keep their values and the time of its last answer.
#[tokio::test]
async fn each_tier_keeps_its_last_values_on_failure() {
    const FAILING: [&str; 3] = ["getinfo", "getmempoolinfo", "getdeprecationinfo"];
    let mut fake = spawn_fake().await;
    let cadence = Cadence {
        eos: Duration::from_millis(100),
        ..Cadence::uniform(Duration::from_millis(100))
    };
    let (
        _status_tx,
        MonitorOutput {
            mut stats,
            mut details,
            mut rpc_error,
            ..
        },
    ) = monitor_with(&fake, fake.cookie_file.clone(), cadence);
    let full = wait_for(&mut stats, "every tier's values", |s| {
        s.as_ref()
            .is_some_and(|s| s.peers == 8 && s.mempool_transactions == 42 && s.eos.is_some())
    })
    .await
    .expect("some");
    let full_details = wait_for(&mut details, "the mempool's bytes", |d| {
        d.as_ref().is_some_and(|d| d.mempool_bytes.is_some())
    })
    .await
    .expect("some");

    // zebrad comes back on the same address and answers only the tip.
    fake.child.kill().await.expect("kill fake-zebrad");
    let (child, addr, _) = start_fake(
        fake.dir.path(),
        fake.addr,
        &[("FAKE_ZEBRAD_FAIL_METHOD", &FAILING.join(","))],
    )
    .await;
    fake.child = child;
    assert_eq!(addr, fake.addr, "the fake restarts on the same address");
    timeout(T, async {
        loop {
            let counts = call_counts(&fake).await;
            if FAILING
                .iter()
                .all(|method| counts[method].as_u64().expect("a count") >= 2)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("every other tier failed twice");
    let since = stats.borrow().as_ref().expect("kept").updated_at;
    let kept = wait_for(&mut stats, "a newer tip", |s| {
        s.as_ref().is_some_and(|s| s.updated_at > since)
    })
    .await
    .expect("some");
    assert_eq!(kept.peers, 8);
    assert_eq!(kept.mempool_transactions, 42);
    assert_eq!(kept.zebrad_version, full.zebrad_version);
    assert_eq!(kept.eos, full.eos);
    let kept_details = details.borrow().clone().expect("kept");
    assert_eq!(kept_details.mempool_bytes, Some(32_500));
    assert_eq!(kept_details.subversion.as_deref(), Some("/Zebra:7.0.0/"));
    assert_eq!(kept_details.protocol_version, Some(170_140));
    assert!(
        kept_details.updated_at > full_details.updated_at,
        "the tip refreshed them"
    );

    // The tip fails too: the values stay, at the time of the tip's last answer.
    fake.child.kill().await.expect("kill fake-zebrad");
    let refused = wait_for(&mut rpc_error, "the refused calls", |p| {
        p.as_ref()
            .is_some_and(|p| p.kind == RpcProblemKind::Refused)
    })
    .await
    .expect("some");
    let at = stats.borrow().as_ref().expect("kept").updated_at;
    let more = wait_for(&mut rpc_error, "more refused calls", |p| {
        p.as_ref()
            .is_some_and(|p| p.failures >= refused.failures.saturating_add(8))
    })
    .await
    .expect("some");
    assert_eq!(more.since, refused.since, "no tip answered in between");
    let last = stats.borrow().clone().expect("kept");
    assert_eq!(last.updated_at, at, "only the tip's answers move it");
    assert_eq!(last.height, 2_500_000);
    assert_eq!(last.peers, 8);
    assert_eq!(last.mempool_transactions, 42);
}

/// A node starting with an RPC address is asked its tip at the starting cadence for the
/// starting time, and at the tip's cadence after it.
#[tokio::test]
async fn a_starting_node_is_asked_its_tip_more_often_at_first() {
    let fake = spawn_fake().await;
    let cadence = Cadence {
        starting: Duration::from_millis(100),
        starting_for: Duration::from_secs(1),
        ..Cadence::uniform(Duration::from_secs(3600))
    };
    let (status_tx, status_rx) = watch::channel(Status::default());
    let MonitorOutput { mut stats, .. } = Monitor::spawn_with(
        status_rx,
        MonitorConfig::new(fake.cookie_file.clone(), cadence),
    );
    status_tx.send_modify(|s| {
        s.phase = Phase::Starting;
        s.rpc_addr = Some(fake.addr);
    });
    wait_for(&mut stats, "stats while starting", Option::is_some).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // Each end-of-support check reads the heights once more, apart from the tip's polls.
    let tips = |counts: Value| {
        let count = |method: &str| counts[method].as_u64().expect("a count");
        count("getblockchaininfo") - count("getdeprecationinfo")
    };
    let early = tips(call_counts(&fake).await);
    assert!(
        (5..=12).contains(&early),
        "{early} tips in the first second"
    );
    assert_eq!(call_counts(&fake).await["getinfo"], 1);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(tips(call_counts(&fake).await), early, "then hourly");
}

#[path = "../src/bin/fake/chain.rs"]
mod chain;

/// `getblockhash` answers up to the tip with the hash of `fake/chain.rs`, and zebrad's error
/// above it.
#[tokio::test]
async fn getblockhash_answers_up_to_the_tip() {
    let fake = spawn_fake().await;
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    for height in [0, 1, chain::TIP] {
        let hash: String = timeout(T, client.call("getblockhash", json!([height])))
            .await
            .expect("in time")
            .expect("a hash");
        assert_eq!(hash, chain::block_hash(height), "{height}");
    }
    for params in [json!([chain::TIP + 1]), json!([-1]), json!([])] {
        let above = timeout(T, client.call::<String>("getblockhash", params.clone()))
            .await
            .expect("in time");
        assert!(
            matches!(above, Err(RpcError::Rpc { code: -8, .. })),
            "{params}: {above:?}"
        );
    }
}

/// One request with `authorization`, as raw HTTP, and what came back.
async fn raw_request(addr: SocketAddr, authorization: Option<&str>) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"getinfo","params":[]}"#;
    let auth = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connects");
    stream
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .expect("request sent");
    let mut answer = Vec::new();
    timeout(T, stream.read_to_end(&mut answer))
        .await
        .expect("in time")
        .expect("read");
    answer
}

/// zebrad 7.0.0 drops a connection with a wrong cookie without an answer; fake-zebrad does so
/// in `close-on-wrong-cookie`, and answers 401 otherwise.
#[tokio::test]
async fn a_wrong_cookie_is_refused_by_401_or_by_closing() {
    let answering = spawn_fake().await;
    let answer = raw_request(answering.addr, Some("Basic d3Jvbmc6Y29va2ll")).await;
    assert!(
        String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 401"),
        "{}",
        String::from_utf8_lossy(&answer)
    );

    let closing = spawn_fake_with(&[("FAKE_ZEBRAD_MODE", "close-on-wrong-cookie")]).await;
    assert!(
        raw_request(closing.addr, Some("Basic d3Jvbmc6Y29va2ll"))
            .await
            .is_empty()
    );
    assert!(raw_request(closing.addr, None).await.is_empty());
    let client = RpcClient::new(closing.addr, closing.cookie_file.clone()).expect("client");
    let info: Value = timeout(T, client.call("getinfo", json!([])))
        .await
        .expect("in time")
        .expect("the right cookie still gets answers");
    assert_eq!(info["blocks"], 2_500_000);
}

/// zebrad 7.0.0 and Zakura refuse a stale cookie by closing the connection: the client reads
/// the cookie again after that as after a `401`, and carries on once zebrad's new cookie is in
/// the file.
#[tokio::test]
async fn a_new_cookie_is_read_after_a_closed_connection() {
    let fake = spawn_fake_with(&[("FAKE_ZEBRAD_MODE", "close-on-wrong-cookie")]).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cookie_file = dir.path().join(".cookie");
    std::fs::write(&cookie_file, "__cookie__:stale").expect("write");
    let client = RpcClient::new(fake.addr, cookie_file.clone()).expect("client");

    // The file still holds the stale cookie: one attempt, a read again that finds the same
    // cookie, and the closed connection.
    let err = timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect_err("stale cookie");
    assert!(
        matches!(&err, RpcError::Http(err) if !err.is_timeout()),
        "{err:?}"
    );
    assert_eq!(client.cookie_reads(), 2);

    // zebrad wrote a new cookie: the kept one is refused once more, the client reads the new
    // one and the call succeeds with it.
    std::fs::copy(&fake.cookie_file, &cookie_file).expect("copy cookie");
    let info = timeout(T, client.get_info())
        .await
        .expect("in time")
        .expect("getinfo after a re-read");
    assert_eq!(info.release(), "7.0.0");
    assert_eq!(client.cookie_reads(), 3);
    let counts = call_counts(&fake).await;
    assert_eq!(counts["unauthorized"], 2, "{counts}");
    assert_eq!(counts["getinfo"], 1, "{counts}");
}

/// `FAKE_ZEBRAD_SLOW_METHOD` holds the answers of a method back, and `FAKE_ZEBRAD_FAIL_METHOD`
/// fails its calls with `-32000`; both count a call as it arrives, and leave the other methods
/// alone.
#[tokio::test]
async fn the_fake_slows_and_fails_the_methods_it_is_told_to() {
    let fake = spawn_fake_with(&[
        ("FAKE_ZEBRAD_SLOW_METHOD", "getpeerinfo:1500"),
        ("FAKE_ZEBRAD_FAIL_METHOD", "getmempoolinfo,getinfo"),
    ])
    .await;
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    let slow = tokio::spawn({
        let client = client.clone();
        async move {
            let started = std::time::Instant::now();
            let peers = client.get_peer_info().await;
            (peers, started.elapsed())
        }
    });
    for failing in ["getmempoolinfo", "getinfo"] {
        let err = timeout(T, client.call::<Value>(failing, json!([])))
            .await
            .expect("in time")
            .expect_err("told to fail");
        assert!(
            matches!(err, RpcError::Rpc { code: -32000, .. }),
            "{failing}: {err:?}"
        );
    }
    let chain = timeout(Duration::from_millis(1000), client.get_blockchain_info())
        .await
        .expect("an unnamed method answers at once")
        .expect("getblockchaininfo");
    assert_eq!(chain.blocks, 2_500_000);
    // Counted while its answer waits.
    let counts = call_counts(&fake).await;
    assert_eq!(counts["getpeerinfo"], 1, "{counts}");
    assert_eq!(counts["getmempoolinfo"], 1, "{counts}");
    let (peers, took) = timeout(T, slow)
        .await
        .expect("in time")
        .expect("the task did not panic");
    assert_eq!(peers.expect("a slow answer is an answer").len(), 8);
    assert!(took >= Duration::from_millis(1500), "{took:?}");
}

/// Beside the six methods, `fakegetcallcounts` counts the metrics pages served, the requests
/// refused for their cookie (answered `401` or closed) and the calls of unknown methods, but not
/// its own calls.
#[tokio::test]
async fn the_fake_counts_metrics_pages_and_refused_requests() {
    let fake = spawn_fake().await;
    let http = reqwest::Client::new();
    for _ in 0..2 {
        let page = timeout(T, async {
            http.get(format!("http://{}/metrics", fake.metrics_addr))
                .send()
                .await?
                .error_for_status()?
                .text()
                .await
        })
        .await
        .expect("in time")
        .expect("the metrics page");
        assert!(page.contains("zcash_chain_verified_block_total"), "{page}");
    }
    let refused = raw_request(fake.addr, Some("Basic d3Jvbmc6Y29va2ll")).await;
    assert!(
        String::from_utf8_lossy(&refused).starts_with("HTTP/1.1 401"),
        "{}",
        String::from_utf8_lossy(&refused)
    );
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone()).expect("client");
    let unknown = timeout(T, client.call::<Value>("nosuchmethod", json!([])))
        .await
        .expect("in time");
    assert!(
        matches!(unknown, Err(RpcError::Rpc { code: -32601, .. })),
        "{unknown:?}"
    );

    let counts = call_counts(&fake).await;
    assert_eq!(counts["metrics"], 2, "{counts}");
    assert_eq!(counts["unauthorized"], 1, "{counts}");
    assert_eq!(counts["unknown"], 1, "{counts}");
    // The refused request never reached its method.
    assert_eq!(counts["getinfo"], 0, "{counts}");
    assert_eq!(
        call_counts(&fake).await,
        counts,
        "its own calls are not counted"
    );

    // A refusal by closing the connection counts too, with or without a cookie.
    let closing = spawn_fake_with(&[("FAKE_ZEBRAD_MODE", "close-on-wrong-cookie")]).await;
    assert!(raw_request(closing.addr, None).await.is_empty());
    assert!(
        raw_request(closing.addr, Some("Basic d3Jvbmc6Y29va2ll"))
            .await
            .is_empty()
    );
    let counts = call_counts(&closing).await;
    assert_eq!(counts["unauthorized"], 2, "{counts}");
    assert_eq!(counts["metrics"], 0, "{counts}");
}
