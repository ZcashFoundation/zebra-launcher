//! Contract tests against a real zebrad.
//!
//! Ignored by default, so `cargo test` stays hermetic; CI runs them on bump pull
//! requests with a fetched release binary. Run them by hand with:
//!
//! ```sh
//! ZEBRAD_BIN=/path/to/zebrad cargo test -p launcher-core --test real_zebrad -- --include-ignored --nocapture
//! ```
//!
//! They start zebrad on Regtest through the supervisor and the RPC monitor that marks
//! its runs ready, with every listener on loopback and all state in a temporary
//! directory, and check the log lines and exit behaviour the supervisor relies on, and
//! the answers perf reads while zebrad mines.
//! Every await is bounded by a timeout generous enough for a slow CI machine.

use std::{
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use launcher_core::{
    logfile::RotatingLogConfig,
    perf::{self, ProbeTip, ProberConfig, Sighting},
    process::ZebradCommand,
    rpc::{RpcClient, RpcError, hash_hex, parse_hash},
    supervisor::{Listener, SupervisorConfig, SupervisorError},
};
use launcher_types::{ExitClass, NodeId, Phase, PortRole};
use serde_json::{Value, json};
use tokio::{sync::watch, time::MissedTickBehavior};

#[path = "support/helpers.rs"]
mod support;
use support::{Monitored, contains, dump, free_ports, spawn_monitored, wait_status, within_limit};

/// Starting includes opening the state database, which can be slow on CI.
const START_LIMIT: Duration = Duration::from_secs(120);
/// Above the 60 s stop grace, so an escalation to kill is observed, not timed out.
const STOP_LIMIT: Duration = Duration::from_secs(90);
/// Commands that only talk to the actor.
const CMD_LIMIT: Duration = Duration::from_secs(10);

/// The zebrad under test. The tests are `#[ignore]`, so reaching this without `ZEBRAD_BIN`
/// means `--include-ignored` was passed by mistake: fail loudly instead of passing silently.
fn zebrad_bin() -> Option<PathBuf> {
    match std::env::var_os("ZEBRAD_BIN").filter(|v| !v.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            assert!(
                path.is_file(),
                "ZEBRAD_BIN is set but {} is not a file",
                path.display()
            );
            Some(path)
        }
        None => panic!(
            "ZEBRAD_BIN is not set: these contract tests are ignored by default and run only with \
             `--include-ignored` and ZEBRAD_BIN pointing at a zebrad binary"
        ),
    }
}

/// A TOML literal string for a path (no escapes, so Windows paths work).
fn toml_path(path: &Path) -> String {
    let text = path.display().to_string();
    assert!(!text.contains('\''), "unsupported path {text}");
    format!("'{text}'")
}

/// One zebrad instance: its config, cookie dir and supervisor config.
struct Instance {
    rpc_addr: SocketAddr,
    metrics_addr: SocketAddr,
    cookie_dir: PathBuf,
    config: SupervisorConfig,
}

impl Instance {
    /// Its supervisor, with the RPC monitor that marks its runs ready.
    fn spawn(&self) -> Monitored {
        spawn_monitored(self.config.clone(), self.cookie_dir.join(".cookie"))
    }
}

/// Writes a Regtest config under `dir` that keeps state in `state_dir`, with its RPC and
/// metrics on ports free a moment ago, and a supervisor config with a pid file, a log file
/// and a 60 s stop grace.
fn instance(zebrad: &Path, dir: &Path, state_dir: &Path) -> Instance {
    std::fs::create_dir_all(dir).expect("instance dir");
    let ports = free_ports(2);
    let loopback = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let (rpc_addr, metrics_addr) = (loopback(ports[0]), loopback(ports[1]));
    let cookie_dir = dir.join("rpc");
    let config_path = dir.join("zebrad.toml");
    let toml = format!(
        "[network]\n\
         network = \"Regtest\"\n\
         listen_addr = \"127.0.0.1:0\"\n\
         cache_dir = {state}\n\
         \n\
         [state]\n\
         cache_dir = {state}\n\
         \n\
         [rpc]\n\
         listen_addr = \"{rpc_addr}\"\n\
         cookie_dir = {cookie}\n\
         \n\
         [metrics]\n\
         endpoint_addr = \"{metrics_addr}\"\n\
         \n\
         [tracing]\n\
         use_color = false\n",
        state = toml_path(state_dir),
        cookie = toml_path(&cookie_dir),
    );
    std::fs::write(&config_path, toml).expect("write zebrad.toml");

    let mut config = SupervisorConfig::new(ZebradCommand::new(zebrad, &config_path));
    config.stop_grace = Duration::from_secs(60);
    config.pidfile = Some(dir.join("zebrad.pid"));
    config.log_file = Some(RotatingLogConfig::new(dir.join("zebrad.log")));
    let listener = |role, addr| Listener { role, addr };
    config.before_spawn = support::listening(vec![
        listener(PortRole::Rpc, rpc_addr),
        listener(PortRole::Metrics, metrics_addr),
    ]);
    Instance {
        rpc_addr,
        metrics_addr,
        cookie_dir,
        config,
    }
}

/// Starts `node` and waits until its RPC answers (phase `Running`).
async fn start_running(node: &Instance) -> Monitored {
    let handle = node.spawn();
    if let Err(err) = within_limit(START_LIMIT, "start", handle.start()).await {
        let history = within_limit(CMD_LIMIT, "history", handle.history_since(0))
            .await
            .unwrap_or_default();
        dump(&history);
        panic!("zebrad did not start: {err}");
    }
    wait_status(&handle, START_LIMIT, "RPC answering", |s| {
        s.phase == Phase::Running
    })
    .await;
    handle
}

#[ignore = "needs ZEBRAD_BIN; run with -- --include-ignored"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regtest_starts_reports_and_stops_cleanly() {
    let Some(zebrad) = zebrad_bin() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let node = instance(&zebrad, &dir.path().join("node"), &dir.path().join("state"));
    let pidfile = node.config.pidfile.clone().expect("pidfile");
    let log_file = node.config.log_file.clone().expect("log file").path;

    let handle = start_running(&node).await;
    let status = handle.status();
    assert_eq!(status.phase, Phase::Running);
    assert!(status.pid.is_some());
    assert!(pidfile.exists(), "pid file written while running");
    assert_eq!(status.rpc_addr, Some(node.rpc_addr));
    assert_eq!(status.metrics_addr, Some(node.metrics_addr));

    // zebrad wrote its RPC cookie where the config said, in `__cookie__:<base64>` form.
    let cookie = std::fs::read_to_string(node.cookie_dir.join(".cookie")).expect("read .cookie");
    let password = cookie
        .strip_prefix("__cookie__:")
        .unwrap_or_else(|| panic!("unexpected cookie format: {cookie:?}"));
    assert!(!password.is_empty() && !password.contains(char::is_whitespace));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(node.cookie_dir.join(".cookie"))
            .expect("cookie metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "cookie is owner-only");
    }

    let stop_started = Instant::now();
    within_limit(STOP_LIMIT, "stop", handle.stop())
        .await
        .expect("stop");
    eprintln!(
        "zebrad stopped {:?} after the stop request",
        stop_started.elapsed()
    );

    let status = handle.status();
    let history = within_limit(CMD_LIMIT, "history", handle.history_since(0))
        .await
        .expect("history");
    let exit = status.last_exit.clone().expect("exit recorded");
    if exit.code != Some(0) || exit.class != ExitClass::Clean {
        dump(&history);
    }
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pid, None);
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert_eq!(exit.class, ExitClass::Clean);
    assert!(exit.requested);
    assert_eq!(exit.detail, None, "a graceful stop is not a kill: {exit:?}");
    assert!(!pidfile.exists(), "pid file removed after exit");

    for needle in [
        "received SIGTERM, starting shutdown",
        "shutting down Zebra",
        "stopping zebrad",
    ] {
        assert!(contains(&history, needle), "missing {needle:?}");
    }
    assert!(
        !contains(&history, "did not stop within"),
        "the stop did not escalate to a kill"
    );

    within_limit(CMD_LIMIT, "shutdown", handle.shutdown())
        .await
        .expect("shutdown");
    // The writer thread flushes once the actor is gone; poll briefly for the file.
    let deadline = Instant::now() + CMD_LIMIT;
    loop {
        let text = std::fs::read_to_string(&log_file).unwrap_or_default();
        if text.contains("Starting zebrad") && text.contains("stopping zebrad") {
            break;
        }
        assert!(Instant::now() < deadline, "log file incomplete:\n{text}");
        within_limit(
            CMD_LIMIT,
            "poll",
            tokio::time::sleep(Duration::from_millis(100)),
        )
        .await;
    }
}

#[ignore = "needs ZEBRAD_BIN; run with -- --include-ignored"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_instance_on_the_same_state_fails_with_db_locked() {
    let Some(zebrad) = zebrad_bin() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let state = dir.path().join("state");
    let first = instance(&zebrad, &dir.path().join("first"), &state);
    let second = instance(&zebrad, &dir.path().join("second"), &state);

    let first_handle = start_running(&first).await;

    let second_handle = second.spawn();
    // zebrad opens the state before its RPC, so the start normally learns of the
    // lock panic; it is not relied on.
    match within_limit(START_LIMIT, "second start", second_handle.start()).await {
        Ok(()) => eprintln!("second zebrad reached Running before the lock panic"),
        Err(SupervisorError::ExitedDuringStart(info)) => {
            eprintln!("second zebrad exited before reaching Running");
            assert_eq!(info.class, ExitClass::DbLocked, "{info:?}");
        }
        Err(err) => panic!("unexpected start error: {err}"),
    }
    let status = wait_status(&second_handle, START_LIMIT, "second zebrad fails", |s| {
        !matches!(s.phase, Phase::Starting | Phase::Running)
    })
    .await;
    let history = within_limit(CMD_LIMIT, "history", second_handle.history_since(0))
        .await
        .expect("history");
    if status.phase
        != (Phase::Failed {
            class: ExitClass::DbLocked,
        })
    {
        dump(&history);
    }
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::DbLocked
        }
    );
    let exit = status.last_exit.expect("exit recorded");
    eprintln!("second zebrad: {exit:?}");
    assert_eq!(exit.class, ExitClass::DbLocked);
    assert!(!exit.requested);
    // zebrad 7.0.0 says "Database likely already open"; 7.1.0 and later say the database "is
    // locked by another process".
    let locked = |text: &str| {
        ["Database likely already open", "locked by another process"]
            .iter()
            .any(|wording| text.contains(wording))
    };
    assert!(exit.detail.as_deref().is_some_and(locked), "{exit:?}");
    assert!(
        contains(&history, "Database likely already open")
            || contains(&history, "locked by another process")
    );

    // A deterministic failure is not retried.
    within_limit(
        CMD_LIMIT,
        "no restart",
        tokio::time::sleep(Duration::from_secs(2)),
    )
    .await;
    assert_eq!(second_handle.status().phase, status.phase);

    // The first zebrad was not disturbed.
    assert_eq!(first_handle.status().phase, Phase::Running);
    within_limit(STOP_LIMIT, "stop first", first_handle.stop())
        .await
        .expect("stop first");
    let exit = first_handle.status().last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert_eq!(exit.class, ExitClass::Clean);

    within_limit(CMD_LIMIT, "shutdown second", second_handle.shutdown())
        .await
        .expect("shutdown second");
    within_limit(CMD_LIMIT, "shutdown first", first_handle.shutdown())
        .await
        .expect("shutdown first");
}

/// Adds zebrad's light wallet endpoint at `addr` to the instance's config, as a user may set
/// it in the editor.
fn add_light_endpoint(node: &Instance, addr: SocketAddr) {
    let path = &node.config.command.config;
    let text = std::fs::read_to_string(path).expect("read zebrad.toml");
    let text = text.replacen(
        "[rpc]\n",
        &format!("[rpc]\nlightwalletd_listen_addr = \"{addr}\"\n"),
        1,
    );
    std::fs::write(path, text).expect("write zebrad.toml");
}

/// A Regtest miner address (Zebra's book, `regtest.md`), so `generate` mines.
const REGTEST_MINER: &str = "t27eWDgjFYJGVXmzrXeVjnb5J3uXDM9xH9v";

/// Adds a miner address to the instance's config, so its `generate` mines blocks on Regtest.
fn add_miner(node: &Instance) {
    let path = &node.config.command.config;
    let text = std::fs::read_to_string(path).expect("read zebrad.toml");
    let text = format!("{text}\n[mining]\nminer_address = \"{REGTEST_MINER}\"\n");
    std::fs::write(path, text).expect("write zebrad.toml");
}

/// How long [`genesis_committed`] waits between two `getblockhash 0` calls.
const GENESIS_POLL: Duration = Duration::from_millis(50);

/// Waits until the node has committed its genesis block, within [`START_LIMIT`].
///
/// zebrad opens its RPC before it commits the Regtest genesis block, and its
/// `getblockchaininfo`, which marks the run `Running`, names the genesis block before it is
/// committed, so a `generate` right after the start fails with "Zebra's state is empty". zebrad
/// answers `getblockhash 0` once the block is in the state that `generate` reads, and with a
/// JSON-RPC error ("No blocks in state") until then. zebrad has no call that waits for a block,
/// so it is asked again every [`GENESIS_POLL`] while it answers with an error; any other failure
/// fails at once.
async fn genesis_committed(rpc: &RpcClient) {
    let mut polls = tokio::time::interval(GENESIS_POLL);
    polls.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last = None;
    let committed = async {
        loop {
            polls.tick().await;
            match rpc.call::<String>("getblockhash", json!([0])).await {
                Ok(_) => return,
                Err(err @ RpcError::Rpc { .. }) => last = Some(err),
                Err(err) => panic!("getblockhash 0: {err}"),
            }
        }
    };
    let answered = tokio::time::timeout(START_LIMIT, committed).await;
    answered.unwrap_or_else(|_| {
        let last = last.map_or_else(|| "nothing".to_string(), |err| err.to_string());
        panic!(
            "zebrad did not commit its genesis block within {START_LIMIT:?}; getblockhash 0 \
             last answered {last}"
        )
    })
}

/// Mines `blocks` on the node within [`START_LIMIT`], once it has committed its genesis block
/// ([`genesis_committed`]).
async fn mine(rpc: &RpcClient, blocks: u32) -> Vec<String> {
    genesis_committed(rpc).await;
    let generate = rpc.call_timeout("generate", json!([blocks]), START_LIMIT);
    within_limit(START_LIMIT, "generate", generate)
        .await
        .expect("generate mines on Regtest")
}

/// `getblockhash height`, in hex in display order.
async fn hash_at(rpc: &RpcClient, height: u32) -> String {
    let hash = rpc.call("getblockhash", json!([height]));
    within_limit(CMD_LIMIT, "getblockhash", hash)
        .await
        .unwrap_or_else(|err| panic!("getblockhash {height}: {err}"))
}

/// A sighting is the block `getblockhash` names at its height, with `getblock`'s facts: a size,
/// a transaction count and the parent `getblockhash` names a height below.
async fn check_sighting(rpc: &RpcClient, sighting: &Sighting) {
    assert_eq!(
        hash_hex(&sighting.hash),
        hash_at(rpc, sighting.height).await,
        "the probe's hash in getblock's order: {sighting:?}"
    );
    let facts = sighting
        .block
        .expect("getblock answered for the probe's hash");
    assert!(facts.size.is_some_and(|size| size > 0), "{facts:?}");
    assert!(facts.tx.is_some_and(|tx| tx >= 1), "{facts:?}");
    let parent = hash_at(rpc, sighting.height - 1).await;
    assert_eq!(facts.prev, parse_hash(&parent), "{facts:?}");
}

/// What perf asks a node, against a real zebrad (docs/PERF.md, "The answer's hash"): its
/// `getbestblockheightandhash` sends the hash as 32 numbers in internal order (7.0.0 to 8.0.0),
/// which the fakes, answering hex, hid until every probe of M6's real nodes failed. zebrad mines
/// on Regtest while a prober asks it: each block's sighting must name the block `getblockhash`
/// names for its height, with `getblock`'s size, count and parent, so a node whose answers perf
/// cannot read fails here.
#[ignore = "needs ZEBRAD_BIN; run with -- --include-ignored"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perf_reads_a_real_zebrads_best_block_and_getblock() {
    let Some(zebrad) = zebrad_bin() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let node = instance(&zebrad, &dir.path().join("node"), &dir.path().join("state"));
    add_miner(&node);
    let handle = start_running(&node).await;
    let rpc = RpcClient::new(node.rpc_addr, node.cookie_dir.join(".cookie"));
    let mined = mine(&rpc, 2).await;
    assert_eq!(mined.len(), 2, "{mined:?}");

    // The shapes as they come, for the log.
    let best = rpc.call::<Value>("getbestblockheightandhash", json!([]));
    let best = within_limit(CMD_LIMIT, "getbestblockheightandhash", best)
        .await
        .expect("getbestblockheightandhash");
    eprintln!("getbestblockheightandhash: {best}");
    let height = best["height"].as_u64().expect("a height");
    let tip = hash_at(&rpc, u32::try_from(height).expect("a u32 height")).await;
    let block = rpc.call::<Value>("getblock", json!([tip, 1]));
    let block = within_limit(CMD_LIMIT, "getblock", block)
        .await
        .expect("getblock");
    let parts = ["hash", "height", "size", "nTx", "previousblockhash"];
    let shown: Vec<String> = (parts.iter())
        .map(|key| format!("{key}={}", block[key]))
        .collect();
    eprintln!("getblock {tip} 1: {}", shown.join(" "));
    assert_eq!(
        block["hash"],
        json!(tip),
        "getblock sends hex in display order"
    );

    let (link, mut ends) = perf::link();
    let (probe_tx, probe) = watch::channel(ProbeTip::default());
    let _prober = perf::spawn(ProberConfig {
        rpc: rpc.clone(),
        node: NodeId::new("zebrad").expect("a valid id"),
        run: 1,
        tick: Duration::from_millis(100),
        epoch: tokio::time::Instant::now(),
        link,
        tip: Arc::new(probe_tx),
    });
    let first = within_limit(CMD_LIMIT, "a sighting", ends.sightings.recv())
        .await
        .expect("the prober runs");
    eprintln!("first sighting: {first:?}");
    assert_eq!(u64::from(first.height), height);
    check_sighting(&rpc, &first).await;
    mine(&rpc, 1).await;
    let second = within_limit(CMD_LIMIT, "a second sighting", ends.sightings.recv())
        .await
        .expect("the prober runs");
    eprintln!("second sighting: {second:?}");
    assert_eq!(second.height, first.height + 1);
    check_sighting(&rpc, &second).await;
    let facts = second.block.expect("checked");
    assert_eq!(
        facts.prev,
        Some(first.hash),
        "its parent is the block seen before"
    );
    let seen = probe.borrow().clone();
    assert_eq!(seen.failing, None, "{seen:?}");
    assert_eq!(
        (seen.counts.errors, seen.counts.timeouts),
        (0, 0),
        "{seen:?}"
    );

    within_limit(STOP_LIMIT, "stop", handle.stop())
        .await
        .expect("stop");
    within_limit(CMD_LIMIT, "shutdown", handle.shutdown())
        .await
        .expect("shutdown");
}

#[ignore = "needs ZEBRAD_BIN; run with -- --include-ignored"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_taken_light_wallet_port_fails_as_port_in_use() {
    let Some(zebrad) = zebrad_bin() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let node = instance(&zebrad, &dir.path().join("node"), &dir.path().join("state"));
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    add_light_endpoint(&node, taken.local_addr().expect("addr"));

    let handle = node.spawn();
    // zebrad opens its RPC before the light wallet endpoint, so the start may succeed.
    match within_limit(START_LIMIT, "start", handle.start()).await {
        Ok(()) | Err(SupervisorError::ExitedDuringStart(_)) => {}
        Err(err) => panic!("start: {err}"),
    }
    let status = wait_status(&handle, START_LIMIT, "failed", |s| {
        matches!(s.phase, Phase::Failed { .. })
    })
    .await;
    let history = within_limit(CMD_LIMIT, "history", handle.history_since(0))
        .await
        .expect("history");
    if status.phase
        != (Phase::Failed {
            class: ExitClass::PortInUse,
        })
    {
        dump(&history);
    }
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::PortInUse
        }
    );
    let exit = status.last_exit.expect("exit recorded");
    eprintln!("zebrad with a taken endpoint port: {exit:?}");
    assert_eq!(exit.code, Some(1), "an error, not a panic: {exit:?}");
    within_limit(CMD_LIMIT, "shutdown", handle.shutdown())
        .await
        .expect("shutdown");
}
