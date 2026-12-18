//! The zebrad supervisor: one actor task owns the child process and publishes
//! its state.
//!
//! Commands arrive over an `mpsc` channel, state leaves over a `watch` channel,
//! and log lines fan out over a `broadcast` channel with a bounded history for
//! late subscribers. There are no locks: every piece of mutable state lives in
//! the actor task.
//!
//! ```text
//!   SupervisorHandle ──Cmd──▶ actor ──▶ watch<Status>
//!        ▲                     │ ▲ ──▶ watch<Option<TreeProbe>>
//!        │                     │ │ ──▶ broadcast<Arc<LogLine>>
//!        │                     │ │ ──▶ watch<LogCounts>
//!        └── status/logs ──────┘ │
//!                 stdout/stderr readers, exit waiter ──ChildEvent──┘
//! ```
//!
//! A run is [`Phase::Starting`](launcher_types::Phase::Starting) from its spawn until the
//! node's RPC monitor finds its RPC answering and marks it ready
//! ([`SupervisorHandle::mark_ready`]); then it is `Running`. No log line gates that, so a zebrad
//! that logs only warnings, or another implementation's lines, gets there too. A start waits for
//! it at most [`SupervisorConfig::start_reply_wait`].
//!
//! The actor counts the WARN, ERROR and stderr lines of the current run as it records them
//! ([`LogCounts`]), with a total of the warnings and errors of all its runs, and publishes the
//! counts as they move, so a node whose log nobody streams still has its problems counted.
//!
//! The probe watch tells the ResourceHub which process tree to read: `Some` from the spawn
//! until the run is finalized, after its exit drain. On Linux, with
//! [`SupervisorConfig::final_readings`] set, the exit waiter holds an exited zebrad unreaped
//! while the hub takes the run's final reading, for at most [`FINAL_READING_WAIT`]: the zombie
//! keeps its final CPU times, and `waitid` reports its final I/O. The waiter tells the actor
//! of the exit before the hold, so a stop whose grace period ends during it is not escalated.
//!
//! The log stream also carries the launcher's own lines (`LogStream::Launcher`):
//! the actor's notes about what it did (`zebrad started`, `restarting zebrad
//! in 4s`) and whatever callers add with [`SupervisorHandle::note`], which
//! never waits, so a `tracing` layer can forward the launcher's log events
//! into the same ring. Every such line has the launcher's timestamp in
//! zebrad's format, a level and a target.

use std::{
    io,
    net::{Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

use launcher_types::{ExitInfo, LogCounts, LogLevel, LogLine, NodeProgram, PortRole, Status};
use socket2::{Domain, Socket, Type};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::{
    log_span::LogSpan,
    logfile::RotatingLogConfig,
    pidfile::StaleProcess,
    policy::{RestartPolicy, RevivePolicy},
    process::{Spawner, TreeProbe, ZebradCommand},
    resources::FinalReadings,
};

mod actor;

/// Extra time on top of the stop grace period before giving up on a clean
/// shutdown: 70 s in total with the default 60 s grace.
const SHUTDOWN_MARGIN: Duration = Duration::from_secs(10);
/// The shutdown cap is never shorter than this.
const MIN_SHUTDOWN_CAP: Duration = Duration::from_secs(70);
/// How long the exit waiter holds an exited zebrad, unreaped, for the ResourceHub's final
/// reading of its run ([`SupervisorConfig::final_readings`]).
pub const FINAL_READING_WAIT: Duration = Duration::from_secs(2);
/// How long a start waits for its run to be ready before it is answered anyway, with zebrad
/// still starting: the default [`SupervisorConfig::start_reply_wait`].
pub const START_REPLY_WAIT: Duration = Duration::from_secs(30);
/// How soon after a panic zebrad must exit for the panic to be how its run ended: the default
/// [`SupervisorConfig::panic_exit_within`]. zebrad's panics abort it at once. Zakura's unwind
/// and it catches those of the tasks it can drop, such as a peer's, and runs on: a panic it
/// outlives by this long was caught. Longer than an exit held for its final reading
/// ([`FINAL_READING_WAIT`]) and the unwinding of an uncaught panic.
pub const PANIC_EXIT_WITHIN: Duration = Duration::from_secs(10);

/// How long to wait for zebrad to stop, given the stop grace period, before
/// giving up on a clean shutdown. Callers of a running supervisor use
/// [`SupervisorHandle::shutdown_cap`], which applies its actual grace.
pub fn shutdown_cap(grace: Duration) -> Duration {
    (grace + SHUTDOWN_MARGIN).max(MIN_SHUTDOWN_CAP)
}

/// The program a supervisor's next spawn runs ([`SupervisorHandle::set_command`]): its binary
/// with the node's program it was resolved from, which the run's status names
/// ([`Status::program`]), or why it has none, which fails the spawn as
/// [`launcher_types::ExitClass::SpawnFailed`] with the reason.
pub type ProgramCommand = Result<(PathBuf, NodeProgram), String>;

/// What [`SupervisorConfig::before_spawn`] runs before every spawn: given the options of the
/// start the spawn serves (a crash restart's are the default), it returns the addresses zebrad
/// will listen on.
#[derive(Clone)]
pub struct BeforeSpawn(pub Arc<dyn Fn(StartOptions) -> Vec<Listener> + Send + Sync>);

impl std::fmt::Debug for BeforeSpawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BeforeSpawn")
    }
}

/// How the supervisor runs zebrad.
#[derive(Clone, Debug)]
pub struct SupervisorConfig {
    /// The zebrad command line; [`SupervisorHandle::set_command`] replaces its binary.
    pub command: ZebradCommand,
    /// Why `command` has no binary yet, if it has none: every spawn fails with it until
    /// [`SupervisorHandle::set_command`] gives one. A node's runtime starts this way, as its
    /// node resolves the program at every start.
    pub unresolved: Option<String>,
    /// Run on a blocking thread before every spawn of `command`, crash restarts included: a
    /// node's runtime writes the managed keys of its `zebrad.toml` there and returns the
    /// addresses zebrad will listen on, from one reading of the node. Each is checked before the
    /// spawn: one that another program holds fails the start as
    /// [`launcher_types::ExitClass::PortInUse`] before zebrad runs. zebrad's own detection of a
    /// port in use stays the backstop: the check binds each address briefly ([`refusal`]),
    /// which some systems allow even while another program listens there. The RPC, metrics and
    /// health ones are the run's `Status::rpc_addr`, `metrics_addr` and `health_addr`. `None`
    /// runs nothing and checks no address.
    pub before_spawn: Option<BeforeSpawn>,
    /// How long a requested stop may take before zebrad is killed. Fixed for
    /// the supervisor's lifetime; [`SupervisorHandle::stop_grace`] reports it.
    pub stop_grace: Duration,
    /// After zebrad exits, how long to wait for its pipes to close before the
    /// run is classified (a grandchild could keep them open).
    pub exit_drain: Duration,
    /// How soon after a panic zebrad must exit for the panic to be the run's exit detail and,
    /// by its text, its class ([`PANIC_EXIT_WITHIN`]). The first panic counts, unless the run
    /// outlived it by this long: then the first one after it does.
    pub panic_exit_within: Duration,
    /// How long a start waits for its run to be ready ([`SupervisorHandle::mark_ready`]) before
    /// it is answered with zebrad still starting.
    pub start_reply_wait: Duration,
    /// How many log lines to keep for late subscribers: a new subscription's replay and
    /// [`SupervisorHandle::history_since`] come from these.
    pub history_capacity: usize,
    /// Capacity of the live log broadcast; slow subscribers see a gap.
    pub broadcast_capacity: usize,
    /// When to restart after a crash.
    pub restart: RestartPolicy,
    /// When to start zebrad again after it gave up ([`Phase::Failed`](launcher_types::Phase)),
    /// unless a stop was asked for or the failure cannot change by itself
    /// ([`crate::policy::revivable`]). `None` (the desktop) waits for the user. A revive that
    /// comes due is announced ([`SupervisorHandle::revives_due`]) and its node starts it
    /// ([`SupervisorHandle::revive`]), as it does a start: with its program resolved again.
    pub revive: Option<RevivePolicy>,
    /// Where to record the running zebrad's pid, if anywhere.
    pub pidfile: Option<PathBuf>,
    /// Where to copy zebrad's output on disk, if anywhere.
    pub log_file: Option<RotatingLogConfig>,
    /// Where the actor, its log-file writer and each run's exit waiter log. By default the span
    /// current at [`spawn`]; a node's runtime gives the node's spec, so the
    /// lines of a renamed node name its new id.
    pub log_span: LogSpan,
    /// Where to ask the ResourceHub for the final reading of each run, if
    /// anywhere: on Linux, once zebrad has exited, the exit waiter asks with
    /// what zebrad read and wrote, holds it unreaped until the hub answers or
    /// [`FINAL_READING_WAIT`] has passed, then reaps it. A node's runtime
    /// gives the node's registration on the hub. Without it, and on macOS and
    /// Windows, zebrad is reaped at once, and its run's last sample is the last
    /// one taken on the hub's tick.
    pub final_readings: Option<FinalReadings>,
    /// The thread that spawns zebrad, if a caller shares one: a node's runtime gives the
    /// registry's, so the parent-death signal of every node follows that one thread, which
    /// lives as long as the registry. Without it the supervisor starts a thread of its own,
    /// which lives as long as the supervisor.
    pub spawner: Option<Spawner>,
    /// The wall clock, which counts the time the computer sleeps, by which a revive also comes
    /// due; tests move it.
    pub wall_clock: fn() -> SystemTime,
}

/// An address zebrad will listen on ([`BeforeSpawn`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listener {
    /// What the port is for, to name it in the failure.
    pub role: PortRole,
    /// The address to try binding before zebrad starts.
    pub addr: SocketAddr,
}

/// Why a node cannot listen on a port ([`refusal`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Another program holds it.
    InUse,
    /// The system keeps it from Zeal's nodes: on Unix, a port below 1024 without the rights
    /// for it.
    Denied,
}

/// Why binding a TCP socket to `addr` is [`refused`], if it is: another socket holds it, or
/// the system keeps it from Zeal's nodes. Any other failure (no IPv6) does not count; zebrad
/// reports it.
///
/// The probe binds but never listens, so the launcher itself never listens
/// on a non-loopback address: Windows Defender Firewall asks about a program
/// at its first `listen` there, and that prompt is for zebrad. Like the
/// standard library's listener, the probe allows reusing the address on
/// Unix, so a port with connections in `TIME_WAIT` is free; on Windows that
/// option would let the bind succeed over a live listener, so it is not set.
fn tcp_refusal(addr: SocketAddr) -> Option<Refusal> {
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
    };
    let socket = socket.ok()?;
    #[cfg(unix)]
    socket.set_reuseaddr(true).ok()?;
    refused(socket.bind(addr))
}

/// Whether a bind failed as a node's own would: `AddrInUse`, or `PermissionDenied`. On Windows
/// that is how a port in an excluded range (Hyper-V, WSL2, Docker) or one held for exclusive use
/// is refused (`WSAEACCES`), so it is in use; on Unix the system keeps the port from Zeal.
fn refused<T>(bound: io::Result<T>) -> Option<Refusal> {
    match bound.err()?.kind() {
        io::ErrorKind::AddrInUse => Some(Refusal::InUse),
        io::ErrorKind::PermissionDenied if cfg!(windows) => Some(Refusal::InUse),
        io::ErrorKind::PermissionDenied => Some(Refusal::Denied),
        _ => None,
    }
}

/// Why binding a UDP socket to `addr`, an IPv6 address, for IPv6 alone is [`refused`], as it is
/// while a program holds the port there, for IPv6 alone or for both. IPv6 alone, as the IPv4
/// probe before it has IPv4: a process forked meanwhile on another thread (another node's
/// zebrad) keeps a copy of that probe's socket for a moment ([`crate::process::InheritNone`]),
/// and a bind for both would find the port in use by it. A host without IPv6 fails the bind,
/// which does not count.
fn udp_v6_refusal(addr: SocketAddr) -> Option<Refusal> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, None).ok()?;
    socket.set_only_v6(true).ok()?;
    refused(socket.bind(&addr.into()))
}

/// Why a node cannot listen on `listener`'s address, if it cannot: [`tcp_refusal`] for a TCP
/// listener, a UDP bind for Zakura's QUIC one (IPv4, and `[::]` for IPv6 alone:
/// [`udp_v6_refusal`]). A P2P port is probed on `[::]`
/// too when unspecified, where zebrad listens: a program that listens there for IPv6 only
/// holds it as well. On macOS and Windows, `SO_REUSEADDR` / non-exclusive binds allow wildcard
/// and loopback listeners to coexist on `bind`, so wildcard listeners are also checked against
/// loopback and loopback listeners against wildcard (`Refusal::InUse` only). A host without IPv6
/// fails that bind otherwise, and the port counts as free.
pub fn refusal(listener: &Listener) -> Option<Refusal> {
    let port = listener.addr.port();
    match listener.role {
        PortRole::Quic => {
            let v6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, port));
            refused(std::net::UdpSocket::bind(listener.addr)).or_else(|| udp_v6_refusal(v6))
        }
        PortRole::P2p => {
            let primary = if listener.addr.ip().is_unspecified() {
                let v6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, port));
                tcp_refusal(listener.addr).or_else(|| tcp_refusal(v6))
            } else {
                tcp_refusal(listener.addr)
            };
            if primary.is_some() {
                return primary;
            }
            #[cfg(not(target_os = "linux"))]
            if listener.addr.ip().is_unspecified() {
                let lo4 = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
                let lo6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
                return tcp_in_use(lo4).or_else(|| tcp_in_use(lo6));
            }
            None
        }
        _ => {
            if let Some(refusal) = tcp_refusal(listener.addr) {
                return Some(refusal);
            }
            #[cfg(not(target_os = "linux"))]
            if listener.addr.ip().is_loopback() {
                let any4 = SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, port));
                let any6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, port));
                return tcp_in_use(any4).or_else(|| tcp_in_use(any6));
            }
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn tcp_in_use(addr: SocketAddr) -> Option<Refusal> {
    tcp_refusal(addr).filter(|&r| r == Refusal::InUse)
}

impl SupervisorConfig {
    /// Production defaults around `command`: a 60 s stop grace (zebrad's own
    /// task shutdown timeout is 20 s), [`PANIC_EXIT_WITHIN`], [`START_REPLY_WAIT`], 2,000
    /// lines of history, the default restart policy, no revive, no pid file, no log file,
    /// nothing before a spawn and so no address to check, logs in the span current at
    /// [`spawn`], no final readings, a spawner thread of its own and the system's wall clock.
    pub fn new(command: ZebradCommand) -> Self {
        Self {
            command,
            unresolved: None,
            before_spawn: None,
            stop_grace: Duration::from_secs(60),
            exit_drain: Duration::from_secs(2),
            panic_exit_within: PANIC_EXIT_WITHIN,
            start_reply_wait: START_REPLY_WAIT,
            history_capacity: 2_000,
            broadcast_capacity: 1024,
            restart: RestartPolicy::default(),
            revive: None,
            pidfile: None,
            log_file: None,
            log_span: LogSpan::Current,
            final_readings: None,
            spawner: None,
            wall_clock: SystemTime::now,
        }
    }
}

/// Why a supervisor operation failed.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    /// zebrad could not be spawned.
    #[error("could not start zebrad: {0}")]
    Spawn(#[source] io::Error),
    /// A zebrad from an earlier launcher run is still alive; see
    /// [`StartOptions::kill_stale`].
    #[error("a zebrad from an earlier launcher run is still running (pid {})", .0.pid)]
    StaleProcess(StaleProcess),
    /// zebrad exited before it finished starting.
    #[error("zebrad exited while starting ({:?}){}", .0.class, detail_suffix(.0))]
    ExitedDuringStart(ExitInfo),
    /// A port zebrad needs is held by another program, so zebrad was not
    /// started; the message names it.
    #[error("{0}")]
    PortInUse(String),
    /// A stop sent after the start cancelled it: the start was still being prepared (its
    /// release downloading, [`StartOptions::stops_seen`]), or waiting for an earlier stop to
    /// finish, so zebrad was not started again, or for its run's RPC, and that run is stopping.
    #[error("a stop sent after the start cancelled it")]
    Cancelled,
    /// The supervisor is shutting down or has shut down.
    #[error("the supervisor has shut down")]
    Closed,
}

fn detail_suffix(info: &ExitInfo) -> String {
    info.detail
        .as_deref()
        .map(|detail| format!(": {detail}"))
        .unwrap_or_default()
}

/// Options for [`SupervisorHandle::start_with`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartOptions {
    /// Terminate a zebrad left behind by an earlier launcher run before
    /// starting. Without this, such a process makes the start fail with
    /// [`SupervisorError::StaleProcess`] so the user can decide.
    pub kill_stale: bool,
    /// The caller holds the node's config permit for the whole start and writes no file
    /// meanwhile: a config apply's start. [`SupervisorConfig::before_spawn`] then writes the
    /// managed keys, which it otherwise leaves to the permit's holder.
    pub holds_config: bool,
    /// How many stops had been sent ([`SupervisorHandle::stops`]) when the caller began to
    /// prepare the start: if one was sent since, while there was nothing to stop yet (a
    /// release downloading), the start is cancelled ([`SupervisorError::Cancelled`]). `None`
    /// checks nothing.
    pub stops_seen: Option<u64>,
}

/// A log subscription: what was logged so far, then a live feed.
#[derive(Debug)]
pub struct LogSubscription {
    /// The retained history, oldest first.
    pub history: Vec<Arc<LogLine>>,
    /// Lines logged after the snapshot. A `Lagged` error means lines were
    /// missed; fetch them with [`SupervisorHandle::history_since`].
    pub live: broadcast::Receiver<Arc<LogLine>>,
}

impl LogSubscription {
    /// Leaves out of the history the lines before `since`, which the subscriber holds already:
    /// a window that streams a node's log again after a hide or another page needs only what
    /// came since, not the whole ring again. A `since` past the line after the newest kept is
    /// not this log's: the node was removed and added again, its lines numbered from 0 again,
    /// so the whole history stays.
    pub fn from_seq(mut self, since: u64) -> Self {
        let next = self
            .history
            .last()
            .map_or(0, |line| line.seq.saturating_add(1));
        if since <= next {
            self.history.retain(|line| line.seq >= since);
            if since > 0
                && let Some(first) = self.history.first().map(|line| line.seq)
                && first > since
            {
                self.history
                    .insert(0, Arc::new(LogLine::gap_marker(first - since, first - 1)));
            }
        }
        self
    }
}

/// A launcher line for the log stream: what the launcher did or decided,
/// shown next to zebrad's lines. See [`SupervisorHandle::note`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// When it happened, by the launcher's clock.
    pub at: SystemTime,
    /// How loud it is.
    pub level: LogLevel,
    /// Where it came from: a `tracing` target such as `zeal::updater`.
    pub target: String,
    /// The message, with any fields appended as `key=value`.
    pub message: String,
}

enum Cmd {
    Start {
        options: StartOptions,
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    Subscribe {
        reply: oneshot::Sender<LogSubscription>,
    },
    History {
        since: u64,
        reply: oneshot::Sender<Vec<Arc<LogLine>>>,
    },
    /// A launcher line for the log stream. No reply: see [`SupervisorHandle::note`].
    Note(Note),
    /// The program of the next spawn: see [`SupervisorHandle::set_command`].
    SetCommand {
        program: ProgramCommand,
        lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
    },
    /// See [`SupervisorHandle::set_downloading`].
    Downloading(Option<String>),
    /// Run `run` is ready: see [`SupervisorHandle::mark_ready`].
    Ready {
        run: u64,
    },
    /// The revive that came due, prepared or not: see [`SupervisorHandle::revive`].
    Revive {
        prepared: Result<StartOptions, String>,
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    },
}

/// A cloneable handle to the supervisor actor.
#[derive(Clone, Debug)]
pub struct SupervisorHandle {
    cmd: mpsc::Sender<Cmd>,
    status: watch::Receiver<Status>,
    probe: watch::Receiver<Option<TreeProbe>>,
    log_counts: watch::Receiver<LogCounts>,
    stop_grace: Duration,
    /// Every stop sent, counted as it is sent ([`SupervisorHandle::stops`]).
    stops: Arc<watch::Sender<u64>>,
    /// Every revive that came due ([`SupervisorHandle::revives_due`]).
    revives_due: watch::Receiver<u64>,
}

/// Starts the supervisor actor. Must be called from within a Tokio runtime.
/// The actor, its log-file writer and each run's exit waiter log in
/// [`SupervisorConfig::log_span`], so a node's supervisor logs to that node.
///
/// zebrad is not started until [`SupervisorHandle::start`] is called.
pub fn spawn(config: SupervisorConfig) -> io::Result<SupervisorHandle> {
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (status_tx, status_rx) = watch::channel(Status {
        stop_is_graceful: config.command.stop_is_graceful(),
        kind: config.command.imp.kind,
        ..Status::default()
    });
    let (probe_tx, probe_rx) = watch::channel(None);
    let (log_counts_tx, log_counts_rx) = watch::channel(LogCounts::default());
    let (stops, stops_rx) = watch::channel(0);
    let (revives_due_tx, revives_due) = watch::channel(0);
    let stop_grace = config.stop_grace;
    let mut span = config.log_span.clone().here();
    let actor = span.get().in_scope(|| {
        actor::Actor::new(
            config,
            cmd_rx,
            status_tx,
            probe_tx,
            log_counts_tx,
            stops_rx,
            revives_due_tx,
        )
    })?;
    tokio::spawn(span.instrument(actor.run()));
    Ok(SupervisorHandle {
        cmd: cmd_tx,
        status: status_rx,
        probe: probe_rx,
        log_counts: log_counts_rx,
        stop_grace,
        stops: Arc::new(stops),
        revives_due,
    })
}

impl SupervisorHandle {
    /// The current status.
    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// How long a requested stop may take before zebrad is killed
    /// ([`SupervisorConfig::stop_grace`]).
    pub fn stop_grace(&self) -> Duration {
        self.stop_grace
    }

    /// How long a caller should wait for [`Self::stop`] or [`Self::shutdown`]
    /// before giving up: [`shutdown_cap`] of the actual grace, so the cap
    /// always outlasts the escalation to a kill.
    pub fn shutdown_cap(&self) -> Duration {
        shutdown_cap(self.stop_grace)
    }

    /// A receiver that wakes on every status change.
    pub fn watch_status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// A receiver of the current run's [`TreeProbe`]: `Some` from the spawn until the run is
    /// finalized (after its exit drain), `None` between runs. A new run has a higher run id.
    /// The sender closes when the actor ends.
    pub fn watch_probe(&self) -> watch::Receiver<Option<TreeProbe>> {
        self.probe.clone()
    }

    /// A receiver of the current run's [`LogCounts`]: its WARN, ERROR and stderr lines, the
    /// launcher's notes included, published as they move. A new run counts from 0 under its
    /// own id, and carries on the total of every run's warnings and errors
    /// ([`LogCounts::problems_total`]); before the first, the counts are run 0's. The sender
    /// closes when the actor ends.
    pub fn watch_log_counts(&self) -> watch::Receiver<LogCounts> {
        self.log_counts.clone()
    }

    /// How many stops were sent to the supervisor, counted as each is sent, even with nothing
    /// to stop: a start still being prepared (its release downloading) watches it to end when
    /// a stop comes ([`StartOptions::stops_seen`]). A restart's own stop is not counted.
    pub fn stops(&self) -> watch::Receiver<u64> {
        self.stops.subscribe()
    }

    /// Counts the revives that came due ([`SupervisorConfig::revive`]): the node's runtime
    /// starts each ([`Self::revive`]). The sender closes when the actor ends.
    pub fn revives_due(&self) -> watch::Receiver<u64> {
        self.revives_due.clone()
    }

    /// Starts the revive that came due ([`Self::revives_due`]) with `prepared`'s options, once
    /// its node holds a start permit and resolved the program again, as for a start. It counts
    /// in [`Status::restarts`]; one that cannot start anything schedules the next. `Err(why)`
    /// says the node could not prepare it: the node stays failed until the next revive. A stop
    /// or a start since it came due ended it: then this starts nothing and answers
    /// [`SupervisorError::Cancelled`]. Answered as [`Self::start`] is.
    pub async fn revive(
        &self,
        prepared: Result<StartOptions, String>,
    ) -> Result<(), SupervisorError> {
        let (reply, response) = oneshot::channel();
        self.send(Cmd::Revive { prepared, reply }).await?;
        response.await.map_err(|_| SupervisorError::Closed)?
    }

    /// The current stop count, for a restart-like operation such as config apply.
    pub(crate) fn stops_count(&self) -> u64 {
        *self.stops.borrow()
    }

    /// Waits until `predicate` holds for the status, checking the current
    /// value first. Fails with [`SupervisorError::Closed`] once the actor is gone.
    pub async fn wait_until(
        &self,
        mut predicate: impl FnMut(&Status) -> bool,
    ) -> Result<Status, SupervisorError> {
        let mut rx = self.status.clone();
        loop {
            {
                let status = rx.borrow_and_update();
                if predicate(&status) {
                    return Ok(status.clone());
                }
            }
            rx.changed().await.map_err(|_| SupervisorError::Closed)?;
        }
    }

    /// Starts zebrad and waits until its run is ready (phase `Running`), or for
    /// [`SupervisorConfig::start_reply_wait`], after which it answers `Ok` with zebrad still
    /// `Starting`. A stop sent meanwhile ends the wait at once with
    /// [`SupervisorError::Cancelled`]. Also cancels a pending crash restart and resets the crash
    /// history, since the user asked explicitly.
    pub async fn start(&self) -> Result<(), SupervisorError> {
        self.start_with(StartOptions::default()).await
    }

    /// [`Self::start`] with options.
    pub async fn start_with(&self, options: StartOptions) -> Result<(), SupervisorError> {
        self.send_start(options).await?.await
    }

    /// Sends a start and returns its answer to wait for: a command sent once this has returned
    /// is handled after the start, so a [`Self::stop`] then stops what it launched.
    pub async fn send_start(
        &self,
        options: StartOptions,
    ) -> Result<impl Future<Output = Result<(), SupervisorError>> + Send + 'static, SupervisorError>
    {
        let (reply, response) = oneshot::channel();
        self.send(Cmd::Start { options, reply }).await?;
        Ok(async move { response.await.map_err(|_| SupervisorError::Closed)? })
    }

    /// Sets the program every spawn from the next one on runs, crash restarts included: a binary,
    /// or why there is none ([`ProgramCommand`]). Sent before a start, it is in place for it.
    pub async fn set_command(&self, program: ProgramCommand) -> Result<(), SupervisorError> {
        self.set_command_leased(program, None).await
    }

    /// Like [`Self::set_command`], keeping `lease` alive while the supervisor is armed with or
    /// running `program`.
    pub async fn set_command_leased(
        &self,
        program: ProgramCommand,
        lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<(), SupervisorError> {
        self.send(Cmd::SetCommand { program, lease }).await
    }

    /// Shows in the status the release a start, a restart or a config apply waits for while it
    /// downloads, or none once it ends ([`Status::downloading`]). It returns once the command is
    /// queued: the status shows the tag when the supervisor takes it, which can be after this
    /// returns, and before any command sent later.
    pub async fn set_downloading(&self, tag: Option<String>) -> Result<(), SupervisorError> {
        self.send(Cmd::Downloading(tag)).await
    }

    /// Run `run`'s RPC answered: if it is the current run and still starting, it is `Running`
    /// and the starts waiting on it are answered. Any other run's is ignored. The node's RPC
    /// monitor sends it.
    pub async fn mark_ready(&self, run: u64) -> Result<(), SupervisorError> {
        self.send(Cmd::Ready { run }).await
    }

    /// Stops zebrad (gracefully, then by force after the grace period) and
    /// waits until it has exited. Cancels a pending restart, a start sent
    /// while an earlier stop was under way, and the starts waiting for the
    /// stopped run's RPC ([`SupervisorError::Cancelled`]), and a start still being prepared
    /// ([`StartOptions::stops_seen`]). Otherwise does nothing if zebrad is not running.
    pub async fn stop(&self) -> Result<(), SupervisorError> {
        self.stops
            .send_modify(|stops| *stops = stops.wrapping_add(1));
        self.send_stop().await
    }

    async fn send_stop(&self) -> Result<(), SupervisorError> {
        let (reply, response) = oneshot::channel();
        self.send(Cmd::Stop { reply }).await?;
        response.await.map_err(|_| SupervisorError::Closed)
    }

    /// Stops zebrad without incrementing [`Self::stops`], so a restart-like operation can tell
    /// an external stop sent meanwhile apart from its own stop.
    pub(crate) async fn stop_for_restart(&self) -> Result<(), SupervisorError> {
        self.send_stop().await
    }

    /// Stops zebrad, then starts it again.
    pub async fn restart(&self) -> Result<(), SupervisorError> {
        self.restart_with(StartOptions::default()).await
    }

    /// [`Self::restart`] with options for its start; its own stop is not counted
    /// ([`Self::stops`]).
    pub async fn restart_with(&self, options: StartOptions) -> Result<(), SupervisorError> {
        self.send_stop().await?;
        self.start_with(options).await
    }

    /// Stops zebrad and ends the actor. Further commands fail with
    /// [`SupervisorError::Closed`].
    pub async fn shutdown(&self) -> Result<(), SupervisorError> {
        let (reply, response) = oneshot::channel();
        self.send(Cmd::Shutdown { reply }).await?;
        response.await.map_err(|_| SupervisorError::Closed)
    }

    /// Takes a consistent snapshot of the log history plus a live feed.
    pub async fn subscribe(&self) -> Result<LogSubscription, SupervisorError> {
        let (reply, response) = oneshot::channel();
        self.send(Cmd::Subscribe { reply }).await?;
        response.await.map_err(|_| SupervisorError::Closed)
    }

    /// The retained lines with `seq >= since`, oldest first.
    pub async fn history_since(&self, since: u64) -> Result<Vec<Arc<LogLine>>, SupervisorError> {
        let (reply, response) = oneshot::channel();
        self.send(Cmd::History { since, reply }).await?;
        response.await.map_err(|_| SupervisorError::Closed)
    }

    /// Adds a launcher line to the log stream, timestamped now: what the
    /// launcher did or decided, next to zebrad's lines. It never waits: the
    /// line goes to the actor with `try_send`, so a `tracing` layer may call
    /// this from a logging callback. Returns false when the line was dropped
    /// because the actor is behind (its command queue is full) or gone.
    pub fn note(&self, level: LogLevel, target: &str, message: impl Into<String>) -> bool {
        self.note_at(Note {
            at: SystemTime::now(),
            level,
            target: target.to_string(),
            message: message.into(),
        })
    }

    /// [`Self::note`] with every field given, for an event that happened
    /// earlier.
    pub fn note_at(&self, note: Note) -> bool {
        self.cmd.try_send(Cmd::Note(note)).is_ok()
    }

    async fn send(&self, cmd: Cmd) -> Result<(), SupervisorError> {
        self.cmd
            .send(cmd)
            .await
            .map_err(|_| SupervisorError::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A supervisor with the production defaults whose zebrad is never started.
    fn idle_supervisor() -> SupervisorHandle {
        spawn(SupervisorConfig::new(ZebradCommand::new(
            "zebrad",
            "zebrad.toml",
        )))
        .expect("the supervisor starts")
    }

    /// Logs `note 0` to `note {count - 1}` through the queue, waiting for room: `note` would
    /// drop a line once 64 wait.
    async fn send_notes(handle: &SupervisorHandle, count: u64) {
        for n in 0..count {
            let note = Note {
                at: SystemTime::now(),
                level: LogLevel::Info,
                target: "zeal::test".to_string(),
                message: format!("note {n}"),
            };
            handle.send(Cmd::Note(note)).await.expect("the actor runs");
        }
    }

    #[tokio::test]
    async fn history_keeps_two_thousand_lines() {
        let handle = idle_supervisor();
        send_notes(&handle, 2_500).await;

        let history = handle.history_since(0).await.expect("the actor runs");
        assert_eq!(history.len(), 2_000, "the newest 2,000 lines");
        assert_eq!(history.first().map(|line| line.seq), Some(500));
        assert_eq!(
            history.last().map(|line| line.message.as_str()),
            Some("note 2499")
        );
        // A late subscriber's replay is the ring, so it is capped too.
        let replay = handle.subscribe().await.expect("the actor runs").history;
        assert_eq!(replay.len(), 2_000);
        handle.shutdown().await.expect("the actor shuts down");
    }

    /// M3 review: every show of the window, and every return to the Dashboard or the Logs page,
    /// subscribed again with no `since`, so the whole ring (2,000 lines, about 0.64 MB) went to
    /// the UI again, which dropped every line it held. A subscription from a line on replays
    /// only the lines from it.
    #[tokio::test]
    async fn a_subscription_from_a_line_replays_only_the_lines_from_it() {
        let handle = idle_supervisor();
        send_notes(&handle, 100).await;
        let seqs = |subscription: LogSubscription| -> Vec<u64> {
            subscription.history.iter().map(|line| line.seq).collect()
        };
        let subscribe = || async { handle.subscribe().await.expect("the actor runs") };
        assert_eq!(seqs(subscribe().await.from_seq(97)), [97, 98, 99]);
        assert!(seqs(subscribe().await.from_seq(100)).is_empty(), "all held");
        assert_eq!(seqs(subscribe().await.from_seq(0)).len(), 100);
        // Numbers past the next line are another runtime's: the whole ring.
        assert_eq!(seqs(subscribe().await.from_seq(5_000)).len(), 100);

        // When lines between `since` and the ring's oldest retained entry were evicted,
        // `from_seq` prepends a gap marker so the subscriber sees the drop.
        send_notes(&handle, 2_500).await;
        let resumed = subscribe().await.from_seq(100);
        let gap = resumed.history.first().expect("gap marker");
        assert_eq!(gap.dropped, Some(500));
        assert_eq!(gap.seq, 599);
        assert_eq!(resumed.history.get(1).map(|l| l.seq), Some(600));
        handle.shutdown().await.expect("the actor shuts down");
    }

    /// A Zakura node's start was refused, its QUIC port "in use by another program", while a
    /// test spawned another zebrad: the probe's UDP socket on 0.0.0.0, closed, was still open in
    /// the process being spawned, and the probe's next bind, on `[::]` for IPv4 and IPv6, met it.
    /// That bind is for IPv6 alone now, and still meets a socket on `[::]`, for IPv6 alone or
    /// for both.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_quic_probe_s_ipv6_bind_meets_ipv6_sockets_alone() {
        let any = |port| SocketAddr::from((Ipv6Addr::UNSPECIFIED, port));
        // The IPv4 probe's socket, still open in a process being spawned.
        let v4 = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).expect("bound");
        let port = v4.local_addr().expect("its address").port();
        assert_eq!(udp_v6_refusal(any(port)), None);

        for only_v6 in [true, false] {
            let held = Socket::new(Domain::IPV6, Type::DGRAM, None).and_then(|socket| {
                socket.set_only_v6(only_v6)?;
                socket.bind(&any(0).into())?;
                Ok(socket)
            });
            let Ok(held) = held else {
                eprintln!("skipped: this host has no IPv6");
                return;
            };
            let addr = held.local_addr().expect("its address");
            let port = addr.as_socket().expect("an IP address").port();
            let refusal = udp_v6_refusal(any(port));
            assert_eq!(refusal, Some(Refusal::InUse), "IPv6 alone: {only_v6}");
        }
    }
}
