//! The supervisor actor task. See the module docs of [`super`]. Its deadlines are on tokio's
//! clock ([`Instant`]), so a test that pauses time moves them on.

use std::{
    collections::VecDeque,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use launcher_types::{
    BuildId, ExitClass, ExitInfo, LogCounts, LogEvent, LogLevel, LogLine, LogStream, NodePort,
    NodeProgram, Phase, PortRole, StaleProcessInfo, Status, StopHow, StopReport, SupervisorEvent,
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader},
    process::Child,
    runtime::Handle,
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};

use super::{
    BeforeSpawn, Cmd, Listener, LogSubscription, Note, Refusal, StartOptions, SupervisorConfig,
    SupervisorError,
};
use crate::{
    clock,
    logfile::LogFileWriter,
    logs::{Detector, classify_event, classify_exit, parse_line},
    pidfile::{self, StaleProcess},
    policy::{self, Decision, REVIVE_RESET, RestartTracker},
    process::{ChildHandle, SpawnedChild, Spawner, StopMethod, TreeProbe},
    resources::FinalReadings,
};

/// Whether `binary`, the program of release `tag`, is still the file Zeal verified
/// ([`crate::releases::verified`]), on a blocking thread before each of its spawns, crash
/// restarts and the config editor's restarts included: a program changed or gone since never
/// runs. Gives the commit its verification recorded.
#[cfg(target_os = "linux")]
fn check_release(binary: &Path, tag: &str) -> io::Result<(Option<String>, String)> {
    match crate::releases::verified(binary) {
        Ok(Some(verified)) => Ok((verified.commit, verified.sha256)),
        Ok(None) => Err(io::Error::other(format!(
            "{tag} does not match its verification"
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("release not downloaded: {tag}'s program is missing"),
        )),
        Err(err) => Err(io::Error::other(format!(
            "{tag} could not be checked: {err}"
        ))),
    }
}

/// No release runs off Linux: a node's never resolves
/// ([`crate::registry::resolve_program`]).
#[cfg(not(target_os = "linux"))]
fn check_release(_: &Path, _: &str) -> io::Result<(Option<String>, String)> {
    Err(io::Error::other(
        "Zebra and Zakura publish Linux binaries only",
    ))
}

/// Longer lines are truncated; zebrad's are a few hundred bytes.
const MAX_LINE_BYTES: usize = 64 * 1024;
/// How long to wait for a stale zebrad to exit after killing it, once it outlived the stop
/// grace period after its termination request ([`Actor::terminate_stale`]).
const STALE_KILL_WAIT: Duration = Duration::from_secs(5);
/// How long a start that terminated a stale zebrad gives the ports it held to be released before
/// one still in use fails the start ([`first_taken`]). Windows only: there a port a process
/// listened on can still be refused for a moment after the process has ended. On Unix its
/// sockets are closed before it is gone, so a port in use there is another program's.
const STALE_PORT_WAIT: Duration = if cfg!(windows) {
    Duration::from_secs(2)
} else {
    Duration::ZERO
};
/// How often [`first_taken`] probes a port in use again within its wait.
const PORT_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// How often to check whether the stale zebrad the status shows is still alive.
const STALE_WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// The `target` of the actor's own notes.
const LAUNCHER_TARGET: &str = "launcher_core::supervisor";

enum ChildEvent {
    Line {
        run: u64,
        stream: LogStream,
        text: String,
    },
    Eof {
        run: u64,
        stream: LogStream,
    },
    /// Linux: run `run`'s zebrad has exited, and the exit waiter holds it unreaped for the
    /// run's final reading, for at most [`super::FINAL_READING_WAIT`]. `Exited` follows.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ExitSeen {
        run: u64,
    },
    Exited {
        run: u64,
        status: io::Result<std::process::ExitStatus>,
    },
    /// The stale zebrad `pid` was asked to stop, and killed if it outlived the stop grace
    /// period; `alive` says whether it is still there.
    StaleTerminated {
        pid: u32,
        alive: bool,
    },
    /// The stale zebrad `pid` the status shows has exited.
    StaleGone {
        pid: u32,
    },
    /// The binary run `run` executed, hashed after its spawn ([`build_of`]).
    Built {
        run: u64,
        build: io::Result<BuildId>,
    },
    /// Launch `id`'s preparation and spawn ended ([`Actor::launch`]).
    Launched {
        id: u64,
        outcome: Launched,
    },
}

/// How a launch's preparation and spawn ended, off the actor loop.
enum Launched {
    Spawned {
        spawned: Box<SpawnedChild>,
        listeners: Vec<Listener>,
        commit: Option<String>,
        expected_sha256: Option<String>,
    },
    /// A port zebrad would listen on is taken or denied: why, as the status says it.
    PortRefused(String),
    /// The preparation or the spawn failed.
    Failed(io::Error),
}

/// A start whose preparation and spawn run off the actor loop ([`Actor::launch`]), so a
/// program or data folder on a share that stopped answering holds no command; never set while
/// `run` or `pending_stale` is.
struct PendingLaunch {
    id: u64,
    start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    /// The stops sent meanwhile: the zebrad it spawns is stopped at once, and they are answered
    /// once it has exited, or at once when nothing was spawned.
    stop: Option<Vec<oneshot::Sender<()>>>,
}

/// A start waiting for a stale zebrad to exit after it was terminated; see
/// [`Actor::terminate_stale`].
struct PendingStale {
    stale: StaleProcess,
    options: StartOptions,
    start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
}

struct ExitOutcome {
    code: Option<i32>,
    signal: Option<i32>,
}

struct StopState {
    /// When the stop was requested, by the monotonic clock: [`Status::last_stop`] counts the
    /// stop's length on it, back from the exit, as a wall clock stepped meanwhile would not.
    requested: Instant,
    deadline: Instant,
    escalated: bool,
    forced: bool,
    /// The stop sent `SIGTERM` ([`StopMethod::Signal`]).
    sigterm: bool,
    replies: Vec<oneshot::Sender<()>>,
}

/// The child has exited; the run ends once its pipes close or the drain
/// deadline passes.
struct Exited {
    outcome: ExitOutcome,
    /// The stop that was under way when the child exited, if any.
    stop: Option<StopState>,
    /// Stops requested after the exit. There is nothing left to signal, so
    /// they only mark the run as stopped (no restart) and are answered when
    /// it is finalized.
    late_stop: Option<Vec<oneshot::Sender<()>>>,
    /// When the exit was seen.
    at: Instant,
    drain_deadline: Instant,
}

impl Exited {
    /// Whether a stop was requested, before or after the exit.
    fn stopped(&self) -> bool {
        self.stop.is_some() || self.late_stop.is_some()
    }
}

/// Where a run is in its life. Every handler matches on this, so a command
/// that arrives after the child exited cannot act on a reaped pid.
enum RunState {
    /// Spawned; waiting for its RPC to answer (`Cmd::Ready`).
    Starting,
    /// Its RPC answered.
    Running,
    /// A stop was requested; waiting for the child to exit.
    Stopping(StopState),
    /// The child exited; waiting for its pipes to close.
    Exited(Exited),
}

impl RunState {
    /// Records the child's exit, keeping the stop that preceded it (or any late stop seen during
    /// Linux's `waitid(WNOWAIT)` hold).
    fn on_exit(
        &mut self,
        outcome: ExitOutcome,
        late_stop: Option<Vec<oneshot::Sender<()>>>,
        at: Instant,
        drain_deadline: Instant,
    ) {
        let stop = match std::mem::replace(self, RunState::Starting) {
            RunState::Stopping(stop) => Some(stop),
            RunState::Exited(exited) => {
                // One exit per run; keep what was recorded.
                *self = RunState::Exited(exited);
                return;
            }
            RunState::Starting | RunState::Running => None,
        };
        *self = RunState::Exited(Exited {
            outcome,
            stop,
            late_stop,
            at,
            drain_deadline,
        });
    }
}

/// The callers still waiting on a run that has ended.
struct RunReplies {
    start: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    stop: Vec<oneshot::Sender<()>>,
    info: ExitInfo,
}

impl RunReplies {
    /// Start requests learn that zebrad exited; stop requests that it stopped.
    fn send(self) {
        for reply in self.start {
            let _ = reply.send(Err(SupervisorError::ExitedDuringStart(self.info.clone())));
        }
        for reply in self.stop {
            let _ = reply.send(());
        }
    }
}

struct Run {
    id: u64,
    handle: ChildHandle,
    detector: Detector,
    /// The first deterministic cause of failure logged in this run, which
    /// decides the exit class over the exit code.
    deterministic_cause: Option<ExitClass>,
    detail: Option<String>,
    /// The panics logged in this run, oldest first, kept apart until the run ends or logs
    /// another cause: the first the run ends soon after counts
    /// ([`SupervisorConfig::panic_exit_within`]). Those the run outlived are dropped, and past
    /// [`PANICS_KEPT`] the oldest.
    panics: VecDeque<LoggedPanic>,
    stdout_eof: bool,
    stderr_eof: bool,
    state: RunState,
    /// zebrad has exited and is held unreaped for the run's final reading
    /// ([`ChildEvent::ExitSeen`]); its `Exited` has not come yet. A stop under way then has
    /// nothing left to stop, so its deadline is not armed and it is never escalated.
    exit_seen: bool,
    /// Stops requested after `exit_seen` became true, before `Exited` arrived.
    late_stop: Option<Vec<oneshot::Sender<()>>>,
    /// Callers waiting for this run to reach `Running`, for at most
    /// [`SupervisorConfig::start_reply_wait`] from its spawn.
    start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    started_at: Instant,
    /// When its RPC answered, which made it Running.
    running_since: Option<Instant>,
    tasks: Vec<JoinHandle<()>>,
    /// Expected sha256 when running a verified release, cross-checked against `/proc/<pid>/exe`.
    expected_sha256: Option<String>,
    /// Keeps the run's release folder alive until the run is finalized.
    _program_lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// The most panics a run keeps waiting to settle ([`Run::panics`]): Zakura runs on after those
/// it catches, which a peer can cause.
const PANICS_KEPT: usize = 16;

/// A panic a run logged: Zakura catches those of the tasks it can drop and runs on, so a panic
/// is how a run ended only if it ended soon after.
struct LoggedPanic {
    at: Instant,
    cause: Option<ExitClass>,
    message: Option<String>,
}

impl Run {
    /// Keeps what `event`, logged at `at`, says about how the run ends: the first deterministic
    /// cause and the first message, in the order they were logged. A panic's (`panicked`) waits
    /// in [`Run::panics`] until the run ends or logs another cause, which settle it.
    fn note(&mut self, event: LogEvent, panicked: bool, at: Instant, within: Duration) {
        let cause = classify_event(&event);
        let message = match event {
            LogEvent::FatalError { message }
            | LogEvent::ConfigRefused { message }
            | LogEvent::Panic { message }
            | LogEvent::DbLocked { message }
            | LogEvent::DbOpenFailed { message }
            | LogEvent::PortInUse { message }
            | LogEvent::EosHalt { message } => Some(message),
            _ => None,
        };
        if panicked {
            // The first panic counts, unless the run outlived it: a caught panic may be
            // followed by the one that ends the run, so each waits until the run outlives it.
            while self.panics.len() >= PANICS_KEPT
                || self
                    .panics
                    .front()
                    .is_some_and(|panic| at.saturating_duration_since(panic.at) > within)
            {
                self.panics.pop_front();
            }
            self.panics.push_back(LoggedPanic { at, cause, message });
            return;
        }
        if cause.is_none() && message.is_none() {
            return;
        }
        self.settle_panic(at, within);
        self.keep(cause, message);
    }

    /// Keeps the first panic logged at most `within` before `at`, the run's end or a later
    /// cause, as how the run ends; drops the older ones, which the run outlived, and the rest.
    fn settle_panic(&mut self, at: Instant, within: Duration) {
        if let Some(panic) = std::mem::take(&mut self.panics)
            .into_iter()
            .find(|panic| at.saturating_duration_since(panic.at) <= within)
        {
            self.keep(panic.cause, panic.message);
        }
    }

    /// Keeps `cause` and `message` where the run has none yet.
    fn keep(&mut self, cause: Option<ExitClass>, message: Option<String>) {
        if self.deterministic_cause.is_none() {
            self.deterministic_cause = cause;
        }
        if let Some(message) = message {
            self.detail.get_or_insert(message);
        }
    }
}

pub(super) struct Actor {
    config: SupervisorConfig,
    cmd_rx: mpsc::Receiver<Cmd>,
    cmd_closed: bool,
    status: watch::Sender<Status>,
    /// The current run's tree, for the ResourceHub: set in `install_run`, cleared in
    /// `finalize`.
    probe: watch::Sender<Option<TreeProbe>>,
    logs: broadcast::Sender<Arc<LogLine>>,
    history: VecDeque<Arc<LogLine>>,
    next_seq: u64,
    /// The current run's counts, published as `record` moves them and started again by
    /// `install_run`, which carries their total of every run on.
    log_counts_tx: watch::Sender<LogCounts>,
    /// The thread that spawns zebrad: [`SupervisorConfig::spawner`], or one of its own.
    spawner: Spawner,
    log_file: Option<LogFileWriter>,
    restarts: RestartTracker,
    /// The give-ups since the node last ran an hour, if it is revived
    /// ([`SupervisorConfig::revive`]).
    revives: Option<RestartTracker>,
    /// The revive to come, if one is scheduled or due; a stop or a start ends it.
    revive: Option<Revive>,
    /// Bumped as each revive comes due, for the node to start it
    /// ([`super::SupervisorHandle::revives_due`]).
    revives_due: watch::Sender<u64>,
    child_tx: mpsc::Sender<ChildEvent>,
    child_rx: mpsc::Receiver<ChildEvent>,
    run: Option<Run>,
    next_run_id: u64,
    backoff_until: Option<Instant>,
    /// A start waiting for a stale zebrad to exit; never set while `run` is.
    pending_stale: Option<PendingStale>,
    /// A start being prepared and spawned off the loop, and the last launch's id.
    pending_launch: Option<PendingLaunch>,
    last_launch: u64,
    /// The task that reports when the stale zebrad the status shows exits, with its pid.
    stale_watch: Option<(u32, JoinHandle<()>)>,
    /// Starts requested while a stop is in progress; served once zebrad has exited, unless a
    /// later stop cancels them.
    pending_start: Vec<(StartOptions, oneshot::Sender<Result<(), SupervisorError>>)>,
    /// `Some` once a shutdown was requested; the actor exits when zebrad is gone.
    shutdown_replies: Option<Vec<oneshot::Sender<()>>>,
    /// The node's program the binary of `config.command` was resolved from
    /// ([`Cmd::SetCommand`]), which each run's status names from its spawn on.
    program: Option<NodeProgram>,
    /// Keeps `program`'s release folder alive while the supervisor is armed with it.
    program_lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// Every stop sent, counted by the handles as they send it
    /// ([`super::SupervisorHandle::stops`]).
    stops: watch::Receiver<u64>,
}

/// A revive of a node that gave up ([`SupervisorConfig::revive`]). Until it spawns, the status
/// shows when it comes ([`Status::revive_at`]), so no caller reads the node as settled meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Revive {
    /// Scheduled: due once either clock says so, as [`Status::revive_at`] shows it.
    At(clock::Due),
    /// Due: the node prepares its start ([`super::SupervisorHandle::revive`]).
    Due,
}

impl Actor {
    pub(super) fn new(
        mut config: SupervisorConfig,
        cmd_rx: mpsc::Receiver<Cmd>,
        status: watch::Sender<Status>,
        probe: watch::Sender<Option<TreeProbe>>,
        log_counts_tx: watch::Sender<LogCounts>,
        stops: watch::Receiver<u64>,
        revives_due: watch::Sender<u64>,
    ) -> io::Result<Self> {
        // The caller's thread, or one of the supervisor's own; held by the field alone.
        let spawner = match config.spawner.take() {
            Some(spawner) => spawner,
            None => Spawner::new(Handle::current())?,
        };
        // A log file that cannot be opened (owned by another user, on a
        // read-only folder) costs zebrad its copy on disk, not its runs: the
        // lines stay in memory, and the first one says why.
        let (log_file, unopened) = match &config.log_file {
            None => (None, None),
            Some(log) => match LogFileWriter::spawn(log.clone(), config.log_span.clone()) {
                Ok(writer) => (Some(writer), None),
                Err(err) => {
                    tracing::warn!(%err, path = %log.path.display(), "could not open the zebrad log file");
                    let message = format!(
                        "could not open {}: {err}; zebrad's output is not written to disk until \
                         Zeal opens again",
                        log.path.display()
                    );
                    (None, Some(message))
                }
            },
        };
        let (logs, _) = broadcast::channel(config.broadcast_capacity.max(1));
        let (child_tx, child_rx) = mpsc::channel(1024);
        let mut actor = Self {
            restarts: RestartTracker::new(config.restart.clone()),
            revives: config.revive.as_ref().map(|revive| revive.tracker()),
            revive: None,
            revives_due,
            history: VecDeque::with_capacity(config.history_capacity.min(10_000)),
            config,
            cmd_rx,
            cmd_closed: false,
            status,
            probe,
            logs,
            next_seq: 0,
            log_counts_tx,
            spawner,
            log_file,
            child_tx,
            child_rx,
            run: None,
            next_run_id: 1,
            backoff_until: None,
            pending_stale: None,
            pending_launch: None,
            last_launch: 0,
            stale_watch: None,
            pending_start: Vec::new(),
            shutdown_replies: None,
            program: None,
            program_lease: None,
            stops,
        };
        if let Some(message) = unopened {
            actor.push_note(
                Note {
                    at: SystemTime::now(),
                    level: LogLevel::Warn,
                    target: LAUNCHER_TARGET.to_string(),
                    message,
                },
                None,
            );
        }
        Ok(actor)
    }

    pub(super) async fn run(mut self) {
        const MAX_CHILD_STREAK: usize = 64;
        let mut child_streak = 0usize;
        loop {
            if self.shutdown_replies.is_some()
                && self.run.is_none()
                && self.pending_launch.is_none()
            {
                break;
            }
            let deadline = self.next_deadline();
            if child_streak >= MAX_CHILD_STREAK {
                child_streak = 0;
                tokio::select! {
                    biased;
                    cmd = self.cmd_rx.recv(), if !self.cmd_closed => match cmd {
                        Some(cmd) => self.on_cmd(cmd).await,
                        None => {
                            self.cmd_closed = true;
                            self.begin_shutdown(None);
                        }
                    },
                    _ = sleep_until_or_never(deadline) => self.on_timer().await,
                    event = self.child_rx.recv() => {
                        if let Some(event) = event {
                            self.on_child_event(event).await;
                        }
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                event = self.child_rx.recv() => {
                    if let Some(event) = event {
                        child_streak += 1;
                        self.on_child_event(event).await;
                    }
                }
                cmd = self.cmd_rx.recv(), if !self.cmd_closed => {
                    child_streak = 0;
                    match cmd {
                        Some(cmd) => self.on_cmd(cmd).await,
                        None => {
                            self.cmd_closed = true;
                            self.begin_shutdown(None);
                        }
                    }
                },
                _ = sleep_until_or_never(deadline) => {
                    child_streak = 0;
                    self.on_timer().await;
                }
            }
        }
        // zebrad's last lines are on disk, and the file closed, before the
        // shutdown is answered: Zeal may exit, or delete the node's folder.
        if let Some(log_file) = self.log_file.take() {
            log_file.close().await;
        }
        for reply in self.shutdown_replies.take().into_iter().flatten() {
            let _ = reply.send(());
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let revive = match self.revive {
            Some(Revive::At(due)) => {
                let (now, wall) = (Instant::now(), (self.config.wall_clock)());
                // Nothing tells the actor the computer woke: it reads the wall clock again.
                let look = now.checked_add(clock::WALL_CLOCK_LOOK);
                Some(look.map_or(due.instant(now, wall), |look| {
                    due.instant(now, wall).min(look)
                }))
            }
            _ => None,
        };
        let mut deadline = self.backoff_until.or(revive);
        if let Some(run) = &self.run {
            let run_deadline = match &run.state {
                RunState::Starting if !run.start_replies.is_empty() => {
                    run.started_at.checked_add(self.config.start_reply_wait)
                }
                RunState::Stopping(stop) if !stop.escalated && !run.exit_seen => {
                    Some(stop.deadline)
                }
                RunState::Exited(exited) => Some(exited.drain_deadline),
                _ => None,
            };
            if let Some(run_deadline) = run_deadline {
                deadline = Some(deadline.map_or(run_deadline, |d| d.min(run_deadline)));
            }
        }
        deadline
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Start { options, reply } => self.on_start(options, reply).await,
            Cmd::Stop { reply } => self.on_stop(vec![reply]),
            Cmd::Shutdown { reply } => self.begin_shutdown(Some(reply)),
            Cmd::Subscribe { reply } => {
                let _ = reply.send(LogSubscription {
                    history: self.history.iter().cloned().collect(),
                    live: self.logs.subscribe(),
                });
            }
            Cmd::History { since, reply } => {
                let _ = reply.send(
                    self.history
                        .iter()
                        .filter(|line| line.seq >= since)
                        .cloned()
                        .collect(),
                );
            }
            Cmd::Note(note) => self.push_note(note, None),
            Cmd::SetCommand { program, lease } => match program {
                Ok((binary, program)) => {
                    self.config.command.binary = binary;
                    self.config.unresolved = None;
                    self.program = Some(program);
                    self.program_lease = lease;
                }
                Err(why) => {
                    self.config.unresolved = Some(why);
                    self.program_lease = None;
                }
            },
            Cmd::Downloading(tag) => self.status.send_modify(|s| s.downloading = tag),
            Cmd::Ready { run } => self.on_ready(run),
            Cmd::Revive { prepared, reply } => self.on_revive(prepared, reply).await,
        }
    }

    async fn on_start(
        &mut self,
        options: StartOptions,
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    ) {
        if self.shutdown_replies.is_some() {
            let _ = reply.send(Err(SupervisorError::Closed));
            return;
        }
        // The last command wins: a stop sent while the start was prepared, when there was
        // nothing to stop yet.
        if (options.stops_seen).is_some_and(|seen| seen != *self.stops.borrow()) {
            let _ = reply.send(Err(SupervisorError::Cancelled));
            self.note("a start was cancelled by a stop sent while it was prepared".to_string());
            return;
        }
        if let Some(pending) = self.pending_launch.as_mut() {
            // The last command wins: a stop sent while zebrad was being started no longer
            // stops the zebrad it spawns, and is answered now.
            for reply in pending.stop.take().into_iter().flatten() {
                let _ = reply.send(());
            }
            pending.start_replies.push(reply);
            return;
        }
        if let Some(run) = self.run.as_mut() {
            match &run.state {
                // zebrad has exited, its exit not in yet: served once the run is finalized,
                // as a start after the exit is, which a clean exit starts zebrad for.
                RunState::Starting | RunState::Running if run.exit_seen => {
                    self.pending_start.push((options, reply));
                }
                RunState::Starting => {
                    let elapsed = run
                        .started_at
                        .checked_add(self.config.start_reply_wait)
                        .is_some_and(|at| Instant::now() >= at);
                    if elapsed {
                        let _ = reply.send(Ok(()));
                    } else {
                        run.start_replies.push(reply);
                    }
                }
                RunState::Running => {
                    let _ = reply.send(Ok(()));
                }
                // Served once the stopped run is finalized.
                RunState::Stopping(_) => self.pending_start.push((options, reply)),
                RunState::Exited(exited) if exited.stopped() || exited.outcome.code == Some(0) => {
                    self.pending_start.push((options, reply));
                }
                // The child is gone but the exit is not classified yet;
                // `finalize` answers with `ExitedDuringStart`.
                RunState::Exited(_) => run.start_replies.push(reply),
            }
            return;
        }
        // An explicit start cancels a scheduled restart and forgives past crashes.
        if self.backoff_until.take().is_some() {
            self.status.send_modify(|s| {
                if matches!(s.phase, Phase::Backoff { .. }) {
                    s.phase = Phase::Stopped;
                }
            });
        }
        if self.revive.take().is_some() {
            self.status.send_modify(|s| s.revive_at = None);
        }
        self.restarts.reset();
        if let Some(revives) = self.revives.as_mut() {
            revives.reset();
        }
        self.spawn_run(options, vec![reply]).await;
    }

    /// Starts a run unless a zebrad from an earlier launcher run is still
    /// alive: that fails the start, or with `kill_stale` is terminated first
    /// ([`Self::terminate_stale`]) and the start continues from
    /// [`Self::on_stale_terminated`].
    async fn spawn_run(
        &mut self,
        options: StartOptions,
        start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    ) {
        if let Some(pending) = self.pending_stale.as_mut() {
            // An earlier start is waiting for the stale zebrad to exit.
            pending.start_replies.extend(start_replies);
            return;
        }
        if let Some(pending) = self.pending_launch.as_mut() {
            // An earlier start is being prepared.
            pending.start_replies.extend(start_replies);
            return;
        }
        if let Some(path) = &self.config.pidfile {
            match pidfile::check(path) {
                Ok(Some(stale)) => {
                    if options.kill_stale {
                        self.terminate_stale(stale, options, start_replies);
                    } else {
                        self.report_stale(&stale, start_replies);
                    }
                    return;
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(?err, "could not read the zebrad pid file"),
            }
        }
        self.launch(options, start_replies, Duration::ZERO);
    }

    /// Fails `start_replies` with the stale zebrad and shows it in the status
    /// until it exits ([`Self::watch_stale`]) or a start goes ahead.
    fn report_stale(
        &mut self,
        stale: &StaleProcess,
        start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    ) {
        let info = StaleProcessInfo::from(stale);
        self.status.send_modify(|s| s.stale = Some(info));
        self.watch_stale(stale.pid);
        for reply in start_replies {
            let _ = reply.send(Err(SupervisorError::StaleProcess(stale.clone())));
        }
    }

    /// Checks off the actor loop, every [`STALE_WATCH_INTERVAL`], whether the
    /// stale zebrad `pid` is still alive; once it is gone,
    /// [`ChildEvent::StaleGone`] takes it off the status. It can exit by
    /// itself, be ended outside the launcher, or outlive its kill ([`STALE_KILL_WAIT`]).
    fn watch_stale(&mut self, pid: u32) {
        if let Some((watched, task)) = &self.stale_watch {
            if *watched == pid && !task.is_finished() {
                return;
            }
            task.abort();
        }
        let tx = self.child_tx.clone();
        let task = tokio::spawn(async move {
            while pidfile::is_alive(pid) {
                // The actor is gone.
                if tx.is_closed() {
                    return;
                }
                tokio::time::sleep(STALE_WATCH_INTERVAL).await;
            }
            let _ = tx.send(ChildEvent::StaleGone { pid }).await;
        });
        self.stale_watch = Some((pid, task));
    }

    /// The stale zebrad `pid` has exited: the status no longer shows it. A
    /// start waiting for it to exit after terminating it
    /// ([`Self::on_stale_terminated`]) goes ahead by itself.
    fn on_stale_gone(&mut self, pid: u32) {
        if self
            .stale_watch
            .as_ref()
            .is_some_and(|(watched, _)| *watched == pid)
        {
            self.stale_watch = None;
        }
        if self
            .pending_stale
            .as_ref()
            .is_some_and(|pending| pending.stale.pid == pid)
        {
            return;
        }
        let cleared = self.status.send_if_modified(|s| {
            let shown = s.stale.as_ref().is_some_and(|stale| stale.pid == pid);
            if shown {
                s.stale = None;
            }
            shown
        });
        if cleared {
            self.note(format!(
                "the zebrad left behind by an earlier run (pid {pid}) has exited"
            ));
        }
    }

    /// Asks the stale zebrad to stop and waits for it off the actor loop, so
    /// commands keep being answered meanwhile: for the stop grace period, as a
    /// stop gives zebrad to shut down, then it is killed and waited for up to
    /// [`STALE_KILL_WAIT`]. The outcome arrives as [`ChildEvent::StaleTerminated`].
    fn terminate_stale(
        &mut self,
        stale: StaleProcess,
        options: StartOptions,
        start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    ) {
        let pid = stale.pid;
        if let Err(err) = pidfile::terminate(pid) {
            tracing::warn!(?err, pid, "could not terminate stale zebrad");
        }
        let tx = self.child_tx.clone();
        let grace = self.config.stop_grace;
        tokio::spawn(async move {
            let gone_within = async |wait: Duration| {
                let deadline = Instant::now() + wait;
                while pidfile::is_alive(pid) && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                !pidfile::is_alive(pid)
            };
            if !gone_within(grace).await {
                if let Err(err) = pidfile::kill(pid) {
                    tracing::warn!(?err, pid, "could not kill stale zebrad");
                }
                gone_within(STALE_KILL_WAIT).await;
            }
            let alive = pidfile::is_alive(pid);
            let _ = tx.send(ChildEvent::StaleTerminated { pid, alive }).await;
        });
        self.pending_stale = Some(PendingStale {
            stale,
            options,
            start_replies,
        });
    }

    async fn on_stale_terminated(&mut self, pid: u32, alive: bool) {
        let Some(pending) = self.pending_stale.take_if(|p| p.stale.pid == pid) else {
            return;
        };
        if alive {
            self.report_stale(&pending.stale, pending.start_replies);
            return;
        }
        if let Some(path) = &self.config.pidfile {
            let _ = pidfile::remove(path);
        }
        self.note_event(
            format!("terminated a zebrad left behind by an earlier run (pid {pid})"),
            SupervisorEvent::StaleTerminated { pid },
        );
        self.launch(pending.options, pending.start_replies, STALE_PORT_WAIT);
    }

    /// Spawns zebrad for a start with `options`; the stale check has passed.
    /// [`SupervisorConfig::before_spawn`] runs first and gives the addresses zebrad will listen
    /// on: one that another program holds fails the start, and the run records them, so the
    /// check, the file the step wrote and the run come from one reading of the node. A program
    /// that did not resolve ([`SupervisorConfig::unresolved`]) fails the start as a spawn would,
    /// and so does a release's program that is no longer the file Zeal verified
    /// ([`check_release`]). A port in use is probed again for up to `port_wait`
    /// ([`STALE_PORT_WAIT`] once a stale zebrad was terminated) before it fails the start. The
    /// preparation, the port check and the spawn run off the actor loop, which answers commands
    /// meanwhile ([`PendingLaunch`]); [`ChildEvent::Launched`] brings the outcome to
    /// [`Self::on_launched`].
    fn launch(
        &mut self,
        options: StartOptions,
        start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
        port_wait: Duration,
    ) {
        self.status.send_modify(|s| s.stale = None);
        if let Some((_, task)) = self.stale_watch.take() {
            task.abort();
        }

        if let Some(why) = &self.config.unresolved {
            let detail = why.clone();
            let refused =
                || SupervisorError::Spawn(io::Error::new(io::ErrorKind::NotFound, detail.clone()));
            return self.refuse(
                ExitClass::SpawnFailed,
                "could not start",
                detail.clone(),
                start_replies,
                refused,
            );
        }

        let release = match &self.program {
            Some(NodeProgram::Release { tag }) => {
                Some((self.config.command.binary.clone(), tag.clone()))
            }
            _ => None,
        };
        let step = self.config.before_spawn.clone();
        let (spawner, command) = (self.spawner.clone(), self.config.command.clone());
        self.last_launch = self.last_launch.wrapping_add(1);
        let (id, tx) = (self.last_launch, self.child_tx.clone());
        tokio::spawn(async move {
            let outcome = prepare_and_spawn(release, step, options, port_wait, spawner, command);
            let outcome = outcome.await;
            // The actor waits for every launch before it ends, so the send fails only if it
            // panicked; the child is then dropped, which kills it.
            let _ = tx.send(ChildEvent::Launched { id, outcome }).await;
        });
        self.pending_launch = Some(PendingLaunch {
            id,
            start_replies,
            stop: None,
        });
    }

    /// Launch `id` ended: the run it spawned is installed, stopped at once if a stop came
    /// meanwhile, or its refusal fails its starts as [`Self::refuse`] does.
    fn on_launched(&mut self, id: u64, outcome: Launched) {
        let Some(pending) = self.pending_launch.take_if(|pending| pending.id == id) else {
            return;
        };
        let PendingLaunch {
            start_replies,
            stop,
            ..
        } = pending;
        let (class, what, detail, refused): (_, _, _, Box<dyn Fn() -> SupervisorError>) =
            match outcome {
                Launched::Spawned {
                    spawned,
                    listeners,
                    commit,
                    expected_sha256,
                } => {
                    self.install_run(*spawned, &listeners, commit, expected_sha256, start_replies);
                    if let Some(replies) = stop {
                        self.on_stop(replies);
                    }
                    return;
                }
                Launched::PortRefused(detail) => {
                    let refused = {
                        let detail = detail.clone();
                        Box::new(move || SupervisorError::PortInUse(detail.clone()))
                    };
                    (ExitClass::PortInUse, "not starting", detail, refused)
                }
                Launched::Failed(err) => {
                    let (kind, text) = (err.kind(), err.to_string());
                    let refused = Box::new(move || {
                        SupervisorError::Spawn(io::Error::new(kind, text.clone()))
                    });
                    (
                        ExitClass::SpawnFailed,
                        "could not start",
                        err.to_string(),
                        refused,
                    )
                }
            };
        match stop {
            // Nothing ran, and the stop sent meanwhile is done: the node stays as it was.
            Some(replies) => {
                let program = self.program();
                self.note_event(
                    format!("{what} {program}: {detail}"),
                    SupervisorEvent::NotStarted { class, detail },
                );
                for reply in start_replies {
                    let _ = reply.send(Err(SupervisorError::Cancelled));
                }
                for reply in replies {
                    let _ = reply.send(());
                }
            }
            None => self.refuse(class, what, detail, start_replies, refused),
        }
    }

    /// Fails a start refused before anything ran as `class`, with `detail`, noted after `what`
    /// ("not starting zebrad: …"): its run never spawned ([`ExitInfo::spawned`]), and each of
    /// `start_replies` gets `refused`'s error.
    fn refuse(
        &mut self,
        class: ExitClass,
        what: &str,
        detail: String,
        start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
        refused: impl Fn() -> SupervisorError,
    ) {
        let program = self.program();
        self.note_event(
            format!("{what} {program}: {detail}"),
            SupervisorEvent::NotStarted {
                class,
                detail: detail.clone(),
            },
        );
        let info = ExitInfo {
            code: None,
            class,
            detail: Some(detail),
            at: SystemTime::now(),
            requested: false,
            spawned: false,
        };
        let revive_at = self.schedule_revive(class, info.at);
        self.status.send_modify(|s| {
            s.phase = Phase::Failed { class };
            s.last_exit = Some(info);
            s.revive_at = revive_at;
        });
        for reply in start_replies {
            let _ = reply.send(Err(refused()));
        }
    }

    /// Makes `spawned` the current run, listening on `listeners`, of a release built from
    /// `commit` if its verification named one.
    fn install_run(
        &mut self,
        spawned: SpawnedChild,
        listeners: &[Listener],
        commit: Option<String>,
        expected_sha256: Option<String>,
        start_replies: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    ) {
        let SpawnedChild {
            handle,
            child,
            stdout,
            stderr,
            #[cfg(target_os = "linux")]
            exe,
        } = spawned;
        let id = self.next_run_id;
        self.next_run_id += 1;
        let pid = handle.pid();
        // One reading of each clock, so the status, the run and the probe agree on the spawn.
        let spawned_at = SystemTime::now();
        let spawned = Instant::now();
        let probe = handle.probe(id, spawned_at, spawned.into_std());
        let addr = |role: PortRole| listeners.iter().find(|l| l.role == role).map(|l| l.addr);
        let (rpc_addr, metrics_addr, health_addr) = (
            addr(PortRole::Rpc),
            addr(PortRole::Metrics),
            addr(PortRole::Health),
        );

        // A spawned task does not inherit the actor's span: the exit waiter, which logs, runs in
        // the node's own. The pumps log nothing, so they are not entered into it on every line.
        let tasks = vec![
            tokio::spawn(pump(stdout, id, LogStream::Stdout, self.child_tx.clone())),
            tokio::spawn(pump(stderr, id, LogStream::Stderr, self.child_tx.clone())),
            tokio::spawn(
                self.config
                    .log_span
                    .clone()
                    .here()
                    .instrument(wait_for_exit(
                        child,
                        id,
                        self.child_tx.clone(),
                        self.config.final_readings.clone(),
                    )),
            ),
        ];

        if let Some(path) = &self.config.pidfile
            && let Err(err) = pidfile::write(path, pid, &self.config.command.binary)
        {
            tracing::warn!(?err, "could not write the zebrad pid file");
        }
        // Off the actor loop: a binary of 100 MB takes a few hundred milliseconds.
        let (tx, binary) = (self.child_tx.clone(), self.config.command.binary.clone());
        tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "linux")]
            let build = match exe {
                Some(file) => sha256_of(file),
                None => build_of(pid, &binary),
            };
            #[cfg(not(target_os = "linux"))]
            let build = build_of(pid, &binary);
            let _ = tx.blocking_send(ChildEvent::Built { run: id, build });
        });

        let ports: Vec<NodePort> = listeners
            .iter()
            .map(|l| NodePort {
                role: l.role,
                port: l.addr.port(),
            })
            .collect();
        self.run = Some(Run {
            id,
            handle,
            detector: Detector::new(self.config.command.imp.dialect),
            deterministic_cause: None,
            detail: None,
            panics: VecDeque::new(),
            stdout_eof: false,
            stderr_eof: false,
            state: RunState::Starting,
            exit_seen: false,
            late_stop: None,
            start_replies,
            started_at: spawned,
            running_since: None,
            tasks,
            expected_sha256,
            _program_lease: self.program_lease.clone(),
        });
        self.log_counts_tx
            .send_modify(|counts| *counts = counts.next_run(id));
        self.probe.send_replace(Some(probe));
        self.status.send_modify(|s| {
            s.phase = Phase::Starting;
            s.revive_at = None;
            s.run = id;
            s.pid = Some(pid);
            s.started_at = Some(spawned_at);
            s.rpc_addr = rpc_addr;
            s.metrics_addr = metrics_addr;
            s.health_addr = health_addr;
            s.build = None;
            s.program.clone_from(&self.program);
            s.commit = commit;
            s.ports = ports;
        });
        let program = self.program();
        self.note_event(
            format!("{program} started (pid {pid})"),
            SupervisorEvent::Started { pid },
        );
    }

    fn on_stop(&mut self, replies: Vec<oneshot::Sender<()>>) {
        // The last command wins: a start waiting for an earlier stop would launch zebrad right
        // after this stop is answered.
        if !self.pending_start.is_empty() {
            for (_, reply) in self.pending_start.drain(..) {
                let _ = reply.send(Err(SupervisorError::Cancelled));
            }
            self.note("a start waiting for the stop was cancelled by a later stop".to_string());
        }
        if let Some(pending) = self.pending_stale.take() {
            for reply in pending.start_replies {
                let _ = reply.send(Err(SupervisorError::Cancelled));
            }
            self.note("a start waiting for a stale zebrad was cancelled by a stop".to_string());
        }
        if let Some(pending) = self.pending_launch.as_mut() {
            // The last command wins here too: the starts end now, and the zebrad the launch
            // spawns is stopped at once.
            for reply in pending.start_replies.drain(..) {
                let _ = reply.send(Err(SupervisorError::Cancelled));
            }
            let first = pending.stop.is_none();
            pending.stop.get_or_insert_with(Vec::new).extend(replies);
            if first {
                self.note("a start being prepared was cancelled by a stop".to_string());
            }
            return;
        }
        if let Some(run) = self.run.as_mut() {
            match &mut run.state {
                RunState::Starting | RunState::Running if run.exit_seen => {
                    for reply in run.start_replies.drain(..) {
                        let _ = reply.send(Err(SupervisorError::Cancelled));
                    }
                    let first = run.late_stop.is_none();
                    run.late_stop.get_or_insert_with(Vec::new).extend(replies);
                    if first {
                        self.note_event(
                            "stop requested after zebrad exited; it will not be restarted"
                                .to_string(),
                            SupervisorEvent::StopRequested {
                                how: StopHow::AfterExit,
                            },
                        );
                    }
                }
                RunState::Starting | RunState::Running => {
                    // The last command wins here too: the starts waiting for this run's RPC
                    // end now, not once the stop is done.
                    for reply in run.start_replies.drain(..) {
                        let _ = reply.send(Err(SupervisorError::Cancelled));
                    }
                    let mut forced = false;
                    let mut sigterm = false;
                    let (note, how) = match run.handle.request_stop() {
                        Ok(StopMethod::Signal) => {
                            sigterm = true;
                            ("stop requested (SIGTERM)".to_string(), StopHow::Graceful)
                        }
                        Ok(StopMethod::Terminated) => {
                            forced = true;
                            ("stop requested (terminated: this zebrad cannot stop gracefully on this platform)".to_string(), StopHow::Terminated)
                        }
                        Err(err) => {
                            forced = true;
                            let _ = run.handle.kill();
                            (
                                format!("could not ask zebrad to stop ({err}); killed it"),
                                StopHow::Killed,
                            )
                        }
                    };
                    let requested = Instant::now();
                    run.state = RunState::Stopping(StopState {
                        requested,
                        deadline: requested + self.config.stop_grace,
                        escalated: false,
                        forced,
                        sigterm,
                        replies,
                    });
                    self.status.send_modify(|s| s.phase = Phase::Stopping);
                    self.note_event(note, SupervisorEvent::StopRequested { how });
                }
                RunState::Stopping(stop)
                | RunState::Exited(Exited {
                    stop: Some(stop), ..
                }) => stop.replies.extend(replies),
                // The child is already gone: there is no pid to signal and
                // the phase stays until the exit is classified. The stop
                // still counts, so the run is not restarted.
                RunState::Exited(exited) => {
                    let first = exited.late_stop.is_none();
                    exited
                        .late_stop
                        .get_or_insert_with(Vec::new)
                        .extend(replies);
                    if first {
                        self.note_event(
                            "stop requested after zebrad exited; it will not be restarted"
                                .to_string(),
                            SupervisorEvent::StopRequested {
                                how: StopHow::AfterExit,
                            },
                        );
                    }
                }
            }
            return;
        }
        // Nothing is running. A start waiting for a stale zebrad to exit (`pending_stale`) was
        // cancelled above.
        if self.backoff_until.take().is_some() {
            self.status.send_modify(|s| s.phase = Phase::Stopped);
            self.note_event(
                "scheduled restart cancelled".to_string(),
                SupervisorEvent::RestartCancelled,
            );
        }
        if self.revive.take().is_some() {
            self.status.send_modify(|s| {
                s.phase = Phase::Stopped;
                s.revive_at = None;
            });
            self.note("scheduled revive cancelled".to_string());
        }
        for reply in replies {
            let _ = reply.send(());
        }
    }

    fn begin_shutdown(&mut self, reply: Option<oneshot::Sender<()>>) {
        self.shutdown_replies
            .get_or_insert_with(Vec::new)
            .extend(reply);
        let launching = (self.pending_launch.as_mut())
            .map(|pending| std::mem::take(&mut pending.start_replies));
        let waiting = self
            .pending_start
            .drain(..)
            .map(|(_, reply)| reply)
            .chain(
                self.pending_stale
                    .take()
                    .into_iter()
                    .flat_map(|p| p.start_replies),
            )
            .chain(launching.into_iter().flatten());
        for reply in waiting {
            let _ = reply.send(Err(SupervisorError::Closed));
        }
        self.on_stop(Vec::new());
    }

    async fn on_timer(&mut self) {
        let now = Instant::now();
        if let Some(run) = self.run.as_mut() {
            // zebrad has exited, held for its final reading: the stop is done.
            let exited = run.exit_seen;
            let wait = self.config.start_reply_wait;
            let answer_starts = run.started_at.checked_add(wait).is_some_and(|at| now >= at);
            match &mut run.state {
                // The run's RPC has not answered in time: the starts return, and the status
                // shows it still starting.
                RunState::Starting if answer_starts && !run.start_replies.is_empty() => {
                    for reply in run.start_replies.drain(..) {
                        let _ = reply.send(Ok(()));
                    }
                    let program = self.program();
                    self.note(format!(
                        "{program}'s RPC did not answer within {wait:?}; it is still starting"
                    ));
                }
                RunState::Stopping(stop) if !stop.escalated && !exited && now >= stop.deadline => {
                    stop.escalated = true;
                    stop.forced = true;
                    let killed = run.handle.kill();
                    let (grace, program) = (self.config.stop_grace, self.program());
                    let (text, event) = match killed {
                        Ok(()) => (
                            format!("{program} did not stop within {grace:?}; killed it"),
                            SupervisorEvent::KilledAfterGrace {
                                grace_ms: millis(grace),
                            },
                        ),
                        Err(err) => (
                            format!("could not kill {program}: {err}"),
                            SupervisorEvent::KillFailed {
                                error: err.to_string(),
                            },
                        ),
                    };
                    self.note_event(text, event);
                }
                RunState::Exited(exited) if now >= exited.drain_deadline => {
                    self.finalize().await;
                }
                _ => {}
            }
        }
        if self.backoff_until.is_some_and(|until| now >= until) {
            self.backoff_until = None;
            self.status
                .send_modify(|s| s.restarts = s.restarts.saturating_add(1));
            self.spawn_run(StartOptions::default(), Vec::new()).await;
        }
        if let Some(Revive::At(due)) = self.revive
            && now >= due.instant(now, (self.config.wall_clock)())
        {
            // The node starts it as it does a start, which resolves the program again
            // (`Self::on_revive`); the status shows it until then.
            self.revive = Some(Revive::Due);
            self.revives_due
                .send_modify(|due| *due = due.wrapping_add(1));
        }
    }

    /// Starts the revive that came due with the options its node `prepared`, or schedules the
    /// next when the node could not prepare it, or when a zebrad left behind by an earlier run
    /// holds the node ([`Self::report_stale`]): it may be gone by then. A stop or a start since
    /// it came due ended it.
    async fn on_revive(
        &mut self,
        prepared: Result<StartOptions, String>,
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    ) {
        if self.revive != Some(Revive::Due) {
            let _ = reply.send(Err(SupervisorError::Cancelled));
            return;
        }
        // Nothing runs while a revive is scheduled or due, so this spawns no second run.
        self.revive = None;
        let program = self.program();
        match prepared {
            Ok(options) => {
                self.status
                    .send_modify(|s| s.restarts = s.restarts.saturating_add(1));
                // A start of its own: the crashes before the give-up no longer count.
                self.restarts.reset();
                self.note(format!("reviving {program}"));
                self.spawn_run(options, vec![reply]).await;
            }
            Err(why) => {
                self.note(format!("not reviving {program}: {why}"));
                let _ = reply.send(Err(SupervisorError::Spawn(io::Error::other(why))));
            }
        }
        // A launch under way schedules its own revive if it is refused (`Self::refuse`).
        if self.run.is_none() && self.pending_launch.is_none() && self.revive.is_none() {
            let class = match self.status.borrow().phase {
                Phase::Failed { class } => class,
                _ => ExitClass::Crash,
            };
            let revive_at = self.schedule_revive(class, SystemTime::now());
            self.status.send_modify(|s| s.revive_at = revive_at);
        }
    }

    async fn on_child_event(&mut self, event: ChildEvent) {
        let current = self.run.as_ref().map(|run| run.id);
        match event {
            ChildEvent::Line { run, stream, text } if Some(run) == current => {
                self.push_line(stream, text);
            }
            ChildEvent::Eof { run, stream } if Some(run) == current => {
                if let Some(run) = self.run.as_mut() {
                    match stream {
                        LogStream::Stdout => run.stdout_eof = true,
                        LogStream::Stderr => run.stderr_eof = true,
                        LogStream::Launcher => {}
                    }
                }
                self.maybe_finalize().await;
            }
            ChildEvent::ExitSeen { run } if Some(run) == current => {
                if let Some(run) = self.run.as_mut() {
                    run.exit_seen = true;
                }
            }
            ChildEvent::Exited { run, status } if Some(run) == current => {
                let outcome = match status {
                    Ok(status) => ExitOutcome {
                        code: status.code(),
                        signal: unix_signal(&status),
                    },
                    Err(err) => {
                        tracing::warn!(?err, "waiting for zebrad failed");
                        ExitOutcome {
                            code: None,
                            signal: None,
                        }
                    }
                };
                if let Some(run) = self.run.as_mut() {
                    let late = run.late_stop.take();
                    let now = Instant::now();
                    run.state
                        .on_exit(outcome, late, now, now + self.config.exit_drain);
                }
                self.maybe_finalize().await;
            }
            ChildEvent::StaleTerminated { pid, alive } => {
                self.on_stale_terminated(pid, alive).await
            }
            ChildEvent::StaleGone { pid } => self.on_stale_gone(pid),
            ChildEvent::Launched { id, outcome } => self.on_launched(id, outcome),
            // The status names run `run` until the next spawn, also once it has exited.
            ChildEvent::Built { run, build } => match build {
                Ok(build) => {
                    if let Some(active) = self.run.as_mut().filter(|r| r.id == run)
                        && let Some(expected) = active.expected_sha256.as_deref()
                        && build.sha256 != expected
                    {
                        let why = "the running release binary does not match its verified checksum; killing it".to_string();
                        active.deterministic_cause = Some(ExitClass::SpawnFailed);
                        active.detail = Some(why.clone());
                        let _ = active.handle.kill();
                        self.note(why);
                        return;
                    }
                    self.status.send_if_modified(|s| {
                        let current = s.run == run;
                        if current {
                            s.build = Some(build);
                        }
                        current
                    });
                }
                Err(err) => tracing::warn!(%err, run, "could not hash the binary zebrad runs"),
            },
            // Events from a previous run that are still draining.
            _ => {}
        }
    }

    async fn maybe_finalize(&mut self) {
        let ready = self.run.as_ref().is_some_and(|run| {
            matches!(run.state, RunState::Exited(_)) && run.stdout_eof && run.stderr_eof
        });
        if ready {
            self.finalize().await;
        }
    }

    async fn finalize(&mut self) {
        let Some(mut run) = self.run.take() else {
            return;
        };
        let ended = match &run.state {
            RunState::Exited(exited) => exited.at,
            RunState::Stopping(_) | RunState::Starting | RunState::Running => Instant::now(),
        };
        run.settle_panic(ended, self.config.panic_exit_within);
        let no_outcome = || ExitOutcome {
            code: None,
            signal: None,
        };
        let (exit, stop, late_stop) = match run.state {
            RunState::Exited(exited) => (exited.outcome, exited.stop, exited.late_stop),
            // Only exited runs are finalized; these arms are defensive and
            // still answer the callers of a stop under way.
            RunState::Stopping(stop) => (no_outcome(), Some(stop), None),
            RunState::Starting | RunState::Running => (no_outcome(), None, None),
        };
        // A stop issued before the exit; one issued after it did not end the run.
        let requested = stop.is_some();
        let forced = stop.as_ref().is_some_and(|stop| stop.forced);
        let stopped = requested || late_stop.is_some() || self.shutdown_replies.is_some();
        // zebrad handles `SIGTERM` only once its runtime runs, just after
        // `Starting zebrad`: before that, the stop's signal ends it with the
        // signal's default action.
        let sigterm_before_handler = stop.as_ref().is_some_and(|stop| stop.sigterm)
            && exit.code.is_none()
            && exit.signal.is_some_and(is_sigterm);
        let mut class = classify_exit(exit.code, run.deterministic_cause);
        if (forced || sigterm_before_handler) && !class.is_deterministic() {
            // The launcher killed zebrad to finish the stop the user asked
            // for, or its stop signal did; that is not a crash.
            // (`classify_exit` already gives `Clean` for exit code 0.) A
            // non-zero exit or a panic during a graceful stop stays a crash,
            // with `requested` set.
            class = ExitClass::Clean;
        }
        let detail = run.detail.or_else(|| {
            if forced {
                Some("killed by the launcher".to_string())
            } else if sigterm_before_handler {
                Some("stopped by SIGTERM before zebrad could shut down gracefully".to_string())
            } else {
                exit.signal
                    .map(|signal| format!("killed by signal {signal}"))
            }
        });
        let (at, now) = (SystemTime::now(), Instant::now());
        let info = ExitInfo {
            code: exit.code,
            class,
            detail,
            at,
            requested,
            spawned: true,
        };
        let exited_at = info.at;
        // A stop issued before the exit is reported; one issued after it did
        // not end the run, so there is nothing to time. Its length is the monotonic clock's,
        // counted back from the exit: a wall clock stepped back while zebrad stopped, as a
        // WSL host's time sync does, would put the request after the exit.
        let last_stop = stop.as_ref().map(|stop| {
            let took = now.saturating_duration_since(stop.requested);
            StopReport {
                requested_at: at.checked_sub(took).unwrap_or(at),
                exited_at: at,
                forced: stop.forced,
            }
        });

        // How the run ended is published before its probe is withdrawn: a reader of both (the
        // Recorder reads the probe, then the status) that finds the probe gone finds the exit
        // too, and does not close the run without its class. It goes with `started_at`
        // cleared, which tells the Recorder the exit is run `s.run`'s.
        self.status.send_modify(|s| {
            s.pid = None;
            s.started_at = None;
            s.rpc_addr = None;
            s.metrics_addr = None;
            s.health_addr = None;
            s.ports.clear();
            s.last_exit = Some(info.clone());
            if let Some(report) = last_stop {
                s.last_stop = Some(report);
            }
        });
        self.probe.send_replace(None);
        // Before the callers are answered and a next run is spawned: on Windows the drop ends
        // the run's job, and with it what zebrad left running.
        drop(run.handle);
        for task in &run.tasks {
            task.abort();
        }

        if let Some(path) = &self.config.pidfile
            && let Err(err) = pidfile::remove(path)
        {
            tracing::warn!(?err, "could not remove the zebrad pid file");
        }
        let code = exit
            .code
            .map_or_else(|| "no exit code".to_string(), |c| format!("exit code {c}"));
        let program = self.program();
        self.note_event(
            format!(
                "{program} exited ({code}, {class:?}{})",
                if requested { ", stop requested" } else { "" }
            ),
            SupervisorEvent::Exited {
                code: exit.code,
                class,
                requested,
            },
        );

        // The callers waiting on this run are answered only once the status
        // shows how it ended, so a caller that reads the status after its
        // reply sees the final phase.
        let mut stop_replies = stop.map(|stop| stop.replies).unwrap_or_default();
        stop_replies.extend(late_stop.unwrap_or_default());
        let mut replies = RunReplies {
            start: run.start_replies,
            stop: stop_replies,
            info,
        };

        // zebrad also exits 0 by itself: at its `state.debug_stop_at_height`, which it exits
        // at again on every start, or on a `SIGTERM` from outside the launcher. It chose to
        // stop, so it is not restarted.
        if stopped || class == ExitClass::Clean {
            self.status.send_modify(|s| s.phase = Phase::Stopped);
            replies.send();
            if self.shutdown_replies.is_none() && !self.pending_start.is_empty() {
                let mut merged = StartOptions::default();
                let mut replies = Vec::with_capacity(self.pending_start.len());
                for (opts, reply) in self.pending_start.drain(..) {
                    merged.kill_stale |= opts.kill_stale;
                    merged.holds_config |= opts.holds_config;
                    replies.push(reply);
                }
                self.restarts.reset();
                self.spawn_run(merged, replies).await;
            }
            return;
        }

        let now = Instant::now();
        if run.started_at.elapsed() >= self.config.restart.window {
            self.restarts.reset();
        }
        if let Some(revives) = self.revives.as_mut()
            && run
                .running_since
                .is_some_and(|at| at.elapsed() >= REVIVE_RESET)
        {
            revives.reset();
        }
        // Starts sent while the exit was held: zebrad did not exit cleanly, so they learn
        // that it exited, as a start sent after the exit does.
        replies
            .start
            .extend(self.pending_start.drain(..).map(|(_, reply)| reply));
        match self.restarts.on_exit(class, now.into_std()) {
            Decision::GiveUp => {
                let program = self.program();
                self.note_event(
                    format!("not restarting {program} ({class:?})"),
                    SupervisorEvent::NotRestarting { class },
                );
                let revive_at = self.schedule_revive(class, exited_at);
                self.status.send_modify(|s| {
                    s.phase = Phase::Failed { class };
                    s.revive_at = revive_at;
                });
            }
            Decision::RestartAfter(delay) => {
                let crashes = self.restarts.recent_crashes(now.into_std());
                self.backoff_until = Some(now + delay);
                self.status.send_modify(|s| {
                    s.phase = Phase::Backoff {
                        until: SystemTime::now() + delay,
                        crashes,
                    }
                });
                let program = self.program();
                self.note_event(
                    format!("restarting {program} in {delay:?}"),
                    SupervisorEvent::Restarting {
                        delay_ms: millis(delay),
                        crashes,
                    },
                );
            }
        }
        replies.send();
    }

    /// Schedules the revive of a node that gave up as `class` at `at`, if its policy revives it
    /// ([`SupervisorConfig::revive`]), and gives when it is due. Every give-up counts as one,
    /// whatever its class.
    fn schedule_revive(&mut self, class: ExitClass, at: SystemTime) -> Option<SystemTime> {
        let revives = self.revives.as_mut().filter(|_| policy::revivable(class))?;
        let now = Instant::now();
        let Decision::RestartAfter(wait) = revives.on_exit(ExitClass::Crash, now.into_std()) else {
            return None;
        };
        // Due when the status says, `wait` after `at` by the wall clock, which counts a sleep.
        self.revive = Some(Revive::At(clock::Due::after(wait, at)));
        let program = self.program();
        self.note(format!("reviving {program} in {wait:?}"));
        at.checked_add(wait)
    }

    /// Records a line of zebrad output: on disk, in the history, to live
    /// subscribers, and through the event detector of the current run.
    fn push_line(&mut self, stream: LogStream, text: String) {
        if let Some(log_file) = &self.log_file {
            log_file.write_line(stream, text.trim_end_matches(['\r', '\n']));
        }
        let seq = self.take_seq();
        self.record(Arc::new(parse_line(seq, stream, &text)));
    }

    /// Records a launcher line: on disk in zebrad's line format, behind the
    /// launcher marker, and in the history and the live feed with its
    /// timestamp, level and target set. A message of several lines is the
    /// stamped line and continuation lines, as zebrad's multi-line messages
    /// are: each behind the marker on disk, without timestamp, level or
    /// target in the ring.
    fn push_note(&mut self, note: Note, event: Option<SupervisorEvent>) {
        let timestamp = clock::rfc3339(note.at);
        let mut lines = note
            .message
            .trim_end_matches(['\r', '\n'])
            .split('\n')
            .map(|line| line.trim_end_matches('\r'));
        let first = lines.next().unwrap_or_default();
        if let Some(log_file) = &self.log_file {
            log_file.write_line(
                LogStream::Launcher,
                &format!(
                    "{timestamp} {:>5} {}: {first}",
                    note.level.as_str(),
                    note.target
                ),
            );
        }
        let seq = self.take_seq();
        self.record(Arc::new(LogLine {
            seq,
            stream: LogStream::Launcher,
            timestamp: Some(timestamp),
            level: Some(note.level),
            spans: None,
            target: Some(note.target),
            message: first.to_string(),
            dropped: None,
            event,
        }));
        for line in lines {
            self.push_line(LogStream::Launcher, line.to_string());
        }
    }

    /// The next sequence number.
    fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Keeps `line` in the history, sends it to live subscribers, counts it and feeds it to the
    /// event detector of the current run.
    fn record(&mut self, line: Arc<LogLine>) {
        if self.history.len() >= self.config.history_capacity.max(1) {
            self.history.pop_front();
        }
        self.history.push_back(line.clone());
        let _ = self.logs.send(line.clone());
        self.log_counts_tx
            .send_if_modified(|counts| counts.count(&line));

        if let Some(run) = self.run.as_mut()
            && let Some(event) = run.detector.detect(&line)
        {
            let panicked = run.detector.was_panic();
            run.note(
                event,
                panicked,
                Instant::now(),
                self.config.panic_exit_within,
            );
        }
    }

    /// Run `id`'s RPC answered: a run still starting is Running, and the starts waiting on it
    /// learn that it came up. Another run's Ready, sent before a restart, changes nothing.
    fn on_ready(&mut self, id: u64) {
        let Some(run) = self
            .run
            .as_mut()
            .filter(|run| run.id == id && !run.exit_seen)
        else {
            return;
        };
        match run.state {
            RunState::Starting => {
                run.state = RunState::Running;
                run.running_since = Some(Instant::now());
                self.status.send_modify(|s| s.phase = Phase::Running);
                for reply in run.start_replies.drain(..) {
                    let _ = reply.send(Ok(()));
                }
            }
            // A stop is under way: the callers learn zebrad came up, the
            // phase stays Stopping.
            RunState::Stopping(_) => {
                for reply in run.start_replies.drain(..) {
                    let _ = reply.send(Ok(()));
                }
            }
            // Already running, or the child exited before this was handled:
            // an exited run never becomes Running.
            RunState::Running | RunState::Exited(_) => {}
        }
    }

    /// Adds the actor's own note to the log stream: what it did, at INFO.
    /// The node's program, as the notes name it: `zebrad` or `zakurad`.
    fn program(&self) -> &'static str {
        self.config.command.imp.kind.program()
    }

    fn note(&mut self, text: String) {
        self.note_event(text, None);
    }

    /// [`Self::note`] with the typed `event` it tells of, for readers that do not parse `text`.
    fn note_event(&mut self, text: String, event: impl Into<Option<SupervisorEvent>>) {
        self.push_note(
            Note {
                at: SystemTime::now(),
                level: LogLevel::Info,
                target: LAUNCHER_TARGET.to_string(),
                message: text,
            },
            event.into(),
        );
    }
}

/// A launch's work off the actor loop ([`Actor::launch`]): checks a release's program
/// (`release`, its binary and tag) is still the one Zeal verified and runs the pre-spawn `step`,
/// both on a blocking thread; fails when a port it gives is taken, probed again for up to
/// `port_wait`; then spawns `command` on `spawner`.
async fn prepare_and_spawn(
    release: Option<(PathBuf, String)>,
    step: Option<BeforeSpawn>,
    options: StartOptions,
    port_wait: Duration,
    spawner: Spawner,
    command: crate::process::ZebradCommand,
) -> Launched {
    let prepared = tokio::task::spawn_blocking(move || {
        let (commit, expected_sha256) = match release {
            Some((binary, tag)) => {
                let (commit, sha256) = check_release(&binary, &tag)?;
                (commit, Some(sha256))
            }
            None => (None, None),
        };
        // The step logs what fails in it; zebrad starts all the same.
        let listeners = step.map_or_else(Vec::new, |BeforeSpawn(step)| step(options));
        Ok((listeners, commit, expected_sha256))
    })
    .await
    .unwrap_or_else(|err| {
        Err(io::Error::other(format!(
            "the start could not be prepared: {err}"
        )))
    });
    let (listeners, commit, expected_sha256) = match prepared {
        Ok(prepared) => prepared,
        Err(err) => return Launched::Failed(err),
    };
    if let Some((taken, refusal)) = first_taken(&listeners, port_wait, super::refusal).await {
        let (role, addr) = (taken.role.label(), taken.addr);
        return Launched::PortRefused(match refusal {
            Refusal::InUse => {
                format!("the {role} port {addr} is already in use by another program")
            }
            Refusal::Denied => {
                format!("the system does not let Zeal's nodes use the {role} port {addr}")
            }
        });
    }
    match spawner.spawn(command).await {
        Ok(spawned) => Launched::Spawned {
            spawned: Box::new(spawned),
            listeners,
            commit,
            expected_sha256,
        },
        Err(err) => Launched::Failed(err),
    }
}

/// The first of `listeners` whose address another program holds or the system refuses, by
/// `refusal` ([`super::refusal`] outside tests), and why. While one is in use and `wait` has not
/// passed, they are probed again every [`PORT_RETRY_INTERVAL`]; a port the system refuses is
/// not waited for.
async fn first_taken(
    listeners: &[Listener],
    wait: Duration,
    refusal: impl Fn(&Listener) -> Option<Refusal>,
) -> Option<(Listener, Refusal)> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let taken = (listeners.iter()).find_map(|listener| Some((*listener, refusal(listener)?)));
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match taken {
            Some((_, Refusal::InUse)) if !left.is_zero() => {
                tokio::time::sleep(left.min(PORT_RETRY_INTERVAL)).await;
            }
            taken => return taken,
        }
    }
}

/// `duration` in whole milliseconds, for a [`SupervisorEvent`]; saturates at `u64::MAX`, far
/// past any delay or grace the supervisor uses.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

async fn sleep_until_or_never(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(unix)]
fn unix_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn unix_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// Whether `signal`, as [`unix_signal`] gives it, is `SIGTERM`.
#[cfg(unix)]
fn is_sigterm(signal: i32) -> bool {
    signal == nix::libc::SIGTERM
}

#[cfg(not(unix))]
fn is_sigterm(_signal: i32) -> bool {
    false
}

/// Waits for run `run`'s zebrad to exit, reaps it and reports its exit. With `final_readings`
/// on Linux it first waits for the exit without reaping, tells the actor
/// ([`ChildEvent::ExitSeen`], so a stop under way is not escalated while zebrad is held), asks
/// the ResourceHub for the run's final reading with what zebrad read and wrote, and reaps once
/// the hub answers or [`super::FINAL_READING_WAIT`] has passed: until then the zombie keeps
/// its final CPU times.
async fn wait_for_exit(
    mut child: Child,
    run: u64,
    tx: mpsc::Sender<ChildEvent>,
    final_readings: Option<FinalReadings>,
) {
    #[cfg(target_os = "linux")]
    if let Some(finals) = final_readings
        && let Some(pid) = child.id()
    {
        let wait = super::FINAL_READING_WAIT;
        match exited(pid).await {
            Ok(io) => {
                let _ = tx.send(ChildEvent::ExitSeen { run }).await;
                if !finals.read(run, Some(io), wait).await {
                    tracing::debug!(run, "no final reading of the run within {wait:?}");
                }
            }
            Err(err) => tracing::debug!(%err, run, "waiting for zebrad's exit failed"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    drop(final_readings);
    let status = child.wait().await;
    let _ = tx.send(ChildEvent::Exited { run, status }).await;
}

/// Waits until the child `pid` has exited, without reaping it, and returns what it read and
/// wrote ([`wait_exited`]). The wait runs on a thread of its own, not `spawn_blocking`: a
/// runtime dropped while zebrad runs waits for its blocking tasks, and this one would wait for
/// zebrad.
#[cfg(target_os = "linux")]
async fn exited(pid: u32) -> io::Result<crate::resources::ExitIo> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("zeal-exit-wait".into())
        .spawn(move || {
            let _ = tx.send(wait_exited(pid));
        })?;
    rx.await
        .map_err(|_| io::Error::other("the exit waiter's thread ended without an answer"))?
}

/// Blocks until the child `pid` has exited, leaving it a zombie (`waitid` with `WNOWAIT`), and
/// returns what it read from and wrote to storage, its reaped children included, from the
/// rusage the raw syscall fills (the libc wrapper and nix take none). Blocks are 512 bytes.
#[cfg(target_os = "linux")]
fn wait_exited(pid: u32) -> io::Result<crate::resources::ExitIo> {
    use nix::libc;
    // SAFETY: both are plain C structs of integers, for which all zero bits are valid.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `waitid` writes at most one `siginfo_t` and one `rusage` through the two
        // pointers, which point at live locals of those types. The arguments are passed as
        // longs, as the kernel reads them.
        let result = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::c_long::from(libc::P_PID),
                libc::c_long::from(pid),
                &raw mut info,
                libc::c_long::from(libc::WEXITED | libc::WNOWAIT),
                &raw mut usage,
            )
        };
        if result == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    let bytes = |blocks: libc::c_long| u64::try_from(blocks).unwrap_or(0).saturating_mul(512);
    Ok(crate::resources::ExitIo {
        read: bytes(usage.ru_inblock),
        written: bytes(usage.ru_oublock),
    })
}

/// Forwards lines from one pipe until EOF, then reports EOF.
async fn pump<R: AsyncRead + Unpin>(
    reader: R,
    run: u64,
    stream: LogStream,
    tx: mpsc::Sender<ChildEvent>,
) {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let mut buf = Vec::with_capacity(1024);
    while let Ok(true) = read_line_bounded(&mut reader, &mut buf, MAX_LINE_BYTES).await {
        let text = String::from_utf8_lossy(&buf).into_owned();
        if tx
            .send(ChildEvent::Line { run, stream, text })
            .await
            .is_err()
        {
            return;
        }
    }
    let _ = tx.send(ChildEvent::Eof { run, stream }).await;
}

/// Reads one line (without its newline) into `buf`, keeping at most `max`
/// bytes of it. Returns `Ok(false)` at EOF with nothing read.
async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> io::Result<bool> {
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(!buf.is_empty());
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let chunk_len = newline.unwrap_or(available.len());
        let room = max.saturating_sub(buf.len());
        buf.extend_from_slice(&available[..chunk_len.min(room)]);
        let consumed = chunk_len + usize::from(newline.is_some());
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

/// The binary process `pid` executes, by its sha256. On Linux that is the file the process
/// executed, through `/proc/<pid>/exe`, even after `path` was replaced, as `cargo build` does;
/// elsewhere, and on Linux once the process is gone, it is the file at `path`.
fn build_of(pid: u32, path: &Path) -> io::Result<BuildId> {
    #[cfg(target_os = "linux")]
    if let Ok(exe) = File::open(format!("/proc/{pid}/exe")) {
        return sha256_of(exe);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
    sha256_of(File::open(path)?)
}

fn sha256_of(mut file: File) -> io::Result<BuildId> {
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)?;
    let sha256 = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(BuildId { sha256 })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    /// An RPC port for [`super::first_taken`], whose probes the tests make up.
    fn rpc_port() -> [super::Listener; 1] {
        [super::Listener {
            role: launcher_types::PortRole::Rpc,
            addr: std::net::SocketAddr::from(([127, 0, 0, 1], 18232)),
        }]
    }

    /// After a stale zebrad was terminated on Windows, the port it listened on can be refused
    /// for a moment after it ended: a port in use is probed again until the wait has passed, so
    /// the start goes ahead once the port is released, and fails only after the whole wait when
    /// another program holds it.
    #[tokio::test(start_paused = true)]
    async fn a_port_in_use_is_probed_again_until_the_wait_has_passed() {
        use super::*;

        let listeners = rpc_port();
        let wait = Duration::from_secs(2);

        let probes = Cell::new(0);
        let released_after_three_probes = |_: &Listener| {
            probes.set(probes.get() + 1);
            (probes.get() <= 3).then_some(Refusal::InUse)
        };
        let start = tokio::time::Instant::now();
        let taken = first_taken(&listeners, wait, released_after_three_probes).await;
        assert_eq!(taken, None);
        assert_eq!(probes.get(), 4);
        let elapsed = start.elapsed();
        assert!(
            elapsed >= 3 * PORT_RETRY_INTERVAL && elapsed < wait,
            "{elapsed:?}"
        );

        let start = tokio::time::Instant::now();
        let held = |_: &Listener| Some(Refusal::InUse);
        let taken = first_taken(&listeners, wait, held).await;
        assert_eq!(taken, Some((listeners[0], Refusal::InUse)));
        let elapsed = start.elapsed();
        assert!(
            elapsed >= wait && elapsed < wait + PORT_RETRY_INTERVAL,
            "{elapsed:?}"
        );
    }

    /// A port the system refuses is not waited for; without a wait, as at every start but one
    /// after a stale zebrad was terminated on Windows, a port in use is probed once.
    #[tokio::test(start_paused = true)]
    async fn only_a_port_in_use_is_probed_again_and_only_with_a_wait() {
        use super::*;

        let listeners = rpc_port();
        let probes = &Cell::new(0);
        let probe = |refusal: Option<Refusal>| {
            probes.set(0);
            move |_: &Listener| {
                probes.set(probes.get() + 1);
                refusal
            }
        };

        let denied = first_taken(
            &listeners,
            Duration::from_secs(2),
            probe(Some(Refusal::Denied)),
        );
        assert_eq!(denied.await, Some((listeners[0], Refusal::Denied)));
        assert_eq!(probes.get(), 1);

        let in_use = first_taken(&listeners, Duration::ZERO, probe(Some(Refusal::InUse)));
        assert_eq!(in_use.await, Some((listeners[0], Refusal::InUse)));
        assert_eq!(probes.get(), 1);

        let free = first_taken(&listeners, Duration::from_secs(2), probe(None));
        assert_eq!(free.await, None);
        assert_eq!(probes.get(), 1);

        // On Unix a terminated zebrad's sockets are closed before it is gone.
        assert_eq!(STALE_PORT_WAIT.is_zero(), cfg!(not(windows)));
    }

    /// A panic the run outlived does not hide a later one that ends it, as Zakura's fatal
    /// `Zakura refuses to run` logged soon after a panic it caught: here the caught panic at
    /// 0 ms, the fatal one at 50 ms and the end at 120 ms, where a panic counts within 100 ms.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_panic_the_run_outlived_does_not_hide_the_one_that_ends_it() {
        use launcher_types::LogDialect;

        use super::*;
        use crate::process::ZebradCommand;

        // A Run needs the handle of a process: `true` ignores its arguments and exits.
        let spawner = Spawner::new(Handle::current()).expect("the spawner thread starts");
        let mut spawned = spawner
            .spawn(ZebradCommand::new("true", "zebrad.toml"))
            .await
            .expect("true spawns");
        spawned.child.wait().await.expect("true exits");
        let start = Instant::now();
        let mut run = Run {
            id: 1,
            handle: spawned.handle,
            detector: Detector::new(LogDialect::ZAKURA),
            deterministic_cause: None,
            detail: None,
            panics: VecDeque::new(),
            stdout_eof: false,
            stderr_eof: false,
            state: RunState::Starting,
            exit_seen: false,
            late_stop: None,
            start_replies: Vec::new(),
            started_at: start,
            running_since: None,
            tasks: Vec::new(),
            expected_sha256: None,
            _program_lease: None,
        };

        let within = Duration::from_millis(100);
        let caught = LogEvent::Panic {
            message: "a peer's task panicked".to_owned(),
        };
        run.note(caught, true, start, within);
        let fatal = LogEvent::EosHalt {
            message: "Zakura refuses to run".to_owned(),
        };
        run.note(fatal, true, start + Duration::from_millis(50), within);
        run.settle_panic(start + Duration::from_millis(120), within);

        assert_eq!(run.detail.as_deref(), Some("Zakura refuses to run"));
        assert_eq!(run.deterministic_cause, Some(ExitClass::EosHalt));
    }

    /// Linux: the hash is of the file the process executed, so replacing the file at its path
    /// after the spawn changes nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_binary_replaced_after_the_spawn_keeps_the_runs_hash() {
        use std::process::Command;

        use super::*;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("zebrad");
        // A link, not a copy: while this test writes a copy, a test on another thread may fork
        // a child that holds the copy open for writing until it execs, and then this spawn
        // fails with "Text file busy".
        std::os::unix::fs::symlink("/bin/sleep", &path).expect("link sleep");
        let executed = sha256_of(File::open(&path).expect("open")).expect("hash");
        let mut child = Command::new(&path).arg("30").spawn().expect("spawn");
        // With no pre_exec hook, unlike zebrad's spawn, spawn() uses posix_spawn, which can
        // return while `/proc/<pid>/exe` still names this test binary.
        let exe = format!("/proc/{}/exe", child.id());
        let sleep = std::fs::canonicalize(&path).expect("the link leads to sleep");
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_link(&exe).ok().as_ref() != Some(&sleep) {
            assert!(Instant::now() < deadline, "sleep's exec ends within 5 s");
            std::thread::sleep(Duration::from_millis(1));
        }
        let other = dir.path().join("other");
        std::fs::write(&other, b"a newer build").expect("write");
        std::fs::rename(&other, &path).expect("replace");

        let build = build_of(child.id(), &path);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(build.expect("hashed").sha256, executed.sha256);
        assert_ne!(
            sha256_of(File::open(&path).expect("open")).expect("hash"),
            executed,
            "the path names another file now"
        );
    }
}
