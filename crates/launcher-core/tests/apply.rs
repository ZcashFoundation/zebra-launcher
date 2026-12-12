//! `apply::apply_and_restart` against the `fake-zebrad` binary: the file
//! handling and the restart with a real supervisor. The rollback branches,
//! which need a zebrad that refuses one file and accepts the next, are
//! covered by the scripted node in the module's unit tests (fake-zebrad's
//! mode is fixed per process).
//!
//! Every await is bounded by [`within`], so a hang fails fast.

use std::{fs, net::SocketAddr, time::Duration};

use launcher_core::{
    apply,
    config::{self, ManagedKeys},
    paths::{NodePaths, Paths},
    supervisor::{Listener, SupervisorConfig, SupervisorError},
};
use launcher_types::{ApplyOutcome, ConfigDocument, ExitClass, Network, Phase, PortRole};

#[path = "support/helpers.rs"]
mod support;
use support::{
    Monitored, fake_zebrad_command, fast_supervisor_config, free_ports, spawn_monitored, within,
};

struct Fixture {
    _dir: tempfile::TempDir,
    paths: NodePaths,
    keys: ManagedKeys,
    original: ConfigDocument,
    handle: Monitored,
}

/// A managed `zebrad.toml` in a temporary layout and a supervisor running
/// fake-zebrad in `mode` on it. The RPC listener is on a port free a moment
/// ago, so tests do not collide.
fn fixture(mode: &str) -> Fixture {
    fixture_with(mode, |_| {})
}

/// [`fixture`], with the supervisor's configuration changed by `customize`.
fn fixture_with(mode: &str, customize: impl FnOnce(&mut SupervisorConfig)) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let launcher = Paths::under(dir.path());
    launcher.ensure_dirs().expect("dirs");
    let paths = launcher.launcher_node();
    let mut keys = ManagedKeys::defaults(Network::Mainnet, &paths, paths.default_state_dir());
    keys.rpc_addr = SocketAddr::from(([127, 0, 0, 1], free_ports(1)[0]));
    config::ensure(&paths, &keys).expect("ensure");
    let original = config::read(&paths).expect("read");

    let mut config = fast_supervisor_config(fake_zebrad_command(mode, &paths.zebrad_config()));
    config.pidfile = Some(paths.pidfile());
    let rpc = Listener {
        role: PortRole::Rpc,
        addr: keys.rpc_addr,
    };
    config.before_spawn = support::listening(vec![rpc]);
    customize(&mut config);
    let handle = spawn_monitored(config, paths.rpc_cookie_file());
    Fixture {
        _dir: dir,
        paths,
        keys,
        original,
        handle,
    }
}

fn new_text(original: &ConfigDocument) -> String {
    format!("{}\n[mempool]\ntx_cost_limit = 1000\n", original.text)
}

async fn apply(fx: &Fixture) -> Result<ApplyOutcome, launcher_types::ApplyError> {
    within(apply::apply_and_restart(
        &fx.paths,
        &fx.handle.handle,
        new_text(&fx.original),
        fx.original.token.clone(),
        &fx.keys,
    ))
    .await
}

fn assert_new_file_kept(fx: &Fixture) {
    let text = fs::read_to_string(fx.paths.zebrad_config()).expect("read zebrad.toml");
    assert!(text.contains("tx_cost_limit = 1000"), "{text}");
    assert!(
        !fx.paths.pending_apply_marker().exists(),
        "the marker is removed once the change is committed"
    );
    assert_eq!(
        fs::read_to_string(fx.paths.zebrad_config_backup()).expect("backup"),
        fx.original.text
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarts_a_running_zebrad_with_the_new_file() {
    let fx = fixture("ok");
    within(fx.handle.start()).await.expect("start");
    let before = within(fx.handle.wait_until(|s| s.pid.is_some()))
        .await
        .expect("running");

    assert_eq!(
        apply(&fx).await,
        Ok(ApplyOutcome::Applied { restarted: true })
    );
    assert_new_file_kept(&fx);

    // A new zebrad process runs on the new file.
    let after = fx.handle.status();
    assert_eq!(after.phase, Phase::Running);
    assert!(after.pid.is_some());
    assert_ne!(after.pid, before.pid);
    let exit = after.last_exit.expect("the previous run was stopped");
    assert!(exit.requested, "{exit:?}");
    assert_eq!(exit.class, ExitClass::Clean);

    within(fx.handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saves_only_while_zebrad_is_stopped() {
    let fx = fixture("ok");
    assert_eq!(
        apply(&fx).await,
        Ok(ApplyOutcome::Applied { restarted: false })
    );
    assert_new_file_kept(&fx);
    let status = fx.handle.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pid, None, "nothing was started");

    // The saved file is what the next start uses.
    within(fx.handle.start()).await.expect("start");
    assert_eq!(fx.handle.status().phase, Phase::Running);
    within(fx.handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_zebrad_gets_the_file_for_its_next_start() {
    let fx = fixture("config-error");
    let err = within(fx.handle.start())
        .await
        .expect_err("fake-zebrad refuses every file in this mode");
    assert!(
        matches!(err, SupervisorError::ExitedDuringStart(_)),
        "{err}"
    );
    let failed = Phase::Failed {
        class: ExitClass::ConfigError,
    };
    assert_eq!(fx.handle.status().phase, failed);

    // Failed is settled: the file is saved and zebrad is left alone.
    assert_eq!(
        apply(&fx).await,
        Ok(ApplyOutcome::Applied { restarted: false })
    );
    assert_new_file_kept(&fx);
    assert_eq!(fx.handle.status().phase, failed);
    within(fx.handle.shutdown()).await.expect("shutdown");
}

/// S04 review: a save waits for the restart as long as the supervisor does (until zebrad's RPC
/// answers, or `start_reply_wait`), so a zebrad still opening its state when that wait ends is
/// reported restarted with the new file. Before, the app's own wait (20 s) ran out before the
/// supervisor's (30 s), and the save said "zebrad is still starting" (work/logs/
/// s04r-apply-wait-before.log, with 1 s and 2 s).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_whose_rpc_is_slow_to_answer_is_applied() {
    let fx = fixture_with("ok", |config| {
        // The fake opens its RPC endpoint only after this delay.
        config
            .command
            .env
            .push(("FAKE_ZEBRAD_STARTUP_DELAY_MS".into(), "600000".into()));
        config.start_reply_wait = Duration::from_secs(2);
    });
    within(fx.handle.start()).await.expect("start");
    assert_eq!(fx.handle.status().phase, Phase::Starting);

    assert_eq!(
        apply(&fx).await,
        Ok(ApplyOutcome::Applied { restarted: true })
    );
    assert_new_file_kept(&fx);
    assert_eq!(fx.handle.status().phase, Phase::Starting);
    within(fx.handle.shutdown()).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_external_stop_during_apply_cancels_the_restart_and_restores_the_file() {
    let fx = fixture_with("ignore-term", |config| {
        config.stop_grace = Duration::from_millis(500);
    });
    within(fx.handle.start()).await.expect("start");
    within(fx.handle.wait_until(|s| s.phase == Phase::Running))
        .await
        .expect("running");

    let stop_handle = fx.handle.handle.clone();
    let stopper = tokio::spawn(async move {
        let _ = stop_handle.wait_until(|s| s.phase == Phase::Stopping).await;
        stop_handle.stop().await
    });

    let err = apply(&fx).await.expect_err("external stop cancels restart");
    assert_eq!(
        err.kind,
        launcher_types::ApplyErrorKind::NotStarted,
        "{err}"
    );
    stopper.await.expect("join").expect("external stop");

    assert_eq!(fx.handle.status().phase, Phase::Stopped);
    assert_eq!(fx.handle.status().pid, None);
    assert_eq!(
        fs::read_to_string(fx.paths.zebrad_config()).expect("read zebrad.toml"),
        fx.original.text
    );
    assert!(!fx.paths.pending_apply_marker().exists());
    within(fx.handle.shutdown()).await.expect("shutdown");
}
