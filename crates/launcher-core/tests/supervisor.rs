//! Supervisor behaviour against the `fake-zebrad` binary.
//!
//! Every await is bounded by [`within`], so a hang fails fast instead of
//! stalling the test run.

use std::{
    io::{BufRead, BufReader},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_core::{
    clock, impls,
    logfile::RotatingLogConfig,
    logs::Detector,
    pidfile,
    policy::RevivePolicy,
    process::{InheritNone, ZebradCommand},
    supervisor::{
        self, BeforeSpawn, Listener, Note, StartOptions, SupervisorConfig, SupervisorError,
        SupervisorHandle,
    },
};
use launcher_types::{
    ExitClass, LogCounts, LogDialect, LogEvent, LogLevel, LogStream, Phase, PortRole, Status,
    SupervisorEvent,
};
use sha2::{Digest, Sha256};
use tokio::time::timeout;

#[path = "support/helpers.rs"]
mod support;
use support::{
    LIMIT, Monitored, contains, fake_zebrad, fake_zebrad_command, fast_supervisor_config,
    free_ports, messages, rpc_endpoint, spawn_monitored, wait_status, within, within_limit,
};

struct Fixture {
    _dir: tempfile::TempDir,
    config: SupervisorConfig,
    /// The fake's RPC endpoint, which the status reports and the monitor polls.
    rpc: Listener,
    cookie_file: PathBuf,
}

impl Fixture {
    /// The supervisor, with the RPC monitor that makes each of its runs Running.
    fn spawn(&self) -> Monitored {
        spawn_monitored(self.config.clone(), self.cookie_file.clone())
    }
}

/// fake-zebrad in `mode` on a Regtest config in a temporary directory, with a
/// pid file and a log file next to it.
fn fixture(mode: &str) -> Fixture {
    fixture_with(mode, "")
}

/// [`fixture`], with `rpc_keys` added to the config's `[rpc]` table.
fn fixture_with(mode: &str, rpc_keys: &str) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("zebrad.toml");
    let cookie_dir = dir.path().join("rpc");
    let (rpc_table, rpc) = rpc_endpoint(&cookie_dir);
    let toml = format!("[network]\nnetwork = \"Regtest\"\n{rpc_table}{rpc_keys}");
    std::fs::write(&config_path, toml).expect("write config");
    let mut config = fast_supervisor_config(fake_zebrad_command(mode, &config_path));
    config.pidfile = Some(dir.path().join("zebrad.pid"));
    config.log_file = Some(RotatingLogConfig::new(dir.path().join("zebrad.log")));
    config.before_spawn = support::listening(vec![rpc]);
    Fixture {
        _dir: dir,
        config,
        rpc,
        cookie_file: cookie_dir.join(".cookie"),
    }
}

/// [`fixture`] as Zakura: fake-zebrad plays it, and the supervisor runs it as Zakura.
fn zakura_fixture(mode: &str) -> Fixture {
    let mut fx = fixture(mode);
    fx.config.command.imp = &impls::ZAKURA;
    let zakura = ("FAKE_ZEBRAD_IMPL".into(), "zakura".into());
    fx.config.command.env.push(zakura);
    fx
}

async fn wait_phase(
    handle: &SupervisorHandle,
    f: impl FnMut(&Phase) -> bool,
) -> launcher_types::Status {
    let mut f = f;
    wait_status(handle, LIMIT, "the phase", |s| f(&s.phase)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_streams_logs_and_stops_cleanly() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    assert!(sub.history.is_empty());
    // SIGTERM is graceful; without the stdin mode Windows terminates.
    assert_eq!(handle.status().stop_is_graceful, cfg!(unix));

    within(handle.start()).await.expect("start");
    // `start` resolves once the monitor found zebrad's RPC answering.
    let status = handle.status();
    assert_eq!(status.phase, Phase::Running);
    assert!(status.pid.is_some());
    assert_eq!(status.run, 1);
    // The node's own addresses, from its listeners.
    assert_eq!(status.rpc_addr, Some(fx.rpc.addr));
    assert_eq!(status.metrics_addr, None, "no metrics listener");
    assert!(fx.config.pidfile.as_ref().unwrap().exists());

    // Live lines arrive with contiguous sequence numbers.
    let mut seen = Vec::new();
    while !contains(&seen, "estimated progress to chain tip") {
        let line = within(sub.live.recv()).await.expect("live line");
        seen.push(line);
    }
    for pair in seen.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1, "gap in {:?}", messages(&seen));
    }

    let t0 = std::time::Instant::now();
    within(handle.stop()).await.expect("stop");
    let took = t0.elapsed();
    let status = handle.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pid, None);
    let exit = status.last_exit.expect("exit recorded");
    if cfg!(unix) {
        assert_eq!(exit.code, Some(0), "{exit:?}");
        assert_eq!(exit.detail, None, "{exit:?}");
    } else {
        // A stop on Windows terminates the job, so zebrad never exits on its own: the
        // launcher records the kill.
        assert_ne!(exit.code, Some(0), "{exit:?}");
        assert_eq!(
            exit.detail.as_deref(),
            Some("killed by the launcher"),
            "{exit:?}"
        );
    }
    assert_eq!(exit.class, ExitClass::Clean);
    assert!(exit.requested);
    assert!(!fx.config.pidfile.as_ref().unwrap().exists());
    assert_eq!(status.restarts, 0, "nothing restarted by itself");
    let report = status.last_stop.expect("the stop is reported");
    // Graceful on Unix (SIGTERM); a job termination, so forced, on Windows.
    assert_eq!(report.forced, !status.stop_is_graceful, "{report:?}");
    // The stop was requested and zebrad exited while `stop` ran, by the monotonic clock, which
    // no step of the wall clock moves; zebrad took some time to exit.
    let stopping = report
        .exited_at
        .duration_since(report.requested_at)
        .expect("not after the exit");
    assert!(stopping <= took, "{report:?} in a stop of {took:?}");
    assert!(stopping > Duration::ZERO, "{report:?}");
    assert_eq!(report.exited_at, exit.at);

    let history = within(handle.history_since(0)).await.expect("history");
    if cfg!(unix) {
        assert!(
            contains(&history, "received SIGTERM, starting shutdown"),
            "{:#?}",
            messages(&history)
        );
        assert!(contains(&history, "stopping zebrad"));
    }
    assert!(
        history
            .iter()
            .any(|l| l.stream == LogStream::Launcher && l.message.contains("zebrad started"))
    );
    assert!(
        history
            .iter()
            .any(|l| l.stream == LogStream::Launcher && l.message.contains("zebrad exited"))
    );
    // The notes carry their typed events, in the order they happened: the UI's timeline
    // reads these, not the words.
    let events: Vec<&SupervisorEvent> = history.iter().filter_map(|l| l.event.as_ref()).collect();
    assert!(
        matches!(events.first(), Some(SupervisorEvent::Started { .. })),
        "{events:?}"
    );
    assert!(
        matches!(events.get(1), Some(SupervisorEvent::StopRequested { .. })),
        "{events:?}"
    );
    assert_eq!(
        events.last(),
        Some(&&SupervisorEvent::Exited {
            code: exit.code,
            class: ExitClass::Clean,
            requested: true,
        }),
        "{events:?}"
    );
    // Only the supervisor's notes carry one.
    assert!(
        history
            .iter()
            .all(|l| l.event.is_none() || l.stream == LogStream::Launcher)
    );

    within(handle.shutdown()).await.expect("shutdown");
    // Read once, without waiting: the shutdown is answered once the last
    // line, the exit note, is on disk.
    let log = std::fs::read_to_string(fx.config.log_file.as_ref().unwrap().path.clone())
        .unwrap_or_default();
    assert!(log.contains("Starting zebrad"), "log file: {log:?}");
    assert!(log.contains("zebrad exited"), "log file: {log:?}");
}

/// Seeds 0 and 7 (bugs-deferred row 1): zebrad with `[tracing] filter = "warn"` logs no INFO
/// line, so neither `Starting zebrad` nor `Opened RPC endpoint`, which were all that made a
/// node Running: it stayed Starting forever. Its RPC answering makes it Running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_logging_only_warnings_reaches_running() {
    let fx = fixture("filter-warn");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    let status = handle.status();
    assert_eq!(status.phase, Phase::Running);
    assert_eq!(status.rpc_addr, Some(fx.rpc.addr));
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        history
            .iter()
            .all(|l| l.stream == LogStream::Launcher || l.level != Some(LogLevel::Info)),
        "zebrad logged no INFO line: {:#?}",
        messages(&history)
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// Each run publishes the sha256 of the binary it executed (DESIGN-M3-M6 3.5).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_publishes_the_build_it_executed() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    // The sha256 of the 170 MB debug fake takes 5 s alone, and more on a busy machine.
    let status = wait_status(&handle, LIMIT * 3, "the build", |s| s.build.is_some()).await;
    let binary = std::fs::read(support::fake_zebrad()).expect("the fake reads");
    let sha256: String = Sha256::digest(&binary)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(status.build.map(|build| build.sha256), Some(sha256));
    within(handle.shutdown()).await.expect("shutdown");
}

/// Seed 8: Zakura logs under `zakurad::` and `zakura_` targets and says "Zakura" where zebrad
/// says "Zebra"; it ends a locked database or a QUIC port in use with a WARN line where zebrad
/// panics, and its panics exit 101. A Zakura node reaches Running through its RPC, stops
/// cleanly, and each failure is classified, a stray `ZAKURA_*` variable its loader refuses
/// included. Its line for a locked database is the one for any database RocksDB cannot open,
/// a folder it cannot write or a broken one, so it is not taken for a lock. A configuration it
/// loaded and then refused, on its fatal error line or its `shutting down` line, is a
/// configuration error with Zakura's reason, not a crash restarted into the same file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zakura_node_runs_stops_and_is_classified() {
    let fx = zakura_fixture("ok");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    assert_eq!(handle.status().phase, Phase::Running);
    within(handle.stop()).await.expect("stop");
    let exit = handle.status().last_exit.expect("exit recorded");
    assert_eq!(exit.class, ExitClass::Clean, "{exit:?}");
    within(handle.shutdown()).await.expect("shutdown");

    let cases = [
        (
            "db-locked",
            None,
            ExitClass::DbOpenFailed,
            1,
            "cannot open state database",
        ),
        (
            "quic-in-use",
            None,
            ExitClass::PortInUse,
            1,
            "Address already in use",
        ),
        ("panic", None, ExitClass::Crash, 101, "simulated panic"),
        (
            "ok",
            Some("zakura_x"),
            ExitClass::ConfigError,
            1,
            "`ZAKURA_X`",
        ),
        (
            "config-refused",
            None,
            ExitClass::ConfigError,
            1,
            "mining.miner_mesh requires the Zakura P2P v2 stack",
        ),
        (
            "storage-refused",
            None,
            ExitClass::ConfigError,
            1,
            "tx_retention (5000) must be at least 10000",
        ),
    ];
    for (mode, stray, class, code, detail) in cases {
        let mut fx = zakura_fixture(mode);
        if let Some(stray) = stray {
            // Set by the command itself, so not removed as an inherited one would be.
            fx.config.command.env.push((stray.into(), "1".into()));
        }
        let handle = fx.spawn();
        let err = within(handle.start())
            .await
            .expect_err("it exits before its RPC opens");
        let SupervisorError::ExitedDuringStart(info) = err else {
            panic!("{mode}: {err}");
        };
        assert_eq!(
            (info.class, info.code),
            (class, Some(code)),
            "{mode}: {info:?}"
        );
        let text = info.detail.as_deref().unwrap_or_default();
        assert!(text.contains(detail), "{mode}: {info:?}");
        within(handle.shutdown()).await.expect("shutdown");
    }
}

/// The message of fake-zebrad's `caught-panic` panic.
const CAUGHT_PANIC: &str = "simulated caught panic";

/// A Zakura node in the `caught-panic` mode, which panics after start-up and runs on, as Zakura
/// does after a panic it catches: started, and run on 500 ms past its panic, where a panic
/// counts as how a run ends only if it ends within 100 ms.
async fn outlived_caught_panic() -> (Fixture, Monitored) {
    let mut fx = zakura_fixture("caught-panic");
    fx.config.panic_exit_within = Duration::from_millis(100);
    let handle = fx.spawn();
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    within(handle.start()).await.expect("start");
    while !contains(&sub.history, CAUGHT_PANIC) {
        sub.history
            .push(within(sub.live.recv()).await.expect("live line"));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    (fx, handle)
}

/// Zakura catches the panics of the tasks it can drop, as a peer's, and runs on: a stop long
/// after one is clean and does not name the panic, though its text names a cause that a
/// restart cannot fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_zakura_outlives_is_not_how_a_stop_ends() {
    let (_fx, handle) = outlived_caught_panic().await;
    within(handle.stop()).await.expect("stop");
    let exit = handle.status().last_exit.expect("exit recorded");
    assert_eq!(exit.class, ExitClass::Clean, "{exit:?}");
    let detail = exit.detail.as_deref().unwrap_or_default();
    assert!(!detail.contains(CAUGHT_PANIC), "{exit:?}");
    within(handle.shutdown()).await.expect("shutdown");
}

/// A kill of a Zakura that outlived a panic is a crash by the kill's signal, and is restarted:
/// the panic is neither its detail nor, by its text, a cause that refuses a restart.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_zakura_outlives_is_not_how_a_kill_ends() {
    let (_fx, handle) = outlived_caught_panic().await;
    let pid = handle.status().pid.expect("zakurad runs");
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
    let killed = SystemTime::now();
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).expect("kill zakurad");
    let status = wait_status(&handle, LIMIT, "the kill's exit", |s| {
        s.last_exit.as_ref().is_some_and(|exit| exit.at >= killed)
    })
    .await;
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.class, ExitClass::Crash, "{exit:?}");
    assert_eq!(
        exit.detail.as_deref(),
        Some("killed by signal 9"),
        "{exit:?}"
    );
    wait_status(&handle, LIMIT, "the restart", |s| s.run == 2).await;
    within(handle.shutdown()).await.expect("shutdown");
}

/// Only the current run's Ready makes it Running: one from an earlier run, sent before a
/// restart, leaves the next run Starting and its start waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ready_from_an_earlier_run_leaves_the_current_run_starting() {
    let fx = fixture("ok");
    // No monitor: only the Readies sent here mark a run ready.
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let first = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    wait_phase(&handle, |p| *p == Phase::Starting).await;
    within(handle.stop()).await.expect("stop");
    let _ = within(first).await;
    let second = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    let status = wait_status(&handle, LIMIT, "run 2", |s| s.run == 2).await;
    assert_eq!(status.phase, Phase::Starting);

    within(handle.mark_ready(1)).await.expect("sent");
    // Commands are handled in order: once this answers, the Ready was.
    within(handle.history_since(0)).await.expect("history");
    assert_eq!(handle.status().phase, Phase::Starting);
    within(handle.mark_ready(2)).await.expect("sent");
    within(second).await.expect("the start is answered");
    assert_eq!(handle.status().phase, Phase::Running);
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_names_each_run_until_it_is_finalized() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    let mut probe = handle.watch_probe();
    assert!(probe.borrow().is_none(), "no run yet");

    within(handle.start()).await.expect("start");
    let status = handle.status();
    let first = probe
        .borrow_and_update()
        .clone()
        .expect("a probe while zebrad runs");
    assert_eq!(Some(first.pid), status.pid);
    assert_eq!(
        Some(first.spawned_at),
        status.started_at,
        "the probe and the status read the clock once"
    );

    within(handle.stop()).await.expect("stop");
    assert_eq!(handle.status().pid, None);
    assert!(
        probe.borrow().is_none(),
        "cleared once the run is finalized"
    );

    within(handle.start()).await.expect("start again");
    let second = probe.borrow().clone().expect("a probe for the next run");
    assert!(
        second.run > first.run,
        "run {} after {}",
        second.run,
        first.run
    );
    assert_eq!(Some(second.pid), handle.status().pid);
    assert!(second.spawned > first.spawned);

    within(handle.shutdown()).await.expect("shutdown");
    assert!(probe.borrow().is_none());
    // The sender goes with the actor.
    within(async { while probe.changed().await.is_ok() {} }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_child_is_killed_after_the_grace_period() {
    let mut fx = fixture("hang-on-signal");
    fx.config.stop_grace = Duration::from_millis(500);
    // Stop while the fake is still starting up: like zebrad, it handles
    // shutdown requests from the start.
    fx.config
        .command
        .env
        .push(("FAKE_ZEBRAD_STARTUP_DELAY_MS".into(), "5000".into()));
    let handle = fx.spawn();
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    let answer = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    // Its signal handlers are up before its first line.
    while within(sub.live.recv()).await.expect("live line").stream == LogStream::Launcher {}
    let started = std::time::Instant::now();
    within(handle.stop()).await.expect("stop");
    let _ = within(answer).await;
    // Measured on the monotonic clock: the report's times are wall-clock times, which can
    // step back between the request and the exit.
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10));
    let exit = handle.status().last_exit.expect("exit recorded");
    assert!(exit.requested);
    assert_ne!(exit.code, Some(0), "{exit:?}");
    // The kill finished the stop the user asked for: not a crash.
    assert_eq!(exit.class, ExitClass::Clean, "{exit:?}");
    assert_eq!(exit.detail.as_deref(), Some("killed by the launcher"));
    let report = handle.status().last_stop.expect("the stop is reported");
    assert!(report.forced, "{report:?}");
    // The grace period only runs where the stop is graceful; a Windows job termination is
    // immediate.
    if cfg!(unix) {
        assert!(took >= Duration::from_millis(500), "{took:?}");
    }
    let history = within(handle.history_since(0)).await.expect("history");
    // On Windows the stop itself terminates the job, so there is no grace period to run
    // out.
    let expected = if cfg!(unix) {
        "did not stop within"
    } else {
        "stop requested (terminated"
    };
    assert!(contains(&history, expected), "{:#?}", messages(&history));
    // The SIGTERM reached the fake's handler instead of killing it outright.
    #[cfg(unix)]
    assert!(
        contains(&history, "ignoring in hang-on-signal mode"),
        "{:#?}",
        messages(&history)
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// Unix: a stop on Windows terminates zebrad, so it never crashes while stopping.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_during_a_graceful_stop_is_not_clean() {
    let fx = fixture("crash-on-stop");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    within(handle.stop()).await.expect("stop");

    let status = handle.status();
    assert_eq!(
        status.phase,
        Phase::Stopped,
        "a requested stop never restarts"
    );
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(3), "{exit:?}");
    assert_eq!(exit.class, ExitClass::Crash, "{exit:?}");
    assert!(exit.requested, "{exit:?}");
    assert_eq!(exit.detail, None, "not killed by the launcher: {exit:?}");
    let report = status.last_stop.expect("the stop is reported");
    assert!(
        !report.forced,
        "a crash while stopping is not a kill: {report:?}"
    );
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        contains(
            &history,
            "zebrad exited (exit code 3, Crash, stop requested)"
        ),
        "{:#?}",
        messages(&history)
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// A crashing fake whose output pipes stay open for `linger` after it exits
/// (a grandchild holds them, as a zebrad subprocess could), so the supervisor
/// sits in its exit drain with the phase still `Starting` or `Running`.
fn draining_crash_fixture(linger: Duration) -> Fixture {
    let mut fx = fixture("crash");
    fx.config.exit_drain = Duration::from_millis(1500);
    fx.config.command.env.push((
        "FAKE_ZEBRAD_LINGER_MS".into(),
        linger.as_millis().to_string().into(),
    ));
    fx
}

/// Starts `handle` and returns once the fake has crashed and the supervisor
/// has had time to record the exit, while its pipes are still open.
async fn start_and_wait_for_the_crash(handle: &SupervisorHandle) {
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    // Not waited for: a start the crash comes before is answered only once the drain ends.
    let _start = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    loop {
        let line = within(sub.live.recv()).await.expect("live line");
        if line.message.contains("simulated crash") {
            break;
        }
    }
    // The exit event follows the last line within microseconds; the actor
    // processes child events before commands.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let phase = handle.status().phase;
    assert!(
        matches!(phase, Phase::Starting | Phase::Running),
        "the exit is not classified while the pipes are open: {phase:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_after_the_exit_does_not_signal_or_relabel_the_crash() {
    let fx = draining_crash_fixture(Duration::from_secs(4));
    let handle = fx.spawn();
    start_and_wait_for_the_crash(&handle).await;

    // Answered when the drain ends, not after the stop grace.
    within(handle.stop()).await.expect("stop");
    let status = handle.status();
    assert_eq!(status.phase, Phase::Stopped);
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(2), "{exit:?}");
    assert_eq!(exit.class, ExitClass::Crash, "{exit:?}");
    assert!(!exit.requested, "the stop did not end the run: {exit:?}");

    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        !contains(&history, "stop requested ("),
        "no signal to a reaped pid: {:#?}",
        messages(&history)
    );
    assert!(
        contains(&history, "stop requested after zebrad exited"),
        "{:#?}",
        messages(&history)
    );
    // The user asked for a stop: the crash policy does not restart zebrad.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(handle.status().phase, Phase::Stopped);
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(!contains(&history, "restarting zebrad in"));
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_during_the_exit_drain_learns_that_zebrad_exited() {
    let fx = draining_crash_fixture(Duration::from_secs(4));
    let handle = fx.spawn();
    start_and_wait_for_the_crash(&handle).await;

    let err = within(handle.start()).await.expect_err("the child is gone");
    let SupervisorError::ExitedDuringStart(info) = err else {
        panic!("unexpected error: {err}");
    };
    assert_eq!(info.class, ExitClass::Crash, "{info:?}");
    assert_eq!(info.code, Some(2), "{info:?}");
    // Nobody asked for a stop, so the crash policy applies.
    assert!(
        !matches!(handle.status().phase, Phase::Stopped),
        "{:?}",
        handle.status().phase
    );
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_error_fails_without_restarting() {
    let fx = fixture("config-error");
    let handle = fx.spawn();
    let err = within(handle.start()).await.expect_err("start fails");
    let SupervisorError::ExitedDuringStart(info) = err else {
        panic!("unexpected error: {err}");
    };
    assert_eq!(info.class, ExitClass::ConfigError);
    assert_eq!(info.code, Some(1));
    assert!(
        info.detail
            .as_deref()
            .unwrap_or_default()
            .contains("Configuration error"),
        "{info:?}"
    );
    assert_eq!(
        handle.status().phase,
        Phase::Failed {
            class: ExitClass::ConfigError
        }
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        handle.status().phase,
        Phase::Failed {
            class: ExitClass::ConfigError
        },
        "must not restart"
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// fake-zebrad in `ok` mode with its light wallet endpoint, a key the user may set, at `addr`.
fn light_fixture(addr: std::net::SocketAddr) -> Fixture {
    fixture_with("ok", &format!("lightwalletd_listen_addr = \"{addr}\"\n"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_taken_light_wallet_port_fails_without_restarting() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let fx = light_fixture(taken.local_addr().expect("addr"));
    let handle = fx.spawn();
    // The endpoint opens after the RPC, so the start itself may succeed.
    match within(handle.start()).await {
        Ok(()) | Err(SupervisorError::ExitedDuringStart(_)) => {}
        Err(err) => panic!("start: {err}"),
    }
    let status = wait_phase(&handle, |phase| matches!(phase, Phase::Failed { .. })).await;
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::PortInUse
        }
    );
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(1), "{exit:?}");
    assert!(
        exit.detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("lightwalletd gRPC endpoint at")),
        "{exit:?}"
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// Starts a fake in `crash` mode. It exits before its RPC opens, so `start`
/// learns of the exit; the crash is then handled as any other, which is what
/// these tests check.
async fn start_a_crashing_fake(handle: &SupervisorHandle) {
    match within(handle.start()).await {
        Err(SupervisorError::ExitedDuringStart(_)) => {}
        other => panic!("start: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crashes_restart_with_backoff_then_give_up() {
    let fx = fixture("crash");
    let handle = fx.spawn();
    start_a_crashing_fake(&handle).await;
    let status = wait_phase(&handle, |p| matches!(p, Phase::Failed { .. })).await;
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::Crash
        }
    );
    let history = within(handle.history_since(0)).await.expect("history");
    let restarts = history
        .iter()
        .filter(|l| l.message.starts_with("restarting zebrad in"))
        .count();
    assert_eq!(restarts, 2, "{:#?}", messages(&history));
    assert_eq!(status.restarts, 2, "both automatic restarts are counted");
    assert_eq!(status.last_stop, None, "no stop was requested");
    let exits = history
        .iter()
        .filter(|l| l.message.starts_with("zebrad exited"))
        .count();
    assert_eq!(exits, 3);
    within(handle.shutdown()).await.expect("shutdown");
}

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3_600);

/// Moves tokio's clock on by `by` at once. The clock is paused only meanwhile, so the
/// fake-zebrads a revive spawns run on the real clock.
async fn jump(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

/// The status once the node gave up after the exit `last` shows: failed, with another exit and
/// a revive scheduled. The exit is told apart, not ordered by its wall time, which a step of the
/// system clock (WSL2 steps it back) can put before the last one's. A give-up takes three
/// spawns of fake-zebrad and their exits, which a machine busy with other builds can each hold
/// up for seconds: 3 times [`LIMIT`].
async fn gave_up_after(handle: &SupervisorHandle, last: &Status) -> Status {
    wait_status(handle, LIMIT * 3, "the next give-up", |s| {
        matches!(s.phase, Phase::Failed { .. })
            && s.revive_at.is_some()
            && s.last_exit != last.last_exit
    })
    .await
}

/// Starts each revive of `handle` as it comes due, with the program the supervisor has, as a
/// node's runtime does after resolving it again (`NodeHandle::revive`).
fn revive_when_due(handle: &SupervisorHandle) {
    let handle = handle.clone();
    tokio::spawn(async move {
        let mut due = handle.revives_due();
        while due.changed().await.is_ok() {
            let _ = handle.revive(Ok(StartOptions::default())).await;
        }
    });
}

/// Once the actor has handled every timer that was due when this was called. Its loop takes
/// child events, then commands, then its timer, and once it has answered a command it looks at
/// its timer again before it waits: on a current-thread runtime nothing else runs meanwhile, so
/// a timer due before the round trip is handled by the time it is answered. A check that a
/// clock jump changed nothing runs after this, not after a sleep.
async fn due_timers_handled(handle: &SupervisorHandle) {
    within(handle.history_since(u64::MAX))
        .await
        .expect("the supervisor runs");
}

/// How long after its give-up the node is revived.
fn revive_delay(status: &Status) -> Duration {
    let exit = status.last_exit.as_ref().expect("the give-up is recorded");
    let at = status.revive_at.expect("a revive is scheduled");
    at.duration_since(exit.at)
        .expect("the revive follows the give-up")
}

/// D2, on in headless: a node that gave up starts again an hour later, then after 2 h, 4 h and
/// so on up to a day. Each revive is a run of its own and counts as a restart; one that cannot
/// start anything doubles the wait too.
#[tokio::test]
async fn a_node_that_gave_up_is_revived_with_backoff() {
    let mut fx = fixture("crash");
    fx.config.revive = Some(RevivePolicy::default());
    let handle = fx.spawn();
    revive_when_due(&handle);
    start_a_crashing_fake(&handle).await;
    let mut status = gave_up_after(&handle, &Status::default()).await;
    let crash = Phase::Failed {
        class: ExitClass::Crash,
    };
    assert_eq!((&status.phase, status.run, status.restarts), (&crash, 3, 2));
    for hours in [1, 2, 4] {
        assert_eq!(revive_delay(&status), HOUR * hours, "{status:?}");
        jump(HOUR * hours - MINUTE).await;
        assert_eq!(handle.status().run, status.run, "revived early");
        jump(MINUTE).await;
        let run = status.run;
        status = gave_up_after(&handle, &status).await;
        // The revive and the two crash restarts after it.
        assert_eq!((&status.phase, status.run), (&crash, run + 3));
    }
    assert_eq!(status.restarts, 2 + 3 * 3);
    within(handle.set_command(Err("the program is gone".into()), None))
        .await
        .expect("the supervisor runs");
    for hours in [8, 16, 24, 24] {
        assert_eq!(revive_delay(&status), HOUR * hours, "{status:?}");
        jump(HOUR * hours).await;
        status = gave_up_after(&handle, &status).await;
        let class = ExitClass::SpawnFailed;
        assert_eq!(status.phase, Phase::Failed { class });
    }
    assert_eq!(revive_delay(&status), HOUR * 24);
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        contains(&history, "reviving zebrad in 3600s"),
        "{:#?}",
        messages(&history)
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// How far the sleep test's computer has slept: its wall clock is that far ahead of this one's.
static SLEPT: AtomicU64 = AtomicU64::new(0);

/// The wall clock of the sleep test's computer.
fn slept_wall() -> SystemTime {
    SystemTime::now() + Duration::from_secs(SLEPT.load(Ordering::SeqCst))
}

/// A revive was timed on the monotonic clock alone, which stops while a Linux computer sleeps,
/// while the status shows its time by the wall clock: a node due at 02:46 that slept from 02:00
/// to 08:00 read "revive at 02:46" until 08:46. It now comes due by either clock, which the
/// supervisor reads at least each minute: here the minute after a 2 h sleep revives a node due
/// an hour after its give-up.
#[tokio::test]
async fn a_revive_due_while_the_computer_slept_comes_once_it_wakes() {
    let mut fx = fixture("crash");
    fx.config.revive = Some(RevivePolicy::default());
    fx.config.wall_clock = slept_wall;
    let handle = fx.spawn();
    revive_when_due(&handle);
    start_a_crashing_fake(&handle).await;
    let status = gave_up_after(&handle, &Status::default()).await;
    assert_eq!(revive_delay(&status), HOUR, "{status:?}");
    SLEPT.fetch_add(2 * 3_600, Ordering::SeqCst);
    jump(MINUTE).await;
    let revived = gave_up_after(&handle, &status).await;
    // The revive and the two crash restarts after it.
    assert_eq!(revived.run, status.run + 3);
    within(handle.shutdown()).await.expect("shutdown");
}

/// A configuration error or an end-of-support halt cannot change by itself: never revived.
#[tokio::test]
async fn config_errors_and_end_of_support_halts_are_never_revived() {
    for (mode, class) in [
        ("config-error", ExitClass::ConfigError),
        ("eos-halt", ExitClass::EosHalt),
    ] {
        let mut fx = fixture(mode);
        fx.config.revive = Some(RevivePolicy::default());
        let handle = fx.spawn();
        let _ = within(handle.start()).await;
        let status = wait_phase(&handle, |p| matches!(p, Phase::Failed { .. })).await;
        assert_eq!(status.phase, Phase::Failed { class });
        assert_eq!(status.revive_at, None, "{mode}");
        jump(HOUR * 48).await;
        due_timers_handled(&handle).await;
        let now = handle.status();
        let seen = |s: Status| (s.phase, s.run, s.restarts, s.last_exit, s.revive_at);
        assert_eq!(seen(now), seen(status), "{mode} must not be revived");
        within(handle.shutdown()).await.expect("shutdown");
    }
}

/// A user's Stop ends the wait for a revive: the node is stopped and stays so.
#[tokio::test]
async fn a_stop_cancels_a_pending_revive() {
    let mut fx = fixture("ok");
    fx.config.revive = Some(RevivePolicy::default());
    fx.config.unresolved = Some("the program is gone".into());
    let handle = fx.spawn();
    within(handle.start()).await.expect_err("nothing to start");
    let failed = gave_up_after(&handle, &Status::default()).await;
    assert_eq!(revive_delay(&failed), HOUR);
    within(handle.stop()).await.expect("stop");
    let status = handle.status();
    assert_eq!((&status.phase, status.revive_at), (&Phase::Stopped, None));
    jump(HOUR * 2).await;
    due_timers_handled(&handle).await;
    assert_eq!(handle.status(), status, "a stopped node is not revived");
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(contains(&history, "scheduled revive cancelled"));
    within(handle.shutdown()).await.expect("shutdown");
}

/// S10 review: a revive that came due is the node's to start, and the status shows it until it
/// spawns, so nothing reads the node as settled meanwhile. One the node could not prepare waits
/// for the next, and one a stop ended starts nothing.
#[tokio::test]
async fn a_due_revive_shows_until_its_node_starts_it() {
    let mut fx = fixture("ok");
    fx.config.revive = Some(RevivePolicy::default());
    fx.config.unresolved = Some("not there yet".into());
    let handle = fx.spawn();
    let mut due = handle.revives_due();
    within(handle.start()).await.expect_err("nothing to start");
    let failed = gave_up_after(&handle, &Status::default()).await;
    jump(HOUR).await;
    within(due.changed()).await.expect("the revive came due");
    due_timers_handled(&handle).await;
    assert_eq!(handle.status(), failed, "the revive shows until it spawns");

    let refused = within(handle.revive(Err("a data change runs".into()))).await;
    assert!(
        matches!(refused, Err(SupervisorError::Spawn(_))),
        "{refused:?}"
    );
    let later = handle.status();
    assert_eq!((&later.phase, later.restarts), (&failed.phase, 0));
    let next = later.revive_at.expect("the next revive");
    let wait = next.duration_since(SystemTime::now()).expect("ahead");
    assert!(wait > HOUR * 2 - MINUTE && wait <= HOUR * 2, "{wait:?}");

    jump(HOUR * 2).await;
    within(due.changed()).await.expect("due again");
    within(handle.stop()).await.expect("stop");
    let cancelled = within(handle.revive(Ok(StartOptions::default()))).await;
    assert!(
        matches!(cancelled, Err(SupervisorError::Cancelled)),
        "{cancelled:?}"
    );
    let stopped = handle.status();
    assert_eq!((stopped.phase, stopped.revive_at), (Phase::Stopped, None));
    assert_eq!((stopped.run, stopped.restarts), (0, 0));
    within(handle.shutdown()).await.expect("shutdown");
}

/// A run that is Running for an hour starts the revives over: the next give-up is revived an
/// hour later, not four.
#[cfg(unix)]
#[tokio::test]
async fn an_hour_of_running_starts_the_revives_over() {
    let mut fx = fixture("ok");
    fx.config.revive = Some(RevivePolicy::default());
    fx.config.unresolved = Some("not there yet".into());
    let binary = fx.config.command.binary.clone();
    let handle = fx.spawn();
    revive_when_due(&handle);
    within(handle.start())
        .await
        .expect_err("nothing to start yet");
    let first = gave_up_after(&handle, &Status::default()).await;
    jump(HOUR).await;
    let second = gave_up_after(&handle, &first).await;
    assert_eq!(revive_delay(&second), HOUR * 2);
    // The next revive finds the program, and it runs for an hour.
    let path = binary.to_str().expect("a UTF-8 path").to_owned();
    let program = Ok((binary, launcher_types::NodeProgram::File { path }));
    within(handle.set_command(program, None))
        .await
        .expect("set");
    jump(HOUR * 2).await;
    let running = wait_phase(&handle, |p| *p == Phase::Running).await;
    jump(HOUR).await;
    // Then it is killed, and its crash restart cannot start.
    within(handle.set_command(Err("the program is gone".into()), None))
        .await
        .expect("set");
    let pid = running.pid.expect("zebrad runs");
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).expect("kill zebrad");
    let third = gave_up_after(&handle, &second).await;
    let class = ExitClass::SpawnFailed;
    assert_eq!(third.phase, Phase::Failed { class });
    assert_eq!(revive_delay(&third), HOUR, "{third:?}");
    within(handle.shutdown()).await.expect("shutdown");
}

/// Checks that the one run of `handle` ended with exit code 0 that nobody in
/// the launcher asked for, and left the node stopped. The actor decides on a
/// restart as it records the exit, and shows one as `Backoff`: once the status
/// shows the exit and a phase after it, and the actor has answered a command
/// since, the decision is in the status.
async fn assert_stopped_by_itself(handle: &SupervisorHandle) {
    let after_run =
        |s: &Status| !matches!(s.phase, Phase::Starting | Phase::Running | Phase::Stopping);
    wait_status(handle, LIMIT, "the exit", |s| {
        s.last_exit.is_some() && after_run(s)
    })
    .await;
    let history = within(handle.history_since(0)).await.expect("history");
    let status = handle.status();
    assert_eq!(status.phase, Phase::Stopped, "{:#?}", messages(&history));
    assert_eq!(status.restarts, 0, "{:#?}", messages(&history));
    assert_eq!(status.pid, None);
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert_eq!(exit.class, ExitClass::Clean);
    assert!(!exit.requested, "{exit:?}");
    assert_eq!(status.last_stop, None, "no stop was requested");
    let exits = history
        .iter()
        .filter(|l| l.message.starts_with("zebrad exited"))
        .count();
    assert_eq!(exits, 1, "{:#?}", messages(&history));
    assert!(!contains(&history, "restarting zebrad in"));
}

/// zebrad exits 0 by itself once it reaches `state.debug_stop_at_height`
/// ("Stop at height" in Configure), and again at once on every later start:
/// the node is stopped, not restarted as a crash until it fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zebrad_stopping_at_its_configured_height_leaves_the_node_stopped() {
    let fx = fixture("stop-at-height");
    let handle = fx.spawn();
    start_a_crashing_fake(&handle).await;
    assert_stopped_by_itself(&handle).await;
    within(handle.shutdown()).await.expect("shutdown");
}

/// The state letter of `/proc/<pid>/stat`, `None` once the process is gone.
#[cfg(target_os = "linux")]
fn proc_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?.1.chars().next()
}

/// Linux: once zebrad exits, the exit waiter asks the ResourceHub for the run's final reading
/// while zebrad is a zombie, with the I/O its exit reported, and reaps it once the hub answers.
/// A hub that never answers holds the exit for at most 2 s. The exit waiter is a task of its
/// own, which does not inherit the actor's span: it runs in the node's, so its line about the
/// hub that never answered names the node, as the actor's lines do (bugs-deferred rows 21 and
/// 22). zebrad exits on the test's SIGTERM, so the hold is measured from a moment before its
/// 2 s began.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hub_that_never_acks_holds_the_exit_for_at_most_two_seconds() {
    use launcher_core::{log_span::LogSpan, nodes::NodeSpec, resources::FinalReadings};
    use launcher_types::Network;
    use tracing_subscriber::layer::SubscriberExt;

    use crate::support::Lines;

    // The runtime has one thread, so this subscriber sees what every task logs.
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let _default = tracing::subscriber::set_default(tracing_subscriber::registry().with(Lines {
        target: "launcher_core::supervisor",
        level: tracing::Level::DEBUG,
        tx,
    }));
    // With one dispatcher registered, tracing-core asks only the default of the thread that
    // first reaches a callsite whether it is interested, and keeps the answer. Another test
    // reaches the line this test waits for, on a thread without a subscriber, which would leave
    // it out. With a second dispatcher, idle, it asks every one registered.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let mut fx = fixture("ok");
    let (finals, mut requests) = FinalReadings::channel();
    fx.config.final_readings = Some(finals);
    let (_spec, spec) = tokio::sync::watch::channel(NodeSpec::first(Network::Mainnet));
    fx.config.log_span = LogSpan::Node(spec);
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    let pid = handle.status().pid.expect("zebrad runs");
    let run = handle
        .watch_probe()
        .borrow()
        .as_ref()
        .expect("the run's probe")
        .run;
    // zebrad handles SIGTERM only from just after `Starting zebrad`: signal it once it runs.
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    while !contains(&sub.history, "estimated progress to chain tip") {
        sub.history
            .push(within(sub.live.recv()).await.expect("live line"));
    }
    // Before the exit, so before the exit waiter's 2 s begin.
    let signalled = std::time::Instant::now();
    let zebrad = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
    nix::sys::signal::kill(zebrad, nix::sys::signal::Signal::SIGTERM).expect("signal zebrad");

    // Kept and never answered.
    let request = within(requests.recv()).await.expect("the final request");
    let asked = std::time::Instant::now();
    assert_eq!(request.run, run);
    assert!(request.io.is_some(), "waitid reported the I/O");
    assert_eq!(proc_state(pid), Some('Z'), "held unreaped");
    assert_eq!(
        handle.status().last_exit,
        None,
        "the exit waits for the hub"
    );

    let status = wait_status(&handle, LIMIT, "the exit", |s| s.last_exit.is_some()).await;
    // A timer never fires early, so the whole 2 s lie between the signal and the exit.
    let held = signalled.elapsed();
    assert!(
        held >= supervisor::FINAL_READING_WAIT,
        "held {held:?} from the signal"
    );
    let held = asked.elapsed();
    assert!(
        held < Duration::from_millis(3500),
        "held {held:?} from the request"
    );
    assert_eq!(proc_state(pid), None, "reaped");
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert_eq!(exit.class, ExitClass::Clean);
    assert!(
        request.ack.is_closed(),
        "the supervisor stopped waiting for the answer"
    );
    // Logged before the reaping.
    let seen = std::iter::from_fn(|| events.try_recv().ok())
        .find(|line| line.message.contains("no final reading of the run"))
        .expect("the exit waiter's line");
    assert_eq!(seen.node.as_deref(), Some("zebrad-mainnet"), "{seen:?}");
    within(handle.shutdown()).await.expect("shutdown");
}

/// R19, Linux: a start sent while the exit waiter holds a zebrad that exited 0 by itself for
/// the hub's final reading failed with `ExitedDuringStart(Clean)`, and nothing started, though
/// the same start a moment later, once the exit was in, started zebrad. It now waits for the
/// exit and starts zebrad, as a start sent after it does.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_during_the_final_reading_hold_starts_zebrad() {
    use launcher_core::resources::FinalReadings;

    let mut fx = fixture("ok");
    let (finals, mut requests) = FinalReadings::channel();
    fx.config.final_readings = Some(finals);
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    let pid = handle.status().pid.expect("zebrad runs");
    // zebrad handles SIGTERM only from just after `Starting zebrad`: signal it once it runs.
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    while !contains(&sub.history, "estimated progress to chain tip") {
        sub.history
            .push(within(sub.live.recv()).await.expect("live line"));
    }
    // Signalled from outside the launcher, it exits 0, which no restart follows.
    let zebrad = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
    nix::sys::signal::kill(zebrad, nix::sys::signal::Signal::SIGTERM).expect("signal zebrad");
    // Kept and never answered: the exit is held for 2 s.
    let _request = within(requests.recv()).await.expect("the final request");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(handle.status().last_exit, None, "the exit is held");

    within(handle.start())
        .await
        .expect("the start waits for the exit, then starts zebrad");
    let status = handle.status();
    assert_eq!(status.phase, Phase::Running);
    assert_ne!(status.pid, Some(pid), "a new zebrad");
    let exit = status.last_exit.expect("the first run's exit");
    assert_eq!(exit.class, ExitClass::Clean, "{exit:?}");
    within(handle.shutdown()).await.expect("shutdown");
}

/// Linux: a stop whose grace period ends while the exit waiter holds the exited zebrad for the
/// hub's final reading is not escalated. zebrad stopped in time, so nothing is killed, the stop
/// is not forced, and an exit during the stop keeps its class: a crash is not made clean.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_whose_grace_ends_while_zebrad_is_held_is_not_forced() {
    for (mode, code, class) in [
        ("ok", 0, ExitClass::Clean),
        ("crash-on-stop", 3, ExitClass::Crash),
    ] {
        let mut fx = fixture(mode);
        // A grace period that ends inside the 2 s hold. The hold begins at the exit, after the
        // stop, so a grace under 2 s ends inside it whenever zebrad exits within the grace:
        // 1.8 s gives a loaded runner that long to stop it.
        let grace = supervisor::FINAL_READING_WAIT - Duration::from_millis(200);
        fx.config.stop_grace = grace;
        let (finals, mut requests) = launcher_core::resources::FinalReadings::channel();
        fx.config.final_readings = Some(finals);
        let handle = fx.spawn();
        within(handle.start()).await.expect("start");

        let asked = std::time::Instant::now();
        let stop = tokio::spawn({
            let handle = handle.clone();
            async move { handle.stop().await }
        });
        // Kept and never answered: zebrad is held for 2 s, past the grace period.
        let request = within(requests.recv()).await.expect("the final request");
        within(stop).await.expect("the stop task").expect("stop");
        let took = asked.elapsed();
        assert!(
            took >= grace,
            "{mode}: the stop took {took:?}, so its grace period did not end during the hold"
        );
        drop(request);

        let status = handle.status();
        let exit = status.last_exit.expect("exit recorded");
        assert_eq!(
            (exit.code, exit.class),
            (Some(code), class),
            "{mode}: {exit:?}"
        );
        assert!(exit.requested, "{mode}: {exit:?}");
        assert_eq!(
            exit.detail, None,
            "{mode}: not killed by the launcher: {exit:?}"
        );
        let report = status.last_stop.expect("the stop is reported");
        assert!(!report.forced, "{mode}: {report:?}");
        let history = within(handle.history_since(0)).await.expect("history");
        assert!(
            !contains(&history, "did not stop within"),
            "{mode}: {:#?}",
            messages(&history)
        );
        within(handle.shutdown()).await.expect("shutdown");
    }
}

/// A `kill <pid>` from outside Zeal (or Activity Monitor's Quit) ends zebrad
/// gracefully with exit code 0: Zeal does not start it again a second later.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigterm_from_outside_the_launcher_leaves_the_node_stopped() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    // zebrad handles SIGTERM only from just after `Starting zebrad`: signal it once it runs.
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    while !contains(&sub.history, "estimated progress to chain tip") {
        sub.history
            .push(within(sub.live.recv()).await.expect("live line"));
    }
    let pid = handle.status().pid.expect("zebrad runs");
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal zebrad");
    assert_stopped_by_itself(&handle).await;
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_lock_and_port_conflicts_are_deterministic_failures() {
    let fx = fixture("db-locked");
    let handle = fx.spawn();
    // The fake panics before its RPC opens: the start learns of the exit.
    let _ = within(handle.start()).await;
    let status = wait_phase(&handle, |p| matches!(p, Phase::Failed { .. })).await;
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::DbLocked
        }
    );
    let exit = status.last_exit.expect("exit");
    assert!(
        exit.detail
            .as_deref()
            .unwrap_or_default()
            .contains("Database likely already open"),
        "{exit:?}"
    );
    within(handle.shutdown()).await.expect("shutdown");

    let fx = fixture("port-in-use");
    let handle = fx.spawn();
    let err = within(handle.start())
        .await
        .expect_err("start fails before the RPC opens");
    let SupervisorError::ExitedDuringStart(info) = err else {
        panic!("unexpected error: {err}");
    };
    assert_eq!(info.class, ExitClass::PortInUse);
    assert!(info.spawned, "zebrad ran and panicked");
    assert_eq!(
        handle.status().phase,
        Phase::Failed {
            class: ExitClass::PortInUse
        }
    );
    within(handle.shutdown()).await.expect("shutdown");
}

#[test]
fn the_port_probe_sees_a_socket_that_holds_the_address() {
    let refusal = |role, addr| supervisor::refusal(&Listener { role, addr });
    let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let taken = holder.local_addr().expect("bound address");
    assert_eq!(
        refusal(PortRole::Rpc, taken),
        Some(supervisor::Refusal::InUse)
    );

    // A UDP socket on a port does not hold it for zebrad's TCP listeners, loopback or every
    // address, and holds it for Zakura's QUIC one. The port is one the probe finds free over TCP
    // before the UDP socket binds it: Windows counts TCP and UDP ports apart and excludes port
    // ranges per protocol, so a port it hands a UDP socket can be refused over TCP whatever
    // holds it, and one free over TCP can be refused over UDP. No other test here gets it.
    let lo = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let any = |port| SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    let tcp_free = |port| {
        refusal(PortRole::Rpc, lo(port)).is_none() && refusal(PortRole::P2p, any(port)).is_none()
    };
    let (port, _udp) = std::iter::repeat_with(|| free_ports(1)[0])
        .take(1_000)
        .find_map(|port| {
            if !tcp_free(port) {
                return None;
            }
            Some((port, std::net::UdpSocket::bind(lo(port)).ok()?))
        })
        .expect("a port free over TCP binds over UDP");
    assert_eq!(refusal(PortRole::Rpc, lo(port)), None, "only TCP counts");
    assert_eq!(refusal(PortRole::P2p, any(port)), None, "only TCP counts");
    assert_eq!(
        refusal(PortRole::Quic, lo(port)),
        Some(supervisor::Refusal::InUse),
        "QUIC listens over UDP"
    );

    // Port 0 always binds: nothing holds it.
    assert_eq!(refusal(PortRole::Rpc, lo(0)), None);
    drop(holder);
}

/// A start's preparation that hangs (here its pre-spawn step, as a program or data folder on a
/// share that stopped answering does) no longer holds the supervisor: its history and a stop
/// are answered meanwhile. The stop cancels the start, and the zebrad spawned once the step
/// returns is stopped at once (review wave R43).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_start_preparation_does_not_hold_the_supervisor() {
    let mut fx = fixture("ok");
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (released, rpc) = (Arc::clone(&release), fx.rpc);
    fx.config.before_spawn = Some(BeforeSpawn(Arc::new(move |_| {
        let until = std::time::Instant::now() + LIMIT;
        while !released.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        vec![rpc]
    })));
    let handle = fx.spawn();
    let start = tokio::spawn({
        let handle = handle.clone();
        async move { handle.start().await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Far within the step's hang.
    let soon = Duration::from_secs(2);
    let history = tokio::time::timeout(soon, handle.history_since(0)).await;
    history
        .expect("the history is answered while the start prepares")
        .expect("the supervisor runs");
    let stop = tokio::spawn({
        let handle = handle.clone();
        async move { handle.stop().await }
    });
    let started = tokio::time::timeout(soon, start)
        .await
        .expect("the stop cancels the start at once")
        .expect("the start task ends");
    assert!(
        matches!(started, Err(SupervisorError::Cancelled)),
        "{started:?}"
    );
    release.store(true, std::sync::atomic::Ordering::SeqCst);
    within(stop)
        .await
        .expect("the stop task ends")
        .expect("stopped");
    let status = wait_phase(&handle, |phase| *phase == Phase::Stopped).await;
    assert!(
        status.last_exit.as_ref().is_some_and(|exit| exit.requested),
        "{status:?}"
    );
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_another_program_holds_fails_the_start_before_zebrad_runs() {
    let mut fx = fixture("ok");
    let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let taken = holder.local_addr().expect("bound address");
    let (listeners, receiver) = tokio::sync::watch::channel(vec![Listener {
        role: PortRole::Rpc,
        addr: taken,
    }]);
    fx.config.before_spawn = Some(BeforeSpawn(Arc::new(move |_| receiver.borrow().clone())));
    let handle = fx.spawn();

    let err = within(handle.start()).await.expect_err("the port is taken");
    assert!(
        matches!(&err, SupervisorError::PortInUse(message) if message.contains(&taken.to_string())),
        "{err}"
    );
    let status = handle.status();
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::PortInUse
        }
    );
    assert_eq!(status.pid, None, "zebrad never ran");
    let exit = status.last_exit.expect("the failure is recorded");
    assert_eq!(exit.class, ExitClass::PortInUse);
    assert!(!exit.spawned, "the start was refused before the spawn");
    assert!(
        exit.detail.as_deref().unwrap_or_default().contains("RPC"),
        "{exit:?}"
    );
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        contains(&history, "not starting zebrad: the RPC port"),
        "{:#?}",
        messages(&history)
    );
    assert!(!contains(&history, "zebrad started"));

    // The ports are the step's at each spawn: with a port nobody holds the start goes
    // ahead. (The port just freed could already be another test's.)
    listeners.send_replace(vec![fx.rpc]);
    within(handle.start())
        .await
        .expect("start once the port is free");
    assert_eq!(handle.status().phase, Phase::Running);
    within(handle.shutdown()).await.expect("shutdown");
    drop(holder);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_cannot_be_started_never_ran() {
    let mut fx = fixture("ok");
    fx.config.command = ZebradCommand::new("/nonexistent/zebrad", "zebrad.toml");
    let handle = fx.spawn();
    let err = within(handle.start()).await.expect_err("no such program");
    assert!(matches!(err, SupervisorError::Spawn(_)), "{err}");
    let exit = handle.status().last_exit.expect("the failure is recorded");
    assert_eq!((exit.class, exit.spawned), (ExitClass::SpawnFailed, false));
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_of_support_halt_is_a_deterministic_failure() {
    let fx = fixture("eos-halt");
    let handle = fx.spawn();
    // The fake opens its RPC before it panics, so the start can resolve first.
    let _ = within(handle.start()).await;
    let status = wait_phase(&handle, |p| matches!(p, Phase::Failed { .. })).await;
    assert_eq!(
        status.phase,
        Phase::Failed {
            class: ExitClass::EosHalt
        }
    );
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.class, ExitClass::EosHalt, "{exit:?}");
    assert!(!exit.requested, "{exit:?}");
    assert!(
        exit.detail
            .as_deref()
            .unwrap_or_default()
            .contains("Zebra refuses to run"),
        "{exit:?}"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(handle.status().phase, status.phase, "must not restart");
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        contains(&history, "not restarting zebrad (EosHalt)"),
        "{:#?}",
        messages(&history)
    );
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_of_support_warning_keeps_zebrad_running() {
    let fx = fixture("eos-warn");
    let handle = fx.spawn();
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    within(handle.start()).await.expect("start");
    // The warning is detected as `EosWarn` from the heartbeat lines.
    let mut detector = Detector::new(LogDialect::ZEBRAD);
    loop {
        let line = within(sub.live.recv()).await.expect("live line");
        if let Some(LogEvent::EosWarn { message }) = detector.detect(&line) {
            assert!(
                message.starts_with("Your Zebra release is too old"),
                "{message}"
            );
            break;
        }
    }
    // A warning only: zebrad keeps running and nothing is classified.
    let status = handle.status();
    assert_eq!(status.phase, Phase::Running);
    assert_eq!(status.last_exit, None);
    within(handle.stop()).await.expect("stop");
    let exit = handle.status().last_exit.expect("exit recorded");
    assert_eq!(exit.class, ExitClass::Clean, "{exit:?}");
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_subscriber_gets_history_then_contiguous_live_lines() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    assert!(sub.history.len() > 5, "{:#?}", messages(&sub.history));
    let last = sub.history.last().unwrap().seq;
    let next = within(sub.live.recv()).await.expect("live line");
    assert_eq!(next.seq, last + 1);
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stderr_flood_does_not_block_and_history_is_bounded() {
    let mut fx = fixture("stderr-flood");
    fx.config.history_capacity = 500;
    let handle = fx.spawn();
    let mut counts = handle.watch_log_counts();
    let started = std::time::Instant::now();
    within(handle.start()).await.expect("start");
    // Wait until the flood has been drained: the heartbeat after it shows up.
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    loop {
        let line = within(sub.live.recv()).await;
        match line {
            Ok(line) if line.message.contains("estimated progress") => break,
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(err) => panic!("{err}"),
        }
    }
    assert!(started.elapsed() < Duration::from_secs(10));
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(history.len() <= 500, "{}", history.len());
    assert!(
        history
            .iter()
            .any(|l| l.stream == LogStream::Stderr && l.message.starts_with("flood line"))
    );
    // All 20 000 lines are counted, though the ring keeps 500.
    let flooded = wait_counts(&mut counts, "the flood", |c| c.stderr >= 20_000).await;
    assert_eq!(
        flooded,
        LogCounts {
            stderr: 20_000,
            ..LogCounts::new(1)
        }
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// The run's counts once `predicate` holds for them.
async fn wait_counts(
    counts: &mut tokio::sync::watch::Receiver<LogCounts>,
    what: &str,
    predicate: impl FnMut(&LogCounts) -> bool,
) -> LogCounts {
    *within_limit(LIMIT, what, counts.wait_for(predicate))
        .await
        .expect("the supervisor is alive")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_counts_follow_a_run() {
    // eos-warn: zebrad's end-of-support WARN on every 50 ms heartbeat, nothing on stderr.
    let fx = fixture("eos-warn");
    let handle = fx.spawn();
    let mut counts = handle.watch_log_counts();
    assert_eq!(
        *counts.borrow(),
        LogCounts::default(),
        "run 0, before the first"
    );
    within(handle.start()).await.expect("start");
    let first = wait_counts(&mut counts, "40 warnings", |c| c.warn >= 40).await;
    assert_eq!(
        (first.run, first.error, first.stderr),
        (1, 0, 0),
        "{first:?}"
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// A run that crashes and restarts: the next run counts from 0, and its total keeps the crashed
/// run's warnings, so the UI's badge does not lose them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_run_counts_from_0_and_keeps_the_crashed_runs_total() {
    let mut fx = fixture("crash");
    // Each run lives through the startup delay, then crashes. The first crash restarts zebrad
    // after 50 ms; the second gives up.
    fx.config.command.env.push((
        "FAKE_ZEBRAD_STARTUP_DELAY_MS".into(),
        "1500".to_string().into(),
    ));
    fx.config.restart.max_crashes = 2;
    let handle = fx.spawn();
    let counts = handle.watch_log_counts();
    // Run 1 crashes before its RPC opens, so the start learns of the exit.
    let _start = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    wait_phase(&handle, |p| *p == Phase::Starting).await;
    assert!(
        handle.note(LogLevel::Warn, "zeal::test", "a warning of run 1"),
        "queued"
    );

    let status = wait_phase(&handle, |p| matches!(p, Phase::Failed { .. })).await;
    assert_eq!(status.restarts, 1, "{status:?}");
    // Run 2's counts: its crash's stderr line, with run 1's WARN in their total.
    within(handle.shutdown()).await.expect("shutdown");
    assert_eq!(
        *counts.borrow(),
        LogCounts {
            stderr: 1,
            problems_total: 1,
            ..LogCounts::new(2)
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_utf8_is_replaced_not_fatal() {
    let fx = fixture("non-utf8");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    loop {
        if sub
            .history
            .iter()
            .chain(std::iter::empty())
            .any(|l| l.message.contains('\u{FFFD}'))
        {
            break;
        }
        let line = within(sub.live.recv()).await.expect("live line");
        if line.message.contains('\u{FFFD}') {
            break;
        }
    }
    assert_eq!(handle.status().phase, Phase::Running);
    within(handle.shutdown()).await.expect("shutdown");
}

/// Guards the parent-death signal's thread semantics: zebrad gets SIGTERM once the thread that
/// spawned it ends, so that thread must outlive the idle period. Only Linux has the signal. The
/// runtime's idle blocking threads end after 200 ms rather than tokio's 10 s, so a spawn moved
/// onto one of them would end zebrad well within the second this waits.
#[cfg(target_os = "linux")]
#[test]
fn stays_running_while_idle() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_keep_alive(Duration::from_millis(200))
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let fx = fixture("ok");
        let handle = fx.spawn();
        within(handle.start()).await.expect("start");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(handle.status().phase, Phase::Running);
        within(handle.shutdown()).await.expect("shutdown");
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_pidfile_blocks_start_unless_killed() {
    let fx = fixture("ok");
    // A zebrad "left behind": the fake started outside the supervisor.
    let mut orphan = Command::new(fake_zebrad())
        .args([
            "-c",
            &fx.config.command.config.display().to_string(),
            "start",
        ])
        .env("FAKE_ZEBRAD_MODE", "ok")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn orphan");
    let pidfile_path = fx.config.pidfile.clone().unwrap();
    let orphan_pid = orphan.id();
    pidfile::write(&pidfile_path, orphan_pid, &fake_zebrad()).expect("write pidfile");

    let handle = fx.spawn();
    let err = within(handle.start())
        .await
        .expect_err("stale process blocks start");
    assert!(
        matches!(err, SupervisorError::StaleProcess(ref s) if s.pid == orphan_pid),
        "{err}"
    );
    assert_eq!(
        handle.status().stale.as_ref().map(|s| s.pid),
        Some(orphan_pid)
    );

    // A real orphan is reaped by init once it dies; here the test process is its
    // parent, so reap it in the background or it would linger as a zombie that
    // `is_alive` still reports.
    let reaper = tokio::task::spawn_blocking(move || orphan.wait());
    within(handle.start_with(StartOptions {
        kill_stale: true,
        ..StartOptions::default()
    }))
    .await
    .expect("start after kill");
    assert_eq!(handle.status().phase, Phase::Running);
    assert_eq!(handle.status().stale, None);
    // The orphan either shut down gracefully on SIGTERM (exit 0) or was killed
    // before its handler was up; either way it is gone.
    let _status = within(reaper).await.unwrap().expect("orphan reaped");
    assert!(!pidfile::is_alive(orphan_pid));
    within(handle.shutdown()).await.expect("shutdown");
}

/// How long a stale zebrad that exited may still be shown.
const STALE_GONE_LIMIT: Duration = Duration::from_secs(10);

/// A zebrad left behind that the user ends outside Zeal, after a start
/// reported it, is no longer shown as running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_zebrad_that_exits_is_no_longer_reported() {
    let fx = fixture("ok");
    let mut orphan = Command::new(fake_zebrad())
        .args([
            "-c",
            &fx.config.command.config.display().to_string(),
            "start",
        ])
        .env("FAKE_ZEBRAD_MODE", "ok")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn orphan");
    let orphan_pid = orphan.id();
    pidfile::write(
        fx.config.pidfile.as_ref().unwrap(),
        orphan_pid,
        &fake_zebrad(),
    )
    .expect("write pidfile");

    let handle = fx.spawn();
    let err = within(handle.start())
        .await
        .expect_err("stale process blocks start");
    assert!(
        matches!(err, SupervisorError::StaleProcess(ref s) if s.pid == orphan_pid),
        "{err}"
    );
    assert_eq!(
        handle.status().stale.as_ref().map(|s| s.pid),
        Some(orphan_pid)
    );

    // Ended outside the launcher, which gets no command.
    orphan.kill().expect("kill orphan");
    orphan.wait().expect("reap orphan");
    let status = wait_status(
        &handle,
        STALE_GONE_LIMIT,
        "the exited stale zebrad to be forgotten",
        |s| s.stale.is_none(),
    )
    .await;
    assert_eq!(status.phase, Phase::Stopped, "nothing was started");
    assert_eq!(status.pid, None);
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        contains(&history, &format!("(pid {orphan_pid}) has exited")),
        "{:#?}",
        messages(&history)
    );
    within(handle.shutdown()).await.expect("shutdown");
}

/// After a reboot the pid in a pid file left behind can belong to init or a
/// system daemon, which this user can neither inspect nor stop: the node
/// still starts.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pid_file_naming_another_users_process_does_not_block_start() {
    use std::os::unix::fs::MetadataExt;
    let uid = |path: &str| std::fs::metadata(path).map(|meta| meta.uid());
    let ours = uid("/proc/self").expect("/proc/self exists on Linux");
    if ours == 0 || uid("/proc/1").is_ok_and(|owner| owner == ours) {
        eprintln!("skipped: init is not another user's process here");
        return;
    }
    let fx = fixture("ok");
    pidfile::write(fx.config.pidfile.as_ref().unwrap(), 1, &fake_zebrad()).expect("write pidfile");
    let handle = fx.spawn();
    within(handle.start())
        .await
        .expect("the node starts despite the pid file");
    assert_eq!(handle.status().stale, None);
    assert_ne!(handle.status().pid, Some(1));
    within(handle.shutdown()).await.expect("shutdown");
}

/// A process of the same user whose executable cannot be read (it made
/// itself undumpable, like `systemd --user`) is not a zebrad the launcher
/// started either: those are always readable. Reporting it would offer to
/// terminate it.
///
/// Here rather than in the library's unit tests: the resource reader's test
/// there reads its own process tree, and this unreadable child would be in it.
#[cfg(target_os = "linux")]
#[test]
fn an_unreadable_process_of_the_same_user_is_not_stale() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let ours = std::fs::metadata("/proc/self")
        .expect("/proc/self exists on Linux")
        .uid();
    if ours == 0 {
        eprintln!("skipped: root can read every process's executable");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("zebrad.pid");
    // A binary the user may run but not read makes its process undumpable,
    // so its /proc/<pid>/exe cannot be read.
    let sleep = dir.path().join("sleep");
    std::fs::copy("/bin/sleep", &sleep).expect("copy sleep");
    std::fs::set_permissions(&sleep, std::fs::Permissions::from_mode(0o111)).expect("chmod");
    // A test on another thread that forked while the copy was open for writing holds it open
    // in its child until that child's exec, and the exec of the copy is refused meanwhile
    // ("Text file busy"): tried again for up to 5 s. A link would not do: the binary must be
    // execute-only.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut live = loop {
        match (Command::new(&sleep).arg("30").stdin(Stdio::null()))
            .inherit_none()
            .spawn()
        {
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            spawned => break spawned.expect("an execute-only sleep spawns"),
        }
    };
    let pid = live.id();
    // Until the exec, the child still shows the test binary.
    let readable = || std::fs::read_link(format!("/proc/{pid}/exe")).is_ok();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while readable() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let found = (!readable()).then(|| {
        pidfile::write(&path, pid, std::path::Path::new("/opt/zebrad")).expect("write");
        pidfile::check(&path)
    });
    let still_alive = pidfile::is_alive(pid);
    live.kill().expect("kill");
    live.wait().expect("reap");
    let Some(found) = found else {
        eprintln!("skipped: this file system lets the user read the execute-only binary");
        return;
    };
    assert!(still_alive, "the process itself is alive");
    assert_eq!(found.expect("read"), None);
    assert!(!path.exists(), "the entry is removed");
}

/// R18: a stale zebrad that took more than 5 s to exit after `SIGTERM` failed the start
/// with `StaleProcess`, and the user had to click again. It now gets the node's stop grace
/// period, as a stop gives zebrad, and is then killed, and the start goes ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_actor_answers_commands_while_a_stale_zebrad_is_terminated() {
    let mut fx = fixture("ok");
    fx.config.stop_grace = Duration::from_secs(3);
    // A left-behind zebrad that ignores the termination request, so the
    // supervisor waits the whole grace period for it, then kills it (on Unix;
    // Windows terminates it outright).
    let mut orphan = Command::new(fake_zebrad())
        .args([
            "-c",
            &fx.config.command.config.display().to_string(),
            "start",
        ])
        .env("FAKE_ZEBRAD_MODE", "hang-on-signal")
        .env("FAKE_ZEBRAD_HEARTBEAT_MS", "60000")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn orphan");
    // Its signal handlers are installed before its first line. The rest of its output is
    // read too: a write to a closed pipe would end it before the start finds it. The line it
    // logs as it ignores the termination request tells the test the start is waiting for it.
    let mut stdout = BufReader::new(orphan.stdout.take().expect("piped stdout"));
    let mut stdout = tokio::task::spawn_blocking(move || {
        let mut first_line = String::new();
        stdout.read_line(&mut first_line).map(|_| stdout)
    })
    .await
    .expect("task")
    .expect("the orphan started");
    let (ignored_tx, ignored) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let (mut ignored_tx, mut line) = (Some(ignored_tx), String::new());
        while stdout.read_line(&mut line).is_ok_and(|read| read > 0) {
            if line.contains("shutdown requested, ignoring")
                && let Some(tx) = ignored_tx.take()
            {
                let _ = tx.send(());
            }
            line.clear();
        }
    });
    let orphan_pid = orphan.id();
    pidfile::write(
        fx.config.pidfile.as_ref().unwrap(),
        orphan_pid,
        &fake_zebrad(),
    )
    .expect("write pidfile");
    // The test process is the orphan's parent: reap it once it dies, or it would linger as a
    // zombie that `is_alive` still reports. On a thread of its own, killed if the test fails,
    // so a failure cannot leave the runtime waiting for it.
    let mut orphan = Reaped::new(orphan);

    let handle = fx.spawn();
    let starter = {
        let handle = handle.clone();
        tokio::spawn(async move {
            handle
                .start_with(StartOptions {
                    kill_stale: true,
                    ..StartOptions::default()
                })
                .await
        })
    };
    // On Unix the start has signalled the orphan once it logs that it ignores the request;
    // Windows terminates it outright, with no line.
    #[cfg(unix)]
    within(ignored)
        .await
        .expect("the orphan logs that it ignores the termination request");
    #[cfg(windows)]
    drop(ignored);
    // The actor is not blocked on the stale zebrad: on Unix it is still waiting for the
    // orphan (which ignores SIGTERM) and must answer well within the grace period; on Windows
    // the termination is immediate and the actor may be busy starting zebrad, which a cold
    // process spawn can make slow, after probing the RPC port the orphan held until the
    // system released it (up to 2 s).
    let answer_within = if cfg!(unix) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(10)
    };
    let history = timeout(answer_within, handle.history_since(0))
        .await
        .expect("the actor answers while the stale zebrad is waited for")
        .expect("supervisor is alive");
    // On Unix the orphan ignores SIGTERM, so the actor is still waiting for it here; on
    // Windows termination is immediate and the start has usually gone ahead by now.
    #[cfg(unix)]
    {
        assert!(
            !contains(&history, "zebrad started"),
            "{:#?}",
            messages(&history)
        );
        assert!(!starter.is_finished(), "the stale zebrad is still alive");
    }
    #[cfg(windows)]
    let _ = &history;

    // Killed after the grace period on Unix; on Windows not refused for the RPC port the
    // orphan held: the start waited for it to be released.
    let result = within(starter).await.expect("task");
    result.expect("the stale zebrad was terminated and the start went ahead");
    assert_eq!(handle.status().phase, Phase::Running);
    assert_eq!(handle.status().stale, None);
    orphan.join().expect("orphan reaped");
    assert!(!pidfile::is_alive(orphan_pid));
    within(handle.shutdown()).await.expect("shutdown");
}

/// A child reaped on a thread of its own, and killed when dropped before it ended.
struct Reaped {
    pid: u32,
    reaper: Option<std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>>>,
}

impl Reaped {
    fn new(mut child: std::process::Child) -> Self {
        let pid = child.id();
        let reaper = std::thread::spawn(move || child.wait());
        Reaped {
            pid,
            reaper: Some(reaper),
        }
    }

    /// Waits for the child, which has ended or is ending, to be reaped.
    fn join(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let reaper = self.reaper.take().expect("joined once");
        reaper.join().expect("the reaper thread does not panic")
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        // Still unreaped, so the pid is still the child's.
        if self
            .reaper
            .as_ref()
            .is_some_and(|reaper| !reaper.is_finished())
        {
            #[cfg(unix)]
            if let Ok(pid) = i32::try_from(self.pid) {
                let pid = nix::unistd::Pid::from_raw(pid);
                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
            }
            #[cfg(windows)]
            let _ = pidfile::terminate(self.pid);
        }
    }
}

/// On Windows a port a terminated stale zebrad listened on can still be refused for a moment
/// after it has ended, so a start that terminated one probes a port in use again for a while;
/// on Unix its sockets are closed by the time it is gone, so a port still in use is another
/// program's and fails the start at once. Here the test holds the RPC port for the stale zebrad
/// and releases it a while after the zebrad is gone, as Windows can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_terminated_a_stale_zebrad_waits_for_its_port_on_windows_only() {
    /// How long after the stale zebrad is gone the test releases the RPC port: about halfway
    /// through the supervisor's 2 s wait on Windows, and long after its one probe on Unix.
    const LATE_RELEASE: Duration = Duration::from_secs(1);

    let fx = fixture("ok");
    let holder = std::net::TcpListener::bind(fx.rpc.addr).expect("the RPC port was free");
    // The stale zebrad's config has no [rpc]: the test holds the port in its place.
    let orphan_config = fx.config.command.config.with_file_name("orphan.toml");
    std::fs::write(&orphan_config, "[network]\nnetwork = \"Regtest\"\n").expect("write config");
    let mut orphan = Command::new(fake_zebrad())
        .args(["-c", &orphan_config.display().to_string(), "start"])
        .env("FAKE_ZEBRAD_MODE", "ok")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .inherit_none()
        .spawn()
        .expect("spawn orphan");
    // By its first line it runs the binary the pid file names. The rest of its output is read
    // too: a write to a closed pipe would end it before the start finds it.
    let mut stdout = BufReader::new(orphan.stdout.take().expect("piped stdout"));
    let mut stdout = tokio::task::spawn_blocking(move || {
        let mut first_line = String::new();
        stdout.read_line(&mut first_line).map(|_| stdout)
    })
    .await
    .expect("task")
    .expect("the orphan started");
    std::thread::spawn(move || std::io::copy(&mut stdout, &mut std::io::sink()));
    let orphan_pid = orphan.id();
    pidfile::write(
        fx.config.pidfile.as_ref().unwrap(),
        orphan_pid,
        &fake_zebrad(),
    )
    .expect("write pidfile");

    // Releases the port LATE_RELEASE after the orphan is gone by the supervisor's own check.
    let release = tokio::task::spawn_blocking(move || {
        // A zombie counts as alive: it is reaped once it exits.
        #[cfg(unix)]
        orphan.wait().expect("reap orphan");
        let deadline = std::time::Instant::now() + LIMIT;
        while pidfile::is_alive(orphan_pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "the orphan was not terminated"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // On Windows it is gone only once its process object is signaled, which a wait on it
        // shows, and not as soon as its exit code is set.
        #[cfg(windows)]
        assert!(
            orphan.try_wait().expect("the orphan's state").is_some(),
            "the orphan was taken as gone before it ended"
        );
        std::thread::sleep(LATE_RELEASE);
        drop(holder);
    });

    let handle = fx.spawn();
    let result = within(handle.start_with(StartOptions {
        kill_stale: true,
        ..StartOptions::default()
    }))
    .await;
    if cfg!(windows) {
        result.expect("the start waited for the RPC port the stale zebrad held");
        assert_eq!(handle.status().phase, Phase::Running);
        within(handle.stop()).await.expect("stop");
    } else {
        let addr = fx.rpc.addr.to_string();
        assert!(
            matches!(&result, Err(SupervisorError::PortInUse(m)) if m.contains(&addr)),
            "{result:?}"
        );
        assert_eq!(handle.status().pid, None, "zebrad never ran");
    }
    let history = within(handle.history_since(0)).await.expect("history");
    let terminated =
        format!("terminated a zebrad left behind by an earlier run (pid {orphan_pid})");
    assert!(contains(&history, &terminated), "{:#?}", messages(&history));
    within(release)
        .await
        .expect("the port is released once the orphan is gone");
    within(handle.shutdown()).await.expect("shutdown");
}

/// A stop sent once `send_start` has returned is handled after the start, so it stops what the
/// start launched rather than finding nothing to stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_after_send_start_stops_what_it_launched() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    let answer = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    within(handle.stop()).await.expect("stop");
    // Whether zebrad's RPC answered before the stop reached it or not.
    let _ = within(answer).await;
    let status = handle.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pid, None);
    let exit = status.last_exit.expect("the launched zebrad exited");
    assert!(exit.requested, "{exit:?}");
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(contains(&history, "zebrad started (pid "));
    within(handle.shutdown()).await.expect("shutdown");
}

/// A start sent while a stop is under way waits for zebrad to exit. A stop sent after it, such
/// as a tray Stop all or the updater's stop, cancels it: zebrad stays stopped once that stop
/// has returned, instead of being launched again right after.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_cancels_a_start_waiting_for_an_earlier_stop() {
    // zebrad ignores the stop until the grace period ends, so the stop stays under way. Unix
    // only: a stop on Windows ends zebrad's job at once.
    let fx = fixture("hang-on-signal");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    let first_stop = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.stop().await })
    };
    wait_phase(&handle, |p| *p == Phase::Stopping).await;
    let answer = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    within(handle.stop()).await.expect("the later stop");
    within(first_stop)
        .await
        .expect("task")
        .expect("the first stop");
    let started = within(answer).await;
    assert!(
        matches!(started, Err(SupervisorError::Cancelled)),
        "the start was not cancelled: {started:?}"
    );
    let status = handle.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pid, None);
    let history = within(handle.history_since(0)).await.expect("history");
    let launches = history
        .iter()
        .filter(|l| l.stream == LogStream::Launcher && l.message.starts_with("zebrad started"))
        .count();
    assert_eq!(launches, 1, "{:#?}", messages(&history));
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_stops_zebrad_and_closes_the_actor() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    let pid = handle.status().pid.unwrap();
    within(handle.shutdown()).await.expect("shutdown");
    assert_eq!(handle.status().phase, Phase::Stopped);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !pidfile::is_alive(pid) || cfg!(windows),
        "zebrad should be gone"
    );
    assert!(matches!(
        within(handle.start()).await,
        Err(SupervisorError::Closed)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_startup_and_restart() {
    let mut fx = fixture("ok");
    fx.config
        .command
        .env
        .push(("FAKE_ZEBRAD_STARTUP_DELAY_MS".into(), "1500".into()));
    let handle = fx.spawn();
    let starter = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.start().await })
    };
    wait_phase(&handle, |p| matches!(p, Phase::Starting | Phase::Running)).await;
    within(handle.stop()).await.expect("stop");
    assert_eq!(handle.status().phase, Phase::Stopped);
    // The stop cancels a start still waiting for the RPC.
    let start_result = within(starter).await.expect("task");
    assert!(
        matches!(start_result, Err(SupervisorError::Cancelled) | Ok(())),
        "{start_result:?}"
    );

    within(handle.restart(StartOptions::default()))
        .await
        .expect("restart");
    assert_eq!(handle.status().phase, Phase::Running);
    within(handle.shutdown()).await.expect("shutdown");
}

/// zebrad handles `SIGTERM` only once its runtime runs, just after
/// `Starting zebrad`: a Stop clicked while it is still starting kills it with
/// the signal's default action. That is the stop the user asked for, not a
/// crash.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_before_zebrad_handles_signals_is_not_a_crash() {
    let mut fx = fixture("ok");
    fx.config
        .command
        .env
        .push(("FAKE_ZEBRAD_PRE_HANDLER_DELAY_MS".into(), "5000".into()));
    let handle = fx.spawn();
    let answer = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    wait_phase(&handle, |p| *p == Phase::Starting).await;
    within(handle.stop()).await.expect("stop");
    let _ = within(answer).await;
    let status = handle.status();
    assert_eq!(status.phase, Phase::Stopped);
    let exit = status.last_exit.expect("the run ended");
    assert!(exit.requested, "{exit:?}");
    assert_eq!(exit.class, ExitClass::Clean, "{exit:?}");
    assert_ne!(exit.detail.as_deref(), Some("killed by signal 15"));
    within(handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launcher_notes_join_the_log_stream_with_their_fields() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    let mut sub = within(handle.subscribe()).await.expect("subscribe");

    // A note from a caller, such as the launcher's tracing layer. It never waits.
    let before = SystemTime::now();
    assert!(handle.note(
        LogLevel::Warn,
        "zeal::updater",
        "update check failed err=offline"
    ));
    let after = SystemTime::now();
    let line = within(sub.live.recv()).await.expect("live line");
    assert_eq!(line.seq, 0);
    assert_eq!(line.stream, LogStream::Launcher);
    assert_eq!(line.level, Some(LogLevel::Warn));
    assert_eq!(line.target.as_deref(), Some("zeal::updater"));
    assert_eq!(line.message, "update check failed err=offline");
    assert_eq!(line.spans, None);
    assert!(!line.is_gap_marker());
    // Timestamped by the launcher's clock in zebrad's format, so the lines sort together.
    let timestamp = line.timestamp.clone().expect("a timestamp");
    assert!(
        clock::rfc3339(before) <= timestamp && timestamp <= clock::rfc3339(after),
        "{timestamp}"
    );

    // A note with its own time keeps it.
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_793_210_144);
    assert!(handle.note_at(Note {
        at,
        level: LogLevel::Error,
        target: "zeal::apply".into(),
        message: "zebrad refused the new configuration".into(),
    }));
    let line = within(sub.live.recv()).await.expect("live line");
    assert_eq!(line.seq, 1);
    assert_eq!(
        line.timestamp.as_deref(),
        Some("2026-10-28T17:55:44.000000Z")
    );
    assert_eq!(line.level, Some(LogLevel::Error));
    assert_eq!(line.target.as_deref(), Some("zeal::apply"));

    // The actor's own notes carry the same fields.
    within(handle.start()).await.expect("start");
    let history = within(handle.history_since(0)).await.expect("history");
    assert_eq!(
        history[0].message, "update check failed err=offline",
        "notes are retained like any line"
    );
    let started = history
        .iter()
        .find(|l| l.message.starts_with("zebrad started"))
        .expect("start note");
    assert_eq!(started.stream, LogStream::Launcher);
    assert_eq!(started.level, Some(LogLevel::Info));
    assert_eq!(started.target.as_deref(), Some("launcher_core::supervisor"));
    assert!(
        started
            .timestamp
            .as_deref()
            .is_some_and(|t| t.ends_with('Z'))
    );

    within(handle.shutdown()).await.expect("shutdown");
    // On disk the line is in zebrad's format, behind the launcher marker.
    let log = std::fs::read_to_string(fx.config.log_file.as_ref().unwrap().path.clone())
        .unwrap_or_default();
    assert!(
        log.contains(
            "[launcher] 2026-10-28T17:55:44.000000Z ERROR zeal::apply: zebrad refused the new configuration"
        ),
        "log file: {log:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_multi_line_note_continues_like_a_multi_line_zebrad_message() {
    let fx = fixture("ok");
    let handle = fx.spawn();
    let mut sub = within(handle.subscribe()).await.expect("subscribe");

    // A field whose Display spans lines, such as a TOML parse error; the
    // trailing line ending goes, as it does for zebrad's lines.
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_793_210_144);
    assert!(handle.note_at(Note {
        at,
        level: LogLevel::Error,
        target: "zeal::config".into(),
        message: "a\nb\n".into(),
    }));
    let first = within(sub.live.recv()).await.expect("live line");
    assert_eq!(first.seq, 0);
    assert_eq!(first.stream, LogStream::Launcher);
    assert_eq!(
        first.timestamp.as_deref(),
        Some("2026-10-28T17:55:44.000000Z")
    );
    assert_eq!(first.level, Some(LogLevel::Error));
    assert_eq!(first.target.as_deref(), Some("zeal::config"));
    assert_eq!(first.message, "a");
    // The continuation line: the same stream, no timestamp, level or target.
    let second = within(sub.live.recv()).await.expect("live line");
    assert_eq!(second.seq, 1);
    assert_eq!(second.stream, LogStream::Launcher);
    assert_eq!(second.timestamp, None);
    assert_eq!(second.level, None);
    assert_eq!(second.target, None);
    assert_eq!(second.message, "b");

    within(handle.shutdown()).await.expect("shutdown");
    // On disk each line is behind the launcher marker. The writer thread may
    // still be draining, so poll.
    let path = fx.config.log_file.as_ref().unwrap().path.clone();
    let expected = "[launcher] 2026-10-28T17:55:44.000000Z ERROR zeal::config: a\n[launcher] b\n";
    let deadline = std::time::Instant::now() + LIMIT;
    loop {
        let log = std::fs::read_to_string(&path).unwrap_or_default();
        if log.contains(expected) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "log file: {log:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_is_not_starved_during_a_stderr_flood() {
    let fx = fixture("stderr-flood");
    let handle = fx.spawn();
    within(handle.start()).await.expect("start");
    within(handle.stop()).await.expect("stop");
    assert_eq!(handle.status().phase, Phase::Stopped);
    within(handle.shutdown()).await.expect("shutdown");
}

/// Sweep-4 V12: every node spawns from the registry's one spawner, and a node whose program
/// sits on a network share that stopped answering blocks it in `open()` for minutes. A FIFO
/// plays that program: opening it to read waits for a writer. Another node's start on the same
/// spawner waited behind it with no limit, and its actor answered no Stop or logs meanwhile.
///
/// Linux only: there the spawner opens the program before it runs it, and that open waits on
/// the FIFO. Elsewhere exec refuses a FIFO at once (macOS's posix_spawn too), so the spawn
/// would fail instead of hang. The dispatch is the same on every platform, but nothing tests a
/// spawn that hangs on a Mac (in posix_spawn) or on Windows (in CreateProcessW on a dead SMB
/// share): CI there only lints the dispatch and runs it with spawns that return.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_does_not_open_holds_up_no_other_nodes_start() {
    use launcher_core::process::Spawner;

    /// Gives the blocked `open()` its writer, so the spawner thread goes on even if the test
    /// fails.
    struct Writer(PathBuf);
    impl Drop for Writer {
        fn drop(&mut self) {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(&self.0);
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let hung_program = dir.path().join("zebrad");
    nix::unistd::mkfifo(&hung_program, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
    let writer = Writer(hung_program.clone());
    let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("a spawner");

    let mut hung = Box::pin(spawner.spawn(ZebradCommand::new(
        hung_program,
        dir.path().join("zebrad.toml"),
    )));
    assert!(
        timeout(Duration::from_millis(300), &mut hung)
            .await
            .is_err(),
        "the spawner is blocked opening the hung node's program"
    );

    let mut fx = fixture("ok");
    fx.config.spawner = Some(spawner.clone());
    let handle = fx.spawn();
    let limit = Duration::from_secs(10);
    within_limit(limit, "the other node's start", handle.start())
        .await
        .expect("start");
    assert_eq!(handle.status().phase, Phase::Running);
    within_limit(limit, "the other node's stop", handle.stop())
        .await
        .expect("stop");
    assert_eq!(handle.status().phase, Phase::Stopped);

    drop(writer);
    let spawned = within(hung).await;
    assert!(spawned.is_err(), "a FIFO does not run");
    within(handle.shutdown()).await.expect("shutdown");
}
