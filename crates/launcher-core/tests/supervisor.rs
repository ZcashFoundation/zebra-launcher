//! Supervisor behaviour against the `fake-zebrad` binary.
//!
//! Every await is bounded by [`within`], so a hang fails fast instead of
//! stalling the test run.

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use launcher_core::{
    clock,
    logfile::RotatingLogConfig,
    logs::Detector,
    pidfile,
    process::Spawner,
    supervisor::{
        self, Listener, Note, StartOptions, SupervisorConfig, SupervisorError, SupervisorHandle,
    },
};
use launcher_types::{ExitClass, LogCounts, LogEvent, LogLevel, LogStream, Phase, PortRole};
use tokio::{runtime::Handle, time::timeout};

#[path = "support/helpers.rs"]
mod support;
use support::{
    LIMIT, contains, fake_zebrad, fake_zebrad_command, fast_supervisor_config, messages,
    wait_status, within, within_limit,
};

struct Fixture {
    _dir: tempfile::TempDir,
    config: SupervisorConfig,
}

/// fake-zebrad in `mode` on a Regtest config in a temporary directory, with a
/// pid file and a log file next to it.
fn fixture(mode: &str) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("zebrad.toml");
    std::fs::write(&config_path, "[network]\nnetwork = \"Regtest\"\n").expect("write config");
    let mut config = fast_supervisor_config(fake_zebrad_command(mode, &config_path));
    config.pidfile = Some(dir.path().join("zebrad.pid"));
    config.log_file = Some(RotatingLogConfig::new(dir.path().join("zebrad.log")));
    Fixture { _dir: dir, config }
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    assert!(sub.history.is_empty());
    // SIGTERM is graceful; without the stdin mode Windows terminates.
    assert_eq!(handle.status().stop_is_graceful, cfg!(unix));

    within(handle.start()).await.expect("start");
    assert_eq!(handle.status().phase, Phase::Running);
    // `start` resolves when zebrad accepts its config; the listeners open a little later.
    let status = within(handle.wait_until(|s| s.rpc_addr.is_some() && s.metrics_addr.is_some()))
        .await
        .expect("listeners open");
    assert!(status.pid.is_some());
    assert_eq!(status.rpc_addr, Some("127.0.0.1:8232".parse().unwrap()));
    assert_eq!(status.metrics_addr, Some("127.0.0.1:9999".parse().unwrap()));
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

    within(handle.stop()).await.expect("stop");
    let status = handle.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pid, None);
    let exit = status.last_exit.expect("exit recorded");
    if cfg!(unix) {
        assert_eq!(exit.code, Some(0), "{exit:?}");
        assert_eq!(exit.detail, None, "{exit:?}");
    } else {
        // Without the stdin-close mode a stop on Windows terminates the job, so
        // zebrad never exits on its own: the launcher records the kill.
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
    // Graceful on Unix (SIGTERM); a job termination, so forced, on Windows without stdin-close.
    assert_eq!(report.forced, !status.stop_is_graceful, "{report:?}");
    assert!(report.exited_at >= report.requested_at, "{report:?}");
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

    within(handle.shutdown()).await.expect("shutdown");
    // Read once, without waiting: the shutdown is answered once the last
    // line, the exit note, is on disk.
    let log = std::fs::read_to_string(fx.config.log_file.as_ref().unwrap().path.clone())
        .unwrap_or_default();
    assert!(log.contains("Starting zebrad"), "log file: {log:?}");
    assert!(log.contains("zebrad exited"), "log file: {log:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_names_each_run_until_it_is_finalized() {
    let fx = fixture("ok");
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
async fn stdin_close_mode_stops_gracefully_on_every_platform() {
    let mut fx = fixture("ok");
    fx.config.command.shutdown_on_stdin_close = true;
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    assert!(handle.status().stop_is_graceful);
    within(handle.start()).await.expect("start");
    within(handle.stop()).await.expect("stop");
    let status = handle.status();
    assert!(
        status.stop_is_graceful,
        "fixed for the supervisor's lifetime"
    );
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(0), "{exit:?}");
    let history = within(handle.history_since(0)).await.expect("history");
    assert!(
        contains(&history, "stdin closed, starting shutdown"),
        "{:#?}",
        messages(&history)
    );
    assert!(contains(&history, "stop requested (stdin closed)"));
    within(handle.shutdown()).await.expect("shutdown");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    within(handle.start()).await.expect("start");
    let started = std::time::Instant::now();
    within(handle.stop()).await.expect("stop");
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
    // On Windows (without the stdin-close mode) the stop itself terminates the job, so
    // there is no grace period to run out.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_during_a_graceful_stop_is_not_clean() {
    let mut fx = fixture("crash-on-stop");
    // The graceful path on every platform, so the stop is never forced.
    fx.config.command.shutdown_on_stdin_close = true;
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
/// sits in its exit drain with the phase still `Running`.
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
    start_a_crashing_fake(handle).await;
    loop {
        let line = within(sub.live.recv()).await.expect("live line");
        if line.message.contains("simulated crash") {
            break;
        }
    }
    // The exit event follows the last line within microseconds; the actor
    // processes child events before commands.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        handle.status().phase,
        Phase::Running,
        "the exit is not classified while the pipes are open"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_after_the_exit_does_not_signal_or_relabel_the_crash() {
    let fx = draining_crash_fixture(Duration::from_secs(4));
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let fx = fixture("ok");
    let config_path = fx._dir.path().join("zebrad.toml");
    std::fs::write(
        &config_path,
        format!("[network]\nnetwork = \"Regtest\"\n[rpc]\nlightwalletd_listen_addr = \"{addr}\"\n"),
    )
    .expect("write config");
    fx
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_taken_light_wallet_port_fails_without_restarting() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let fx = light_fixture(taken.local_addr().expect("addr"));
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    // The endpoint opens after `Starting zebrad`, so the start itself may succeed.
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

/// Starts a fake in `crash` mode. It exits right after it reports `Starting
/// zebrad`, and that line and the exit reach the actor from different tasks,
/// so `start` either succeeds or learns of the exit; the crash is handled the
/// same way afterwards, which is what these tests check.
async fn start_a_crashing_fake(handle: &SupervisorHandle) {
    match within(handle.start()).await {
        Ok(()) | Err(SupervisorError::ExitedDuringStart(_)) => {}
        Err(err) => panic!("start: {err}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crashes_restart_with_backoff_then_give_up() {
    let fx = fixture("crash");
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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

/// Waits past every restart `fast_supervisor_config` would schedule, then
/// checks that the one run of `handle` ended with exit code 0 that nobody in
/// the launcher asked for, and left the node stopped.
async fn assert_stopped_by_itself(handle: &SupervisorHandle) {
    wait_status(handle, LIMIT, "the exit", |s| s.last_exit.is_some()).await;
    // The backoffs are 50 to 200 ms and the third crash gives up: a restart
    // would show by now.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let status = handle.status();
    let history = within(handle.history_since(0)).await.expect("history");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
/// A hub that never answers holds the exit for at most 2 s.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_that_never_acks_holds_the_exit_for_at_most_two_seconds() {
    let mut fx = fixture("ok");
    fx.config
        .command
        .env
        .push(("FAKE_ZEBRAD_EXIT_AFTER_MS".into(), "300".into()));
    let (finals, mut requests) = launcher_core::resources::FinalReadings::channel();
    fx.config.final_readings = Some(finals);
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    within(handle.start()).await.expect("start");
    let pid = handle.status().pid.expect("zebrad runs");
    let run = handle
        .watch_probe()
        .borrow()
        .as_ref()
        .expect("the run's probe")
        .run;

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
    let held = asked.elapsed();
    assert!(
        held >= Duration::from_millis(1800) && held < Duration::from_millis(3500),
        "held {held:?}"
    );
    assert_eq!(proc_state(pid), None, "reaped");
    let exit = status.last_exit.expect("exit recorded");
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert_eq!(exit.class, ExitClass::Clean);
    assert!(
        request.ack.is_closed(),
        "the supervisor stopped waiting for the answer"
    );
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
        // The graceful path, and a grace period that ends inside the 2 s hold.
        fx.config.command.shutdown_on_stdin_close = true;
        fx.config.stop_grace = Duration::from_secs(1);
        let (finals, mut requests) = launcher_core::resources::FinalReadings::channel();
        fx.config.final_readings = Some(finals);
        let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
            took >= Duration::from_millis(1800),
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    // The fake prints `Starting zebrad` before it panics, so the start resolves first.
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let err = within(handle.start())
        .await
        .expect_err("start fails before Starting zebrad");
    let SupervisorError::ExitedDuringStart(info) = err else {
        panic!("unexpected error: {err}");
    };
    assert_eq!(info.class, ExitClass::PortInUse);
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
    let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let taken = holder.local_addr().expect("bound address");
    assert!(supervisor::addr_in_use(taken));
    // A UDP socket on a port does not hold it for zebrad's TCP listeners.
    let bound = std::net::UdpSocket::bind("127.0.0.1:0").expect("a UDP socket");
    let udp = bound.local_addr().expect("bound address");
    assert!(!supervisor::addr_in_use(udp), "only TCP counts");
    // Port 0 always binds: nothing holds it.
    assert!(!supervisor::addr_in_use(
        "127.0.0.1:0".parse().expect("an address")
    ));
    drop(holder);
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
    fx.config.listeners = receiver;
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");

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

    // The ports follow the watch: with a port nobody holds the start goes
    // ahead. (Port 0 always binds; the port just freed could already be
    // another test's.)
    listeners.send_replace(vec![Listener {
        role: PortRole::Metrics,
        addr: "127.0.0.1:0".parse().expect("an address"),
    }]);
    within(handle.start())
        .await
        .expect("start once the port is free");
    assert_eq!(handle.status().phase, Phase::Running);
    within(handle.shutdown()).await.expect("shutdown");
    drop(holder);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_of_support_halt_is_a_deterministic_failure() {
    let fx = fixture("eos-halt");
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    // The fake prints `Starting zebrad` before it panics, so the start can resolve first.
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let mut sub = within(handle.subscribe()).await.expect("subscribe");
    within(handle.start()).await.expect("start");
    // The warning is detected as `EosWarn` from the heartbeat lines.
    let mut detector = Detector::new();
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let mut fx = fixture("eos-warn");
    fx.config.log_counts_every = Duration::from_millis(100);
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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

    // A new run counts from 0 again, under its own id.
    within(handle.restart()).await.expect("restart");
    let second = wait_counts(&mut counts, "run 2's counts", |c| c.run == 2).await;
    assert!(second.warn < first.warn, "{second:?} after {first:?}");
    // The total of every run's warnings and errors carries on.
    assert!(
        second.problems_total >= first.problems_total.saturating_add(second.warn),
        "{second:?} after {first:?}"
    );
    wait_counts(&mut counts, "run 2's warnings", |c| {
        c.run == 2 && c.warn > 0
    })
    .await;
    within(handle.shutdown()).await.expect("shutdown");

    // stderr-flood: 20 000 lines on stderr, twice what the ring keeps, and all of them counted.
    let mut fx = fixture("stderr-flood");
    fx.config.log_counts_every = Duration::from_millis(100);
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let mut counts = handle.watch_log_counts();
    within(handle.start()).await.expect("start");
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

/// A count that moves goes out at once when the last publish is 5 s old, and otherwise once it
/// is, with whatever moved meanwhile.
#[tokio::test(start_paused = true)]
async fn log_counts_are_published_at_most_every_five_seconds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = SupervisorConfig::new(fake_zebrad_command("ok", &dir.path().join("zebrad.toml")));
    assert_eq!(supervisor::LOG_COUNTS_EVERY, Duration::from_secs(5));
    assert_eq!(config.log_counts_every, supervisor::LOG_COUNTS_EVERY);
    // Never started: the launcher's notes are the lines counted, under run 0.
    let handle = supervisor::spawn(config).expect("spawn supervisor");
    let mut counts = handle.watch_log_counts();
    let note = |level| assert!(handle.note(level, "zeal::test", "a line"), "queued");
    let start = tokio::time::Instant::now();

    note(LogLevel::Warn);
    within(counts.changed()).await.expect("published");
    assert_eq!(
        start.elapsed(),
        Duration::ZERO,
        "the first goes out at once"
    );
    assert_eq!(
        *counts.borrow_and_update(),
        LogCounts {
            warn: 1,
            problems_total: 1,
            ..LogCounts::new(0)
        }
    );

    // What moves within the next 5 s waits for them; an INFO line moves nothing.
    tokio::time::sleep(Duration::from_secs(1)).await;
    note(LogLevel::Error);
    note(LogLevel::Info);
    tokio::time::sleep(Duration::from_secs(2)).await;
    note(LogLevel::Warn);
    tokio::time::sleep(Duration::from_millis(1_999)).await;
    assert!(!counts.has_changed().expect("open"), "nothing before 5 s");
    within(counts.changed()).await.expect("published");
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert_eq!(
        *counts.borrow_and_update(),
        LogCounts {
            warn: 2,
            error: 1,
            problems_total: 3,
            ..LogCounts::new(0)
        }
    );

    // Quiet for longer than 5 s, the next count goes out at once again.
    tokio::time::sleep(Duration::from_secs(10)).await;
    note(LogLevel::Error);
    within(counts.changed()).await.expect("published");
    assert_eq!(start.elapsed(), Duration::from_secs(15));
    assert_eq!(counts.borrow_and_update().error, 2);

    // Lines that count nothing publish nothing.
    note(LogLevel::Info);
    tokio::time::sleep(supervisor::LOG_COUNTS_EVERY * 2).await;
    assert!(!counts.has_changed().expect("open"), "nothing moved");
    within(handle.shutdown()).await.expect("shutdown");
}

/// A run that crashes and restarts before its counts' deadline goes out with its last counts as
/// the next run starts, and they stay out until the next run's turn: the lines it logged since
/// its last publish are not lost to the next run's 0s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crashed_runs_last_counts_go_out_before_its_restart_counts_from_0() {
    let mut fx = fixture("crash");
    // Each run lives through the startup delay, then crashes. The first crash restarts zebrad
    // after 50 ms; the second gives up.
    fx.config.command.env.push((
        "FAKE_ZEBRAD_STARTUP_DELAY_MS".into(),
        "1500".to_string().into(),
    ));
    fx.config.restart.max_crashes = 2;
    // Longer than the test: once run 1's 0s are out, nothing goes out on the deadline.
    fx.config.log_counts_every = Duration::from_secs(600);
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let mut counts = handle.watch_log_counts();
    within(handle.start()).await.expect("start");
    assert_eq!(
        *counts.borrow_and_update(),
        LogCounts::new(1),
        "run 1's 0s go out as it starts, so what it counts next waits"
    );
    assert!(
        handle.note(LogLevel::Warn, "zeal::test", "a warning inside the window"),
        "queued"
    );

    let status = wait_phase(&handle, |p| matches!(p, Phase::Failed { .. })).await;
    assert_eq!(status.restarts, 1, "{status:?}");
    // Run 1 went out as run 2 started, with the WARN and the crash's stderr line, and stays
    // out: run 2's counts wait for its turn.
    assert_eq!(
        *counts.borrow_and_update(),
        LogCounts {
            warn: 1,
            stderr: 1,
            problems_total: 1,
            ..LogCounts::new(1)
        }
    );

    // Run 2's counts go out as the supervisor shuts down, with run 1's WARN in their total.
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stays_running_while_idle() {
    // Guards the Linux parent-death-signal thread semantics: the spawning
    // thread must outlive the idle period, or zebrad would receive SIGTERM.
    let fx = fixture("ok");
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    within(handle.start()).await.expect("start");
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(handle.status().phase, Phase::Running);
    within(handle.shutdown()).await.expect("shutdown");
}

/// Supervisors given one [`Spawner`] spawn their zebrads from its one thread, the thread
/// every node's parent-death signal follows on Linux: it counts both. A supervisor given
/// none starts a thread of its own, so the shared one does not count its zebrad.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_supervisors_share_one_spawner() {
    let spawner = Spawner::new(Handle::current()).expect("the spawner thread starts");
    let mut fixtures = [fixture("ok"), fixture("ok")];
    for fx in &mut fixtures {
        fx.config.spawner = Some(spawner.clone());
    }
    let handles = fixtures
        .iter()
        .map(|fx| supervisor::spawn(fx.config.clone()).expect("spawn supervisor"))
        .collect::<Vec<_>>();
    for handle in &handles {
        within(handle.start()).await.expect("start");
    }
    assert_eq!(
        spawner.spawned(),
        2,
        "both zebrads came from the one thread"
    );
    assert_ne!(handles[0].status().pid, handles[1].status().pid);

    let own = fixture("ok");
    let alone = supervisor::spawn(own.config.clone()).expect("spawn supervisor");
    within(alone.start()).await.expect("start");
    assert_eq!(
        spawner.spawned(),
        2,
        "a supervisor given none spawns on its own"
    );

    // The thread outlives the first supervisor and spawns the second's next run.
    within(handles[0].shutdown()).await.expect("shutdown");
    within(handles[1].restart()).await.expect("restart");
    assert_eq!(spawner.spawned(), 3);
    within(handles[1].shutdown()).await.expect("shutdown");
    within(alone.shutdown()).await.expect("shutdown");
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
        .spawn()
        .expect("spawn orphan");
    let pidfile_path = fx.config.pidfile.clone().unwrap();
    let orphan_pid = orphan.id();
    pidfile::write(&pidfile_path, orphan_pid, &fake_zebrad()).expect("write pidfile");

    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    within(handle.start_with(StartOptions { kill_stale: true }))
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
        .spawn()
        .expect("spawn orphan");
    let orphan_pid = orphan.id();
    pidfile::write(
        fx.config.pidfile.as_ref().unwrap(),
        orphan_pid,
        &fake_zebrad(),
    )
    .expect("write pidfile");

    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let mut live = Command::new(&sleep)
        .arg("30")
        .stdin(Stdio::null())
        .spawn()
        .expect("an execute-only sleep spawns");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_actor_answers_commands_while_a_stale_zebrad_is_terminated() {
    let fx = fixture("ok");
    // A left-behind zebrad that ignores the termination request, so the
    // supervisor waits the whole stale-kill period for it (on Unix; Windows
    // terminates it outright).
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
        .spawn()
        .expect("spawn orphan");
    // Its signal handlers are installed before its first line. The rest of its output is
    // read too: a write to a closed pipe would end it before the start finds it.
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

    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let starter = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.start_with(StartOptions { kill_stale: true }).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The actor is not blocked on the stale zebrad: on Unix it is still waiting for the
    // orphan (which ignores SIGTERM) and must answer well within STALE_KILL_WAIT; on Windows
    // the termination is immediate and the actor may be busy starting zebrad, which a cold
    // process spawn can make slow.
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

    let result = within(starter).await.expect("task");
    if cfg!(unix) {
        assert!(
            matches!(result, Err(SupervisorError::StaleProcess(ref s)) if s.pid == orphan_pid),
            "{result:?}"
        );
        assert_eq!(
            handle.status().stale.as_ref().map(|s| s.pid),
            Some(orphan_pid)
        );
    } else {
        result.expect("the stale zebrad was terminated");
    }
    // It exits after the wait gave up on it: no longer shown as running.
    orphan.kill().expect("kill orphan");
    orphan.wait().expect("reap orphan");
    wait_status(
        &handle,
        STALE_GONE_LIMIT,
        "the exited stale zebrad to be forgotten",
        |s| s.stale.is_none(),
    )
    .await;
    within(handle.shutdown()).await.expect("shutdown");
}

/// A stop sent once `send_start` has returned is handled after the start, so it stops what the
/// start launched rather than finding nothing to stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_after_send_start_stops_what_it_launched() {
    let fx = fixture("ok");
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let answer = within(handle.send_start(StartOptions::default()))
        .await
        .expect("the start is sent");
    within(handle.stop()).await.expect("stop");
    // Whether zebrad logged `Starting zebrad` before the stop reached it or not.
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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_cancels_a_start_waiting_for_an_earlier_stop() {
    // zebrad ignores the stop until the grace period ends, so the stop stays under way. The
    // stdin-close mode makes the stop a request zebrad can ignore on every platform: without it,
    // a stop on Windows ends zebrad's job at once.
    let mut fx = fixture("hang-on-signal");
    fx.config.command.shutdown_on_stdin_close = true;
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
    let starter = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.start().await })
    };
    wait_phase(&handle, |p| matches!(p, Phase::Starting | Phase::Running)).await;
    within(handle.stop()).await.expect("stop");
    assert_eq!(handle.status().phase, Phase::Stopped);
    let start_result = within(starter).await.expect("task");
    assert!(
        matches!(
            start_result,
            Err(SupervisorError::ExitedDuringStart(_)) | Ok(())
        ),
        "{start_result:?}"
    );

    within(handle.restart()).await.expect("restart");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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
    let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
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

/// Linux: what the exit waiter logs goes in the span of the node it is about.
#[cfg(target_os = "linux")]
mod exit_waiter_span {
    use launcher_core::{log_span::LogSpan, nodes::NodeSpec, resources::FinalReadings, supervisor};
    use launcher_types::Network;
    use tokio::sync::{mpsc, watch};
    use tracing::{
        Event, Subscriber,
        field::{Field, Visit},
        span,
    };
    use tracing_subscriber::{
        Layer,
        layer::{Context, SubscriberExt},
        registry::LookupSpan,
    };

    use super::{fixture, within};

    /// An event: its message, and the `node` field of the innermost span in its scope that has
    /// one.
    #[derive(Debug)]
    struct Seen {
        message: String,
        node: Option<String>,
    }

    /// Sends each event with its node, found the way the app's log routing
    /// (`src-tauri/src/logging.rs`) finds the node a line is about.
    struct NodeOfEvents(mpsc::UnboundedSender<Seen>);

    /// A span's `node` field.
    struct NodeField(String);

    /// The `node` and `message` fields of a span or an event.
    #[derive(Default)]
    struct Fields {
        node: Option<String>,
        message: Option<String>,
    }

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            match field.name() {
                "node" => self.node = Some(format!("{value:?}")),
                "message" => self.message = Some(format!("{value:?}")),
                _ => {}
            }
        }
    }

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for NodeOfEvents {
        fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
            let mut fields = Fields::default();
            attrs.record(&mut fields);
            if let (Some(node), Some(span)) = (fields.node, ctx.span(id)) {
                span.extensions_mut().insert(NodeField(node));
            }
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            let node = ctx.event_scope(event).and_then(|mut scope| {
                scope.find_map(|span| span.extensions().get::<NodeField>().map(|n| n.0.clone()))
            });
            let _ = self.0.send(Seen {
                message: fields.message.unwrap_or_default(),
                node,
            });
        }
    }

    /// The exit waiter is a task of its own, which does not inherit the actor's span: it runs
    /// in the node's, so its line about a hub that never answered names the node, as the
    /// actor's lines do (bugs-deferred rows 21 and 22).
    #[tokio::test]
    async fn the_exit_waiter_logs_in_the_nodes_span() {
        // The runtime has one thread, so this subscriber sees what every task logs.
        let (tx, mut events) = mpsc::unbounded_channel();
        let _default =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(NodeOfEvents(tx)));
        // With one dispatcher registered, tracing-core asks only the default of the thread that
        // first reaches a callsite whether it is interested, and keeps the answer. Two other
        // tests reach the line this test waits for, on threads without a subscriber, which
        // would leave it out. With a second dispatcher, idle, it asks every one registered.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let mut fx = fixture("ok");
        fx.config
            .command
            .env
            .push(("FAKE_ZEBRAD_EXIT_AFTER_MS".into(), "300".into()));
        let (finals, mut requests) = FinalReadings::channel();
        fx.config.final_readings = Some(finals);
        let (_spec, spec) = watch::channel(NodeSpec::first(Network::Mainnet));
        fx.config.log_span = LogSpan::Node(spec);
        let handle = supervisor::spawn(fx.config.clone()).expect("spawn supervisor");
        within(handle.start()).await.expect("start");

        // Kept and never answered.
        let _request = within(requests.recv()).await.expect("the final request");
        let seen = within(async {
            loop {
                let seen = events.recv().await.expect("the layer is alive");
                if seen.message.contains("no final reading of the run") {
                    break seen;
                }
            }
        })
        .await;
        assert_eq!(seen.node.as_deref(), Some("zebrad-mainnet"), "{seen:?}");
        within(handle.shutdown()).await.expect("shutdown");
    }
}
