//! The metrics poller against fake-zebrad's `/metrics` endpoint, which serves
//! the `zebrad-7.0.0-metrics.txt` fixture.

use std::{net::SocketAddr, process::Stdio, sync::Arc, time::Duration};

use launcher_core::{
    impls::{self, Impl},
    log_span::LogSpan,
    metrics::poller::{self, FAILURE_LIMIT},
    process::InheritNone,
    supervisor::Listener,
};
use launcher_types::{MetricsSnapshot, Phase, PortRole, Status, metrics::names};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::watch,
};

#[path = "support/helpers.rs"]
mod support;
use support::{
    LIMIT, fake_zebrad, fake_zebrad_command, fast_supervisor_config, free_ports, rpc_endpoint,
    spawn_monitored, within, within_limit,
};

/// A fake-zebrad config that binds its metrics endpoint to a free loopback port.
const METRICS_CONFIG: &str =
    "[network]\nnetwork = \"Regtest\"\n\n[metrics]\nendpoint_addr = \"127.0.0.1:0\"\n";

/// The brief's bound for the first snapshot after `Running`.
const FIRST_SNAPSHOT_LIMIT: Duration = Duration::from_secs(15);

async fn wait_for(
    metrics: &mut watch::Receiver<Option<MetricsSnapshot>>,
    limit: Duration,
    what: &str,
    predicate: impl FnMut(&Option<MetricsSnapshot>) -> bool,
) -> Option<MetricsSnapshot> {
    within_limit(limit, what, metrics.wait_for(predicate))
        .await
        .expect("the poller is running")
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_appears_while_running_and_clears_on_stop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("zebrad.toml");
    let cookie_dir = dir.path().join("rpc");
    let (rpc_table, rpc) = rpc_endpoint(&cookie_dir);
    let endpoint = Listener {
        role: PortRole::Metrics,
        addr: SocketAddr::from(([127, 0, 0, 1], free_ports(1)[0])),
    };
    let toml = format!(
        "[network]\nnetwork = \"Regtest\"\n{rpc_table}[metrics]\nendpoint_addr = \"{}\"\n",
        endpoint.addr
    );
    std::fs::write(&config_path, toml).expect("write config");
    let mut config = fast_supervisor_config(fake_zebrad_command("ok", &config_path));
    config.before_spawn = support::listening(vec![rpc, endpoint]);
    let handle = spawn_monitored(config, cookie_dir.join(".cookie"));
    let mut metrics = poller::spawn(
        handle.watch_status(),
        Duration::from_millis(200),
        LogSpan::Current,
        Arc::default(),
        &impls::ZEBRAD,
    );
    assert_eq!(*metrics.borrow(), None);

    within(handle.start()).await.expect("start");
    let snapshot = wait_for(
        &mut metrics,
        FIRST_SNAPSHOT_LIMIT,
        "the first metrics snapshot",
        Option::is_some,
    )
    .await
    .expect("some");
    assert_eq!(handle.status().metrics_addr, Some(endpoint.addr));
    assert_eq!(snapshot.gauge(names::READY_PEERS), Some(0.0));
    assert_eq!(snapshot.counter(names::VERIFIED_BLOCKS), Some(1.0));
    assert!(snapshot.at <= std::time::SystemTime::now());

    // The next poll is a fresh read.
    let seen = snapshot.at;
    wait_for(&mut metrics, LIMIT, "a newer snapshot", |s| {
        s.as_ref().is_some_and(|s| s.at > seen)
    })
    .await;

    // Not running: the snapshot is withdrawn.
    within(handle.stop()).await.expect("stop");
    assert_eq!(handle.status().phase, Phase::Stopped);
    wait_for(&mut metrics, LIMIT, "the cleared snapshot", Option::is_none).await;

    within(handle.shutdown()).await.expect("shutdown");
    // The supervisor is gone, so the poller ends and drops its sender.
    let closed = within(metrics.changed()).await;
    assert!(closed.is_err(), "the poller ended");
}

/// fake-zebrad started by hand, with the metrics address it printed.
struct Fake {
    child: Child,
    metrics_addr: SocketAddr,
    _dir: tempfile::TempDir,
}

/// fake-zebrad started by hand as `imp`, serving its metrics page.
async fn spawn_fake(imp: &Impl) -> Fake {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("zebrad.toml");
    std::fs::write(&config, METRICS_CONFIG).expect("write config");
    let mut child = Command::new(fake_zebrad())
        .arg("-c")
        .arg(&config)
        .arg("start")
        .env("FAKE_ZEBRAD_HEARTBEAT_MS", "60000")
        .env("FAKE_ZEBRAD_IMPL", imp.kind.slug())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .inherit_none()
        .spawn()
        .expect("fake-zebrad spawns");
    let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let metrics_addr = within(async {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("stdout is readable")
                .expect("fake-zebrad printed the metrics line before exiting");
            if let Some((_, addr)) = line.split_once("Opened metrics endpoint at ") {
                return addr.trim().parse::<SocketAddr>().expect("a socket address");
            }
        }
    })
    .await;
    // Keep draining stdout so the fake never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    assert_ne!(metrics_addr.port(), 0, "the bound port is printed");
    Fake {
        child,
        metrics_addr,
        _dir: dir,
    }
}

/// The published snapshot holds only the families the UI reads, and consecutive failed reads
/// withdraw it.
#[tokio::test]
async fn the_snapshot_holds_only_the_kept_families_until_reads_fail() {
    let mut fake = spawn_fake(&impls::ZEBRAD).await;
    let (status_tx, status_rx) = watch::channel(Status {
        phase: Phase::Running,
        metrics_addr: Some(fake.metrics_addr),
        ..Status::default()
    });
    let interval = Duration::from_millis(100);
    let mut metrics = poller::spawn(
        status_rx,
        interval,
        LogSpan::Current,
        Arc::default(),
        &impls::ZEBRAD,
    );
    let snapshot = wait_for(&mut metrics, LIMIT, "the first snapshot", Option::is_some)
        .await
        .expect("some");

    // Only the families the UI derives its series from, each whole: the seven of them on the
    // fixture's page of 57.
    let kept: Vec<&str> = snapshot.families.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        kept,
        [
            names::VERIFIED_BLOCKS,
            names::READY_PEERS,
            names::BLOCK_CACHE_BYTES,
            names::UNREADY_PEERS,
            names::CHECKPOINT_HEIGHT,
            names::DISK_BYTES,
            names::MEMORY_BYTES,
        ]
    );
    assert_eq!(snapshot.gauge(names::MEMORY_BYTES), Some(61_440.0));
    let peers = snapshot.family(names::READY_PEERS).expect("ready peers");
    assert_eq!(
        peers.samples[0].labels,
        [("network".to_owned(), "regtest".to_owned())]
    );
    // No handshake on Regtest: no failure, and no time.
    assert_eq!(
        (snapshot.turned_away, snapshot.handshake),
        (Some([0; 3]), Some((0.0, 0)))
    );
    // What the UI gets every read: under 2 KB of JSON.
    let json = serde_json::to_vec(&snapshot).expect("a snapshot serializes");
    assert!(json.len() < 2048, "{} bytes", json.len());

    // The endpoint goes away while the status still says Running: the
    // snapshot is kept through the first failures, then withdrawn.
    fake.child.kill().await.expect("kill fake-zebrad");
    let started = std::time::Instant::now();
    wait_for(
        &mut metrics,
        LIMIT,
        "the withdrawn snapshot",
        Option::is_none,
    )
    .await;
    assert!(
        started.elapsed() >= interval * (FAILURE_LIMIT - 1),
        "withdrawn after {:?}, before {FAILURE_LIMIT} reads could fail",
        started.elapsed()
    );
    drop(status_tx);
}

/// Seed 13: Zakura names its database families `zakura_state_rocksdb_*`, so a Zakura node's
/// database size, memory and cache were empty, and its QUIC traffic was in neither network
/// total. They read as zebrad's, the QUIC bytes added to the TCP ones.
///
/// From 1.9.1 Zakura keeps finalized transactions, about 95 % of the chain, in static files
/// outside RocksDB, sized by their own gauge. The database size left them out, so the Disk tile
/// read about a twentieth of the folder. Their size is added to it.
#[tokio::test]
async fn a_zakura_page_reads_as_zebrads_with_its_quic_bytes_and_static_files() {
    let fake = spawn_fake(&impls::ZAKURA).await;
    let (_status_tx, status_rx) = watch::channel(Status {
        phase: Phase::Running,
        metrics_addr: Some(fake.metrics_addr),
        ..Status::default()
    });
    let interval = Duration::from_millis(100);
    let mut metrics = poller::spawn(
        status_rx,
        interval,
        LogSpan::Current,
        Arc::default(),
        &impls::ZAKURA,
    );
    let snapshot = wait_for(&mut metrics, LIMIT, "the first snapshot", Option::is_some)
        .await
        .expect("some");
    // RocksDB's 1 MiB plus the static files' 20 MiB.
    assert_eq!(snapshot.gauge(names::DISK_BYTES), Some(22_020_096.0));
    assert_eq!(snapshot.gauge(names::MEMORY_BYTES), Some(61_440.0));
    assert_eq!(snapshot.gauge(names::BLOCK_CACHE_BYTES), Some(87.0));
    // TCP plus QUIC, as the dashboard and the history read them.
    for (name, bytes) in [
        (names::NET_IN_BYTES, 6_000.0),
        (names::NET_OUT_BYTES, 2_400.0),
    ] {
        assert_eq!(snapshot.counter(name), Some(bytes), "{name}");
        assert_eq!(snapshot.total(name), Some(bytes), "{name}");
    }
    // Its TCP handshakes, as zebrad's: by reason, and the successful ones' time.
    assert_eq!(
        (snapshot.turned_away, snapshot.handshake),
        (Some([10, 20, 70]), Some((9.0, 9)))
    );
    assert_eq!(snapshot.total(names::HANDSHAKE_FAILURES), Some(100.0));
}
