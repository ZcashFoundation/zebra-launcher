//! Saving an edited `zebrad.toml` and restarting zebrad with it: the
//! orchestration behind the `apply_config` command.
//!
//! [`config::begin_apply_with_managed`] writes the file with a rollback
//! marker; this module decides what happens next. When zebrad is not active
//! the file is committed and waits for the next start; while it is stopping
//! the save is refused, since a restart may start it right after. Otherwise
//! zebrad is stopped and started with the new file: a start that fails as a
//! configuration error restores the previous file and starts zebrad again
//! with it; a supervisor that shut down (the launcher is exiting) restores
//! the previous file too, since zebrad never loaded the new one, and keeps
//! the new one as `zebrad.toml.abandoned`, as the next launch would; a start
//! refused before anything ran (a port taken, a stale zebrad, a spawn that
//! failed) restores the previous file and fails the save; any other outcome
//! keeps the new file, since zebrad got past loading it (or is still starting
//! when the supervisor's start wait runs out).
//!
//! The supervisor is reached through [`ApplyNode`], so the flow is tested
//! here against a scripted node (every branch, the rollback ones included)
//! and in `tests/apply.rs` against `fake-zebrad`. [`apply_gated`]'s gates,
//! which go through a registry's node, are tested in `tests/registry.rs`.

use std::{fmt::Display, future::Future};

use launcher_types::{ApplyError, ApplyErrorKind, ApplyOutcome, ExitClass, Phase};
use tokio::task::{JoinError, spawn_blocking};

use crate::{
    config::{self, ConfigEditError, ManagedKeys, PendingApply},
    paths::NodePaths,
    registry::{NodeHandle, StartError},
    supervisor::{StartOptions, SupervisorError, SupervisorHandle},
};

/// What [`apply_and_restart`] needs from the zebrad supervisor. Implemented
/// by [`SupervisorHandle`]; the tests script one.
pub trait ApplyNode: Sync {
    /// The current phase.
    fn phase(&self) -> Phase;
    /// External stops counted before the apply's own stop, passed to [`Self::start`].
    fn stops(&self) -> u64 {
        0
    }
    /// Stops zebrad and waits until it exited. Does nothing when it is not
    /// running, and does not count as an external stop ([`Self::stops`]).
    fn stop(&self) -> impl Future<Output = Result<(), SupervisorError>> + Send;
    /// Starts zebrad (unless an external stop arrived since `stops_seen`) and
    /// waits until its RPC answers (phase `Running`), or at most
    /// [`START_REPLY_WAIT`](crate::supervisor::START_REPLY_WAIT), after which
    /// it answers `Ok` with zebrad still `Starting`. The caller holds the
    /// node's config permit ([`StartOptions::holds_config`]).
    fn start(&self, stops_seen: u64) -> impl Future<Output = Result<(), SupervisorError>> + Send;
}

impl ApplyNode for SupervisorHandle {
    fn phase(&self) -> Phase {
        self.status().phase
    }

    fn stops(&self) -> u64 {
        self.stops_count()
    }

    async fn stop(&self) -> Result<(), SupervisorError> {
        self.stop_for_restart().await
    }

    async fn start(&self, stops_seen: u64) -> Result<(), SupervisorError> {
        let options = StartOptions {
            holds_config: true,
            stops_seen: Some(stops_seen),
            ..StartOptions::default()
        };
        self.start_with(options).await
    }
}

/// An [`ApplyError`] of `kind` saying `message`.
pub fn apply_error(kind: ApplyErrorKind, message: impl Display) -> ApplyError {
    ApplyError {
        kind,
        message: message.to_string(),
    }
}

/// A file operation failed: [`ApplyErrorKind::Io`].
fn io_error(err: impl Display) -> ApplyError {
    apply_error(ApplyErrorKind::Io, err)
}

/// The blocking task did not finish (it panicked, or the runtime is shutting
/// down): a launcher problem, not the file's.
fn join_error(err: JoinError) -> ApplyError {
    apply_error(
        ApplyErrorKind::Internal,
        format!("the launcher could not finish the configuration change: {err}"),
    )
}

/// The supervisor is gone because the launcher is exiting, so zebrad was
/// not started with the new file.
fn closed_error() -> ApplyError {
    apply_error(
        ApplyErrorKind::Closed,
        "the launcher is shutting down; the configuration change was undone",
    )
}

/// zebrad is stopping. A restart starts it again right after the stop, and
/// so does a start asked for meanwhile, with whatever file is then saved and
/// without a rollback if zebrad refuses it; a stop the user asked for leaves
/// it stopped. The save cannot tell which, so it waits for the stop.
fn stopping_error() -> ApplyError {
    apply_error(
        ApplyErrorKind::Busy,
        "zebrad is stopping; save again once it has stopped",
    )
}

/// The launcher is exiting before zebrad loaded the new file: restores the
/// previous file and keeps the new one as `zebrad.toml.abandoned`, as the
/// next launch would ([`PendingApply::abandon`]), since the editor's window
/// is closing and the edit has no other copy. If that fails, the pending
/// marker makes the next launch do it.
async fn abandon(pending: PendingApply) -> ApplyError {
    match blocking(move || pending.abandon())
        .await
        .and_then(|kept| kept.map_err(io_error))
    {
        Ok(Some(recovered)) => tracing::warn!("{recovered}"),
        // No backup to restore: the new file stays as zebrad.toml.
        Ok(None) => {}
        Err(err) => tracing::warn!(
            %err,
            "could not undo the configuration change the launcher's exit interrupted; the next launch will"
        ),
    }
    closed_error()
}

fn edit_error(err: ConfigEditError) -> ApplyError {
    let kind = match &err {
        ConfigEditError::InvalidToml(_) => ApplyErrorKind::InvalidToml,
        ConfigEditError::Forbidden { .. } => ApplyErrorKind::Forbidden,
        ConfigEditError::Conflict => ApplyErrorKind::Conflict,
        ConfigEditError::ApplyInProgress => ApplyErrorKind::ApplyInProgress,
        ConfigEditError::Io(_) => ApplyErrorKind::Io,
    };
    apply_error(kind, err)
}

/// Runs blocking filesystem work off the async runtime, in the caller's
/// span and under its subscriber: what the work logs (an earlier change
/// undone, a marker without a backup) goes to the node's log, as the
/// caller's own lines do.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApplyError> {
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(tracing::Dispatch::clone);
    spawn_blocking(move || tracing::dispatcher::with_default(&dispatch, || span.in_scope(f)))
        .await
        .map_err(join_error)
}

/// Saves `text` as `zebrad.toml` and, if zebrad was running, restarts it
/// with the new file.
///
/// `token` is the one `config::read` returned. The launcher-managed `keys`
/// are set to the launcher's values before the file is checked and written.
/// When zebrad is not running (stopped, or failed and waiting for the user)
/// the file is saved and the outcome is [`ApplyOutcome::Applied`], not
/// restarted; zebrad reads it on its next start. While zebrad is stopping, which may be the
/// first half of a restart, the save is refused with
/// [`ApplyErrorKind::Busy`]. Otherwise zebrad is restarted, and the save
/// waits for the start as long as the supervisor does: until zebrad's RPC
/// answers, or for [`START_REPLY_WAIT`](crate::supervisor::START_REPLY_WAIT)
/// with zebrad still starting. Both are [`ApplyOutcome::Applied`], since
/// zebrad got past loading the file. If zebrad refuses the file as a
/// configuration error, or exits because a port it is set to is taken
/// (every later start would fail the same way), the previous file is
/// restored, zebrad is started with it, and the outcome is
/// [`ApplyOutcome::RolledBack`] with zebrad's message. When the launcher exits during the restart, the previous file is
/// restored, the new one is kept as `zebrad.toml.abandoned`, and the error
/// is [`ApplyErrorKind::Closed`]. A start refused before anything ran
/// ([`SupervisorError::PortInUse`], [`SupervisorError::StaleProcess`] or
/// [`SupervisorError::Spawn`]), or cancelled by a stop sent before zebrad finished starting
/// ([`SupervisorError::Cancelled`]), restores the previous file too and leaves zebrad
/// stopped; the error is [`ApplyErrorKind::NotStarted`] with the reason. Any other start
/// failure keeps the new file (zebrad got past loading it): the outcome is
/// [`ApplyOutcome::NotStarted`], and the status shows the rest. Rejections leave the file unchanged. A change an earlier
/// apply could not finish (its rollback failed) is undone first
/// ([`config::recover_leftover`]).
///
/// The caller holds the node's config permit across the call, so no other
/// change is in flight, and its start permit, so zebrad's data cannot change
/// underneath the restart. [`apply_gated`] takes both: outside tests, call it
/// instead.
pub async fn apply_and_restart<N: ApplyNode>(
    paths: &NodePaths,
    node: &N,
    text: String,
    token: String,
    keys: &ManagedKeys,
) -> Result<ApplyOutcome, ApplyError> {
    if node.phase() == Phase::Stopping {
        return Err(stopping_error());
    }
    let stops_seen = node.stops();
    {
        let paths = paths.clone();
        blocking(move || config::recover_leftover(&paths))
            .await?
            .map_err(|err| {
                io_error(format!(
                    "an earlier configuration change could not be undone: {err}"
                ))
            })?;
    }
    let pending = {
        let (paths, keys) = (paths.clone(), keys.clone());
        blocking(move || config::begin_apply_with_managed(&paths, &text, &token, &keys))
            .await?
            .map_err(edit_error)?
    };

    let phase = node.phase();
    // zebrad began stopping while the file was written.
    if phase == Phase::Stopping {
        blocking(move || pending.rollback())
            .await?
            .map_err(io_error)?;
        return Err(stopping_error());
    }
    if !phase.is_active() {
        blocking(move || pending.commit())
            .await?
            .map_err(io_error)?;
        tracing::info!("saved the new configuration; zebrad uses it on its next start");
        return Ok(ApplyOutcome::Applied { restarted: false });
    }

    if let Err(err) = node.stop().await {
        if matches!(err, SupervisorError::Closed) {
            return Err(abandon(pending).await);
        }
        // zebrad still runs with the previous file, and the editor keeps the
        // draft. If the restore fails, the next save or launch does it.
        if let Err(rollback) = blocking(move || pending.rollback())
            .await
            .and_then(|restored| restored.map_err(io_error))
        {
            tracing::warn!(%rollback, "could not restore the previous zebrad.toml");
        }
        return Err(apply_error(ApplyErrorKind::Internal, err));
    }

    match node.start(stops_seen).await {
        // zebrad refused the file, or could not bind a port it names: every
        // later start would fail the same way, so the file is not kept.
        Err(SupervisorError::ExitedDuringStart(exit))
            if matches!(exit.class, ExitClass::ConfigError | ExitClass::PortInUse) =>
        {
            let error = exit.detail.unwrap_or_else(|| match exit.class {
                ExitClass::PortInUse => "zebrad could not use a port it is set to".to_string(),
                _ => "zebrad could not load the configuration".to_string(),
            });
            tracing::warn!(%error, "zebrad refused the new configuration; rolling back");
            blocking(move || pending.rollback())
                .await?
                .map_err(|err| {
                    io_error(format!(
                        "zebrad refused the new configuration ({error}), and the previous one could not be restored: {err}"
                    ))
                })?;
            if let Err(err) = node.start(stops_seen).await {
                tracing::warn!(%err, "zebrad did not start with the restored configuration")
            }
            Ok(ApplyOutcome::RolledBack { error })
        }
        // The launcher is exiting: its shutdown answered the stop, then
        // refused the start, so zebrad never loaded the new file.
        Err(SupervisorError::Closed) => Err(abandon(pending).await),
        // Refused before anything ran, or cancelled by an external stop before
        // zebrad finished starting: zebrad never confirmed the new file, so it
        // is not kept untried. The editor keeps the draft.
        Err(
            err @ (SupervisorError::PortInUse(_)
            | SupervisorError::StaleProcess(_)
            | SupervisorError::Spawn(_)
            | SupervisorError::Cancelled),
        ) => {
            tracing::warn!(%err, "zebrad did not start; restoring the previous configuration");
            blocking(move || pending.rollback())
                .await?
                .map_err(|rollback| {
                    io_error(format!(
                        "zebrad did not start ({err}), and the previous configuration could not be restored: {rollback}"
                    ))
                })?;
            Err(apply_error(
                ApplyErrorKind::NotStarted,
                format!(
                    "zebrad was stopped and did not start again: {err}. The previous configuration was restored; your edit was not saved"
                ),
            ))
        }
        started => {
            let outcome = match started {
                Ok(()) => {
                    tracing::info!("zebrad started with the new configuration");
                    ApplyOutcome::Applied { restarted: true }
                }
                Err(err) => {
                    tracing::warn!(%err, "zebrad accepted the new configuration but did not start");
                    ApplyOutcome::NotStarted {
                        error: err.to_string(),
                    }
                }
            };
            blocking(move || pending.commit())
                .await?
                .map_err(io_error)?;
            Ok(outcome)
        }
    }
}

/// `apply_config` for the node `handle`, in the caller's span: the node's
/// config gate ([`ApplyErrorKind::ApplyInProgress`] while another apply
/// runs), its start permit and the program for the restart (both
/// [`ApplyErrorKind::Busy`]), then [`apply_and_restart`].
pub async fn apply_gated(
    handle: NodeHandle,
    text: String,
    token: String,
) -> Result<ApplyOutcome, ApplyError> {
    let _config = handle
        .gates
        .config_writer
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            apply_error(
                ApplyErrorKind::ApplyInProgress,
                ConfigEditError::ApplyInProgress,
            )
        })?;
    // Held across the stop and the start, so the node data cannot change
    // while zebrad is briefly stopped. Taken before anything is written, so
    // a refusal leaves the file unchanged.
    let _start = handle.gates.start_permit().map_err(|_| {
        apply_error(
            ApplyErrorKind::Busy,
            "the node data is being changed; apply the configuration when that has finished",
        )
    })?;

    // The restart runs a program saved while the node ran, or nothing is written.
    handle.program_for_restart().await.map_err(|err| {
        // The reason alone: "nothing was saved" takes the place of "nothing was stopped".
        let err = match err {
            StartError::ProgramNotReady(why) => why,
            err => err.to_string(),
        };
        let why = format!("the node's program is not ready, so nothing was saved: {err}");
        apply_error(ApplyErrorKind::Busy, why)
    })?;
    let keys = handle.managed_keys();
    apply_and_restart(&handle.paths, &handle.supervisor, text, token, &keys).await
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
        time::SystemTime,
    };

    use launcher_types::{ConfigDocument, ExitInfo, Network};
    use tokio::sync::watch;
    use tracing::Instrument;

    use super::*;
    use crate::{
        log_span::testing::{capture, received},
        paths::Paths,
        pidfile::StaleProcess,
    };

    /// What the scripted node does on each `start`, in order; `Running`
    /// once the script is used up.
    #[derive(Clone, Copy, Debug)]
    enum StartOutcome {
        Running,
        ConfigError,
        /// zebrad ran and exited because a port in the new file was taken.
        ExitPortInUse,
        Crash,
        /// The supervisor shut down before it served the start: the
        /// launcher is exiting.
        Closed,
        /// The start was refused before anything was spawned, or cancelled by a stop.
        PortInUse,
        StaleProcess,
        Spawn,
        Cancelled,
    }

    /// A supervisor stand-in: the phase lives in a `watch` channel, the
    /// scripted start outcomes are read by an atomic index. No locks.
    struct ScriptedNode {
        phase: watch::Sender<Phase>,
        /// Phases `phase` reports first, one per read, before the watched
        /// one: a phase that changes between two reads.
        reads: Vec<Phase>,
        read: AtomicUsize,
        starts: Vec<StartOutcome>,
        started: AtomicUsize,
        stopped: AtomicUsize,
        /// `stop` fails as if the supervisor had shut down.
        stop_closed: bool,
        /// Run before every start, so a test can break the files in between.
        before_start: Option<Box<dyn Fn() + Send + Sync>>,
    }

    impl ScriptedNode {
        fn new(phase: Phase, starts: Vec<StartOutcome>) -> Self {
            Self {
                phase: watch::Sender::new(phase),
                reads: Vec::new(),
                read: AtomicUsize::new(0),
                starts,
                started: AtomicUsize::new(0),
                stopped: AtomicUsize::new(0),
                stop_closed: false,
                before_start: None,
            }
        }

        fn starts(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        fn stops(&self) -> usize {
            self.stopped.load(Ordering::SeqCst)
        }
    }

    fn exit(class: ExitClass, detail: Option<&str>) -> SupervisorError {
        SupervisorError::ExitedDuringStart(ExitInfo {
            code: Some(1),
            class,
            detail: detail.map(str::to_string),
            at: SystemTime::now(),
            requested: false,
            spawned: true,
        })
    }

    impl ApplyNode for ScriptedNode {
        fn phase(&self) -> Phase {
            let read = self.read.fetch_add(1, Ordering::SeqCst);
            self.reads
                .get(read)
                .cloned()
                .unwrap_or_else(|| self.phase.borrow().clone())
        }

        async fn stop(&self) -> Result<(), SupervisorError> {
            self.stopped.fetch_add(1, Ordering::SeqCst);
            if self.stop_closed {
                return Err(SupervisorError::Closed);
            }
            self.phase.send_replace(Phase::Stopped);
            Ok(())
        }

        async fn start(&self, _stops_seen: u64) -> Result<(), SupervisorError> {
            if let Some(hook) = &self.before_start {
                hook();
            }
            let index = self.started.fetch_add(1, Ordering::SeqCst);
            match self
                .starts
                .get(index)
                .copied()
                .unwrap_or(StartOutcome::Running)
            {
                StartOutcome::Running => {
                    self.phase.send_replace(Phase::Running);
                    Ok(())
                }
                StartOutcome::ConfigError => {
                    self.phase.send_replace(Phase::Failed {
                        class: ExitClass::ConfigError,
                    });
                    Err(exit(
                        ExitClass::ConfigError,
                        Some("Configuration error: unknown field `bogus`"),
                    ))
                }
                StartOutcome::ExitPortInUse => {
                    self.phase.send_replace(Phase::Failed {
                        class: ExitClass::PortInUse,
                    });
                    Err(exit(
                        ExitClass::PortInUse,
                        Some("Address already in use: 127.0.0.1:8230"),
                    ))
                }
                StartOutcome::Crash => {
                    self.phase.send_replace(Phase::Backoff {
                        until: SystemTime::now(),
                        crashes: 1,
                    });
                    Err(exit(ExitClass::Crash, None))
                }
                StartOutcome::Closed => Err(SupervisorError::Closed),
                StartOutcome::PortInUse => {
                    self.phase.send_replace(Phase::Failed {
                        class: ExitClass::PortInUse,
                    });
                    Err(SupervisorError::PortInUse(
                        "the RPC port 127.0.0.1:8232 is already in use by another program".into(),
                    ))
                }
                StartOutcome::StaleProcess => Err(SupervisorError::StaleProcess(StaleProcess {
                    pid: 4242,
                    binary: "zebrad".into(),
                })),
                StartOutcome::Spawn => Err(SupervisorError::Spawn(std::io::Error::from(
                    std::io::ErrorKind::NotFound,
                ))),
                StartOutcome::Cancelled => Err(SupervisorError::Cancelled),
            }
        }
    }

    /// A managed `zebrad.toml` in a temporary layout, with what `read` returns.
    fn setup() -> (tempfile::TempDir, NodePaths, ManagedKeys, ConfigDocument) {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = Paths::under(dir.path());
        launcher.ensure_dirs().expect("dirs");
        let paths = launcher.launcher_node();
        let keys = ManagedKeys::defaults(Network::Mainnet, &paths, paths.default_state_dir());
        config::ensure(&paths, &keys).expect("ensure");
        let original = config::read(&paths).expect("read");
        (dir, paths, keys, original)
    }

    fn new_text(original: &ConfigDocument) -> String {
        format!("{}\n[mempool]\ntx_cost_limit = 1000\n", original.text)
    }

    async fn apply(
        paths: &NodePaths,
        node: &ScriptedNode,
        keys: &ManagedKeys,
        original: &ConfigDocument,
    ) -> Result<ApplyOutcome, ApplyError> {
        apply_and_restart(
            paths,
            node,
            new_text(original),
            original.token.clone(),
            keys,
        )
        .await
    }

    fn file(paths: &NodePaths) -> String {
        fs::read_to_string(paths.zebrad_config()).expect("read zebrad.toml")
    }

    fn assert_new_file_kept(paths: &NodePaths, original: &ConfigDocument) {
        assert_eq!(file(paths), new_text(original));
        assert!(!paths.pending_apply_marker().exists(), "marker removed");
        assert_eq!(
            fs::read_to_string(paths.zebrad_config_backup()).expect("backup"),
            original.text
        );
    }

    fn assert_restored(paths: &NodePaths, original: &ConfigDocument) {
        assert_eq!(file(paths), original.text);
        assert!(!paths.pending_apply_marker().exists(), "marker removed");
    }

    /// The edit a launcher exit interrupted is kept next to the restored file.
    fn assert_abandoned(paths: &NodePaths, original: &ConfigDocument) {
        assert_eq!(
            fs::read_to_string(paths.zebrad_config_abandoned())
                .expect("the interrupted edit is kept"),
            new_text(original)
        );
    }

    #[tokio::test]
    async fn saves_without_a_restart_while_zebrad_is_settled() {
        let (_dir, paths, keys, original) = setup();
        for phase in [
            Phase::Stopped,
            Phase::Failed {
                class: ExitClass::Crash,
            },
        ] {
            let (_dir, paths, keys, original) = setup();
            let node = ScriptedNode::new(phase.clone(), vec![]);
            let outcome = apply(&paths, &node, &keys, &original).await;
            assert_eq!(
                outcome,
                Ok(ApplyOutcome::Applied { restarted: false }),
                "{phase:?}"
            );
            assert_eq!((node.stops(), node.starts()), (0, 0), "{phase:?}");
            assert_eq!(node.phase(), phase);
            assert_new_file_kept(&paths, &original);
        }
        // The token is checked first: the saved file has a new one.
        let node = ScriptedNode::new(Phase::Stopped, vec![]);
        apply(&paths, &node, &keys, &original)
            .await
            .expect("applied");
        let err = apply(&paths, &node, &keys, &original)
            .await
            .expect_err("stale token");
        assert_eq!(err.kind, ApplyErrorKind::Conflict);
    }

    /// A stopping zebrad may start again right after: a restart stops it
    /// and starts it, and a start asked for meanwhile waits for the stop. A
    /// save then is refused, file untouched, rather than kept untried: zebrad
    /// would start with it, and nothing would roll back a file it refuses.
    #[tokio::test]
    async fn a_save_while_zebrad_is_stopping_is_refused() {
        let (_dir, paths, keys, original) = setup();
        let node = ScriptedNode::new(Phase::Stopping, vec![StartOutcome::ConfigError]);
        let err = apply(&paths, &node, &keys, &original)
            .await
            .expect_err("refused while stopping");
        assert_eq!(err.kind, ApplyErrorKind::Busy, "{err}");
        assert_eq!((node.stops(), node.starts()), (0, 0));
        assert_eq!(file(&paths), original.text);
        assert!(!paths.pending_apply_marker().exists());
        assert!(!paths.zebrad_config_backup().exists());
    }

    /// zebrad starts stopping while the new file is being written: the
    /// file is put back and the save refused, as above.
    #[tokio::test]
    async fn a_save_that_zebrad_starts_stopping_during_is_undone() {
        let (_dir, paths, keys, original) = setup();
        let mut node = ScriptedNode::new(Phase::Stopping, vec![StartOutcome::ConfigError]);
        node.reads = vec![Phase::Running];
        let err = apply(&paths, &node, &keys, &original)
            .await
            .expect_err("refused while stopping");
        assert_eq!(err.kind, ApplyErrorKind::Busy, "{err}");
        assert_eq!((node.stops(), node.starts()), (0, 0));
        assert_restored(&paths, &original);
    }

    #[tokio::test]
    async fn restarts_an_active_zebrad_and_keeps_the_new_file() {
        for phase in [
            Phase::Running,
            Phase::Starting,
            Phase::Backoff {
                until: SystemTime::now(),
                crashes: 2,
            },
        ] {
            let (_dir, paths, keys, original) = setup();
            let node = ScriptedNode::new(phase.clone(), vec![StartOutcome::Running]);
            let outcome = apply(&paths, &node, &keys, &original).await;
            assert_eq!(
                outcome,
                Ok(ApplyOutcome::Applied { restarted: true }),
                "{phase:?}"
            );
            assert_eq!((node.stops(), node.starts()), (1, 1), "{phase:?}");
            assert_eq!(node.phase(), Phase::Running);
            assert_new_file_kept(&paths, &original);
        }
    }

    #[tokio::test]
    async fn rolls_back_when_zebrad_refuses_the_file_and_restarts_the_old_one() {
        let (_dir, paths, keys, original) = setup();
        let node = ScriptedNode::new(
            Phase::Running,
            vec![StartOutcome::ConfigError, StartOutcome::Running],
        );
        let outcome = apply(&paths, &node, &keys, &original).await;
        assert_eq!(
            outcome,
            Ok(ApplyOutcome::RolledBack {
                error: "Configuration error: unknown field `bogus`".into()
            })
        );
        assert_eq!((node.stops(), node.starts()), (1, 2));
        assert_eq!(node.phase(), Phase::Running);
        assert_restored(&paths, &original);
    }

    /// The new file names a port another program holds: zebrad runs, cannot bind it and
    /// exits. Every later start would fail the same way, so the file is rolled back as a
    /// refused one is, and zebrad restarts with the previous file.
    #[tokio::test]
    async fn rolls_back_when_zebrad_exits_because_a_port_in_the_file_is_taken() {
        let (_dir, paths, keys, original) = setup();
        let node = ScriptedNode::new(
            Phase::Running,
            vec![StartOutcome::ExitPortInUse, StartOutcome::Running],
        );
        let outcome = apply(&paths, &node, &keys, &original).await;
        assert_eq!(
            outcome,
            Ok(ApplyOutcome::RolledBack {
                error: "Address already in use: 127.0.0.1:8230".into()
            })
        );
        assert_eq!((node.stops(), node.starts()), (1, 2));
        assert_eq!(node.phase(), Phase::Running);
        assert_restored(&paths, &original);
    }

    #[tokio::test]
    async fn rollback_is_reported_even_when_the_restored_start_fails() {
        let (_dir, paths, keys, original) = setup();
        let node = ScriptedNode::new(
            Phase::Running,
            vec![StartOutcome::ConfigError, StartOutcome::ConfigError],
        );
        let outcome = apply(&paths, &node, &keys, &original).await;
        assert!(matches!(outcome, Ok(ApplyOutcome::RolledBack { .. })));
        assert_eq!(node.starts(), 2);
        assert_restored(&paths, &original);
    }

    #[tokio::test]
    async fn a_rollback_that_cannot_restore_fails_and_keeps_the_marker() {
        let (_dir, paths, keys, original) = setup();
        let mut node = ScriptedNode::new(Phase::Running, vec![StartOutcome::ConfigError]);
        // The backup disappears before zebrad refuses the file.
        let backup = paths.zebrad_config_backup();
        node.before_start = Some(Box::new(move || {
            let _ = fs::remove_file(&backup);
        }));
        let err = apply(&paths, &node, &keys, &original)
            .await
            .expect_err("the rollback fails");
        assert_eq!(err.kind, ApplyErrorKind::Io);
        assert!(err.message.contains("unknown field `bogus`"), "{err}");
        assert!(err.message.contains("could not be restored"), "{err}");
        // Nothing was committed: the new file is still there, and the marker
        // makes the next launch retry the rollback. No second start either.
        assert_eq!(file(&paths), new_text(&original));
        assert!(paths.pending_apply_marker().exists());
        assert_eq!(node.starts(), 1);
    }

    /// A rollback failed (a full disk, say) and left the refused file and
    /// the marker. The next save, with the token of the file the editor
    /// read, puts the previous file back first and goes through, rather than
    /// being refused as "still being applied" until Zeal is relaunched.
    #[tokio::test]
    async fn a_save_after_a_rollback_that_could_not_restore_puts_the_previous_file_back_first() {
        let (_dir, paths, keys, original) = setup();
        let mut node = ScriptedNode::new(Phase::Running, vec![StartOutcome::ConfigError]);
        let backup = paths.zebrad_config_backup();
        let aside = paths.config_dir().join("aside");
        let hook_aside = aside.clone();
        node.before_start = Some(Box::new(move || {
            fs::rename(&backup, &hook_aside).expect("move the backup aside");
        }));
        let err = apply(&paths, &node, &keys, &original)
            .await
            .expect_err("the rollback fails");
        assert_eq!(err.kind, ApplyErrorKind::Io);
        // The disk recovers.
        fs::rename(&aside, paths.zebrad_config_backup()).expect("put the backup back");

        let node = ScriptedNode::new(
            Phase::Failed {
                class: ExitClass::ConfigError,
            },
            vec![],
        );
        let outcome = apply(&paths, &node, &keys, &original).await;
        assert_eq!(outcome, Ok(ApplyOutcome::Applied { restarted: false }));
        assert_new_file_kept(&paths, &original);
        // The refused file, put aside by the recovery, is kept.
        assert_eq!(
            fs::read_to_string(paths.zebrad_config_abandoned()).expect("abandoned"),
            new_text(&original)
        );
    }

    /// The save that undoes a change an earlier apply could not finish does so off the
    /// runtime, and says so in the node's span, as the apply's own lines are: the line reaches
    /// the node's log, where the user looks for what became of the refused file.
    #[tokio::test]
    async fn undoing_an_earlier_change_is_logged_in_the_nodes_span() {
        let (_dir, paths, keys, original) = setup();
        // A rollback that could not restore leaves the refused file and the marker.
        let mut node = ScriptedNode::new(Phase::Running, vec![StartOutcome::ConfigError]);
        let backup = paths.zebrad_config_backup();
        let aside = paths.config_dir().join("aside");
        let hook_aside = aside.clone();
        node.before_start = Some(Box::new(move || {
            fs::rename(&backup, &hook_aside).expect("move the backup aside");
        }));
        apply(&paths, &node, &keys, &original)
            .await
            .expect_err("the rollback fails");
        fs::rename(&aside, paths.zebrad_config_backup()).expect("put the backup back");

        let (_capture, mut events) = capture();
        let node = ScriptedNode::new(Phase::Stopped, vec![]);
        let outcome = apply(&paths, &node, &keys, &original)
            .instrument(tracing::info_span!("node", node = "zebrad-mainnet"))
            .await;
        assert_eq!(outcome, Ok(ApplyOutcome::Applied { restarted: false }));
        let lines = received(&mut events, "a configuration change that could not finish");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].node.as_deref(), Some("zebrad-mainnet"));
    }

    /// The restart's start was refused before anything ran: zebrad never tried the new file,
    /// so the previous one is put back, and the save fails with what refused it.
    #[tokio::test]
    async fn a_restart_refused_before_spawn_rolls_the_file_back() {
        for (refusal, says) in [
            (StartOutcome::PortInUse, "already in use"),
            (StartOutcome::StaleProcess, "still running (pid 4242)"),
            (StartOutcome::Spawn, "could not start zebrad"),
            (StartOutcome::Cancelled, "cancelled"),
        ] {
            let (_dir, paths, keys, original) = setup();
            let node = ScriptedNode::new(Phase::Running, vec![refusal]);
            let err = apply(&paths, &node, &keys, &original)
                .await
                .expect_err("not started");
            assert_eq!(err.kind, ApplyErrorKind::NotStarted, "{refusal:?}: {err}");
            assert!(err.message.contains(says), "{refusal:?}: {err}");
            // The config editor shows the message as it is: it must say zebrad is down and the
            // edit unsaved, not only that the old file is back.
            for said in ["zebrad was stopped and did not start again", "not saved"] {
                assert!(err.message.contains(said), "{refusal:?}: {err}");
            }
            assert_eq!((node.stops(), node.starts()), (1, 1), "{refusal:?}");
            assert_restored(&paths, &original);
        }
    }

    /// zebrad got past loading the file, then stopped: the file is kept,
    /// and the outcome says zebrad did not start with it, not that it did.
    #[tokio::test]
    async fn other_start_failures_keep_the_new_file() {
        let (_dir, paths, keys, original) = setup();
        let node = ScriptedNode::new(Phase::Running, vec![StartOutcome::Crash]);
        let outcome = apply(&paths, &node, &keys, &original).await;
        assert_eq!(
            outcome,
            Ok(ApplyOutcome::NotStarted {
                error: "zebrad exited while starting (Crash)".into()
            })
        );
        assert_eq!(node.starts(), 1);
        assert_new_file_kept(&paths, &original);
    }

    #[tokio::test]
    async fn a_closed_supervisor_undoes_the_change_and_says_so() {
        let (_dir, paths, keys, original) = setup();
        let mut node = ScriptedNode::new(Phase::Running, vec![]);
        node.stop_closed = true;
        let err = apply(&paths, &node, &keys, &original)
            .await
            .expect_err("closed");
        assert_eq!(err.kind, ApplyErrorKind::Closed);
        assert_eq!(node.starts(), 0);
        assert_restored(&paths, &original);
        assert_abandoned(&paths, &original);
    }

    /// The user quits while the apply's stop is under way: the shutdown
    /// answers the stop, then refuses the start. zebrad never loaded the new
    /// file, so it is not kept as zebrad.toml, but it is kept next to it: the
    /// editor's window is closing, so the edit has no other copy.
    #[tokio::test]
    async fn a_supervisor_closed_before_the_start_undoes_the_change_and_says_so() {
        let (_dir, paths, keys, original) = setup();
        let node = ScriptedNode::new(Phase::Running, vec![StartOutcome::Closed]);
        let err = apply(&paths, &node, &keys, &original)
            .await
            .expect_err("closed");
        assert_eq!(err.kind, ApplyErrorKind::Closed);
        assert_eq!((node.stops(), node.starts()), (1, 1));
        assert_restored(&paths, &original);
        assert_abandoned(&paths, &original);
    }

    #[tokio::test]
    async fn rejections_leave_the_file_and_zebrad_alone() {
        let (_dir, paths, keys, original) = setup();
        let node = ScriptedNode::new(Phase::Running, vec![]);
        let cases = [
            (
                "[mempool".to_string(),
                original.token.clone(),
                ApplyErrorKind::InvalidToml,
            ),
            (
                new_text(&original),
                "stale".to_string(),
                ApplyErrorKind::Conflict,
            ),
            // A listener the launcher does not manage (a managed one, such as
            // `rpc.listen_addr`, is overwritten with the launcher's value).
            (
                format!(
                    "{}\n[tracing]\nendpoint_addr = \"0.0.0.0:3000\"\n",
                    original.text
                ),
                original.token.clone(),
                ApplyErrorKind::Forbidden,
            ),
        ];
        for (text, token, kind) in cases {
            let err = apply_and_restart(&paths, &node, text, token, &keys)
                .await
                .expect_err("rejected");
            assert_eq!(err.kind, kind, "{err}");
        }
        assert_eq!((node.stops(), node.starts()), (0, 0));
        assert_eq!(file(&paths), original.text);
        assert!(!paths.pending_apply_marker().exists());
        assert!(!paths.zebrad_config_backup().exists());
    }
}
