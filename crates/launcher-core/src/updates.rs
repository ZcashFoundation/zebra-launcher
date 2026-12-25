//! Launcher self-updates without Tauri: the update policy, its small on-disk
//! records, the post-update health gate, and the updater actor.
//!
//! The policy is a set of pure functions (when to check, when an automatic
//! install may start, when to warn that checks are stale), so the rules are
//! unit-tested on their own. The actor ([`spawn`]) applies them: it owns the
//! update flow and talks to the network only through an [`UpdateBackend`],
//! which the Tauri app implements with `tauri-plugin-updater`.
//!
//! ```text
//!   UpdaterHandle ──Cmd──▶ actor ──▶ watch<UpdateInfo>
//!   watch<Settings> ──────▶  │  ◀── watch<EosStats> (end of support)
//!   watch<Status>  ───────▶  │  ──▶ UpdateBackend: check / download / verify / install
//!                            └───▶ NodeControl: stop zebrad before installing
//! ```
//!
//! In [`UpdateMode::Off`] the actor schedules nothing and never calls the
//! backend unless the user asks for a check.

use std::{
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

pub use launcher_types::EOS_WARNING_WINDOW;
use launcher_types::{
    EosInfo, ExitClass, NodeId, NodeProgram, NodeStats, Phase, RecoveryAction, StaleProcessInfo,
    Status, StopReport, UpdateHealthFailure, UpdateMode, ZebradChannel,
};
use serde::{Deserialize, Serialize};
use tokio::{sync::watch, time::Instant};
use tracing::Instrument;

use crate::{fsutil, log_span, paths::Paths, supervisor::SupervisorHandle};

mod actor;

pub use actor::{UpdaterConfig, UpdaterError, UpdaterHandle, spawn};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The first automatic check runs this long after launch.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(30);
/// Automatic checks repeat about this often, see [`CHECK_JITTER_PERCENT`].
pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Each interval is stretched or shrunk by up to this many percent, so
/// launchers started together do not keep hitting the endpoint together.
pub const CHECK_JITTER_PERCENT: u64 = 10;
/// This close to the estimated halt, a stale last check is worth a warning.
pub const EOS_APPROACH_WINDOW: Duration = Duration::from_secs(28 * DAY.as_secs());
/// A last successful check older than this is stale.
pub const STALE_CHECK_AFTER: Duration = Duration::from_secs(14 * DAY.as_secs());
/// How long an automatic install counts down before it starts.
pub const AUTO_INSTALL_COUNTDOWN: Duration = Duration::from_secs(60);
/// After an update, zebrad must reach `Running` with RPC within this long, counting only the
/// time the computer is awake.
pub const HEALTH_GATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The health gate counts its time limit in steps of at most this long.
const GATE_STEP: Duration = Duration::from_secs(10);
/// A step of the health gate this long or longer by the monotonic clock spans a sleep, which
/// that clock counts on Windows (QueryPerformanceCounter), unlike on Linux and macOS.
const GATE_WAKE_GAP: Duration = Duration::from_secs(60);

/// The updater's record in the config directory.
pub const RECORD_FILE: &str = "updater.json";
/// The marker written just before an update is installed and checked at the
/// next launch.
pub const PENDING_UPDATE_MARKER: &str = "pending_update_check";

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

/// A small seeded pseudo-random source (SplitMix64) for check jitter.
///
/// Not for anything security-related: it only spreads checks out.
#[derive(Clone, Debug)]
pub struct Jitter {
    state: u64,
}

impl Jitter {
    /// A source that yields the same sequence for the same seed.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// `base` plus or minus up to [`CHECK_JITTER_PERCENT`] percent, to the
    /// millisecond.
    pub fn apply(&mut self, base: Duration) -> Duration {
        let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX / 2);
        let span = base_ms / 100 * CHECK_JITTER_PERCENT;
        let offset = self.next_u64() % (2 * span + 1);
        Duration::from_millis(base_ms - span + offset)
    }
}

/// When the next automatic check is due: never in Off mode; otherwise
/// [`FIRST_CHECK_DELAY`] after launch for the first one, then a jittered
/// [`CHECK_INTERVAL`] after the previous attempt.
///
/// Manual checks are not governed by this: the user may always ask.
pub fn next_check(
    mode: UpdateMode,
    launched: Instant,
    last_attempt: Option<Instant>,
    jitter: &mut Jitter,
) -> Option<Instant> {
    match mode {
        UpdateMode::Off => None,
        UpdateMode::Notify | UpdateMode::Auto => Some(match last_attempt {
            None => launched + FIRST_CHECK_DELAY,
            Some(at) => at + jitter.apply(CHECK_INTERVAL),
        }),
    }
}

fn eos_within(eos: Option<&EosInfo>, now: SystemTime, window: Duration) -> bool {
    eos.is_some_and(|eos| launcher_types::eos_within(eos.estimated_time, now, window))
}

/// zebrad's end-of-support warning is on: the estimated halt is within
/// [`EOS_WARNING_WINDOW`], or zebrad already refused to run (`halted`).
pub fn eos_warning_active(eos: Option<&EosInfo>, halted: bool, now: SystemTime) -> bool {
    halted || eos_within(eos, now, EOS_WARNING_WINDOW)
}

/// The UI should warn that update checks are stale: the end of support is
/// within [`EOS_APPROACH_WINDOW`] (or zebrad already halted) and no check
/// succeeded in the last [`STALE_CHECK_AFTER`].
pub fn stale_check_warning(
    last_success: Option<SystemTime>,
    eos: Option<&EosInfo>,
    halted: bool,
    now: SystemTime,
) -> bool {
    if !(halted || eos_within(eos, now, EOS_APPROACH_WINDOW)) {
        return false;
    }
    match last_success {
        None => true,
        Some(at) => now
            .duration_since(at)
            .is_ok_and(|age| age > STALE_CHECK_AFTER),
    }
}

/// What the updater reads zebrad's end of support from
/// ([`crate::registry::RegistryHandle::eos_stats`]).
#[derive(Clone, Debug, PartialEq)]
pub enum EosStats {
    /// No zebrad node is on Mainnet, the only network with an end of support
    /// (a Mainnet node was never added, was removed or moved to Testnet):
    /// none is near, and no node halted at one.
    NoMainnetNode,
    /// The statistics of the running Mainnet zebrad node whose end of
    /// support comes first; `None` while none of them runs, when the last
    /// estimate seen still holds. Boxed: the statistics are large next to the
    /// other variant.
    Mainnet(Option<Box<NodeStats>>),
}

/// Auto mode downloads a found update in the background.
pub fn should_auto_download(mode: UpdateMode, can_install: bool) -> bool {
    mode == UpdateMode::Auto && can_install
}

/// A downloaded update starts its install countdown by itself: Auto mode,
/// at the end-of-support warning, unless the user cancelled the countdown
/// for this version. Otherwise only the user starts an install.
pub fn should_auto_install(
    mode: UpdateMode,
    can_install: bool,
    eos_warning: bool,
    dismissed: bool,
) -> bool {
    mode == UpdateMode::Auto && can_install && eos_warning && !dismissed
}

// ---------------------------------------------------------------------------
// Records on disk
// ---------------------------------------------------------------------------

/// What the updater remembers across launches (`updater.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdaterRecord {
    /// When a check last reached the endpoint.
    pub last_successful_check: Option<SystemTime>,
}

/// `<config_dir>/updater.json`.
pub fn record_path(paths: &Paths) -> PathBuf {
    paths.config_dir().join(RECORD_FILE)
}

/// Loads the record; a missing or unreadable file gives the default.
pub fn load_record(path: &Path) -> UpdaterRecord {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            tracing::warn!(%err, path = %path.display(), "ignoring an unreadable updater record");
            UpdaterRecord::default()
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => UpdaterRecord::default(),
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "could not read the updater record");
            UpdaterRecord::default()
        }
    }
}

/// Saves the record atomically.
pub fn save_record(path: &Path, record: &UpdaterRecord) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    fsutil::write_atomic(path, &json)
}

/// The marker written just before an update is installed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdate {
    /// The launcher version that installed the update.
    pub from_version: String,
    /// The version being installed.
    pub to_version: String,
    /// Whether zebrad was running (or starting) before the update, so the
    /// next launch must bring it back: one node of [`Self::running_nodes`]
    /// was, or the single node of a single-node launcher.
    pub zebrad_was_running: bool,
    /// The nodes that were running, so the next launch brings back and
    /// checks each. Empty in a marker from a single-node launcher, whose node
    /// `zebrad_was_running` covers.
    #[serde(default)]
    pub running_nodes: Vec<NodeId>,
    /// When the marker was written.
    pub written_at: SystemTime,
}

impl PendingUpdate {
    /// The nodes the health gate brings back and checks: those the marker
    /// lists, or for a marker from a single-node launcher whose node was
    /// running, `first`, the node that launcher ran.
    pub fn nodes_to_check(&self, first: Option<&NodeId>) -> Vec<NodeId> {
        if !self.running_nodes.is_empty() {
            self.running_nodes.clone()
        } else if self.zebrad_was_running {
            first.into_iter().cloned().collect()
        } else {
            Vec::new()
        }
    }
}

/// `<config_dir>/pending_update_check`.
pub fn marker_path(paths: &Paths) -> PathBuf {
    paths.config_dir().join(PENDING_UPDATE_MARKER)
}

/// Writes the marker atomically.
pub fn write_marker(path: &Path, pending: &PendingUpdate) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(pending).map_err(io::Error::other)?;
    fsutil::write_atomic(path, &json)
}

/// Reads the marker. `Ok(None)` when there is none; an unreadable marker is
/// an `InvalidData` error.
pub fn read_marker(path: &Path) -> io::Result<Option<PendingUpdate>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Removes the marker; a missing marker is fine.
pub fn clear_marker(path: &Path) -> io::Result<()> {
    fsutil::remove_if_exists(path)
}

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

/// A newer release announced by the update endpoint.
#[derive(Clone, Debug)]
pub struct FoundUpdate<R> {
    /// Its version.
    pub version: String,
    /// Its release notes.
    pub notes: Option<String>,
    /// When it was published.
    pub pub_date: Option<SystemTime>,
    /// The backend's handle for downloading and installing it.
    pub release: R,
}

/// Progress callback for [`UpdateBackend::download`]: bytes in this chunk,
/// and the total size when known.
pub type OnChunk = Box<dyn FnMut(usize, Option<u64>) + Send>;

/// The network and installer side of updates. The Tauri app implements it
/// with `tauri-plugin-updater`; tests use a fake.
///
/// Only [`UpdateBackend::check`] and [`UpdateBackend::download`] make
/// network requests.
pub trait UpdateBackend: Send + Sync + 'static {
    /// A found release, as the backend needs it to download and install.
    type Release: Clone + Send + Sync + 'static;

    /// Whether this installation can replace itself. False for the `.deb`
    /// package, whose updates need root and go through the package manager,
    /// and where the launcher's folder cannot be written
    /// ([`install_folder_writable`]).
    fn can_install(&self) -> bool;

    /// Asks the endpoint for a release newer than the running one.
    fn check(
        &self,
    ) -> impl Future<Output = Result<Option<FoundUpdate<Self::Release>>, String>> + Send;

    /// Downloads the release's package.
    fn download(
        &self,
        release: &Self::Release,
        on_chunk: OnChunk,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send;

    /// Checks the package's signature against the public key built into
    /// the app (and, when configured, the signed version). This hashes the
    /// whole package, so the actor calls it on the blocking pool, once per
    /// install, before zebrad is stopped.
    fn verify(&self, release: &Self::Release, bytes: &[u8]) -> Result<(), String>;

    /// Installs the package. On Windows this ends the process when the
    /// installer starts.
    fn install(
        &self,
        release: &Self::Release,
        bytes: Arc<Vec<u8>>,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Relaunches the app after a successful install.
    fn restart(&self);
}

/// Whether an update can replace the launcher in `folder`, the folder that
/// holds the AppImage or the macOS `.app` bundle: the installer moves the
/// launcher out of that folder and writes the new one in its place. A folder
/// on a read-only volume never can be written: a mounted disk image, or the
/// read-only copy macOS runs a quarantined app from (App Translocation). A
/// folder this user may not write, such as `/opt`, can be with
/// `admin_prompt`, where the installer asks for an administrator's password
/// (macOS), and cannot without (the AppImage).
///
/// Asked before Install is offered: an install that cannot succeed would
/// stop every node for nothing. Always true where neither installer runs.
pub fn install_folder_writable(folder: &Path, admin_prompt: bool) -> bool {
    #[cfg(unix)]
    let access =
        nix::unistd::access(folder, nix::unistd::AccessFlags::W_OK).map_err(io::Error::from);
    #[cfg(not(unix))]
    let access: io::Result<()> = Ok(());
    let writable = folder_writable(&access, admin_prompt);
    if let Err(err) = &access
        && !writable
    {
        tracing::info!(
            folder = %folder.display(),
            %err,
            "the launcher cannot update itself in its folder"
        );
    }
    writable
}

/// [`install_folder_writable`] from the answer to whether the folder can be
/// written.
fn folder_writable(access: &io::Result<()>, admin_prompt: bool) -> bool {
    match access {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => admin_prompt,
        Err(_) => false,
    }
}

/// What the updater needs from the zebrad supervisor.
pub trait NodeControl: Clone + Send + Sync + 'static {
    /// The supervisor's status.
    fn watch_status(&self) -> watch::Receiver<Status>;
    /// RPC stats for the post-update zebrad version check. Supervisor-only
    /// controls retain the status-only health gate.
    fn watch_stats(&self) -> Option<watch::Receiver<Option<NodeStats>>> {
        None
    }
    /// How long [`Self::stop`] may take before the updater gives up on it:
    /// the supervisor's [`SupervisorHandle::shutdown_cap`], which outlasts
    /// its escalation to a kill.
    fn shutdown_cap(&self) -> Duration;
    /// Stops zebrad gracefully (then by force after the grace period) and
    /// waits until it exited.
    fn stop(&self) -> impl Future<Output = Result<(), String>> + Send;
    /// Saves what the exit flow would, once [`Self::stop`] returned and
    /// before the install, which on Windows ends Zeal without that flow.
    /// Outside [`Self::shutdown_cap`], so it bounds its own wait. Nothing by
    /// default.
    fn before_install(&self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
    /// Lets zebrad start again after [`Self::stop`], which may refuse starts until the install
    /// ends: called when the install failed or never began, before [`Self::start`] brings
    /// back what ran. Nothing by default.
    fn allow_starts(&self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
    /// Starts zebrad and waits until its RPC answers (phase `Running`), or at
    /// most [`START_REPLY_WAIT`](crate::supervisor::START_REPLY_WAIT) with
    /// zebrad still `Starting`.
    fn start(&self) -> impl Future<Output = Result<(), String>> + Send;
    /// The nodes that run now, or will without the user, for
    /// [`PendingUpdate::running_nodes`]; asked right before [`Self::stop`].
    /// None for a single node, which `zebrad_was_running` covers. A herd
    /// answers from each node's own status, which is what counts: its folded
    /// [`Self::watch_status`] can lag behind a node that just stopped.
    fn running_nodes(&self) -> Option<Vec<NodeId>> {
        None
    }
}

impl NodeControl for SupervisorHandle {
    fn watch_status(&self) -> watch::Receiver<Status> {
        SupervisorHandle::watch_status(self)
    }

    fn shutdown_cap(&self) -> Duration {
        SupervisorHandle::shutdown_cap(self)
    }

    async fn stop(&self) -> Result<(), String> {
        SupervisorHandle::stop(self)
            .await
            .map_err(|err| err.to_string())
    }

    async fn start(&self) -> Result<(), String> {
        SupervisorHandle::start(self)
            .await
            .map_err(|err| err.to_string())
    }
}

// ---------------------------------------------------------------------------
// Health gate
// ---------------------------------------------------------------------------

fn health_failure(
    pending: &PendingUpdate,
    current_version: &str,
    releases_url: &str,
    message: String,
    recovery: Vec<RecoveryAction>,
) -> UpdateHealthFailure {
    // A newer launcher than the update's, which the user installed since, counts as updated:
    // a failure then is its node's, on the version that runs.
    let newer = update_reached(&pending.to_version, current_version)
        && !versions_match(&pending.to_version, current_version);
    UpdateHealthFailure {
        expected_version: if newer {
            current_version.to_string()
        } else {
            pending.to_version.clone()
        },
        running_version: current_version.to_string(),
        message,
        recovery,
        releases_url: releases_url.to_string(),
        node: None,
    }
}

/// What to offer when zebrad is unhealthy on the new version: its
/// configuration may no longer suit it.
fn unhealthy_recovery() -> Vec<RecoveryAction> {
    vec![
        RecoveryAction::OpenLogs,
        RecoveryAction::ResetConfig,
        RecoveryAction::OpenReleasesPage,
    ]
}

/// Checks that the launcher came back healthy after the update in `pending`:
/// it runs the new version (or a newer one the user installed since) and, if
/// zebrad was running before, zebrad reaches `Running` with an RPC address
/// within `timeout` of the time the computer is awake: a sleep during the
/// check does not use it up.
///
/// A zebrad left by an earlier launcher run (`Status::stale`) is not a
/// failure of the update: the gate waits for the user to resolve it, and the
/// time limit restarts once a start goes ahead. If it is still there at the
/// limit, or it exited by itself and the node is still stopped, the failure
/// names it and offers only the logs. Neither is a stop the user
/// asks for during the check (`Status::last_stop` changes with an exit the
/// stop asked for, and zebrad is `Stopped`), which may also precede the node's
/// removal: a node still stopped that way when the time is up, or removed,
/// passes. A restart passes through that stop too, so a node started again is
/// still checked, within the same time limit.
///
/// A launcher still on the old version means the install did not complete
/// (the marker is written right before it): that is reported with the logs
/// and the releases page only, since zebrad's configuration is not the cause.
///
/// This compatibility entry point does not check zebrad's version. The gates
/// created by [`run_health_gate`] also check RPC stats when the node provides
/// them: they wait, within the same time limit, for stats that carry zebrad's
/// version, since stats published after a failed first `getinfo` carry none.
pub async fn health_gate(
    pending: &PendingUpdate,
    current_version: &str,
    status: watch::Receiver<Status>,
    timeout: Duration,
    releases_url: &str,
) -> Result<(), UpdateHealthFailure> {
    health_gate_inner(
        pending,
        current_version,
        status,
        None,
        timeout,
        releases_url,
    )
    .await
}

async fn health_gate_inner(
    pending: &PendingUpdate,
    current_version: &str,
    mut status: watch::Receiver<Status>,
    mut zebrad: Option<(ZebradChannel, watch::Receiver<Option<NodeStats>>)>,
    timeout: Duration,
    releases_url: &str,
) -> Result<(), UpdateHealthFailure> {
    let fail = |message: String| {
        health_failure(
            pending,
            current_version,
            releases_url,
            message,
            unhealthy_recovery(),
        )
    };
    if !update_reached(&pending.to_version, current_version) {
        return Err(health_failure(
            pending,
            current_version,
            releases_url,
            format!(
                "The update to {} did not complete; Zeal {current_version} is still running.",
                pending.to_version
            ),
            vec![RecoveryAction::OpenLogs, RecoveryAction::OpenReleasesPage],
        ));
    }
    if !pending.zebrad_was_running {
        return Ok(());
    }
    // The awake time left, counted up to `counted_to`.
    let mut left = timeout;
    let mut counted_to = Instant::now();
    let mut stale: Option<StaleProcessInfo> = None;
    // A stale zebrad that blocked the start and has since exited, while the node stays
    // stopped: nothing starts it again by itself.
    let mut blocked: Option<StaleProcessInfo> = None;
    let mut stats_open = zebrad.is_some();
    // A stop recorded after this is one the user asked for during the check; an exit recorded
    // after it, without such a stop, is zebrad stopping by itself.
    let (stop_before, exit_before) = {
        let status = status.borrow();
        (status.last_stop.clone(), status.last_exit.clone())
    };
    loop {
        let running_with_rpc;
        {
            let status = status.borrow_and_update();
            match &status.phase {
                Phase::Running if status.rpc_addr.is_some() => running_with_rpc = true,
                // Stopped by the user during the check, which a restart also passes through:
                // decided when the time is up or the node is removed.
                Phase::Stopped if user_stopped(&status, stop_before.as_ref()) => {
                    running_with_rpc = false
                }
                // zebrad exited 0 by itself, which the supervisor does not restart: it will not
                // come up.
                Phase::Stopped if status.last_exit != exit_before => {
                    return Err(fail(match &status.last_exit {
                        Some(exit) => failed_message(exit.class, Some(exit)),
                        None => "zebrad stopped after the update.".to_string(),
                    }));
                }
                // Not a configuration problem: only a newer release helps.
                Phase::Failed {
                    class: ExitClass::EosHalt,
                } => {
                    return Err(health_failure(
                        pending,
                        current_version,
                        releases_url,
                        "zebrad is past its end of support; update required.".to_string(),
                        vec![RecoveryAction::OpenReleasesPage],
                    ));
                }
                Phase::Failed { class } => {
                    return Err(fail(failed_message(*class, status.last_exit.as_ref())));
                }
                _ => running_with_rpc = false,
            }
            // A zebrad from an earlier launcher run blocks the start. That is
            // not the update's fault: the user was told (`stale_process`) and
            // decides. Once a start goes ahead, zebrad gets the full time
            // again. The status also stops showing it when it exits by itself,
            // and then the node stays stopped until the user starts it.
            if let Some(gone) = stale.take_if(|_| status.stale.is_none()) {
                blocked = Some(gone);
            }
            let stopped = matches!(status.phase, Phase::Stopped);
            if blocked.is_some() && (!stopped || status.stale.is_some()) {
                if !stopped {
                    left = timeout;
                    counted_to = Instant::now();
                }
                blocked = None;
            }
            stale = status.stale.clone();
        }
        let waiting_for_version = running_with_rpc && zebrad.is_some();
        if running_with_rpc {
            let Some((channel, stats)) = zebrad.as_mut() else {
                return Ok(());
            };
            // The monitor publishes its first stats once getinfo was asked, also when that
            // failed: an empty version is one zebrad has not reported yet, asked again later.
            let reported = stats
                .borrow_and_update()
                .as_ref()
                .map(|stats| stats.zebrad_version.clone())
                .filter(|version| !version.is_empty());
            if let Some(actual) = reported {
                return if channel.version_matches(&actual) {
                    Ok(())
                } else {
                    Err(health_failure(
                        pending,
                        current_version,
                        releases_url,
                        format!(
                            "zebrad version mismatch on the {} channel: expected {}, actual {} \
                             (reported by RPC).",
                            channel.as_str(),
                            channel.version(),
                            actual
                        ),
                        vec![RecoveryAction::OpenLogs, RecoveryAction::OpenReleasesPage],
                    ))
                };
            }
            if !stats_open {
                return Err(health_failure(
                    pending,
                    current_version,
                    releases_url,
                    format!(
                        "zebrad RPC stats stopped before the running version could be checked \
                         against the {} channel (expected {}).",
                        channel.as_str(),
                        channel.version()
                    ),
                    vec![RecoveryAction::OpenLogs],
                ));
            }
        }
        tokio::select! {
            changed = status.changed() => if changed.is_err() {
                // A removal ends the node's supervisor, which closes its status.
                if user_stopped(&status.borrow(), stop_before.as_ref()) {
                    tracing::info!("zebrad was stopped and removed during the post-update check");
                    return Ok(());
                }
                return Err(fail(
                    "The zebrad supervisor stopped before zebrad was running.".to_string(),
                ));
            },
            changed = async {
                match zebrad.as_mut() {
                    Some((_, stats)) => stats.changed().await,
                    None => std::future::pending().await,
                }
            }, if stats_open => {
                stats_open = changed.is_ok();
            },
            () = tokio::time::sleep_until(counted_to + left.min(GATE_STEP)) => {
                let now = Instant::now();
                let step = now.saturating_duration_since(counted_to);
                counted_to = now;
                // While the computer is awake this fires at most GATE_STEP after the last
                // count, so a step of GATE_WAKE_GAP or more spans a sleep: it counts nothing.
                if step < GATE_WAKE_GAP {
                    left = left.saturating_sub(step);
                }
                if !left.is_zero() {
                    continue;
                }
                if user_stopped(&status.borrow(), stop_before.as_ref()) {
                    tracing::info!("zebrad was stopped during the post-update check");
                    return Ok(());
                }
                return Err(match (&stale, &blocked) {
                    (Some(stale), _) => health_failure(
                        pending,
                        current_version,
                        releases_url,
                        format!(
                            "zebrad could not start after the update: a zebrad from an earlier \
                             launcher run is still running (pid {}, {}). Stop it, or start zebrad \
                             and let the launcher stop it.",
                            stale.pid, stale.binary
                        ),
                        vec![RecoveryAction::OpenLogs],
                    ),
                    (None, Some(gone)) => health_failure(
                        pending,
                        current_version,
                        releases_url,
                        format!(
                            "zebrad was not started after the update: a zebrad from an earlier \
                             launcher run (pid {}, {}) blocked its start and has since exited. \
                             Start the node.",
                            gone.pid, gone.binary
                        ),
                        vec![RecoveryAction::OpenLogs],
                    ),
                    (None, None) if waiting_for_version => fail(format!(
                        "zebrad reached Running with RPC but did not report its version within {} \
                         minutes after the update.",
                        timeout.as_secs() / 60
                    )),
                    (None, None) => fail(format!(
                        "zebrad did not reach Running with RPC within {} minutes after the update.",
                        timeout.as_secs() / 60
                    )),
                });
            }
        }
    }
}

/// Whether zebrad is `Stopped` by a stop the user asked for during the post-update check: a
/// stop recorded since `stop_before`, the one when the check began, that also ended the last
/// run. A run that zebrad ended by itself after such a stop records no stop of its own.
fn user_stopped(status: &Status, stop_before: Option<&StopReport>) -> bool {
    matches!(status.phase, Phase::Stopped)
        && status.last_stop.as_ref() != stop_before
        && status.last_exit.as_ref().is_some_and(|exit| exit.requested)
}

fn versions_match(a: &str, b: &str) -> bool {
    a.trim_start_matches('v') == b.trim_start_matches('v')
}

/// Whether the launcher at `current` is past the update to `to`: it runs that version, or a
/// newer one the user installed since.
fn update_reached(to: &str, current: &str) -> bool {
    versions_match(to, current) || launcher_types::semver_newer(current, to).unwrap_or(false)
}

fn failed_message(class: ExitClass, exit: Option<&launcher_types::ExitInfo>) -> String {
    let detail = exit
        .and_then(|exit| exit.detail.as_deref())
        .map(|detail| format!(": {detail}"))
        .unwrap_or_default();
    format!("zebrad stopped after the update ({class:?}){detail}.")
}

/// A node the health gate checks ([`run_health_gate`]).
pub struct GateNode<N> {
    /// The node.
    pub node: N,
    /// Its id, which a failure of this node carries.
    pub id: NodeId,
    /// The program whose version the running node must report.
    pub program: NodeProgram,
    /// Start it first when it was running before the update: the launcher
    /// will not start it by itself.
    pub start: bool,
    /// Its name, to say which node failed when the gate checks several.
    pub name: Option<String>,
}

/// Runs the health gate if the marker at `marker` exists, then removes it.
///
/// `nodes` picks from the marker the nodes to check: every node that was
/// running before the update. Each one whose [`GateNode::start`] is set is
/// started first when zebrad was running, also when the update did not
/// complete, since the update stopped it. The nodes are checked side by side,
/// including each program channel's expected zebrad version when RPC stats are
/// available. The first failure is the result, with the node's id and its
/// message led by the node's name when there is one, unless the update itself
/// did not complete. Without a node to check, only the version is. What
/// it logs about one node (a refused start, the user's stop, the failure)
/// names that node, so it reaches the node's log.
/// Returns `None` when there was no marker.
pub async fn run_health_gate<N: NodeControl>(
    marker: &Path,
    current_version: &str,
    nodes: impl FnOnce(&PendingUpdate) -> Vec<GateNode<N>>,
    timeout: Duration,
    releases_url: &str,
) -> Option<Result<(), UpdateHealthFailure>> {
    let pending = match read_marker(marker) {
        Ok(Some(pending)) => pending,
        Ok(None) => return None,
        Err(err) => {
            tracing::warn!(%err, "ignoring an unreadable pending-update marker");
            let _ = clear_marker(marker);
            return None;
        }
    };
    tracing::info!(
        from = %pending.from_version,
        to = %pending.to_version,
        "checking the launcher's health after an update"
    );
    let nodes = nodes(&pending);
    let result = if nodes.is_empty() {
        // Nothing to bring back: only the version counts.
        let idle = PendingUpdate {
            zebrad_was_running: false,
            ..pending.clone()
        };
        let status = watch::channel(Status::default()).1;
        health_gate(&idle, current_version, status, timeout, releases_url).await
    } else {
        // A launcher still on the old version concerns every node.
        let completed = update_reached(&pending.to_version, current_version);
        let mut gates = tokio::task::JoinSet::new();
        for GateNode {
            node,
            id,
            program,
            start,
            name,
        } in nodes
        {
            // What the gate logs about the node goes to its log: a refused
            // start (the first run not done, the node's data being changed)
            // adds no line of its supervisor.
            let span = log_span::node_span(&id);
            if start && pending.zebrad_was_running {
                // The gate below reports a failure to reach Running.
                let node = node.clone();
                tokio::spawn(
                    async move {
                        if let Err(err) = node.start().await {
                            tracing::warn!(%err, "zebrad did not start after the update");
                        }
                    }
                    .instrument(span.clone()),
                );
            }
            // A release or a picked file is not this update's: no version to expect.
            let zebrad = program.channel().zip(node.watch_stats());
            let (pending, version, url) = (
                pending.clone(),
                current_version.to_string(),
                releases_url.to_string(),
            );
            gates.spawn(
                async move {
                    health_gate_inner(
                        &pending,
                        &version,
                        node.watch_status(),
                        zebrad,
                        timeout,
                        &url,
                    )
                    .await
                    .map_err(|mut failure| {
                        if completed {
                            if let Some(name) = name {
                                failure.message = format!("{name}: {}", failure.message);
                            }
                            failure.node = Some(id);
                        }
                        failure
                    })
                }
                .instrument(span),
            );
        }
        let mut result = Ok(());
        while let Some(gate) = gates.join_next().await {
            match gate {
                Ok(Ok(())) => {}
                Ok(Err(failure)) => {
                    result = Err(failure);
                    gates.abort_all();
                    break;
                }
                Err(err) => tracing::warn!(%err, "a health gate task failed"),
            }
        }
        result
    };
    if let Err(err) = clear_marker(marker) {
        tracing::warn!(%err, "could not remove the pending-update marker");
    }
    match &result {
        Ok(()) => tracing::info!(version = %current_version, "the update came back healthy"),
        // About the node that failed, if one did.
        Err(failure) => tracing::error!(
            node = failure.node.as_ref().map(tracing::field::display),
            message = %failure.message,
            "the update did not come back healthy"
        ),
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use launcher_types::ExitInfo;

    use super::*;
    use crate::log_span::testing::{Routed, capture, received};

    const T: Duration = Duration::from_secs(10);

    fn eos_in(days: u64, now: SystemTime) -> EosInfo {
        EosInfo {
            block_height: 3_000_000,
            estimated_time: now + DAY * days as u32,
        }
    }

    /// An AppImage in a folder like `/opt`, which only root may write: the
    /// install would fail after every node was stopped for it.
    #[cfg(unix)]
    #[test]
    fn an_update_cannot_replace_a_launcher_in_a_folder_it_cannot_write() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("opt");
        fs::create_dir(&folder).expect("create the folder");
        fs::write(folder.join("Zeal.AppImage"), b"").expect("write the AppImage");
        assert!(install_folder_writable(&folder, false));

        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).expect("chmod");
        // Root writes any folder whose volume is not read-only.
        let root = fs::write(folder.join("probe"), b"").is_ok();
        if !root {
            assert!(
                !install_folder_writable(&folder, false),
                "the AppImage cannot be moved out of its folder"
            );
            assert!(
                install_folder_writable(&folder, true),
                "macOS asks for an administrator's password instead"
            );
        }
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).expect("chmod back");

        // A folder that is gone cannot be written, with any password.
        assert!(!install_folder_writable(&dir.path().join("gone"), true));
    }

    /// A mounted disk image, or the read-only copy macOS runs a quarantined
    /// app from: no password makes it writable.
    #[test]
    fn a_read_only_volume_never_takes_an_update() {
        let read_only = || Err(io::Error::from(io::ErrorKind::ReadOnlyFilesystem));
        assert!(!folder_writable(&read_only(), true));
        assert!(!folder_writable(&read_only(), false));
        let denied = || Err(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(folder_writable(&denied(), true));
        assert!(!folder_writable(&denied(), false));
        assert!(folder_writable(&Ok(()), false));
    }

    #[test]
    fn off_mode_never_schedules_a_check() {
        let launched = Instant::now();
        let mut jitter = Jitter::new(1);
        assert_eq!(
            next_check(UpdateMode::Off, launched, None, &mut jitter),
            None
        );
        assert_eq!(
            next_check(UpdateMode::Off, launched, Some(launched), &mut jitter),
            None
        );
    }

    #[test]
    fn first_check_at_launch_plus_30s_then_every_6h_with_jitter() {
        let launched = Instant::now();
        let mut jitter = Jitter::new(7);
        for mode in [UpdateMode::Notify, UpdateMode::Auto] {
            assert_eq!(
                next_check(mode, launched, None, &mut jitter),
                Some(launched + FIRST_CHECK_DELAY)
            );
        }
        let low = CHECK_INTERVAL.mul_f64(0.9);
        let high = CHECK_INTERVAL.mul_f64(1.1);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let at = next_check(UpdateMode::Notify, launched, Some(launched), &mut jitter)
                .expect("scheduled");
            let delay = at - launched;
            assert!(delay >= low && delay <= high, "{delay:?}");
            seen.insert(delay);
        }
        assert!(
            seen.len() > 900,
            "jitter should vary: {} values",
            seen.len()
        );
    }

    #[test]
    fn jitter_is_deterministic_per_seed() {
        let a: Vec<_> = (0..5)
            .scan(Jitter::new(42), |j, _| Some(j.apply(CHECK_INTERVAL)))
            .collect();
        let b: Vec<_> = (0..5)
            .scan(Jitter::new(42), |j, _| Some(j.apply(CHECK_INTERVAL)))
            .collect();
        let c: Vec<_> = (0..5)
            .scan(Jitter::new(43), |j, _| Some(j.apply(CHECK_INTERVAL)))
            .collect();
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn eos_warning_window() {
        let now = SystemTime::now();
        assert!(!eos_warning_active(None, false, now));
        assert!(eos_warning_active(None, true, now));
        assert!(!eos_warning_active(Some(&eos_in(15, now)), false, now));
        assert!(eos_warning_active(Some(&eos_in(14, now)), false, now));
        assert!(eos_warning_active(Some(&eos_in(1, now)), false, now));
        let past = EosInfo {
            block_height: 1,
            estimated_time: now - DAY,
        };
        assert!(eos_warning_active(Some(&past), false, now));
    }

    #[test]
    fn stale_check_warning_only_near_eos() {
        let now = SystemTime::now();
        let recent = Some(now - DAY);
        let old = Some(now - DAY * 15);
        let near = eos_in(20, now);
        let far = eos_in(40, now);
        // Far from EOS: never.
        assert!(!stale_check_warning(None, Some(&far), false, now));
        assert!(!stale_check_warning(old, None, false, now));
        // Near EOS: only when the last success is old or missing.
        assert!(stale_check_warning(None, Some(&near), false, now));
        assert!(stale_check_warning(old, Some(&near), false, now));
        assert!(!stale_check_warning(recent, Some(&near), false, now));
        // Halted counts as near.
        assert!(stale_check_warning(old, None, true, now));
    }

    #[test]
    fn auto_install_needs_auto_mode_eos_and_no_dismissal() {
        use UpdateMode::*;
        assert!(should_auto_install(Auto, true, true, false));
        assert!(!should_auto_install(Auto, true, false, false));
        assert!(!should_auto_install(Auto, true, true, true));
        assert!(!should_auto_install(Auto, false, true, false));
        assert!(!should_auto_install(Notify, true, true, false));
        assert!(!should_auto_install(Off, true, true, false));
        assert!(should_auto_download(Auto, true));
        assert!(!should_auto_download(Auto, false));
        assert!(!should_auto_download(Notify, true));
        assert!(!should_auto_download(Off, true));
    }

    #[test]
    fn record_and_marker_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");

        let record_file = record_path(&paths);
        assert_eq!(load_record(&record_file), UpdaterRecord::default());
        let record = UpdaterRecord {
            last_successful_check: Some(
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            ),
        };
        save_record(&record_file, &record).expect("save");
        assert_eq!(load_record(&record_file), record);
        fs::write(&record_file, b"{not json").expect("corrupt");
        assert_eq!(load_record(&record_file), UpdaterRecord::default());

        let marker = marker_path(&paths);
        assert!(marker.ends_with(PENDING_UPDATE_MARKER));
        assert_eq!(read_marker(&marker).expect("read"), None);
        let pending = pending("0.2.0", true);
        write_marker(&marker, &pending).expect("write");
        assert_eq!(read_marker(&marker).expect("read"), Some(pending));
        clear_marker(&marker).expect("clear");
        clear_marker(&marker).expect("clear again");
        assert_eq!(read_marker(&marker).expect("read"), None);
    }

    fn pending(to: &str, was_running: bool) -> PendingUpdate {
        PendingUpdate {
            from_version: "0.1.0".into(),
            to_version: to.into(),
            zebrad_was_running: was_running,
            running_nodes: Vec::new(),
            written_at: SystemTime::UNIX_EPOCH,
        }
    }

    fn running() -> Status {
        Status {
            phase: Phase::Running,
            rpc_addr: Some(SocketAddr::from(([127, 0, 0, 1], 8232))),
            ..Status::default()
        }
    }

    fn rpc_stats(version: &str) -> NodeStats {
        NodeStats {
            best: None,
            height: 1,
            estimated_height: 1,
            verification_progress: 1.0,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: version.into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: SystemTime::UNIX_EPOCH,
        }
    }

    async fn version_gate_result(
        channel: ZebradChannel,
        reported: &str,
    ) -> Result<(), UpdateHealthFailure> {
        let (_status_tx, status) = watch::channel(running());
        let (_stats_tx, stats) = watch::channel(Some(rpc_stats(reported)));
        tokio::time::timeout(
            T,
            health_gate_inner(
                &pending("0.2.0", true),
                "0.2.0",
                status,
                Some((channel, stats)),
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time")
    }

    async fn check_channel_version_gate(channel: ZebradChannel) {
        let expected = channel.version();
        assert!(channel.version_matches(&format!("v{expected}")));
        let with_metadata = format!("{expected}+build.7");
        assert!(channel.version_matches(&with_metadata));
        assert_eq!(version_gate_result(channel, &with_metadata).await, Ok(()));

        let with_commit = format!("{expected}+git.{}", channel.short_commit());
        assert!(channel.version_matches(&with_commit));
        assert_eq!(version_gate_result(channel, &with_commit).await, Ok(()));

        let other = ZebradChannel::ALL
            .into_iter()
            .find(|other| *other != channel)
            .expect("another channel");
        let wrong_commit = format!("{expected}+git.{}", other.short_commit());
        assert!(!channel.version_matches(&wrong_commit));
        let failure = version_gate_result(channel, &wrong_commit)
            .await
            .expect_err("same zebrad base version but another channel's commit");
        assert!(failure.message.contains(channel.as_str()));
        assert!(failure.message.contains(expected));
        assert!(failure.message.contains(&wrong_commit));

        let actual = "0.0.1";
        assert!(!channel.version_matches(actual));
        let failure = version_gate_result(channel, actual)
            .await
            .expect_err("wrong zebrad base version");
        assert!(failure.message.contains(channel.as_str()));
        assert!(failure.message.contains(expected));
        assert!(failure.message.contains(actual));
    }

    #[tokio::test]
    async fn stable_gate_checks_its_own_zebrad_version() {
        check_channel_version_gate(ZebradChannel::Stable).await;
    }

    #[tokio::test]
    async fn beta_gate_checks_its_own_zebrad_version() {
        check_channel_version_gate(ZebradChannel::Beta).await;
    }

    #[tokio::test]
    async fn nightly_gate_checks_its_own_zebrad_version() {
        check_channel_version_gate(ZebradChannel::Nightly).await;
    }

    /// Sweep 2 T11: zebrad's first getinfo fails (it times out while zebrad upgrades its
    /// state), so the monitor publishes its first stats with no version. The gate waits for
    /// the next getinfo, a minute later, instead of calling the right version a mismatch; a
    /// version that never comes fails at the time limit.
    #[tokio::test(start_paused = true)]
    async fn a_first_getinfo_that_failed_is_not_a_version_mismatch() {
        let channel = ZebradChannel::Stable;
        let gate = |stats| {
            let (status_tx, status) = watch::channel(running());
            tokio::spawn(async move {
                let result = health_gate_inner(
                    &pending("0.2.0", true),
                    "0.2.0",
                    status,
                    Some((channel, stats)),
                    HEALTH_GATE_TIMEOUT,
                    "u",
                )
                .await;
                drop(status_tx);
                result
            })
        };

        let (stats_tx, stats) = watch::channel(Some(rpc_stats("")));
        let checked = gate(stats);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!checked.is_finished(), "{:?}", checked.await);
        stats_tx.send_replace(Some(rpc_stats(channel.version())));
        let result = tokio::time::timeout(T, checked)
            .await
            .expect("in time")
            .expect("gate task");
        assert_eq!(result, Ok(()));

        let (_stats_tx, stats) = watch::channel(Some(rpc_stats("")));
        let failure = tokio::time::timeout(HEALTH_GATE_TIMEOUT + T, gate(stats))
            .await
            .expect("in time")
            .expect("gate task")
            .expect_err("no version within the time limit");
        assert!(
            failure.message.contains("did not report its version"),
            "{}",
            failure.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn gate_passes_when_zebrad_reaches_running_with_rpc() {
        let (tx, rx) = watch::channel(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        // Running without RPC is not enough.
        tx.send_replace(Status {
            phase: Phase::Running,
            ..Status::default()
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        tx.send_replace(running());
        let result = tokio::time::timeout(T, gate)
            .await
            .expect("in time")
            .expect("join");
        assert_eq!(result, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn gate_fails_after_five_minutes() {
        let (_tx, rx) = watch::channel(Status::default());
        let result = tokio::time::timeout(
            HEALTH_GATE_TIMEOUT + T,
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "https://r",
            ),
        )
        .await
        .expect("in time");
        let failure = result.expect_err("times out");
        assert_eq!(failure.expected_version, "0.2.0");
        assert_eq!(failure.releases_url, "https://r");
        assert_eq!(
            failure.recovery,
            vec![
                RecoveryAction::OpenLogs,
                RecoveryAction::ResetConfig,
                RecoveryAction::OpenReleasesPage
            ]
        );
        assert!(failure.message.contains("5 minutes"), "{}", failure.message);
    }

    /// Sweep 2 T2: the computer sleeps for an hour one minute into the check, while zebrad
    /// opens its database. Windows' monotonic clock (QueryPerformanceCounter) counts the
    /// sleep, so at the wake every timer that came due in it fires. zebrad, which comes up 3
    /// minutes after the wake, still passes.
    #[tokio::test(start_paused = true)]
    async fn a_sleep_during_the_check_does_not_use_up_its_time() {
        let (tx, rx) = watch::channel(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        // The sleep, as Windows' clock counts it.
        tokio::time::advance(Duration::from_secs(60 * 60)).await;
        tokio::time::sleep(Duration::from_secs(3 * 60)).await;
        tx.send_replace(running());
        let result = tokio::time::timeout(T, gate)
            .await
            .expect("in time")
            .expect("join");
        assert_eq!(result, Ok(()));
    }

    /// The time limit still holds across such a sleep: it counts the awake time on both
    /// sides of it, so a node that never comes up fails about 4 minutes after the wake.
    #[tokio::test(start_paused = true)]
    async fn the_time_limit_counts_the_awake_time_around_a_sleep() {
        let (_tx, rx) = watch::channel(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        tokio::time::advance(Duration::from_secs(60 * 60)).await;
        let woke = Instant::now();
        let failure = tokio::time::timeout(HEALTH_GATE_TIMEOUT + T, gate)
            .await
            .expect("in time")
            .expect("join")
            .expect_err("never Running");
        assert!(
            failure
                .message
                .contains("did not reach Running with RPC within 5 minutes"),
            "{}",
            failure.message
        );
        // The step of the gate's timer that the sleep falls in counts nothing.
        let after_wake = woke.elapsed();
        assert!(
            after_wake >= Duration::from_secs(4 * 60)
                && after_wake <= Duration::from_secs(4 * 60 + 10),
            "{after_wake:?}"
        );
    }

    /// The status a stop the user asked for leaves: `Stopped`, with the stop recorded.
    fn stopped_by_the_user() -> Status {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        Status {
            last_exit: Some(launcher_types::ExitInfo {
                code: Some(0),
                class: ExitClass::Clean,
                detail: None,
                at,
                requested: true,
                spawned: true,
            }),
            last_stop: Some(launcher_types::StopReport {
                requested_at: at,
                exited_at: at,
                forced: false,
            }),
            ..Status::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_the_user_stops_or_removes_during_the_check_is_not_a_failure() {
        for removed in [false, true] {
            let (tx, rx) = watch::channel(Status {
                phase: Phase::Starting,
                ..Status::default()
            });
            let gate = tokio::spawn(async move {
                health_gate(
                    &pending("0.2.0", true),
                    "0.2.0",
                    rx,
                    HEALTH_GATE_TIMEOUT,
                    "https://r",
                )
                .await
            });
            tokio::task::yield_now().await;
            tx.send_replace(Status {
                phase: Phase::Stopping,
                ..Status::default()
            });
            tokio::task::yield_now().await;
            tx.send_replace(stopped_by_the_user());
            if removed {
                // A removal ends the node's supervisor, which closes its status.
                drop(tx);
                let result = tokio::time::timeout(HEALTH_GATE_TIMEOUT + T, gate)
                    .await
                    .expect("in time")
                    .expect("join");
                assert_eq!(result, Ok(()), "removed");
            } else {
                let result = tokio::time::timeout(HEALTH_GATE_TIMEOUT + T, gate)
                    .await
                    .expect("in time")
                    .expect("join");
                assert_eq!(result, Ok(()), "stopped");
                drop(tx);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_from_before_the_check_does_not_end_it() {
        // Stopped when the check begins, with a stop recorded earlier: it still
        // waits for the node to run.
        let (_tx, rx) = watch::channel(stopped_by_the_user());
        let result = tokio::time::timeout(
            HEALTH_GATE_TIMEOUT + T,
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "https://r",
            ),
        )
        .await
        .expect("in time");
        let failure = result.expect_err("times out");
        assert!(failure.message.contains("5 minutes"), "{}", failure.message);
    }

    /// A restart (the Restart command, or a config save) stops the node and starts it again,
    /// passing through `Stopped` with a new stop recorded: the node is still checked, within
    /// the time limit the check began with.
    #[tokio::test(start_paused = true)]
    async fn a_node_the_user_restarts_during_the_check_is_still_checked() {
        let (tx, rx) = watch::channel(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        let began = Instant::now();
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "https://r",
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        tx.send_replace(Status {
            phase: Phase::Stopping,
            ..Status::default()
        });
        tokio::task::yield_now().await;
        tx.send_replace(stopped_by_the_user());
        tokio::task::yield_now().await;
        // Started again, and stuck before Running.
        tx.send_replace(Status {
            phase: Phase::Starting,
            ..stopped_by_the_user()
        });
        let failure = tokio::time::timeout(HEALTH_GATE_TIMEOUT + T, gate)
            .await
            .expect("in time")
            .expect("join")
            .expect_err("never Running");
        assert!(
            failure
                .message
                .contains("did not reach Running with RPC within 5 minutes"),
            "{}",
            failure.message
        );
        assert!(began.elapsed() < HEALTH_GATE_TIMEOUT + Duration::from_secs(1));
        drop(tx);
    }

    /// zebrad exits 0 by itself after a restart the user asked for: the stop recorded is the
    /// user's, but the exit is not, so the check fails at once.
    #[tokio::test(start_paused = true)]
    async fn zebrad_stopping_by_itself_after_a_restart_fails_the_check_at_once() {
        let (tx, rx) = watch::channel(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "https://r",
            )
            .await
        });
        tokio::task::yield_now().await;
        tx.send_replace(stopped_by_the_user());
        tokio::task::yield_now().await;
        tx.send_replace(Status {
            phase: Phase::Starting,
            ..stopped_by_the_user()
        });
        tokio::task::yield_now().await;
        let restarted = stopped_by_the_user();
        tx.send_replace(Status {
            last_exit: Some(launcher_types::ExitInfo {
                code: Some(0),
                class: ExitClass::Clean,
                detail: None,
                at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_060),
                requested: false,
                spawned: true,
            }),
            ..restarted
        });
        let failure = tokio::time::timeout(T, gate)
            .await
            .expect("decided without waiting for the time limit")
            .expect("join")
            .expect_err("zebrad is not running");
        assert!(
            failure.message.contains("stopped after the update (Clean)"),
            "{}",
            failure.message
        );
        drop(tx);
    }

    /// zebrad exits 0 by itself (at its configured stop height, or on a `SIGTERM` from outside
    /// Zeal), so the supervisor leaves it stopped and it will not come up: the check fails at
    /// once with how zebrad ended, not after the time limit.
    #[tokio::test(start_paused = true)]
    async fn zebrad_stopping_by_itself_fails_the_check_at_once() {
        let (tx, rx) = watch::channel(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "https://r",
            )
            .await
        });
        tokio::task::yield_now().await;
        tx.send_replace(Status {
            last_exit: Some(launcher_types::ExitInfo {
                code: Some(0),
                class: ExitClass::Clean,
                detail: None,
                at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
                requested: false,
                spawned: true,
            }),
            ..Status::default()
        });
        let failure = tokio::time::timeout(T, gate)
            .await
            .expect("decided without waiting for the time limit")
            .expect("join")
            .expect_err("zebrad is not running");
        assert!(
            failure.message.contains("stopped after the update (Clean)"),
            "{}",
            failure.message
        );
        drop(tx);
    }

    fn stale_info() -> StaleProcessInfo {
        StaleProcessInfo {
            pid: 4242,
            binary: "/old/zebrad".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn gate_waits_for_a_stale_process_to_be_resolved() {
        let (tx, rx) = watch::channel(Status {
            stale: Some(stale_info()),
            ..Status::default()
        });
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            )
            .await
        });
        // The user resolves it near the end of the time limit...
        tokio::time::sleep(HEALTH_GATE_TIMEOUT - Duration::from_secs(10)).await;
        tx.send_replace(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        // ...and zebrad still gets the full time to come up.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!gate.is_finished());
        tx.send_replace(running());
        let result = tokio::time::timeout(T, gate)
            .await
            .expect("in time")
            .expect("join");
        assert_eq!(result, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn gate_names_an_unresolved_stale_process_without_reset_config() {
        let (_tx, rx) = watch::channel(Status {
            stale: Some(stale_info()),
            ..Status::default()
        });
        let failure = tokio::time::timeout(
            HEALTH_GATE_TIMEOUT + T,
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time")
        .expect_err("still stale");
        assert!(failure.message.contains("4242"), "{}", failure.message);
        assert!(
            failure.message.contains("/old/zebrad"),
            "{}",
            failure.message
        );
        assert_eq!(failure.recovery, vec![RecoveryAction::OpenLogs]);
    }

    /// The stale zebrad that blocked the start exits by itself (or the user ends it outside
    /// Zeal), and the supervisor takes it off the status, but nothing starts the node again:
    /// at the time limit the check names the stale zebrad and offers only the logs, without
    /// blaming the update's zebrad or its configuration.
    #[tokio::test(start_paused = true)]
    async fn gate_names_a_stale_process_that_exited_while_the_node_stayed_stopped() {
        let (tx, rx) = watch::channel(Status {
            stale: Some(stale_info()),
            ..Status::default()
        });
        let began = Instant::now();
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        tx.send_replace(Status::default());
        let failure = tokio::time::timeout(HEALTH_GATE_TIMEOUT + T, gate)
            .await
            .expect("in time")
            .expect("join")
            .expect_err("the node was never started");
        assert!(
            began.elapsed() < HEALTH_GATE_TIMEOUT + Duration::from_secs(1),
            "the time limit restarts only when a start goes ahead"
        );
        assert!(failure.message.contains("4242"), "{}", failure.message);
        assert!(
            failure.message.contains("has since exited"),
            "{}",
            failure.message
        );
        assert!(
            !failure.message.contains("did not reach Running"),
            "{}",
            failure.message
        );
        assert_eq!(failure.recovery, vec![RecoveryAction::OpenLogs]);
        drop(tx);
    }

    /// The stale zebrad exits while the node stays stopped, and the user starts the node later:
    /// zebrad gets the full time from that start.
    #[tokio::test(start_paused = true)]
    async fn a_node_started_after_its_stale_process_exited_gets_the_full_time() {
        let (tx, rx) = watch::channel(Status {
            stale: Some(stale_info()),
            ..Status::default()
        });
        let gate = tokio::spawn(async move {
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        tx.send_replace(Status::default());
        tokio::time::sleep(HEALTH_GATE_TIMEOUT - Duration::from_secs(70)).await;
        tx.send_replace(Status {
            phase: Phase::Starting,
            ..Status::default()
        });
        // Past the limit the check began with: zebrad is still given time.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!gate.is_finished());
        tx.send_replace(running());
        let result = tokio::time::timeout(T, gate)
            .await
            .expect("in time")
            .expect("join");
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn gate_reports_an_eos_halt_without_reset_config() {
        let (_tx, rx) = watch::channel(Status {
            phase: Phase::Failed {
                class: ExitClass::EosHalt,
            },
            ..Status::default()
        });
        let failure = tokio::time::timeout(
            T,
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time")
        .expect_err("halted");
        assert!(
            failure.message.contains("end of support"),
            "{}",
            failure.message
        );
        assert_eq!(failure.recovery, vec![RecoveryAction::OpenReleasesPage]);
    }

    #[tokio::test]
    async fn gate_fails_fast_on_a_failed_zebrad_or_wrong_version() {
        let (_tx, rx) = watch::channel(Status {
            phase: Phase::Failed {
                class: ExitClass::ConfigError,
            },
            last_exit: Some(ExitInfo {
                code: Some(1),
                class: ExitClass::ConfigError,
                detail: Some("unknown field".into()),
                at: SystemTime::UNIX_EPOCH,
                requested: false,
                spawned: true,
            }),
            ..Status::default()
        });
        let failure = tokio::time::timeout(
            T,
            health_gate(
                &pending("0.2.0", true),
                "0.2.0",
                rx.clone(),
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time")
        .expect_err("failed");
        assert!(
            failure.message.contains("unknown field"),
            "{}",
            failure.message
        );
        // The new version runs but zebrad fails: its configuration may be why.
        assert!(failure.recovery.contains(&RecoveryAction::ResetConfig));

        let failure = tokio::time::timeout(
            T,
            health_gate(
                &pending("0.2.0", false),
                "0.1.0",
                rx.clone(),
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time")
        .expect_err("wrong version");
        assert_eq!(failure.running_version, "0.1.0");
        // The install did not complete: zebrad's configuration is not to blame.
        assert!(
            failure.message.contains("did not complete"),
            "{}",
            failure.message
        );
        assert_eq!(
            failure.recovery,
            vec![RecoveryAction::OpenLogs, RecoveryAction::OpenReleasesPage]
        );

        // zebrad was not running before: only the version matters.
        let ok = tokio::time::timeout(
            T,
            health_gate(
                &pending("v0.2.0", false),
                "0.2.0",
                rx,
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time");
        assert_eq!(ok, Ok(()));
    }

    /// A node whose `start` makes it Running with RPC.
    #[derive(Clone)]
    struct InstantNode {
        status: Arc<watch::Sender<Status>>,
        stats: Arc<watch::Sender<Option<NodeStats>>>,
        starts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl NodeControl for InstantNode {
        fn watch_status(&self) -> watch::Receiver<Status> {
            self.status.subscribe()
        }
        fn watch_stats(&self) -> Option<watch::Receiver<Option<NodeStats>>> {
            Some(self.stats.subscribe())
        }
        fn shutdown_cap(&self) -> Duration {
            crate::supervisor::shutdown_cap(Duration::from_secs(60))
        }
        async fn stop(&self) -> Result<(), String> {
            self.stats.send_replace(None);
            self.status.send_replace(Status::default());
            Ok(())
        }
        async fn start(&self) -> Result<(), String> {
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.stats
                .send_replace(Some(rpc_stats(ZebradChannel::Stable.version())));
            self.status.send_replace(running());
            Ok(())
        }
    }

    /// The gate's nodes: `node`, started when it was running.
    fn one(node: &InstantNode) -> impl FnOnce(&PendingUpdate) -> Vec<GateNode<InstantNode>> {
        let node = node.clone();
        move |_| {
            vec![GateNode {
                node,
                id: NodeId::new("zebrad-mainnet").unwrap(),
                program: NodeProgram::Bundled,
                start: true,
                name: None,
            }]
        }
    }

    /// A node the gate starts that never runs: its start is refused at once, as the start
    /// permit refuses one while the node's data is being changed, or, with `user_stops`, the
    /// user stops it 50 ms into the start.
    #[derive(Clone)]
    struct UnstartedNode {
        status: Arc<watch::Sender<Status>>,
        user_stops: bool,
    }

    impl NodeControl for UnstartedNode {
        fn watch_status(&self) -> watch::Receiver<Status> {
            self.status.subscribe()
        }
        fn shutdown_cap(&self) -> Duration {
            crate::supervisor::shutdown_cap(Duration::from_secs(60))
        }
        async fn stop(&self) -> Result<(), String> {
            Ok(())
        }
        async fn start(&self) -> Result<(), String> {
            if self.user_stops {
                tokio::time::sleep(Duration::from_millis(50)).await;
                self.status.send_replace(stopped_by_the_user());
                return Err("zebrad was stopped while it started".into());
            }
            Err("the node data is being changed".into())
        }
    }

    /// The nodes of the events in `lines` whose message contains `needle`.
    fn nodes_of<'a>(lines: &'a [Routed], needle: &str) -> Vec<Option<&'a str>> {
        lines
            .iter()
            .filter(|line| line.message.contains(needle))
            .map(|line| line.node.as_deref())
            .collect()
    }

    /// What the gate logs about a node names it, so it reaches that node's log: a refused
    /// start adds no line of the node's supervisor, so the gate's warning is all its log says
    /// of why the node did not come back. The gate's verdicts about the node name it too.
    #[tokio::test(start_paused = true)]
    async fn the_health_gate_logs_what_concerns_a_node_in_its_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(PENDING_UPDATE_MARKER);
        let id = NodeId::new("zebrad-testnet").expect("a valid id");
        let nodes = |user_stops: bool| {
            let gate = GateNode {
                node: UnstartedNode {
                    status: Arc::new(watch::channel(Status::default()).0),
                    user_stops,
                },
                id: id.clone(),
                program: NodeProgram::Bundled,
                start: true,
                name: None,
            };
            move |_: &PendingUpdate| vec![gate]
        };
        let wait = Duration::from_millis(200);
        let (_guard, mut events) = capture();

        write_marker(&marker, &pending("0.2.0", true)).expect("write");
        let result = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.0", nodes(false), wait, "u"),
        )
        .await
        .expect("in time");
        assert!(
            matches!(&result, Some(Err(failure)) if failure.node.as_ref() == Some(&id)),
            "{result:?}"
        );
        let lines = received(&mut events, "");
        let testnet = [Some("zebrad-testnet")];
        assert_eq!(
            nodes_of(&lines, "zebrad did not start after the update"),
            testnet,
            "{lines:#?}"
        );
        // The failure, whose `message` field the event's text gives way to.
        assert_eq!(
            nodes_of(&lines, "did not reach Running with RPC"),
            testnet,
            "{lines:#?}"
        );

        write_marker(&marker, &pending("0.2.0", true)).expect("write");
        let result =
            tokio::time::timeout(T, run_health_gate(&marker, "0.2.0", nodes(true), wait, "u"))
                .await
                .expect("in time");
        assert_eq!(result, Some(Ok(())));
        let lines = received(&mut events, "");
        assert_eq!(
            nodes_of(&lines, "zebrad was stopped during the post-update check"),
            testnet,
            "{lines:#?}"
        );
    }

    #[tokio::test]
    async fn run_health_gate_starts_zebrad_when_asked_and_clears_the_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(PENDING_UPDATE_MARKER);
        let node = InstantNode {
            status: Arc::new(watch::channel(Status::default()).0),
            stats: Arc::new(watch::channel(None).0),
            starts: Arc::default(),
        };

        assert_eq!(
            tokio::time::timeout(
                T,
                run_health_gate(&marker, "0.2.0", one(&node), HEALTH_GATE_TIMEOUT, "u")
            )
            .await
            .expect("in time"),
            None
        );

        write_marker(&marker, &pending("0.2.0", true)).expect("write");
        let result = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.0", one(&node), HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time");
        assert_eq!(result, Some(Ok(())));
        assert_eq!(node.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!marker.exists());

        // The install did not complete (still 0.2.0): zebrad, which the
        // update stopped, is started again anyway.
        write_marker(&marker, &pending("0.3.0", true)).expect("write");
        let result = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.0", one(&node), HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time");
        // That is the launcher's failure, not the node's.
        assert!(
            matches!(&result, Some(Err(failure)) if failure.node.is_none()),
            "{result:?}"
        );
        tokio::time::timeout(T, async {
            while node.starts.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("zebrad started again");
        assert!(!marker.exists());

        fs::write(&marker, b"garbage").expect("corrupt marker");
        let result = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.0", one(&node), HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time");
        assert_eq!(result, None);
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn a_newer_launcher_than_the_update_counts_as_updated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(PENDING_UPDATE_MARKER);
        let no_nodes = |_: &PendingUpdate| Vec::<GateNode<InstantNode>>::new();
        // The install of 0.2.0 was cut short; the user installed 0.3.0 by hand.
        write_marker(&marker, &pending("0.2.0", false)).expect("write");
        let result = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.3.0", no_nodes, HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time");
        assert_eq!(result, Some(Ok(())));
        assert!(!marker.exists());

        // The nodes that ran are still checked, on the newer launcher's pins.
        write_marker(&marker, &pending("v0.2.0", true)).expect("write");
        let node = InstantNode {
            status: Arc::new(watch::channel(Status::default()).0),
            stats: Arc::new(watch::channel(None).0),
            starts: Arc::default(),
        };
        let result = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.1", one(&node), HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time");
        assert_eq!(result, Some(Ok(())));
        assert_eq!(node.starts.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A node that fails on the newer launcher is the node's failure, on the version that
        // runs: it does not name the update's older version as the one expected.
        write_marker(&marker, &pending("0.2.0", true)).expect("write");
        let failed = InstantNode {
            status: Arc::new(
                watch::channel(Status {
                    phase: Phase::Failed {
                        class: ExitClass::ConfigError,
                    },
                    ..Status::default()
                })
                .0,
            ),
            stats: Arc::new(watch::channel(None).0),
            starts: Arc::default(),
        };
        let nodes = move |_: &PendingUpdate| {
            vec![GateNode {
                node: failed,
                id: NodeId::new("zebrad-mainnet").unwrap(),
                program: NodeProgram::Bundled,
                start: false,
                name: None,
            }]
        };
        let failure = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.3.0", nodes, HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time")
        .expect("a marker")
        .expect_err("the node failed");
        assert_eq!(failure.expected_version, "0.3.0");
        assert_eq!(failure.running_version, "0.3.0");

        // Still the old launcher, or an older one than the update: it did not complete.
        for current in ["0.1.0", "0.2.0-beta.1"] {
            write_marker(&marker, &pending("0.2.0", false)).expect("write");
            let failure = tokio::time::timeout(
                T,
                run_health_gate(&marker, current, no_nodes, HEALTH_GATE_TIMEOUT, "u"),
            )
            .await
            .expect("in time")
            .expect("a marker")
            .expect_err("not updated");
            assert!(failure.message.contains("did not complete"), "{current}");
            assert_eq!(failure.expected_version, "0.2.0");
            assert_eq!(failure.node, None);
        }
    }

    #[tokio::test]
    async fn a_failure_of_the_only_node_checked_carries_its_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(PENDING_UPDATE_MARKER);
        write_marker(&marker, &pending("0.2.0", true)).expect("write");
        // Not the first node, and unnamed: the gate checks one node only.
        let failed = InstantNode {
            status: Arc::new(
                watch::channel(Status {
                    phase: Phase::Failed {
                        class: ExitClass::ConfigError,
                    },
                    ..Status::default()
                })
                .0,
            ),
            stats: Arc::new(watch::channel(None).0),
            starts: Arc::default(),
        };
        let testnet = NodeId::new("zebrad-testnet").unwrap();
        let nodes = {
            let testnet = testnet.clone();
            move |_: &PendingUpdate| {
                vec![GateNode {
                    node: failed,
                    id: testnet,
                    program: NodeProgram::Bundled,
                    start: false,
                    name: None,
                }]
            }
        };
        let failure = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.0", nodes, HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time")
        .expect("a marker")
        .expect_err("the node failed");
        assert!(
            failure
                .message
                .starts_with("zebrad stopped after the update"),
            "{}",
            failure.message
        );
        assert_eq!(failure.node, Some(testnet));
    }

    #[test]
    fn the_gate_checks_the_nodes_the_marker_lists_or_the_single_nodes() {
        let main = NodeId::new("zebrad-mainnet").unwrap();
        let test = NodeId::new("zebrad-testnet").unwrap();
        let listed = PendingUpdate {
            running_nodes: vec![test.clone()],
            ..pending("0.2.0", true)
        };
        assert_eq!(listed.nodes_to_check(Some(&main)), vec![test]);
        // A marker from a single-node launcher: its node is the first node.
        assert_eq!(
            pending("0.2.0", true).nodes_to_check(Some(&main)),
            vec![main.clone()]
        );
        assert!(pending("0.2.0", true).nodes_to_check(None).is_empty());
        // Nothing was running.
        assert!(
            pending("0.2.0", false)
                .nodes_to_check(Some(&main))
                .is_empty()
        );
    }

    #[tokio::test]
    async fn run_health_gate_starts_and_checks_a_node_that_ran_beside_a_halted_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(PENDING_UPDATE_MARKER);
        // The marker the updater writes when the Mainnet node halted at its
        // end of support while the Testnet node ran.
        let testnet = NodeId::new("zebrad-testnet").unwrap();
        let marked = PendingUpdate {
            running_nodes: vec![testnet.clone()],
            ..pending("0.2.0", true)
        };
        write_marker(&marker, &marked).expect("write");
        let node = InstantNode {
            status: Arc::new(watch::channel(Status::default()).0),
            stats: Arc::new(watch::channel(None).0),
            starts: Arc::default(),
        };
        let main = NodeId::new("zebrad-mainnet").unwrap();
        let picked = {
            let node = node.clone();
            move |pending: &PendingUpdate| {
                let ids = pending.nodes_to_check(Some(&main));
                assert_eq!(ids, vec![testnet.clone()], "only the node that ran");
                vec![GateNode {
                    node,
                    id: testnet,
                    program: NodeProgram::Bundled,
                    start: true,
                    name: None,
                }]
            }
        };
        let result = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.0", picked, HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("in time");
        assert_eq!(result, Some(Ok(())));
        assert_eq!(
            node.starts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the gate starts it, then sees it run"
        );
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn run_health_gate_fails_promptly_on_one_nodes_version_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(PENDING_UPDATE_MARKER);
        write_marker(&marker, &pending("0.2.0", true)).expect("write");
        let node = |status, reported: Option<&str>| InstantNode {
            status: Arc::new(watch::channel(status).0),
            stats: Arc::new(watch::channel(reported.map(rpc_stats)).0),
            starts: Arc::default(),
        };
        let waiting = node(Status::default(), None);
        let wrong = node(running(), Some("0.0.1"));
        let nodes = move |_: &PendingUpdate| {
            vec![
                GateNode {
                    node: waiting,
                    id: NodeId::new("zebrad-nightly").unwrap(),
                    program: NodeProgram::BundledNightly,
                    start: false,
                    name: Some("Nightly node".into()),
                },
                GateNode {
                    node: wrong,
                    id: NodeId::new("zebrad-beta").unwrap(),
                    program: NodeProgram::BundledBeta,
                    start: false,
                    name: Some("Beta node".into()),
                },
            ]
        };
        let failure = tokio::time::timeout(
            T,
            run_health_gate(&marker, "0.2.0", nodes, HEALTH_GATE_TIMEOUT, "u"),
        )
        .await
        .expect("the mismatch does not wait for the other node")
        .expect("a marker")
        .expect_err("wrong beta version");
        assert!(failure.message.starts_with("Beta node: "));
        assert_eq!(failure.node, Some(NodeId::new("zebrad-beta").unwrap()));
        assert!(
            failure.message.contains(ZebradChannel::Beta.version()),
            "{}",
            failure.message
        );
        assert!(failure.message.contains("0.0.1"));
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn run_health_gate_checks_every_node_that_was_running_and_names_a_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(PENDING_UPDATE_MARKER);
        let fresh = || InstantNode {
            status: Arc::new(watch::channel(Status::default()).0),
            stats: Arc::new(watch::channel(None).0),
            starts: Arc::default(),
        };
        let (main, test) = (fresh(), fresh());
        // The Testnet node fails as soon as it is checked.
        test.status.send_replace(Status {
            phase: Phase::Failed {
                class: ExitClass::ConfigError,
            },
            ..Status::default()
        });
        let both = |main: &InstantNode, test: &InstantNode| {
            let (main, test) = (main.clone(), test.clone());
            move |pending: &PendingUpdate| {
                assert_eq!(pending.running_nodes.len(), 2, "the marker's nodes");
                vec![
                    GateNode {
                        node: main,
                        id: NodeId::new("zebrad-mainnet").unwrap(),
                        program: NodeProgram::Bundled,
                        start: true,
                        name: Some("Zebra · Mainnet".into()),
                    },
                    // It starts at launch by itself: the gate does not start it.
                    GateNode {
                        node: test,
                        id: NodeId::new("zebrad-testnet").unwrap(),
                        program: NodeProgram::Bundled,
                        start: false,
                        name: Some("Zebra · Testnet".into()),
                    },
                ]
            }
        };
        let marked = PendingUpdate {
            running_nodes: vec![
                NodeId::new("zebrad-mainnet").unwrap(),
                NodeId::new("zebrad-testnet").unwrap(),
            ],
            ..pending("0.2.0", true)
        };
        write_marker(&marker, &marked).expect("write");
        let result = tokio::time::timeout(
            T,
            run_health_gate(
                &marker,
                "0.2.0",
                both(&main, &test),
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time")
        .expect("a marker");
        let failure = result.expect_err("the Testnet node failed");
        assert!(
            failure
                .message
                .starts_with("Zebra · Testnet: zebrad stopped after the update"),
            "{}",
            failure.message
        );
        assert_eq!(
            failure.node,
            Some(NodeId::new("zebrad-testnet").unwrap()),
            "the failure is the Testnet node's, for its verdict and its recovery"
        );
        assert_eq!(main.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(test.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!marker.exists());

        // Nothing was running: only the version is checked.
        write_marker(&marker, &pending("0.2.0", false)).expect("write");
        let result = tokio::time::timeout(
            T,
            run_health_gate(
                &marker,
                "0.2.0",
                |_: &PendingUpdate| Vec::<GateNode<InstantNode>>::new(),
                HEALTH_GATE_TIMEOUT,
                "u",
            ),
        )
        .await
        .expect("in time");
        assert_eq!(result, Some(Ok(())));
        // A marker from a single-node launcher reads with no node list.
        let old: PendingUpdate = serde_json::from_str(
            r#"{"from_version":"0.1.0","to_version":"0.2.0","zebrad_was_running":true,"written_at":{"secs_since_epoch":0,"nanos_since_epoch":0}}"#,
        )
        .expect("an old marker");
        assert!(old.running_nodes.is_empty());
    }
}
