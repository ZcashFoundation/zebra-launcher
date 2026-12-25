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
    monitor::{self, Cadence, MonitorConfig, MonitorOutput},
    nodes::NodeSpec,
    paths::Paths,
    process::{InheritNone, Spawner},
    registry::{NodeHandle, RegistryConfig},
    resources,
    rpc::{BlockchainInfo, DeprecationInfo, Info, MempoolInfo, RpcClient, RpcError},
    runtime,
};
use launcher_herd::herd::ProbeResult;
use launcher_types::{
    Network, NodePort, NodeProgram, Phase, PortRole, RpcProblemKind, Status, ZebradChannel,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    runtime::Handle,
    sync::{Semaphore, watch},
    time::timeout,
};

#[path = "support/helpers.rs"]
mod support;

const T: Duration = Duration::from_secs(20);

/// The release fake-zebrad reports: the stable pin.
fn pinned() -> &'static str {
    ZebradChannel::Stable.version()
}

/// The P2P user agent fake-zebrad reports for itself.
fn pinned_agent() -> String {
    format!("/Zebra:{}/", pinned())
}

/// How long after it is first asked fake-zebrad dates its end of support, as zebrad does from
/// its own tip: the target spacing of the blocks after its tip, 2,500,000, up to 3,706,000
/// (1,043,404 blocks up to 3,543,404 at 75 s, then 162,596 from NU7 at 25 s), less a day.
const TIP_TO_EOS: u64 = 1_043_404 * 75 + 162_596 * 25 - 86_400;

/// The same from the network's height, fake-zebrad's estimated height 2,510,000: 1,033,404
/// blocks up to 3,543,404 at 75 s, then 162,596 from NU7 at 25 s, less a day. The halt comes
/// this soon once the node catches up, 10,000 blocks at 75 s sooner than zebrad's date.
const ESTIMATED_TO_EOS: u64 = 1_033_404 * 75 + 162_596 * 25 - 86_400;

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

/// A running fake-zebrad with its RPC server, and its health endpoint if it has one.
struct Fake {
    child: Child,
    addr: SocketAddr,
    health: Option<SocketAddr>,
    cookie_file: PathBuf,
    dir: tempfile::TempDir,
}

async fn spawn_fake() -> Fake {
    spawn_fake_with(&[]).await
}

/// Like [`spawn_fake`], with extra environment variables for the fake.
async fn spawn_fake_with(env: &[(&str, &str)]) -> Fake {
    spawn_fake_on(None, env).await
}

/// Like [`spawn_fake_with`], with zebrad's health endpoint on a port free a moment ago.
async fn spawn_fake_with_health(env: &[(&str, &str)]) -> Fake {
    let health = SocketAddr::from(([127, 0, 0, 1], support::free_ports(1)[0]));
    spawn_fake_on(Some(health), env).await
}

async fn spawn_fake_on(health: Option<SocketAddr>, env: &[(&str, &str)]) -> Fake {
    let dir = tempfile::tempdir().expect("tempdir");
    let any_port = SocketAddr::from(([127, 0, 0, 1], 0));
    let (child, addr) = start_fake(dir.path(), any_port, health, env).await;
    Fake {
        child,
        addr,
        health,
        cookie_file: dir.path().join("rpc").join(".cookie"),
        dir,
    }
}

/// Starts fake-zebrad with its configuration and its cookie folder (`rpc`) in `dir`, its RPC
/// server on `rpc_addr` and its health endpoint on `health`, if any. Returns it and the RPC
/// address it opened.
async fn start_fake(
    dir: &Path,
    rpc_addr: SocketAddr,
    health: Option<SocketAddr>,
    env: &[(&str, &str)],
) -> (Child, SocketAddr) {
    let cookie_dir = dir.join("rpc");
    let config = dir.join("zebrad.toml");
    let cookie_dir_toml = toml_edit::Value::from(cookie_dir.to_str().expect("utf-8 tempdir"));
    let health = health.map_or_else(String::new, |addr| {
        format!("[health]\nlisten_addr = \"{addr}\"\n")
    });
    std::fs::write(
        &config,
        format!("[rpc]\nlisten_addr = \"{rpc_addr}\"\ncookie_dir = {cookie_dir_toml}\n{health}"),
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
        .inherit_none()
        .spawn()
        .expect("fake-zebrad spawns");
    let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let addr = timeout(T, async {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("stdout is readable")
                .expect("fake-zebrad printed the RPC line before exiting");
            if let Some((_, addr)) = line.split_once("Opened RPC endpoint at ") {
                return addr.trim().parse::<SocketAddr>().expect("a socket address");
            }
        }
    })
    .await
    .expect("RPC endpoint opened in time");
    // Keep draining stdout so the fake never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

    assert_ne!(addr.port(), 0, "the bound port is printed");
    (child, addr)
}

#[tokio::test]
async fn rpc_client_calls_every_method() {
    let fake = spawn_fake().await;
    let cookie = std::fs::read_to_string(&fake.cookie_file).expect("cookie written");
    assert!(cookie.starts_with("__cookie__:"), "{cookie}");

    let client = RpcClient::new(fake.addr, fake.cookie_file.clone());
    let chain: BlockchainInfo = timeout(T, client.call("getblockchaininfo", json!([])))
        .await
        .expect("in time")
        .expect("getblockchaininfo");
    assert_eq!(chain.blocks, 2_500_000);
    assert_eq!(chain.estimated_height, 2_510_000);
    assert_progress(chain.verification_progress);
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

    let info: Info = timeout(T, client.call("getinfo", json!([])))
        .await
        .expect("in time")
        .expect("getinfo");
    assert_eq!(info.version, 7_000_050);
    assert_eq!(info.subversion, pinned_agent());
    assert_eq!(info.protocol_version, Some(170_140));
    assert_eq!(info.connections, 8);
    assert_eq!(info.release(), pinned());
    assert_eq!(info.last_error(), None);

    let mempool: MempoolInfo = timeout(T, client.call("getmempoolinfo", json!([])))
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
    assert!(!peers.truncated);
    let peers = peers.items;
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
    let eos = timeout(
        T,
        client.call::<DeprecationInfo>("getdeprecationinfo", json!([])),
    )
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
    assert_eq!(call_counts(&fake).await["unknown"], 1);
}

#[tokio::test]
async fn rpc_client_requires_the_cookie() {
    let fake = spawn_fake().await;
    let dir = tempfile::tempdir().expect("tempdir");

    let wrong_cookie = dir.path().join(".cookie");
    std::fs::write(&wrong_cookie, "__cookie__:not-the-cookie").expect("write");
    let client = RpcClient::new(fake.addr, wrong_cookie);
    let err = timeout(T, client.call::<Value>("getinfo", json!([])))
        .await
        .expect("in time")
        .expect_err("wrong cookie");
    assert!(matches!(err, RpcError::Status(401)), "{err:?}");

    let client = RpcClient::new(fake.addr, dir.path().join("missing"));
    let err = timeout(T, client.call::<Value>("getinfo", json!([])))
        .await
        .expect("in time")
        .expect_err("missing cookie");
    assert!(matches!(err, RpcError::Cookie { .. }), "{err:?}");
}

/// The monitor's polls, several calls at once, and a herd probe through a clone of the client
/// the monitor published share one read of the cookie.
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

/// A cookie the client kept is refused, with a `401` or, as zebrad 7.0.0 and Zakura do, by
/// closing the connection: the client reads the file again, once. Once zebrad's new cookie is in
/// the file, the client carries on, and its clones keep the cookie in spawned tasks that outlive
/// the client, even once the file is gone.
#[tokio::test]
async fn a_rejected_cookie_is_read_again_once() {
    for close in [false, true] {
        let fake = if close {
            spawn_fake_with(&[("FAKE_ZEBRAD_MODE", "close-on-wrong-cookie")]).await
        } else {
            spawn_fake().await
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let cookie_file = dir.path().join(".cookie");
        std::fs::write(&cookie_file, "__cookie__:from-the-last-start").expect("write");
        let client = RpcClient::new(fake.addr, cookie_file.clone());

        // The file still holds the stale cookie: one attempt, a read again that finds the same
        // cookie, and the refusal.
        let err = timeout(T, client.call::<Value>("getinfo", json!([])))
            .await
            .expect("in time")
            .expect_err("stale cookie");
        let refused = match &err {
            RpcError::Status(401) => !close,
            RpcError::Http(err) => close && !err.is_timeout(),
            _ => false,
        };
        assert!(refused, "closing {close}: {err:?}");
        assert_eq!(client.cookie_reads(), 2);

        // zebrad wrote a new cookie: the client reads it and carries on.
        std::fs::copy(&fake.cookie_file, &cookie_file).expect("copy cookie");
        let info: Value = timeout(T, client.call("getinfo", json!([])))
            .await
            .expect("in time")
            .expect("getinfo after a re-read");
        assert_eq!(info["subversion"], pinned_agent().as_str());
        std::fs::remove_file(&cookie_file).expect("remove cookie");
        let clone = client.clone();
        drop(client);
        let task = tokio::spawn(async move {
            let info = clone.call::<Value>("getinfo", json!([])).await;
            (info, clone.cookie_reads())
        });
        let (info, reads) = timeout(T, task)
            .await
            .expect("in time")
            .expect("the task did not panic");
        assert_eq!(
            info.expect("getinfo with the kept cookie")["subversion"],
            pinned_agent().as_str()
        );
        assert_eq!(reads, 3);
        let counts = call_counts(&fake).await;
        assert_eq!(counts["unauthorized"], 2, "{counts}");
        assert_eq!(counts["getinfo"], 2, "refusals reach no method: {counts}");
    }
}

/// A node's counter counts every request Zeal sends it: its monitor's polls, its metrics
/// poller's reads, and a herd probe and a peer list (PeerWatch's) through the monitor's client.
/// With a poll and a read only when the run starts, the counts settle, and the counter equals
/// what fake-zebrad received. The monitor asks no peer list of its own.
#[tokio::test]
async fn the_request_counter_matches_what_the_fake_received() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path().join("app"));
    paths.ensure_dirs().expect("the launcher's folders");
    let mut config = RegistryConfig::new(paths.clone(), env!("CARGO_BIN_EXE_fake-zebrad"));
    // The tip is asked every 50 ms only until the run is ready.
    config.monitor_cadence = Cadence {
        starting: Duration::from_millis(50),
        ..Cadence::uniform(Duration::from_secs(3600))
    };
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
    let hub = resources::spawn_hub(Arc::clone(&config.reader), config.resource_interval, None);
    let spawner = Spawner::new(Handle::current()).expect("a spawner");
    let (_spec_tx, spec_rx) = watch::channel(spec.clone());
    let (
        NodeHandle {
            supervisor,
            mut stats,
            mut metrics,
            rpc,
            requests,
            ..
        },
        _launched,
    ) = runtime::spawn(
        &config,
        &hub,
        &spawner,
        spec_rx,
        Arc::new(Semaphore::new(1)),
        0,
    )
    .expect("the node's actors");
    // Started on the supervisor, not through a node: the program a node would resolve.
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-zebrad"));
    timeout(
        T,
        supervisor.set_command(Ok((fake, NodeProgram::Bundled)), None),
    )
    .await
    .expect("in time")
    .expect("the program is set");
    timeout(T, supervisor.start())
        .await
        .expect("in time")
        .expect("fake-zebrad starts");
    wait_for(&mut stats, "/ready", |s| {
        s.as_ref().is_some_and(|s| s.ready.is_some())
    })
    .await;
    wait_for(&mut metrics, "metrics", Option::is_some).await;
    let client = rpc
        .borrow()
        .clone()
        .expect("the monitor publishes its client while zebrad runs");
    let counted = requests.load(Ordering::Relaxed);
    let peers = timeout(T, client.get_peer_info())
        .await
        .expect("in time")
        .expect("getpeerinfo");
    assert_eq!(peers.items.len(), 8);
    assert!(
        requests.load(Ordering::Relaxed) > counted,
        "the call is counted"
    );
    assert_eq!(
        timeout(T, RpcTipSource::new(client).hash_at(1, T))
            .await
            .expect("in time"),
        ProbeResult::Hash(chain::block_hash(1))
    );

    // Asked through a client of the test's own, on a counter of its own; the fake does not
    // count `fakegetcallcounts` either.
    let addr = supervisor
        .status()
        .rpc_addr
        .expect("a running node's address");
    let counter = RpcClient::new(addr, spec.paths(&paths).rpc_cookie_file());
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
        "ready",
    ] {
        assert!(
            counts[key].as_u64().expect("a count") >= 1,
            "{key}: {counts}"
        );
    }
    assert_eq!(counts["getblockhash"], 1, "{counts}");
    assert_eq!(counts["getpeerinfo"], 1, "the test's alone: {counts}");
    timeout(T, supervisor.stop())
        .await
        .expect("in time")
        .expect("fake-zebrad stops");
}

/// A node's P2P, RPC, metrics and health ports, free a moment ago.
fn free_ports() -> Vec<NodePort> {
    [
        PortRole::P2p,
        PortRole::Rpc,
        PortRole::Metrics,
        PortRole::Health,
    ]
    .into_iter()
    .zip(support::free_ports(4))
    .map(|(role, port)| NodePort { role, port })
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
    } = monitor::spawn(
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
    assert_eq!(first.estimated_height, 2_510_000);
    assert_progress(first.verification_progress);
    assert_eq!(first.peers, 8);
    assert_eq!(first.mempool_transactions, 42);
    assert_eq!(first.chain, "main");
    assert_eq!(first.zebrad_version, pinned());
    assert_eq!(first.warning, None, "zebrad reports `no errors`");
    assert_eq!(first.ready, None, "a node without a health port");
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
    assert_eq!(detail.subversion.as_deref(), Some(pinned_agent().as_str()));
    assert_eq!(detail.protocol_version, Some(170_140));
    assert_eq!(detail.mempool_bytes, Some(32_500));
    assert_eq!(detail.mempool_usage, Some(41_000));

    // Several more polls, but only one end-of-support check per hour, and never a peer list:
    // that comes only on request.
    let mut seen = first.updated_at;
    for _ in 0..3 {
        let next = wait_for(&mut stats, "a newer poll", |s| {
            s.as_ref().is_some_and(|s| s.updated_at > seen)
        })
        .await
        .expect("some");
        seen = next.updated_at;
    }
    let counts = call_counts(&fake).await;
    assert_eq!(counts["getdeprecationinfo"], 1, "{counts}");
    assert_eq!(counts["getpeerinfo"], 0, "{counts}");
    for method in ["getinfo", "getmempoolinfo"] {
        assert!(counts[method].as_u64().expect("count") >= 3, "{counts}");
    }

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

/// A running node's `ready` is whether its `/ready` answered 200: 503 is not ready.
#[tokio::test]
async fn ready_is_whether_the_ready_endpoint_answers_200() {
    for (ready_at_ms, ready) in [("0", true), ("3600000", false)] {
        let fake = spawn_fake_with_health(&[("FAKE_ZEBRAD_READY_AT_MS", ready_at_ms)]).await;
        let (status_tx, MonitorOutput { mut stats, .. }) = monitor_for(&fake);
        status_tx.send_modify(|s| s.health_addr = fake.health);
        let answered = wait_for(&mut stats, "an answer of /ready", |s| {
            s.as_ref().is_some_and(|s| s.ready.is_some())
        })
        .await
        .expect("some");
        assert_eq!(answered.ready, Some(ready), "ready {ready_at_ms} ms in");
    }
}

/// `/ready` is asked only of a running node with a health address: without one, or while it
/// starts, its `ready` stays `None` and it gets no request.
#[tokio::test]
async fn only_a_running_node_with_a_health_port_is_asked_ready() {
    let fake = spawn_fake_with_health(&[]).await;
    let (status_tx, MonitorOutput { mut stats, .. }) = monitor_for(&fake);
    for (phase, health_addr) in [(Phase::Running, None), (Phase::Starting, fake.health)] {
        status_tx.send_modify(|s| {
            s.phase = phase.clone();
            s.health_addr = health_addr;
        });
        for _ in 0..3 {
            let seen = stats.borrow().as_ref().map(|s| s.updated_at);
            let next = wait_for(&mut stats, "a newer poll", |s| {
                s.as_ref().is_some_and(|s| Some(s.updated_at) > seen)
            })
            .await
            .expect("some");
            assert_eq!(next.ready, None, "{phase:?} with {health_addr:?}");
        }
        assert_eq!(call_counts(&fake).await["ready"], 0, "{phase:?}");
    }
    // Running with it, the same node is asked.
    status_tx.send_modify(|s| s.phase = Phase::Running);
    wait_for(&mut stats, "an answer of /ready", |s| {
        s.as_ref().is_some_and(|s| s.ready == Some(true))
    })
    .await;
    assert!(call_counts(&fake).await["ready"].as_u64() >= Some(1));
}

/// A failed `/ready` keeps the last answer and is no RPC problem: only the tip clears one, so a
/// node whose health listener is gone would show a problem until its next tip.
#[tokio::test]
async fn a_failed_ready_keeps_the_last_answer_and_is_no_rpc_problem() {
    let fake = spawn_fake_with_health(&[]).await;
    let (
        status_tx,
        MonitorOutput {
            mut stats,
            mut rpc_error,
            ..
        },
    ) = monitor_for(&fake);
    status_tx.send_modify(|s| s.health_addr = fake.health);
    wait_for(&mut stats, "an answer of /ready", |s| {
        s.as_ref().is_some_and(|s| s.ready == Some(true))
    })
    .await;
    rpc_error.mark_unchanged();
    // A health address that closes each connection unanswered; the run picks it up.
    let broken = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    status_tx.send_modify(|s| s.health_addr = Some(broken.local_addr().expect("its address")));
    // The second `/ready` is asked only once the first one's failure has been applied.
    for _ in 0..2 {
        let (connection, _) = timeout(T, broken.accept())
            .await
            .expect("a /ready in time")
            .expect("accept");
        drop(connection);
    }
    let seen = stats.borrow().as_ref().map(|s| s.updated_at);
    let next = wait_for(&mut stats, "a newer poll", |s| {
        s.as_ref().is_some_and(|s| Some(s.updated_at) > seen)
    })
    .await
    .expect("some");
    assert_eq!(next.ready, Some(true), "the last answer is kept");
    assert!(
        !rpc_error.has_changed().expect("the monitor runs"),
        "no RPC problem: {:?}",
        *rpc_error.borrow()
    );
}

/// What the fake counted so far (`fakegetcallcounts`).
async fn call_counts(fake: &Fake) -> Value {
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone());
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
    let output = monitor::spawn(status_rx, MonitorConfig::new(cookie_file, cadence));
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

/// A first sync: the node has no tip yet, then a tip far behind (500,000 blocks), whose
/// estimated height zebrad projects from the tip block's time at target spacing. The chain has
/// run slower than that, so the estimate is past the network's height by days, and a date
/// corrected by it would be days early, often "End of support reached" (bugs-sweep-4 V13). The
/// monitor gives no date and asks no `getdeprecationinfo` while the tip is more than 4 weeks
/// behind its estimate, and that is no RPC problem. Before, the date was corrected by the whole
/// 500,000 blocks.
#[tokio::test]
async fn a_node_far_behind_gets_no_end_of_support_date() {
    let fake = spawn_fake_with(&[
        ("FAKE_ZEBRAD_NO_TIP_ANSWERS", "10"),
        ("FAKE_ZEBRAD_ESTIMATED_HEIGHT", "3000000"),
    ])
    .await;
    let (
        _status_tx,
        MonitorOutput {
            mut stats,
            rpc_error,
            ..
        },
    ) = monitor_for(&fake);
    let far = wait_for(&mut stats, "the tip far behind", |s| {
        s.as_ref().is_some_and(|s| s.estimated_height == 3_000_000)
    })
    .await
    .expect("some");
    assert_eq!(far.eos, None);
    // Polls of the tip, `getinfo` and `getmempoolinfo` go on every 100 ms; end of support stays
    // undated.
    let mut seen = far.updated_at;
    for _ in 0..5 {
        let next = wait_for(&mut stats, "a newer poll", |s| {
            s.as_ref().is_some_and(|s| s.updated_at > seen)
        })
        .await
        .expect("some");
        assert_eq!(next.eos, None, "no date for a node far behind");
        seen = next.updated_at;
    }
    assert_eq!(deprecation_calls(&fake).await, 0);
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
    assert_eq!(latest.zebrad_version, pinned());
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

/// zebrad has not written its cookie yet, or Zeal may not read it: the monitor says so from the
/// first failed call, before any statistics, and counts the failures on one problem
/// (bugs-deferred row 5); before, such failures reached only a DEBUG line. At the production
/// cadence, zebrad then writes its cookie: the tip's answer clears the problem, and the first
/// statistics wait for `getinfo` and `getmempoolinfo`, asked once the tip answers. Before, their
/// early failures let the statistics out with 0 peers, no version and an empty mempool until
/// the next minute's calls.
#[tokio::test]
async fn an_unreadable_cookie_shows_rpc_error_before_any_stats() {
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
            rpc,
            probe: _,
        },
    ) = monitor_with(&fake, cookie_file.clone(), cadence);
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

    // Written whole, as zebrad does.
    let written = dir.path().join(".cookie.tmp");
    std::fs::copy(&fake.cookie_file, &written).expect("copy cookie");
    std::fs::rename(&written, &cookie_file).expect("move cookie");
    let first = wait_for(&mut stats, "stats", Option::is_some)
        .await
        .expect("some");
    wait_for(&mut rpc_error, "a cleared problem", Option::is_none).await;
    assert_eq!(first.peers, 8);
    assert_eq!(first.zebrad_version, pinned());
    assert_eq!(first.mempool_transactions, 42);
    let detail = details
        .borrow()
        .clone()
        .expect("the details come with the statistics");
    assert_eq!(detail.mempool_bytes, Some(32_500));
    assert_eq!(detail.subversion.as_deref(), Some(pinned_agent().as_str()));
    let counts = call_counts(&fake).await;
    for method in ["getinfo", "getmempoolinfo"] {
        assert_eq!(
            counts[method], 1,
            "asked once the cookie was there: {counts}"
        );
    }
}

/// A tier that fails keeps what it last answered while the tip refreshes the rest. Once the
/// tip fails while the other tiers answer, the statistics keep their values and the time of
/// the tip's last answer, and the RPC problem is one problem: only the tip's answers clear it.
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
    restart(&mut fake, &FAILING.join(",")).await;
    counted(&fake, "every other tier failed twice", |count| {
        FAILING.iter().all(|method| count(method) >= 2)
    })
    .await;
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
    assert_eq!(
        kept_details.subversion.as_deref(),
        Some(pinned_agent().as_str())
    );
    assert_eq!(kept_details.protocol_version, Some(170_140));
    assert!(
        kept_details.updated_at > full_details.updated_at,
        "the tip refreshed them"
    );

    // zebrad comes back once more and answers all but the tip.
    restart(&mut fake, "getblockchaininfo").await;
    counted(&fake, "an answer of getinfo", |count| count("getinfo") >= 1).await;
    let at = stats.borrow().as_ref().expect("kept").updated_at;
    let first = wait_for(&mut rpc_error, "the tip's failure", Option::is_some)
        .await
        .expect("some");
    counted(&fake, "more answers of getinfo", |count| {
        count("getinfo") >= 4
    })
    .await;
    let last = rpc_error.borrow().clone().expect("the tip fails");
    assert_eq!(last.since, first.since, "never cleared in between");
    assert_eq!(last.kind, RpcProblemKind::Rpc(-32000));
    let last = stats.borrow().clone().expect("kept");
    assert_eq!(last.updated_at, at, "only the tip's answers move it");
    assert_eq!(last.height, 2_500_000);
    assert_eq!(last.peers, 8);
    assert_eq!(last.mempool_transactions, 42);
}

/// Kills `fake` and starts it again on the same address, failing the methods in `failing`.
async fn restart(fake: &mut Fake, failing: &str) {
    fake.child.kill().await.expect("kill fake-zebrad");
    let env = [("FAKE_ZEBRAD_FAIL_METHOD", failing)];
    let (child, addr) = start_fake(fake.dir.path(), fake.addr, fake.health, &env).await;
    fake.child = child;
    assert_eq!(addr, fake.addr, "the fake restarts on the same address");
}

/// Waits until the fake's call counts are `enough`, given a count by method.
async fn counted(fake: &Fake, what: &str, enough: impl Fn(&dyn Fn(&str) -> u64) -> bool) {
    timeout(T, async {
        loop {
            let counts = call_counts(fake).await;
            if enough(&|method| counts[method].as_u64().expect("a count")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// A node starting with an RPC address is asked its tip at the starting cadence for the
/// starting time, and at the tip's cadence after it.
///
/// The starting cadence asks at most 20 times in its 2 s, one call every 100 ms, and the
/// hourly cadence once. The test asks for at least 5, so a runner may take up to 500 ms per
/// call, five times the cadence, without failing it.
#[tokio::test]
async fn a_starting_node_is_asked_its_tip_more_often_at_first() {
    let fake = spawn_fake().await;
    let cadence = Cadence {
        starting: Duration::from_millis(100),
        starting_for: Duration::from_secs(2),
        ..Cadence::uniform(Duration::from_secs(3600))
    };
    let (status_tx, status_rx) = watch::channel(Status::default());
    let MonitorOutput { mut stats, .. } = monitor::spawn(
        status_rx,
        MonitorConfig::new(fake.cookie_file.clone(), cadence),
    );
    status_tx.send_modify(|s| {
        s.phase = Phase::Starting;
        s.rpc_addr = Some(fake.addr);
    });
    wait_for(&mut stats, "stats while starting", Option::is_some).await;
    // The starting time began before the first tip's answer, so it is over by then, and its
    // last call has had a second to reach the fake.
    tokio::time::sleep(cadence.starting_for + Duration::from_secs(1)).await;
    // Each end-of-support check reads the heights once more, apart from the tip's polls.
    let tips = |counts: Value| {
        let count = |method: &str| counts[method].as_u64().expect("a count");
        count("getblockchaininfo") - count("getdeprecationinfo")
    };
    let early = tips(call_counts(&fake).await);
    assert!(
        (5..=20).contains(&early),
        "{early} tips in the first two seconds"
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
    let client = RpcClient::new(fake.addr, fake.cookie_file.clone());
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
    let client = RpcClient::new(closing.addr, closing.cookie_file.clone());
    let info: Value = timeout(T, client.call("getinfo", json!([])))
        .await
        .expect("in time")
        .expect("the right cookie still gets answers");
    assert_eq!(info["blocks"], 2_500_000);
}

/// Checks fake-zebrad's verification progress, the tip's share of its estimated height.
/// The value has no short decimal form, and serde_json's default float parser may read
/// its JSON one unit in the last place away on some targets, so it is compared within
/// that.
fn assert_progress(progress: f64) {
    let expected = 2_500_000.0 / 2_510_000.0;
    assert!(
        (progress - expected).abs() <= f64::EPSILON,
        "{progress} is not {expected}"
    );
}
