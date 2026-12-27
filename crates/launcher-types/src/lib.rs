//! Types shared by the Zeal backend and its UI.
//!
//! This crate is compiled both natively and to WebAssembly, so it stays free of
//! async runtimes, Tauri, and platform-specific code.

#![forbid(unsafe_code)]

use std::{
    fmt,
    net::SocketAddr,
    ops::RangeInclusive,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

pub mod alerts;
pub mod format;
mod health;
pub mod herd;
pub mod history;
pub mod map;
pub mod metrics;
mod nodes;
pub mod peers;
pub mod perf;
mod resources;
pub mod status;
mod tick;
pub mod web;
mod zebrad;

pub use health::{Level, NO_PEERS_FOR, STALE_AFTER, SYNCED_PROGRESS, VOLUME_GAP, VOLUME_INTERVAL};
pub use nodes::{
    LogDialect, MAX_NODES, NodeDraft, NodeEvent, NodeId, NodeInfo, NodeKind, NodePort, NodeProgram,
    NodeUpdate, PortRole, REFUSED_P2P_PORTS, RESERVED_PORTS, ReleaseInfo, ReleaseState,
    assign_ports, canonical_target, node_ports, port_role_problem,
};
pub use resources::{
    MAX_MEMBERS, MachineResources, MemoryPressure, NodeResources, Platform, ProcessUsage,
    VolumeUsage,
};
pub use tick::{NodeTick, Tick};
pub use zebrad::{NodeDocs, ZebradChannel, semver_newer};

/// The names of the events the backend emits and the UI listens to. Logs do
/// not go through an event: they take a `tauri::ipc::Channel` of
/// `Vec<LogLine>` batches, set up by the `subscribe_logs` command for one
/// node.
///
/// An event about one node carries a [`NodeEvent`](crate::NodeEvent): the
/// node's id and the value, `{"node": "zebrad-mainnet", "value": ...}`.
pub mod events {
    /// Every change of the node list: a `Vec<NodeInfo>`
    /// ([`NodeInfo`](crate::NodeInfo)), in the list's order.
    pub const NODES: &str = "nodes";
    /// Every [`Status`](crate::Status) change of a node.
    pub const STATUS: &str = "status";
    /// Every 5 s, what changed since the previous tick: each node's statistics, details,
    /// RPC problem, metrics and resources, the computer's resources and Zeal's own row, a
    /// [`Tick`](crate::Tick). Not sent when nothing changed. Not about one node: each
    /// [`NodeTick`](crate::NodeTick) carries its node's id.
    pub const TICK: &str = "tick";
    /// Every [`UpdateState`](crate::UpdateState) change.
    pub const UPDATE_STATE: &str = "update_state";
    /// Every [`UpdateInfo`](crate::UpdateInfo) change.
    pub const UPDATE_INFO: &str = "update_info";
    /// The launcher did not come back healthy after an update: an
    /// [`UpdateHealthFailure`](crate::UpdateHealthFailure).
    pub const UPDATE_HEALTH_FAILED: &str = "update_health_failed";
    /// One network's [`HerdView`](crate::herd::HerdView), whenever it changes and at most
    /// once a second per network. Not about one node: the value alone.
    pub const HERD: &str = "herd";
    /// Zeal itself hid (`false`) or showed (`true`) its window: to the tray, for the startup
    /// error, or from the tray, a second launch or the macOS dock. A webview may not report
    /// that to the page as a `visibilitychange`, so the UI stops what it asks for on a timer
    /// on this too. Not about one node: a `bool`.
    pub const WINDOW_SHOWN: &str = "window_shown";
}

/// A location the `open_path` command opens with the system's default
/// handler. On the wire it is the snake_case name (`config_dir`, ...). The
/// node's targets are those of the command's `node`, or of the first node
/// in the list when it names none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenTarget {
    /// The folder with the node's config file (`zebrad.toml`, or
    /// `zakura.toml` for a Zakura node).
    ConfigDir,
    /// The node's data folder: the one chosen for it, or its layout's.
    DataDir,
    /// The folder with the node's `zebrad.log`; without a node, the
    /// launcher's log directory (not the first node's), which also holds the
    /// `zebrad.log` of the node set up at first run.
    LogDir,
    /// The launcher's releases page, in the browser.
    ReleasesPage,
    /// The launcher's source repository, in the browser.
    Repo,
    /// The Grafana URL from the settings, in the browser. Fails when none is
    /// set.
    Grafana,
    /// The node's Prometheus metrics page, `http://<metrics_addr>/metrics`,
    /// in the browser. Fails while the node is not running.
    MetricsEndpoint,
    /// DB-IP's site, which the map credits for its GeoIP, in the browser.
    DbIp,
    /// The CC BY 4.0 licence of DB-IP's data, in the browser.
    CcBy,
}

/// Where a log line came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    /// zebrad's stdout.
    Stdout,
    /// zebrad's stderr.
    Stderr,
    /// A note added by the launcher itself, such as "zebrad exited".
    Launcher,
}

/// A `tracing` log level as zebrad prints it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    /// The upper-case name zebrad prints.
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Trace => "TRACE",
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }

    /// The level `s` names, as `tracing` writes it; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "TRACE" => Some(LogLevel::Trace),
            "DEBUG" => Some(LogLevel::Debug),
            "INFO" => Some(LogLevel::Info),
            "WARN" => Some(LogLevel::Warn),
            "ERROR" => Some(LogLevel::Error),
            _ => None,
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One line of zebrad output, parsed where possible.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// Sequence number assigned by the supervisor. A gap means lines were dropped.
    pub seq: u64,
    /// The pipe the line was read from.
    pub stream: LogStream,
    /// The RFC 3339 UTC timestamp as zebrad printed it, if the line had one.
    pub timestamp: Option<String>,
    /// The log level, if the line had one.
    pub level: Option<LogLevel>,
    /// The `tracing` span context, such as `sig{kind=SignalKind(15) name="SIGTERM"}`, if any.
    pub spans: Option<String>,
    /// The `tracing` target, such as `zebrad::signal`, if any.
    pub target: Option<String>,
    /// The message and its fields. For lines without a timestamp and level,
    /// such as continuation lines of a multi-line message, this is the whole line.
    pub message: String,
    /// Set on a gap marker only (see [`LogLine::gap_marker`]): how many lines
    /// the receiver fell behind on. Absent from the wire for every other line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
    /// Set on a supervisor note that tells of a step of the node's runs, so a reader such as
    /// the UI's timeline learns what happened without parsing the message, which is for people.
    /// Absent from the wire for every other line, and from a backend that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<SupervisorEvent>,
}

/// A step of a node's runs that the supervisor took or saw, carried on its note
/// ([`LogLine::event`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SupervisorEvent {
    /// The node's program was spawned as process `pid`.
    Started { pid: u32 },
    /// A start was refused before the spawn: a port in use, a program that would not start.
    NotStarted { class: ExitClass, detail: String },
    /// The launcher asked the node to stop.
    StopRequested { how: StopHow },
    /// The node did not stop within its stop grace of `grace_ms` and was killed.
    KilledAfterGrace { grace_ms: u64 },
    /// The node did not stop within its stop grace and could not be killed.
    KillFailed { error: String },
    /// The node's program exited.
    Exited {
        /// Its exit code; `None` when a signal ended it.
        code: Option<i32>,
        class: ExitClass,
        /// A stop was requested before it exited.
        requested: bool,
    },
    /// A restart is due in `delay_ms`, after `crashes` crashes in the current window.
    Restarting { delay_ms: u64, crashes: u32 },
    /// The supervisor gave up: the node is not restarted.
    NotRestarting { class: ExitClass },
    /// A stop cancelled a scheduled restart.
    RestartCancelled,
    /// A program an earlier run left behind, process `pid`, was terminated for this start.
    StaleTerminated { pid: u32 },
}

/// How a stop was asked for ([`SupervisorEvent::StopRequested`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopHow {
    /// A graceful stop: `SIGTERM`, which the node handles by shutting down.
    Graceful,
    /// A hard stop: the platform cannot ask this node to stop gracefully, so it was terminated.
    Terminated,
    /// The node could not be asked to stop and was killed.
    Killed,
    /// The node had already exited; the stop only keeps it from being restarted.
    AfterExit,
}

impl LogLine {
    /// The launcher's stand-in for `dropped` lines a slow receiver missed.
    ///
    /// It takes `seq`, the sequence number of the last dropped line, so the
    /// sequence the receiver sees stays contiguous; the dropped lines can be
    /// fetched with `log_history` while they are still retained. The message
    /// says the same for display, but [`LogLine::dropped`] is what marks the
    /// line as a gap: a launcher note that happens to use the same words is
    /// not one.
    pub fn gap_marker(dropped: u64, seq: u64) -> Self {
        LogLine {
            seq,
            stream: LogStream::Launcher,
            timestamp: None,
            level: Some(LogLevel::Warn),
            spans: None,
            target: None,
            message: format!("{dropped} lines dropped"),
            dropped: Some(dropped),
            event: None,
        }
    }

    /// Whether this line stands in for dropped lines (see [`LogLine::gap_marker`]).
    pub fn is_gap_marker(&self) -> bool {
        self.dropped.is_some()
    }
}

/// How many WARN, ERROR and stderr lines a node's current run has logged, and how many warnings
/// and errors all of its runs have. Its supervisor counts every line it records, the launcher's
/// notes about the node included, and starts the run's counts again from 0 when a run starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogCounts {
    /// The run counted: the supervisor's run id, 0 before its first run.
    pub run: u64,
    /// The run's lines at level WARN.
    pub warn: u64,
    /// The run's lines at level ERROR.
    pub error: u64,
    /// The run's lines on the node's stderr, whatever their level: panics and fatal errors.
    pub stderr: u64,
    /// The lines at level WARN or ERROR of every run of the supervisor, this one included, and
    /// of its notes before the first: a new run carries it on ([`LogCounts::next_run`]). What a
    /// node's log badge counts, so the problems of a run that ended since the node was looked
    /// at stay on it, even when the counts that run ended with never reached the UI.
    pub problems_total: u64,
}

impl LogCounts {
    /// The counts of run `run` before its first line, with no problem logged before it.
    pub fn new(run: u64) -> Self {
        LogCounts {
            run,
            ..LogCounts::default()
        }
    }

    /// The counts of run `run`, which follows the run these count, before its first line: the
    /// run's own counts start from 0, and [`LogCounts::problems_total`] carries on.
    pub fn next_run(self, run: u64) -> Self {
        LogCounts {
            problems_total: self.problems_total,
            ..LogCounts::new(run)
        }
    }

    /// Counts `line` by its level and by its stream, so an ERROR line on stderr counts in both;
    /// returns whether a count moved. A gap marker counts nothing: it stands for lines that were
    /// counted where they were logged.
    pub fn count(&mut self, line: &LogLine) -> bool {
        if line.is_gap_marker() {
            return false;
        }
        let by_level = match line.level {
            Some(LogLevel::Warn) => Some(&mut self.warn),
            Some(LogLevel::Error) => Some(&mut self.error),
            _ => None,
        };
        let leveled = by_level.map(|count| *count = count.saturating_add(1));
        if leveled.is_some() {
            self.problems_total = self.problems_total.saturating_add(1);
        }
        let stderr = line.stream == LogStream::Stderr;
        if stderr {
            self.stderr = self.stderr.saturating_add(1);
        }
        leveled.is_some() || stderr
    }
}

/// A notable event detected in zebrad's output: what classifies how a run ends, and the
/// end-of-support warning. No log line gates readiness: a run is Running once its RPC answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LogEvent {
    /// A shutdown was requested; `reason` is `SIGTERM`, `SIGINT`, `Ctrl-C`, or similar.
    ShutdownRequested { reason: String },
    /// End-of-support warning: this release halts soon.
    EosWarn { message: String },
    /// End-of-support halt: this release is too old and refuses to run.
    EosHalt { message: String },
    /// The configuration file or environment could not be loaded.
    ConfigError,
    /// The node refused its configuration before it ran, with its reason: Zakura's fatal error
    /// line (which also follows its could-not-load line, after a [`LogEvent::ConfigError`], and
    /// a log file it could not open), or its storage-mode or verification-limit refusal. A
    /// start with the same file is refused again.
    ConfigRefused { message: String },
    /// `zebrad fatal error: ...`, with the detail that follows it.
    FatalError { message: String },
    /// Another process holds the state database lock.
    DbLocked { message: String },
    /// The state database could not be opened, and the node does not say why: Zakura's error
    /// is the same for a lock another process holds, a folder it cannot write and a broken
    /// database.
    DbOpenFailed { message: String },
    /// A listener address is already in use.
    PortInUse { message: String },
    /// Any other panic.
    Panic { message: String },
}

/// Why a zebrad run ended, derived from its exit status and the detected events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitClass {
    /// Exit code 0, or a kill by the launcher after the stop grace period. A non-zero exit
    /// or a panic during a requested stop keeps its own class.
    Clean,
    /// The configuration could not be loaded, or the node refused it before it ran.
    ConfigError,
    /// The release is past its end of support.
    EosHalt,
    /// Another process holds the state database lock.
    DbLocked,
    /// The state database could not be opened, for a reason the node does not tell
    /// ([`LogEvent::DbOpenFailed`]).
    DbOpenFailed,
    /// A listener address is already in use.
    PortInUse,
    /// The process could not be started at all, for example because the binary is missing.
    SpawnFailed,
    /// An unexpected exit: a non-zero code, a signal, or a panic with no known cause.
    Crash,
}

impl ExitClass {
    /// Returns true when restarting without a change cannot help.
    pub fn is_deterministic(self) -> bool {
        matches!(
            self,
            ExitClass::ConfigError
                | ExitClass::EosHalt
                | ExitClass::DbLocked
                | ExitClass::DbOpenFailed
                | ExitClass::PortInUse
                | ExitClass::SpawnFailed
        )
    }
}

/// What the supervisor is doing with zebrad.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Phase {
    /// No zebrad is running and none is scheduled.
    #[default]
    Stopped,
    /// zebrad was spawned, and its RPC has not answered yet.
    Starting,
    /// zebrad's RPC answered in this run.
    Running,
    /// A stop was requested; waiting for zebrad to exit.
    Stopping,
    /// zebrad crashed; a restart is scheduled.
    Backoff {
        /// When the restart happens.
        until: SystemTime,
        /// How many crashes happened in the current window.
        crashes: u32,
    },
    /// zebrad gave up: it is not restarted until the user intervenes, or, in headless, a revive
    /// comes ([`Status::revive_at`]).
    Failed {
        /// Why.
        class: ExitClass,
    },
}

impl Phase {
    /// zebrad runs, or will without the user doing anything: it was spawned
    /// ([`Phase::Starting`]), its RPC answered ([`Phase::Running`])
    /// or crashed and is scheduled to restart ([`Phase::Backoff`]). Such a
    /// node is restarted by a configuration change and brought back after a
    /// launcher update; a [`Phase::Stopping`] node is left stopped, unless a
    /// start follows its stop (a restart, a configuration change). A failed node waiting for a
    /// revive is not active by its phase: [`Status::will_run`] counts it.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Phase::Starting | Phase::Running | Phase::Backoff { .. }
        )
    }

    /// No zebrad runs and the phase schedules none: [`Phase::Stopped`], or [`Phase::Failed`],
    /// which waits for the user or a revive ([`Status::revive_at`]). The node data may change
    /// only once no revive is scheduled either ([`Status::is_settled`]). [`Phase::Stopping`] is
    /// neither active nor settled.
    pub fn is_settled(&self) -> bool {
        matches!(self, Phase::Stopped | Phase::Failed { .. })
    }
}

/// How the last zebrad run ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    /// The exit code, or `None` when zebrad was killed by a signal or never ran
    /// ([`Self::spawned`]).
    pub code: Option<i32>,
    /// The classification derived from the exit code and the logged events.
    pub class: ExitClass,
    /// zebrad's own description of a fatal error or panic, if it logged one.
    pub detail: Option<String>,
    /// When the exit was observed.
    pub at: SystemTime,
    /// Whether the launcher asked zebrad to stop.
    pub requested: bool,
    /// False when the launcher refused the start before spawning anything (a port was taken,
    /// or the program could not be started): nothing ran, so no signal ended it. A status from
    /// a backend without the field reads as spawned.
    #[serde(default = "default_true")]
    pub spawned: bool,
}

/// A zebrad process left behind by an earlier launcher run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleProcessInfo {
    /// Its process id.
    pub pid: u32,
    /// The zebrad binary it was started from, for display.
    pub binary: String,
}

/// The supervisor's view of zebrad, published on a `watch` channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The current phase.
    pub phase: Phase,
    /// The pid of the running zebrad, while there is one.
    pub pid: Option<u32>,
    /// When the current run was spawned.
    pub started_at: Option<SystemTime>,
    /// The id of the current run, or of the last one: 1 for the first spawn, 0 before it. A
    /// status from a backend without the field reads as 0.
    #[serde(default)]
    pub run: u64,
    /// The current run's RPC address: the node's own, set at the spawn.
    pub rpc_addr: Option<SocketAddr>,
    /// The current run's metrics address: the node's own, set at the spawn.
    pub metrics_addr: Option<SocketAddr>,
    /// The current run's health address, where `/ready` answers: the node's own, set at the
    /// spawn. A status from a backend without the field reads as none.
    #[serde(default)]
    pub health_addr: Option<SocketAddr>,
    /// How the previous run ended.
    pub last_exit: Option<ExitInfo>,
    /// A zebrad from an earlier launcher run that is still alive, if detected.
    pub stale: Option<StaleProcessInfo>,
    /// Whether a requested stop lets zebrad run its shutdown: the supervisor
    /// sends `SIGTERM`. False when a stop terminates the process instead,
    /// which is the case on Windows: a hard stop, with no `stopping zebrad` lines. Fixed
    /// for the supervisor's lifetime, set from its configuration. A status
    /// from a backend without the field reads as graceful.
    #[serde(default = "default_true")]
    pub stop_is_graceful: bool,
    /// Automatic restarts after a crash since the launcher started: every
    /// scheduled restart or revive that was carried out. Starts the user asked for and
    /// configuration changes do not count. A status from a backend without
    /// the field reads as zero.
    #[serde(default)]
    pub restarts: u32,
    /// When a node that gave up ([`Phase::Failed`]) is started again, if a revive is scheduled
    /// (headless only); a stop cancels it. A status from a backend without the field reads as
    /// none.
    #[serde(default)]
    pub revive_at: Option<SystemTime>,
    /// How the last requested stop went, once one has finished: how long
    /// zebrad took to exit and whether the launcher had to kill it. A stop
    /// requested after zebrad had already exited is not one.
    #[serde(default)]
    pub last_stop: Option<StopReport>,
    /// The binary run `run` executed, once hashed after its spawn; `None` before. A status
    /// from a backend without the field reads as none.
    #[serde(default)]
    pub build: Option<BuildId>,
    /// The program run `run` executes, as its node named it when the supervisor took it for
    /// the spawn: a program saved while the run lives names only later runs. `None` before
    /// the first spawn. A status from a backend without the field reads as none.
    #[serde(default)]
    pub program: Option<NodeProgram>,
    /// The commit run `run`'s release was built from, as the `verified.json` its program was
    /// checked against at the spawn records it (Zebra's releases name one); `None` for any
    /// other program, and before the first spawn. A status from a backend without the field
    /// reads as none.
    #[serde(default)]
    pub commit: Option<String>,
    /// The release a start waits for while it downloads, the phase still stopped or failed: a
    /// stop ends that start. A restart's or a config apply's, the node still running, too: a
    /// stop ends either, and an apply's also ends when the node exits or fails, as the apply
    /// then starts nothing. A status from a backend without the field reads as none.
    #[serde(default)]
    pub downloading: Option<String>,
    /// The node's kind, whose program the texts about its runs name: fixed for the
    /// supervisor's lifetime. A status from a backend without the field reads as zebrad.
    #[serde(default)]
    pub kind: NodeKind,
    /// The ports run `run` listens on, recorded when it was spawned: an edit saved while it runs
    /// changes `NodeInfo::ports` first, so comparing the two tells when a restart is still needed.
    #[serde(default)]
    pub ports: Vec<NodePort>,
}

/// The binary a run executed: on Linux the file the process runs, even if its path was
/// replaced after the spawn; elsewhere the file at its path right after the spawn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildId {
    /// Its sha256, 64 lowercase hex digits.
    pub sha256: String,
}

impl BuildId {
    /// Its family's tag ([`herd::Family`]); `None` for a digest that is not hex.
    pub fn tag(&self) -> Option<herd::BuildTag> {
        let prefix = self.sha256.get(..16)?;
        u64::from_str_radix(prefix, 16).ok().map(herd::BuildTag)
    }
}

fn default_true() -> bool {
    true
}

/// How a requested stop went ([`Status::last_stop`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReport {
    /// When the stop was requested: [`Self::exited_at`] less the stop's length by the
    /// monotonic clock, so a wall clock stepped meanwhile never puts it after the exit.
    pub requested_at: SystemTime,
    /// When zebrad's exit was recorded.
    pub exited_at: SystemTime,
    /// The launcher killed zebrad: the graceful stop did not finish within
    /// the grace period, or this platform cannot stop it gracefully
    /// ([`Status::stop_is_graceful`]).
    pub forced: bool,
}

impl Status {
    /// zebrad runs or will without the user: its phase is active ([`Phase::is_active`]), or it
    /// gave up and a revive is scheduled ([`Self::revive_at`]).
    pub fn will_run(&self) -> bool {
        self.phase.is_active() || self.revive_at.is_some()
    }

    /// No zebrad runs and none will without the user: its phase is settled
    /// ([`Phase::is_settled`]) and no revive is scheduled. Only then may the node data change.
    pub fn is_settled(&self) -> bool {
        self.phase.is_settled() && self.revive_at.is_none()
    }
}

impl Default for Status {
    /// Stopped, with nothing recorded and a graceful stop.
    fn default() -> Self {
        Self {
            phase: Phase::Stopped,
            pid: None,
            started_at: None,
            run: 0,
            rpc_addr: None,
            metrics_addr: None,
            health_addr: None,
            last_exit: None,
            stale: None,
            stop_is_graceful: true,
            restarts: 0,
            revive_at: None,
            last_stop: None,
            build: None,
            program: None,
            commit: None,
            downloading: None,
            kind: NodeKind::Zebrad,
            ports: Vec::new(),
        }
    }
}

/// The Zcash network zebrad runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    /// The main network.
    #[default]
    Mainnet,
    /// The public test network.
    Testnet,
}

impl Network {
    /// The name zebrad uses in `network.network`.
    pub fn as_str(self) -> &'static str {
        match self {
            Network::Mainnet => "Mainnet",
            Network::Testnet => "Testnet",
        }
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the launcher handles its own updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    /// Never check for updates.
    #[default]
    Off,
    /// Check and tell the user, but do not install.
    Notify,
    /// Check, download and install.
    Auto,
}

/// The launcher's appearance: which of its light and dark looks the UI uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    /// Follow the operating system's light or dark preference, and change with it.
    #[default]
    System,
    /// Always the light look.
    Light,
    /// Always the dark look.
    Dark,
}

impl Theme {
    /// The name on the wire and in `launcher.json`, as serde writes it:
    /// `system`, `light` or `dark`.
    pub fn as_str(self) -> &'static str {
        match self {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
    }
}

/// The launcher's own settings, stored in `launcher.json` next to the node list. Each node's
/// network, data folder, start at launch and stop grace are in its spec
/// ([`NodeInfo`]).
///
/// Missing fields take their default, so older files keep loading.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The file format version. Files older than version 2 predate
    /// `first_run_done` and are migrated when loaded (see
    /// [`Settings::first_run_done`]); files older than version 3 ran a single
    /// node, whose settings become the first node of the node list. Version 4
    /// added the release and picked-file programs ([`NodeProgram`]), version 5
    /// the health port ([`PortRole::Health`]), which every node gets. A file
    /// newer than this build's version is not read.
    pub schema_version: u32,
    /// How launcher updates are handled.
    pub update_mode: UpdateMode,
    /// Closing the window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    /// The Grafana dashboard URL to embed: `http://127.0.0.1` or
    /// `http://localhost` with any port and path, see [`is_loopback_http_url`].
    pub grafana_url: Option<String>,
    /// The first-run flow was completed (`complete_first_run`). Until then
    /// the UI shows it and no node is started.
    ///
    /// New installs start with `false`. A `launcher.json` written before
    /// schema version 2 belongs to a user who already ran the launcher, so
    /// loading it sets this to `true`.
    pub first_run_done: bool,
    /// The light or dark look, or following the operating system. Files
    /// without it follow the system.
    pub theme: Theme,
    /// The webhook, the heartbeat and the digest (docs/ALERTS.md, "Webhook").
    pub alerts: alerts::AlertSettings,
    /// Where the desktop serves the status document over HTTP (docs/ALERTS.md, "Status
    /// server"), read as Zeal starts. `None`, the default, serves nothing.
    pub status_addr: Option<SocketAddr>,
    /// Perf measuring (docs/PERF.md).
    pub perf: PerfSettings,
    /// Network crawling: Zeal connects to other Zcash nodes to find the
    /// reachable ones and hear which announces each block first, and keeps
    /// what it finds in memory only (docs/MAP.md). Off unless turned on.
    pub crawl_network: bool,
}

/// Whether perf measures, and each network's baseline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerfSettings {
    /// The networks with 2 synced nodes or more are measured: on by default.
    pub enabled: bool,
    pub baseline: Baselines,
}

impl Default for PerfSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            baseline: Baselines::default(),
        }
    }
}

/// The node each network's others are compared with; `None`, or a node not on the network,
/// takes its first zebrad node with figures (docs/PERF.md, "Figures").
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Baselines {
    pub mainnet: Option<NodeId>,
    pub testnet: Option<NodeId>,
}

impl Baselines {
    /// `network`'s.
    pub fn of(&self, network: Network) -> Option<&NodeId> {
        match network {
            Network::Mainnet => self.mainnet.as_ref(),
            Network::Testnet => self.testnet.as_ref(),
        }
    }
}

impl Settings {
    /// The current [`Settings::schema_version`].
    pub const SCHEMA_VERSION: u32 = 5;
}

/// The stop grace period a node gets unless the user sets another, in seconds.
pub const DEFAULT_STOP_GRACE_SECS: u64 = 60;
/// The shortest stop grace period that can be saved, in seconds
/// ([`NodeInfo::stop_grace_secs`]). The backend validates against these
/// bounds and the settings form applies them to its field.
pub const MIN_STOP_GRACE_SECS: u64 = 5;
/// The longest stop grace period that can be saved, in seconds.
pub const MAX_STOP_GRACE_SECS: u64 = 3600;
/// The stop grace periods that can be saved, in seconds:
/// [`MIN_STOP_GRACE_SECS`]`..=`[`MAX_STOP_GRACE_SECS`].
pub const STOP_GRACE_SECS: RangeInclusive<u64> = MIN_STOP_GRACE_SECS..=MAX_STOP_GRACE_SECS;

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            update_mode: UpdateMode::Off,
            close_to_tray: true,
            grafana_url: None,
            first_run_done: false,
            theme: Theme::System,
            alerts: alerts::AlertSettings::default(),
            status_addr: None,
            perf: PerfSettings::default(),
            crawl_network: false,
        }
    }
}

/// Returns true when `url` is an `http://` URL whose host is exactly
/// `127.0.0.1` or `localhost`, with an optional port (1 to 65535) and any
/// path, query or fragment. Scheme and host are compared ignoring case.
///
/// This is the one rule for [`Settings::grafana_url`], shared by the backend
/// and the UI: the app's content security policy allows exactly
/// `frame-src http://127.0.0.1:* http://localhost:*`, so `https`, `[::1]` and
/// other loopback addresses would be refused by the webview anyway. User
/// info, backslashes and whitespace are refused because browsers parse them
/// in surprising ways.
pub fn is_loopback_http_url(url: &str) -> bool {
    let Some(rest) = url
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("http://"))
        .map(|_| &url[7..])
    else {
        return false;
    };
    if rest.contains(['\\', '@']) || rest.chars().any(char::is_whitespace) {
        return false;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let port_ok = port.is_none_or(|digits| {
        digits.bytes().all(|b| b.is_ascii_digit()) && matches!(digits.parse::<u16>(), Ok(1..))
    });
    port_ok && (host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost"))
}

/// Node statistics polled from zebrad's JSON-RPC interface, in tiers: the tip
/// (`getblockchaininfo`) every 10 s, `getinfo` and `getmempoolinfo` every minute, end of
/// support hourly. A tier that fails keeps the values it last answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeStats {
    /// The height of the best verified block.
    pub height: u64,
    /// zebrad's estimate of the network chain tip height.
    pub estimated_height: u64,
    /// The best verified block: `height` with its hash, from the same state read
    /// (`getblockchaininfo`), so a new height never pairs with an old hash. `None` when
    /// zebrad reports no hash.
    #[serde(default)]
    pub best: Option<herd::BlockRef>,
    /// Sync progress from 0.0 to 1.0.
    pub verification_progress: f64,
    /// Connected peers: `getinfo.connections`; the statistics wait for `getinfo`'s first
    /// answer, so 0 only from a zebrad without the method.
    pub peers: u32,
    /// Transactions in the mempool.
    pub mempool_transactions: u64,
    /// The chain name zebrad reports, such as `main` or `test`.
    pub chain: String,
    /// The zebrad version, from `getinfo`.
    pub zebrad_version: String,
    /// zebrad's own warning: `getinfo.errors` when it is neither empty nor
    /// `no errors`. Never an error of Zeal's own RPC calls, which are the
    /// node's [`RpcProblem`]; a failed poll keeps it.
    #[serde(default)]
    pub warning: Option<String>,
    /// Whether zebrad's `/ready` endpoint last answered 200, asked every
    /// minute while the node runs. `None` for a node without a health port,
    /// and until its first answer.
    #[serde(default)]
    pub ready: Option<bool>,
    /// When this release stops running, on Mainnet.
    pub eos: Option<EosInfo>,
    /// When the tip last answered: the other tiers' answers do not move it.
    pub updated_at: SystemTime,
}

/// Synced: within a block of the estimated tip, or a progress of 99.99 % or more. Never at
/// height 0 or an estimate of 0: a node with no block yet, or with no peer to estimate the tip
/// from, is not at the tip.
pub fn at_tip(height: u64, estimated_height: u64, verification_progress: f64) -> bool {
    height > 0
        && estimated_height > 0
        && (estimated_height.saturating_sub(height) <= 1 || verification_progress >= 0.9999)
}

/// [`at_tip`] for a node at `height` that is `behind` blocks behind zebrad's estimate of the
/// tip, as the stored history keeps them, with the progress zebrad reports for them: the height
/// over the estimate (zebra-rpc's `getblockchaininfo`). zebrad adds a block to its estimate for
/// every target spacing (25 s from NU7, 75 s before) since its newest block, so a synced node
/// reads a few blocks behind whenever that block is a few minutes old; the progress keeps it at
/// the tip, as it does for [`at_tip`].
pub fn at_tip_behind(height: u64, behind: u64) -> bool {
    let estimated_height = height.saturating_add(behind);
    let progress = if estimated_height == 0 {
        0.0
    } else {
        // Heights are far below 2^53, exact in an f64.
        height as f64 / estimated_height as f64
    };
    at_tip(height, estimated_height, progress)
}

/// `3551204` as `3,551,204`.
pub fn thousands(value: impl Into<u64>) -> String {
    let digits = value.into().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Unix seconds of `at`; 0 before the epoch.
pub fn unix_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// When the running zebrad release reaches its end of support and halts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EosInfo {
    /// The block height at which zebrad halts.
    pub block_height: u64,
    /// zebrad's estimate of when that block is reached.
    pub estimated_time: SystemTime,
}

/// Zeal's calls to a node's RPC interface are failing: set by the first call that fails, of
/// any kind of poll, and cleared by the next answer to the poll of the tip. Apart from
/// [`NodeStats::warning`], which is the node's own. [`NodeTick::rpc_error`] in the `tick`
/// event; `None` while the calls succeed or the node is not running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcProblem {
    /// The newest failure's text, Zeal's own words around what the node or the system said.
    /// Free text: it may name the cookie file's path.
    pub message: String,
    /// When the first of these failures happened.
    pub since: SystemTime,
    /// The calls that failed since then, the first included.
    pub failures: u32,
    /// What kind of failure the newest one was.
    pub kind: RpcProblemKind,
}

/// What kind of failure an [`RpcProblem`] is. On the wire it is the snake_case name, with its
/// number for `status` and `rpc`: `"refused"`, `{"status":401}`, `{"rpc":-32601}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcProblemKind {
    /// The node's RPC cookie could not be read: the node has not written it yet, or Zeal may
    /// not read it.
    Cookie,
    /// The connection was refused: nothing listens on the RPC port.
    Refused,
    /// No answer within the call's time limit.
    Timeout,
    /// Another failure of the connection, such as one closed without an answer.
    Http,
    /// The node answered with this HTTP error status; 401 refuses the cookie.
    Status(u16),
    /// The node answered with an empty body, as it does to a cookie it no longer accepts.
    Empty,
    /// The node answered with this JSON-RPC error code, such as -32601 for an unknown method.
    Rpc(i64),
    /// The answer was not the JSON expected.
    Invalid,
    /// The answer's body was longer than the call allows: 1 MiB, or 4 MiB for an address book.
    TooLarge,
}

/// The details behind [`NodeStats`], from the same polls of zebrad's JSON-RPC
/// interface: [`NodeTick::details`] in the `tick` event
/// ([`events::TICK`]). `None` on the wire while zebrad is not running. Every field but `updated_at` is optional, so a field a
/// zebrad release does not report cannot fail the poll. The peer list is not
/// among them: the core's PeerWatch polls it apart ([`PeerInfo`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeDetails {
    /// The hash of the best block, hex.
    #[serde(default)]
    pub best_block_hash: Option<String>,
    /// The height of the best chain's headers.
    #[serde(default)]
    pub headers: Option<u64>,
    /// The network difficulty at the tip.
    #[serde(default)]
    pub difficulty: Option<f64>,
    /// zebrad's estimate of the chain state's size on disk, in bytes.
    #[serde(default)]
    pub size_on_disk: Option<u64>,
    /// The issued supply in ZEC: the sum of the value pools.
    #[serde(default)]
    pub chain_supply_zec: Option<f64>,
    /// The value pools and their balances, in zebrad's order.
    #[serde(default)]
    pub value_pools: Vec<ValuePool>,
    /// The active network upgrade, such as `NU6`: the `active` entry of
    /// `getblockchaininfo.upgrades` with the highest activation height.
    #[serde(default)]
    pub active_upgrade: Option<String>,
    /// zebrad's P2P user agent, such as `/Zebra:7.0.0/`.
    #[serde(default)]
    pub subversion: Option<String>,
    /// The P2P protocol version zebrad speaks.
    #[serde(default)]
    pub protocol_version: Option<u32>,
    /// The size of the mempool's transactions, in bytes.
    #[serde(default)]
    pub mempool_bytes: Option<u64>,
    /// The memory the mempool uses, in bytes.
    #[serde(default)]
    pub mempool_usage: Option<u64>,
    /// When the tip last answered: the other tiers' answers do not move it.
    pub updated_at: SystemTime,
}

/// One peer, from `getpeerinfo`, which the core's PeerWatch asks each Running node once a minute
/// ([`peers::PEERS_EVERY`]); the `get_node_peers` command answers its latest list. The address is
/// canonical and the user agent printable ASCII. Its `Debug` prints neither the address nor the
/// user agent, so no log line can hold one.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerInfo {
    /// The peer's address, `ip:port`.
    pub addr: String,
    /// The peer connected to us (true) or we to it (false).
    pub inbound: bool,
    /// The peer's user agent, such as `/Zebra:7.0.0/` or `/MagicBean:6.2.0/`.
    #[serde(default)]
    pub user_agent: Option<String>,
    /// The negotiated protocol version.
    #[serde(default)]
    pub protocol_version: Option<u32>,
    /// The connection state zebrad reports, such as `connected` or `failed`; `other` for a
    /// state Zeal does not know.
    #[serde(default)]
    pub state: Option<String>,
    /// When a message was last exchanged with the peer.
    #[serde(default)]
    pub last_seen: Option<SystemTime>,
    /// The round-trip ping time, in seconds.
    #[serde(default)]
    pub ping_secs: Option<f64>,
}

impl fmt::Debug for PeerInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerInfo")
            .field("inbound", &self.inbound)
            .field("protocol_version", &self.protocol_version)
            .finish_non_exhaustive()
    }
}

/// A value pool's balance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValuePool {
    /// The pool: `transparent`, `sprout`, `sapling`, `orchard`, `lockbox` or
    /// `ironwood`.
    pub id: String,
    /// The balance in ZEC.
    pub zec: f64,
}

/// zebrad's end-of-support warning: this close to the estimated halt, Auto mode installs a
/// downloaded update (after a countdown) and the dashboard offers "Check for updates".
pub const EOS_WARNING_WINDOW: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// The estimated end of support is at most `window` after `now` (or already past).
pub fn eos_within(estimated_time: SystemTime, now: SystemTime, window: Duration) -> bool {
    match now.checked_add(window) {
        Some(limit) => estimated_time <= limit,
        None => true,
    }
}

/// One read of zebrad's Prometheus metrics endpoint (`/metrics`), parsed from
/// the text exposition format: [`NodeTick::metrics`] in the `tick` event
/// ([`events::TICK`]). `None` on the wire while zebrad is not running or its
/// endpoint stopped answering.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    /// When the page was read.
    pub at: SystemTime,
    /// The metric families, in the order of the page.
    pub families: Vec<MetricFamily>,
    /// The address book's gauges, read before the families are reduced; `None` when the page
    /// lacks one or one is out of range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<peers::PeerGauges>,
    /// Failed TCP handshakes by reason, `[obsolete_version, timeout, other]`, each a sum that
    /// saturates, read before the families are reduced: zeros without the family; `None` when a
    /// sample is not a count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turned_away: Option<[u32; 3]>,
    /// The seconds and the count of the successful TCP handshakes (`_sum` and `_count`), read
    /// likewise: zeros without them; `None` when the sum is not finite and ≥ 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handshake: Option<(f64, u64)>,
}

impl MetricsSnapshot {
    /// The family called `name` (the base name, such as `zcash_net_peers`).
    pub fn family(&self, name: &str) -> Option<&MetricFamily> {
        self.families.iter().find(|family| family.name == name)
    }

    /// The value of the gauge `name`: its unlabelled sample, or its only
    /// sample ([`MetricFamily::single`]). `None` for a family of another kind
    /// (an untyped family counts as a gauge) or with several labelled
    /// samples; use [`MetricsSnapshot::total`] for those.
    pub fn gauge(&self, name: &str) -> Option<f64> {
        self.family(name)
            .filter(|family| matches!(family.kind, MetricKind::Gauge | MetricKind::Untyped))?
            .single()
    }

    /// The value of the counter `name`, like [`MetricsSnapshot::gauge`].
    pub fn counter(&self, name: &str) -> Option<f64> {
        self.family(name)
            .filter(|family| matches!(family.kind, MetricKind::Counter | MetricKind::Untyped))?
            .single()
    }

    /// The sum over every sample of the counter or gauge `name`
    /// ([`MetricFamily::total`]), such as `state_requests` over its `type`
    /// labels.
    pub fn total(&self, name: &str) -> Option<f64> {
        self.family(name)?.total()
    }
}

/// A metric and its samples: one per label set, plus the `_bucket`, `_sum`
/// and `_count` samples of a histogram or summary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MetricFamily {
    /// The base name as exported, such as `zcash_net_peers`. zebrad registers
    /// dotted names (`zcash.net.peers`); its exporter writes dots as
    /// underscores.
    pub name: String,
    /// The `# TYPE`, or [`MetricKind::Untyped`] without one.
    pub kind: MetricKind,
    /// The `# HELP` text, if the page had one.
    pub help: Option<String>,
    /// The samples, in the order of the page.
    pub samples: Vec<MetricSample>,
}

impl MetricFamily {
    /// The family's one value: the sample without labels, or the only sample
    /// when there is just one (zebrad labels some gauges with `network`).
    /// `None` for several labelled samples, for the parts of a histogram or
    /// summary, and for an empty family.
    pub fn single(&self) -> Option<f64> {
        let own = self
            .samples
            .iter()
            .filter(|sample| sample.name == self.name);
        if let Some(sample) = own.clone().find(|sample| sample.labels.is_empty()) {
            return Some(sample.value);
        }
        match self.samples.as_slice() {
            [only] if only.name == self.name => Some(only.value),
            _ => None,
        }
    }

    /// The sum over every sample, for a counter, gauge or untyped family.
    /// `None` for a histogram or summary, whose samples are not one quantity,
    /// and for an empty family.
    pub fn total(&self) -> Option<f64> {
        if matches!(self.kind, MetricKind::Histogram | MetricKind::Summary)
            || self.samples.is_empty()
        {
            return None;
        }
        Some(self.samples.iter().map(|sample| sample.value).sum())
    }
}

/// A metric family's `# TYPE`. On the wire it is the snake_case name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    /// Only goes up, such as `zcash_net_in_bytes_total`.
    Counter,
    /// Goes up and down, such as `zcash_net_peers`.
    Gauge,
    /// `_bucket{le="..."}` counts, `_sum` and `_count`.
    Histogram,
    /// `{quantile="..."}` values, `_sum` and `_count`.
    Summary,
    /// No `# TYPE` line.
    Untyped,
}

/// One sample of a metric family.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MetricSample {
    /// The full sample name, such as `sync_block_verify_duration_seconds_bucket`.
    pub name: String,
    /// The label pairs in page order, such as `("le", "0.5")`.
    pub labels: Vec<(String, String)>,
    /// The value. `NaN` and the infinities travel as the strings `"NaN"`,
    /// `"+Inf"` and `"-Inf"`, because JSON has no such numbers.
    #[serde(with = "metric_value")]
    pub value: f64,
}

/// Serde for [`MetricSample::value`]: finite values are numbers; `NaN`,
/// `+Inf` and `-Inf` are those strings; and a `null`, which is what
/// serde_json writes for a bare non-finite float, reads as `NaN`.
mod metric_value {
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        if value.is_finite() {
            serializer.serialize_f64(*value)
        } else if value.is_nan() {
            serializer.serialize_str("NaN")
        } else if value.is_sign_positive() {
            serializer.serialize_str("+Inf")
        } else {
            serializer.serialize_str("-Inf")
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wire {
        Number(Option<f64>),
        Text(String),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Number(Some(value)) => value,
            Wire::Number(None) => f64::NAN,
            Wire::Text(text) => match text.as_str() {
                "NaN" => f64::NAN,
                "+Inf" | "Inf" => f64::INFINITY,
                "-Inf" => f64::NEG_INFINITY,
                other => {
                    return Err(D::Error::custom(format!("invalid metric value {other:?}")));
                }
            },
        })
    }
}

/// The launcher-managed `zebrad.toml`, as shown in the editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDocument {
    /// The file content.
    pub text: String,
    /// A compare-and-swap token: pass it back when saving, so an edit made by
    /// someone else in the meantime is detected instead of overwritten.
    pub token: String,
    /// The file's path, for display.
    pub path: String,
}

/// The result of saving an edited `zebrad.toml` (`apply_config`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApplyOutcome {
    /// The new file is kept. `restarted`: zebrad was restarted and started
    /// with it; otherwise zebrad was not running and reads it on its next
    /// start.
    Applied {
        /// Whether zebrad was restarted with the new file.
        restarted: bool,
    },
    /// The new file is kept, and zebrad was restarted with it, but has not
    /// started: it stopped after loading the file. The node's status shows what it does next.
    NotStarted {
        /// What happened to the start.
        error: String,
    },
    /// zebrad refused the new file: the previous file was restored and
    /// zebrad restarted with it.
    RolledBack {
        /// zebrad's description of what is wrong with the new file.
        error: String,
    },
}

/// Why an edited `zebrad.toml` was not saved at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyErrorKind {
    /// The text is not valid TOML.
    InvalidToml,
    /// A key has a value the launcher does not allow, such as a non-loopback
    /// RPC address.
    Forbidden,
    /// The file changed since it was read; reload it and edit again.
    Conflict,
    /// Another configuration change is still being applied.
    ApplyInProgress,
    /// Reading or writing the file failed.
    Io,
    /// The node data is being changed (the data directory, an import or a
    /// deletion of the state), or zebrad is stopping; try again when that has
    /// finished.
    Busy,
    /// The launcher is shutting down, so zebrad could not be restarted.
    Closed,
    /// zebrad was stopped for the restart, but its start was refused before
    /// anything ran (a port taken, a zebrad from an earlier run still alive,
    /// or a program that could not be started), or a stop sent meanwhile cancelled it before
    /// zebrad finished starting: it never confirmed the new file, so the previous one was
    /// restored, and zebrad is left stopped.
    NotStarted,
    /// The launcher could not finish the change for a reason that is neither
    /// the file's nor zebrad's (a task of its own failed); the launcher log
    /// has the detail.
    Internal,
}

/// The rejection returned by `apply_config` when the new file was not saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyError {
    /// What kind of problem it is.
    pub kind: ApplyErrorKind,
    /// A message for the user.
    pub message: String,
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApplyError {}

/// What the first-run flow shows (`get_first_run_info`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstRunInfo {
    /// True until the first-run flow was completed (`complete_first_run`),
    /// so always true while there is no `launcher.json` yet.
    pub is_first_run: bool,
    /// The launcher's own data directory. The chain state goes into its
    /// `state` subdirectory unless the user chooses another data directory.
    pub default_data_dir: String,
    /// Free space on the volume holding [`Self::default_data_dir`], if it
    /// could be read. Mainnet state needs hundreds of GB.
    pub free_bytes_at_default: Option<u64>,
}

/// The result of `choose_data_dir` for a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDataDirChoice {
    /// The node, with its new data folder.
    pub node: NodeInfo,
    /// Free space on the chosen volume, if it could be read. Warning about
    /// too little space is up to the UI.
    pub free_bytes: Option<u64>,
}

/// What the launcher's updater is doing. Sent with every change as the
/// `update_state` event and returned by `get_update_state`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateState {
    /// Nothing to report: no check has run yet, or updates were turned off.
    #[default]
    Idle,
    /// Asking the update endpoint for the latest release.
    Checking,
    /// A newer release exists; `install_update` downloads and installs it.
    Available {
        /// The new launcher version.
        version: String,
        /// The release notes, if the manifest has them.
        notes: Option<String>,
        /// When the release was published, if the manifest says.
        pub_date: Option<SystemTime>,
    },
    /// The new release is being downloaded.
    Downloading {
        /// The version being downloaded.
        version: String,
        /// Bytes received so far.
        downloaded: u64,
        /// The size of the download, when the server sent it.
        total: Option<u64>,
    },
    /// The new release is downloaded and its signature verified.
    ReadyToInstall {
        /// The version that will be installed.
        version: String,
        /// Seconds until it installs by itself, while an automatic install
        /// counts down (Auto mode at the end-of-support warning);
        /// `cancel_update` stops the countdown. `None`: waits for the user.
        countdown_secs: Option<u64>,
    },
    /// zebrad is being stopped and the update installed; the launcher
    /// restarts next.
    Installing {
        /// The version being installed.
        version: String,
    },
    /// The last check found no newer release.
    UpToDate {
        /// When that check finished.
        checked_at: SystemTime,
    },
    /// The last check, download or install failed.
    Error {
        /// Which of them failed.
        step: UpdateStep,
        /// What went wrong, for the user.
        message: String,
        /// When it happened.
        at: SystemTime,
    },
}

/// The step of a launcher update that failed, in [`UpdateState::Error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStep {
    /// Asking the update endpoint for the latest release: nothing was being
    /// updated.
    Check,
    /// Downloading the release.
    Download,
    /// Verifying the release, stopping the nodes or installing it.
    Install,
}

/// A recovery the UI offers when the launcher did not come back healthy after
/// an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    /// Open the log directory (`open_path` with [`OpenTarget::LogDir`]).
    OpenLogs,
    /// Restore the default `zebrad.toml`.
    ResetConfig,
    /// Open the releases page, to reinstall a previous version by hand.
    OpenReleasesPage,
}

/// The launcher did not come back healthy after an update: the
/// `update_health_failed` event, also kept in [`UpdateInfo::health_failure`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateHealthFailure {
    /// The version the update was installing, or the newer one the user installed since,
    /// which counts as updated.
    pub expected_version: String,
    /// The version that is running now.
    pub running_version: String,
    /// What went wrong, for the user.
    pub message: String,
    /// What the UI should offer, in order.
    pub recovery: Vec<RecoveryAction>,
    /// The releases page, where previous installers can be downloaded.
    pub releases_url: String,
    /// The node that did not come back healthy, whose recovery the UI offers; `None` when
    /// the update itself did not complete, which concerns every node.
    #[serde(default)]
    pub node: Option<NodeId>,
}

/// Everything the UI shows about launcher updates: the `update_info` event
/// and `get_update_info`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    /// What the updater is doing.
    pub state: UpdateState,
    /// The mode from the settings.
    pub mode: UpdateMode,
    /// The running launcher version.
    pub current_version: String,
    /// When a check last reached the update endpoint, across launches.
    pub last_successful_check: Option<SystemTime>,
    /// The end of support is near and no check succeeded in the last 14 days:
    /// the UI suggests checking for an update.
    pub stale_check_warning: bool,
    /// False where this install cannot update itself (the `.deb` package, a
    /// development build, or a launcher in a folder it cannot write): the UI
    /// links to [`UpdateInfo::releases_url`] instead of offering to install.
    pub can_install: bool,
    /// The releases page.
    pub releases_url: String,
    /// Set when this launch followed an update that did not come back healthy.
    pub health_failure: Option<UpdateHealthFailure>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_tip_behind_takes_zebrads_progress() {
        assert!(at_tip_behind(3_100_000, 0));
        assert!(at_tip_behind(3_100_000, 1));
        // A synced node whose newest block is about 4 minutes old: 99.9999 %.
        assert!(at_tip_behind(3_100_000, 3));
        // 400 blocks, about 8 hours: 99.987 %, catching up.
        assert!(!at_tip_behind(3_100_000, 400));
        // Early in a sync, 2 blocks are far from 99.99 %.
        assert!(!at_tip_behind(1_000, 2));
        // No block yet, or no estimate of the tip (a node with no peer): never the tip.
        assert!(!at_tip_behind(0, 0));
        assert!(!at_tip_behind(0, 2));
        assert!(!at_tip(0, 0, 0.0));
        assert!(!at_tip(5, 0, 1.0));
        assert!(at_tip_behind(u64::MAX, 5), "no overflow");
    }

    #[test]
    fn thousands_groups_digits_by_three() {
        assert_eq!(thousands(0u64), "0");
        assert_eq!(thousands(999u32), "999");
        assert_eq!(thousands(1_000u32), "1,000");
        assert_eq!(thousands(3_551_204u32), "3,551,204");
        assert_eq!(thousands(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn unix_secs_is_zero_before_the_epoch() {
        assert_eq!(
            unix_secs(SystemTime::UNIX_EPOCH + Duration::from_secs(7)),
            7
        );
        assert_eq!(
            unix_secs(SystemTime::UNIX_EPOCH - Duration::from_secs(7)),
            0
        );
    }

    #[test]
    fn eos_window_bounds() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let day = Duration::from_secs(86_400);
        assert!(eos_within(now - day, now, EOS_WARNING_WINDOW), "past");
        assert!(eos_within(
            now + EOS_WARNING_WINDOW,
            now,
            EOS_WARNING_WINDOW
        ));
        assert!(!eos_within(
            now + EOS_WARNING_WINDOW + day,
            now,
            EOS_WARNING_WINDOW
        ));
    }

    #[test]
    fn apply_payload_shapes() {
        assert_eq!(
            serde_json::to_value(ApplyOutcome::Applied { restarted: true }).unwrap(),
            serde_json::json!({"kind": "applied", "restarted": true})
        );
        assert_eq!(
            serde_json::to_value(ApplyOutcome::NotStarted {
                error: "zebrad is still starting".into()
            })
            .unwrap(),
            serde_json::json!({"kind": "not_started", "error": "zebrad is still starting"})
        );
        assert_eq!(
            serde_json::to_value(ApplyOutcome::RolledBack {
                error: "bad key".into()
            })
            .unwrap(),
            serde_json::json!({"kind": "rolled_back", "error": "bad key"})
        );
        assert_eq!(
            serde_json::to_value(ApplyError {
                kind: ApplyErrorKind::ApplyInProgress,
                message: "busy".into()
            })
            .unwrap(),
            serde_json::json!({"kind": "apply_in_progress", "message": "busy"})
        );
        for (kind, name) in [
            (ApplyErrorKind::InvalidToml, "invalid_toml"),
            (ApplyErrorKind::Forbidden, "forbidden"),
            (ApplyErrorKind::Conflict, "conflict"),
            (ApplyErrorKind::ApplyInProgress, "apply_in_progress"),
            (ApplyErrorKind::Io, "io"),
            (ApplyErrorKind::Busy, "busy"),
            (ApplyErrorKind::Closed, "closed"),
            (ApplyErrorKind::NotStarted, "not_started"),
            (ApplyErrorKind::Internal, "internal"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
        }
    }

    #[test]
    fn open_targets_are_snake_case_on_the_wire() {
        for (target, name) in [
            (OpenTarget::ConfigDir, "config_dir"),
            (OpenTarget::DataDir, "data_dir"),
            (OpenTarget::LogDir, "log_dir"),
            (OpenTarget::ReleasesPage, "releases_page"),
            (OpenTarget::Repo, "repo"),
            (OpenTarget::Grafana, "grafana"),
            (OpenTarget::MetricsEndpoint, "metrics_endpoint"),
            (OpenTarget::DbIp, "db_ip"),
            (OpenTarget::CcBy, "cc_by"),
        ] {
            assert_eq!(serde_json::to_value(target).unwrap(), name);
            let parsed: OpenTarget = serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_eq!(parsed, target);
        }
        assert!(serde_json::from_value::<OpenTarget>(serde_json::json!("home")).is_err());
    }

    #[test]
    fn phase_predicates_cover_every_phase() {
        let backoff = Phase::Backoff {
            until: SystemTime::UNIX_EPOCH,
            crashes: 1,
        };
        let failed = Phase::Failed {
            class: ExitClass::Crash,
        };
        for phase in [Phase::Starting, Phase::Running, backoff] {
            assert!(phase.is_active(), "{phase:?}");
            assert!(!phase.is_settled(), "{phase:?}");
        }
        for phase in [Phase::Stopped, failed] {
            assert!(!phase.is_active(), "{phase:?}");
            assert!(phase.is_settled(), "{phase:?}");
        }
        assert!(!Phase::Stopping.is_active());
        assert!(!Phase::Stopping.is_settled());
    }

    /// S10 review: a failed node waiting for a revive (headless) runs again without the user, so
    /// it is not settled and will run.
    #[test]
    fn a_revive_to_come_makes_a_failed_node_one_that_will_run() {
        let failed = Status {
            phase: Phase::Failed {
                class: ExitClass::Crash,
            },
            ..Status::default()
        };
        assert!(failed.is_settled() && !failed.will_run());
        let reviving = Status {
            revive_at: Some(SystemTime::UNIX_EPOCH),
            ..failed
        };
        assert!(!reviving.is_settled() && reviving.will_run());
        assert!(Status::default().is_settled() && !Status::default().will_run());
    }

    #[test]
    fn gap_markers_carry_a_typed_count() {
        let marker = LogLine::gap_marker(3, 9);
        assert!(marker.is_gap_marker());
        assert_eq!(marker.seq, 9);
        assert_eq!(marker.stream, LogStream::Launcher);
        assert_eq!(marker.message, "3 lines dropped");
        let json = serde_json::to_value(&marker).unwrap();
        assert_eq!(json["dropped"], 3);
        assert_eq!(json["stream"], "launcher");

        // The field marks a gap, not the words: a launcher note that uses them is not one,
        // and no other line carries the field on the wire.
        let note = LogLine {
            dropped: None,
            ..LogLine::gap_marker(3, 9)
        };
        assert!(!note.is_gap_marker());
        let json = serde_json::to_value(&note).unwrap();
        assert!(json.get("dropped").is_none(), "{json}");

        // A payload from a backend without the field still deserializes.
        let old: LogLine = serde_json::from_str(
            r#"{"seq":1,"stream":"stdout","timestamp":null,"level":null,"spans":null,"target":null,"message":"x"}"#,
        )
        .expect("old payload");
        assert_eq!(old.dropped, None);
        let round_trip: LogLine =
            serde_json::from_value(serde_json::to_value(&marker).unwrap()).unwrap();
        assert_eq!(round_trip, marker);
    }

    #[test]
    fn supervisor_events_ride_on_their_note() {
        let note = LogLine {
            message: "zebrad exited (exit code 101, Crash)".into(),
            dropped: None,
            event: Some(SupervisorEvent::Exited {
                code: Some(101),
                class: ExitClass::Crash,
                requested: false,
            }),
            ..LogLine::gap_marker(3, 9)
        };
        let json = serde_json::to_value(&note).unwrap();
        assert_eq!(json["event"]["type"], "exited");
        assert_eq!(json["event"]["class"], "crash");
        let round_trip: LogLine = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip, note);

        // Every other line leaves it off, and a line without it has no event.
        let plain = LogLine {
            event: None,
            ..note
        };
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("event").is_none(), "{json}");
        let old: LogLine = serde_json::from_str(
            r#"{"seq":1,"stream":"launcher","timestamp":null,"level":null,"spans":null,"target":null,"message":"zebrad started (pid 7)"}"#,
        )
        .expect("old payload");
        assert_eq!(old.event, None);

        let stop = SupervisorEvent::StopRequested {
            how: StopHow::Graceful,
        };
        assert_eq!(
            serde_json::to_value(&stop).unwrap(),
            serde_json::json!({"type": "stop_requested", "how": "graceful"})
        );
    }

    #[test]
    fn a_line_counts_by_its_level_and_by_its_stream() {
        let line = |stream, level| LogLine {
            seq: 0,
            stream,
            timestamp: None,
            level,
            spans: None,
            target: None,
            message: "x".into(),
            dropped: None,
            event: None,
        };
        let mut counts = LogCounts::new(3);
        assert!(counts.count(&line(LogStream::Stdout, Some(LogLevel::Warn))));
        // The launcher's notes count as the node's own lines do.
        assert!(counts.count(&line(LogStream::Launcher, Some(LogLevel::Warn))));
        assert!(counts.count(&line(LogStream::Stdout, Some(LogLevel::Error))));
        // A panic on stderr has no level; an ERROR line there counts both ways.
        assert!(counts.count(&line(LogStream::Stderr, None)));
        assert!(counts.count(&line(LogStream::Stderr, Some(LogLevel::Error))));
        assert!(!counts.count(&line(LogStream::Stdout, Some(LogLevel::Info))));
        assert!(!counts.count(&line(LogStream::Stdout, None)));
        // A gap marker is a WARN line in the stream, but its lines were counted already.
        assert!(!counts.count(&LogLine::gap_marker(7, 9)));
        assert_eq!(
            counts,
            LogCounts {
                run: 3,
                warn: 2,
                error: 2,
                stderr: 2,
                problems_total: 4,
            },
            "the total counts warnings and errors, not stderr lines"
        );

        // The next run counts from 0, and its total carries on.
        let mut next = counts.next_run(4);
        assert_eq!(
            next,
            LogCounts {
                problems_total: 4,
                ..LogCounts::new(4)
            }
        );
        assert!(next.count(&line(LogStream::Stdout, Some(LogLevel::Error))));
        assert_eq!((next.error, next.problems_total), (1, 5));

        // A count at its ceiling stays there.
        let mut full = LogCounts {
            warn: u64::MAX,
            problems_total: u64::MAX,
            ..LogCounts::new(1)
        };
        assert!(full.count(&line(LogStream::Stdout, Some(LogLevel::Warn))));
        assert_eq!((full.warn, full.problems_total), (u64::MAX, u64::MAX));

        assert_eq!(
            serde_json::to_value(counts).unwrap(),
            serde_json::json!({"run": 3, "warn": 2, "error": 2, "stderr": 2, "problems_total": 4})
        );
    }

    #[test]
    fn default_status_is_stopped_and_empty() {
        let status = Status::default();
        assert_eq!(status.phase, Phase::Stopped);
        assert_eq!(status.pid, None);
        assert_eq!(status.last_exit, None);
        assert_eq!(status.stale, None);
        assert!(status.stop_is_graceful);
        assert_eq!(status.restarts, 0);
        assert_eq!(status.last_stop, None);
    }

    #[test]
    fn stop_is_graceful_defaults_to_true_on_the_wire() {
        // A payload from a backend without the field.
        let old: Status = serde_json::from_str(
            r#"{"phase":{"phase":"running"},"pid":7,"started_at":null,"rpc_addr":null,"metrics_addr":null,"last_exit":null,"stale":null}"#,
        )
        .expect("old payload");
        assert!(old.stop_is_graceful);
        assert_eq!(old.restarts, 0, "session counters default on the wire");
        assert_eq!(old.last_stop, None);
        let hard = Status {
            stop_is_graceful: false,
            restarts: 3,
            last_stop: Some(StopReport {
                requested_at: SystemTime::UNIX_EPOCH,
                exited_at: SystemTime::UNIX_EPOCH + Duration::from_secs(61),
                forced: true,
            }),
            ..Status::default()
        };
        let json = serde_json::to_value(&hard).unwrap();
        assert_eq!(json["stop_is_graceful"], false);
        assert_eq!(json["restarts"], 3);
        assert_eq!(json["last_stop"]["forced"], true);
        let round_trip: Status = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip, hard);
    }

    #[test]
    fn stats_without_the_new_fields_still_parse() {
        let stats = NodeStats {
            height: 2_500_000,
            estimated_height: 3_000_000,
            best: None,
            verification_progress: 0.8333,
            peers: 8,
            mempool_transactions: 42,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            warning: Some("disk almost full".into()),
            ready: Some(true),
            eos: None,
            updated_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        };
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["warning"], "disk almost full");
        assert_eq!(json["ready"], true);
        let round_trip: NodeStats = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(round_trip, stats);

        // A payload from a backend without the fields.
        let mut old = json;
        let fields = old.as_object_mut().expect("stats serialize as an object");
        fields.remove("warning").expect("the field is serialized");
        fields.remove("ready").expect("the field is serialized");
        let old: NodeStats = serde_json::from_value(old).expect("old stats parse");
        assert_eq!(
            old,
            NodeStats {
                warning: None,
                ready: None,
                ..stats
            }
        );
    }

    #[test]
    fn rpc_problem_kinds_travel_by_name_with_their_number() {
        use serde_json::json;
        for (kind, wire) in [
            (RpcProblemKind::Cookie, json!("cookie")),
            (RpcProblemKind::Refused, json!("refused")),
            (RpcProblemKind::Timeout, json!("timeout")),
            (RpcProblemKind::Http, json!("http")),
            (RpcProblemKind::Status(401), json!({ "status": 401 })),
            (RpcProblemKind::Empty, json!("empty")),
            (RpcProblemKind::Rpc(-32601), json!({ "rpc": -32601 })),
            (RpcProblemKind::Invalid, json!("invalid")),
            (RpcProblemKind::TooLarge, json!("too_large")),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<RpcProblemKind>(wire).unwrap(),
                kind
            );
        }
        let problem = RpcProblem {
            message: "RPC request failed: connection refused".into(),
            since: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            failures: 3,
            kind: RpcProblemKind::Refused,
        };
        let json = serde_json::to_value(&problem).unwrap();
        assert_eq!(json["failures"], 3);
        assert_eq!(json["kind"], "refused");
        assert_eq!(serde_json::from_value::<RpcProblem>(json).unwrap(), problem);
    }

    #[test]
    fn loopback_urls() {
        for ok in [
            "http://127.0.0.1:3000/d/zebra-overview?kiosk&theme=dark",
            "http://localhost",
            "http://localhost:3000",
            "HTTP://LOCALHOST:3000/",
            "http://127.0.0.1?x",
            "http://127.0.0.1#top",
            "http://127.0.0.1:65535/a/b?c=d#e",
        ] {
            assert!(is_loopback_http_url(ok), "{ok}");
        }
        for bad in [
            "",
            "http://",
            "https://localhost",
            "https://127.0.0.1:3000",
            "ftp://127.0.0.1",
            "javascript:alert(1)",
            "//127.0.0.1",
            "127.0.0.1:3000",
            "http://[::1]:3000/x#y",
            "http://[::1",
            "http://0.0.0.0:3000",
            "http://127.0.0.2:3000",
            "http://10.0.0.1:3000",
            "http://example.com",
            "http://127.0.0.1.example.com",
            "http://localhost.example.com:3000",
            "http://127.0.0.1@example.com",
            "http://example.com@127.0.0.1",
            "http://localhost:",
            "http://localhost:0",
            "http://localhost:99999",
            "http://localhost:+80",
            "http://localhost:3000x",
            "http://localhost:30:00",
            "http://127.0.0.1\\@example.com",
            "http://127.0.0.1 /",
            "http://127.0.0.1/a b",
            " http://127.0.0.1",
            "h\u{e9}://127.0.0.1",
        ] {
            assert!(!is_loopback_http_url(bad), "{bad}");
        }
    }

    #[test]
    fn update_state_shapes() {
        assert_eq!(
            serde_json::to_value(UpdateState::Idle).unwrap(),
            serde_json::json!({"state": "idle"})
        );
        assert_eq!(
            serde_json::to_value(UpdateState::ReadyToInstall {
                version: "0.2.0".into(),
                countdown_secs: Some(42)
            })
            .unwrap(),
            serde_json::json!({"state": "ready_to_install", "version": "0.2.0", "countdown_secs": 42})
        );
        assert_eq!(
            serde_json::to_value(UpdateState::Downloading {
                version: "0.2.0".into(),
                downloaded: 10,
                total: None
            })
            .unwrap(),
            serde_json::json!({"state": "downloading", "version": "0.2.0", "downloaded": 10, "total": null})
        );
        assert_eq!(
            serde_json::to_value(RecoveryAction::OpenReleasesPage).unwrap(),
            "open_releases_page"
        );
    }

    #[test]
    fn settings_defaults_fill_missing_fields() {
        let settings: Settings =
            serde_json::from_str(r#"{"close_to_tray":false}"#).expect("partial settings parse");
        assert_eq!(
            settings,
            Settings {
                close_to_tray: false,
                ..Settings::default()
            }
        );
        assert_eq!(settings.theme, Theme::System);
        assert!(!settings.crawl_network, "Network crawling is opt-in");
        let crawling = Settings {
            crawl_network: true,
            ..Settings::default()
        };
        let json = serde_json::to_string(&crawling).expect("settings serialize");
        assert!(json.contains(r#""crawl_network":true"#), "{json}");
        assert_eq!(
            serde_json::from_str::<Settings>(&json).expect("round trip"),
            crawling
        );
        // A file of a single-node launcher still reads; its node's fields are not settings.
        let old: Settings = serde_json::from_str(
            r#"{"schema_version":2,"network":"testnet","data_dir":"/big","stop_grace_secs":90}"#,
        )
        .expect("a version 2 file parses");
        assert_eq!(old.schema_version, 2);
    }

    #[test]
    fn stop_grace_bounds_hold_the_default() {
        assert_eq!(STOP_GRACE_SECS, MIN_STOP_GRACE_SECS..=MAX_STOP_GRACE_SECS);
        assert!(STOP_GRACE_SECS.contains(&DEFAULT_STOP_GRACE_SECS));
        assert!(!STOP_GRACE_SECS.contains(&(MIN_STOP_GRACE_SECS - 1)));
        assert!(!STOP_GRACE_SECS.contains(&(MAX_STOP_GRACE_SECS + 1)));
    }

    #[test]
    fn theme_is_snake_case_on_the_wire() {
        assert_eq!(serde_json::to_value(Theme::System).unwrap(), "system");
        assert_eq!(serde_json::to_value(Theme::Light).unwrap(), "light");
        let settings: Settings =
            serde_json::from_str(r#"{"theme":"dark"}"#).expect("settings with a theme parse");
        assert_eq!(settings.theme, Theme::Dark);
    }

    #[test]
    fn theme_as_str_is_the_serde_name() {
        for theme in [Theme::System, Theme::Light, Theme::Dark] {
            assert_eq!(serde_json::to_value(theme).unwrap(), theme.as_str());
            let parsed: Theme = serde_json::from_value(serde_json::json!(theme.as_str())).unwrap();
            assert_eq!(parsed, theme);
        }
    }

    #[test]
    fn node_details_tolerate_a_sparse_payload() {
        let details: NodeDetails =
            serde_json::from_str(r#"{"updated_at":{"secs_since_epoch":1,"nanos_since_epoch":0}}"#)
                .expect("details with the time only");
        assert_eq!(details.best_block_hash, None);
        assert_eq!(details.chain_supply_zec, None);
        assert!(details.value_pools.is_empty());
        assert_eq!(details.active_upgrade, None);
        assert_eq!(details.mempool_usage, None);
        assert_eq!(
            details.updated_at,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1)
        );
        let peer: PeerInfo = serde_json::from_str(r#"{"addr":"192.0.2.1:8233","inbound":true}"#)
            .expect("a peer with the address only");
        assert_eq!(peer.addr, "192.0.2.1:8233");
        assert!(peer.inbound);
        assert_eq!(peer.user_agent, None);
        assert_eq!(peer.last_seen, None);
        assert_eq!(peer.ping_secs, None);
        let full = NodeDetails {
            value_pools: vec![ValuePool {
                id: "sapling".into(),
                zec: 0.5,
            }],
            active_upgrade: Some("NU6".into()),
            ..details
        };
        let json = serde_json::to_value(&full).unwrap();
        assert_eq!(json["active_upgrade"], "NU6");
        assert_eq!(json["value_pools"][0]["id"], "sapling");
        let round_trip: NodeDetails =
            serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert_eq!(round_trip, full);
        let round_trip: PeerInfo =
            serde_json::from_value(serde_json::to_value(&peer).unwrap()).unwrap();
        assert_eq!(round_trip, peer);
    }

    fn sample(name: &str, labels: &[(&str, &str)], value: f64) -> MetricSample {
        MetricSample {
            name: name.into(),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            value,
        }
    }

    fn family(name: &str, kind: MetricKind, samples: Vec<MetricSample>) -> MetricFamily {
        MetricFamily {
            name: name.into(),
            kind,
            help: None,
            samples,
        }
    }

    #[test]
    fn metric_values_survive_json() {
        for (value, json) in [
            (1.5, serde_json::json!(1.5)),
            (0.0, serde_json::json!(0.0)),
            (f64::INFINITY, serde_json::json!("+Inf")),
            (f64::NEG_INFINITY, serde_json::json!("-Inf")),
        ] {
            let encoded = serde_json::to_value(sample("m", &[("le", "+Inf")], value)).unwrap();
            assert_eq!(encoded["value"], json);
            assert_eq!(encoded["labels"], serde_json::json!([["le", "+Inf"]]));
            let decoded: MetricSample = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded.value, value);
        }
        let encoded = serde_json::to_value(sample("m", &[], f64::NAN)).unwrap();
        assert_eq!(encoded["value"], "NaN");
        let decoded: MetricSample = serde_json::from_value(encoded).unwrap();
        assert!(decoded.value.is_nan());
        // A bare non-finite float is `null` in JSON; that reads as NaN too.
        let decoded: MetricSample =
            serde_json::from_str(r#"{"name":"m","labels":[],"value":null}"#).unwrap();
        assert!(decoded.value.is_nan());
        assert!(
            serde_json::from_str::<MetricSample>(r#"{"name":"m","labels":[],"value":"lots"}"#)
                .is_err()
        );
    }

    #[test]
    fn metric_kinds_are_snake_case_on_the_wire() {
        for (kind, name) in [
            (MetricKind::Counter, "counter"),
            (MetricKind::Gauge, "gauge"),
            (MetricKind::Histogram, "histogram"),
            (MetricKind::Summary, "summary"),
            (MetricKind::Untyped, "untyped"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
            let parsed: MetricKind = serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_eq!(parsed, kind);
        }
        let snapshot = MetricsSnapshot {
            at: SystemTime::UNIX_EPOCH,
            families: vec![family(
                "zcash_net_peers",
                MetricKind::Gauge,
                vec![sample("zcash_net_peers", &[("network", "main")], 8.0)],
            )],
            peers: None,
            turned_away: None,
            handshake: None,
        };
        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json["families"][0]["kind"], "gauge");
        assert_eq!(json["families"][0]["help"], serde_json::Value::Null);
        assert_eq!(json.get("peers"), None, "no gauges, no key");
        let round_trip: MetricsSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip, snapshot);
        // zebrad's gauges: no v2 key.
        let book = [8, 20, 1, 3_000, 500];
        let snapshot = MetricsSnapshot {
            peers: Some(peers::PeerGauges { book, v2: None }),
            ..snapshot
        };
        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json["peers"], serde_json::json!({ "book": book }));
        let round_trip: MetricsSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip, snapshot);
    }

    #[test]
    fn snapshot_lookups() {
        let snapshot = MetricsSnapshot {
            at: SystemTime::UNIX_EPOCH,
            families: vec![
                family(
                    "zcash_net_peers",
                    MetricKind::Gauge,
                    vec![sample("zcash_net_peers", &[("network", "main")], 8.0)],
                ),
                MetricFamily {
                    help: Some("Requests".into()),
                    ..family(
                        "state_requests",
                        MetricKind::Counter,
                        vec![
                            sample("state_requests", &[("type", "tip")], 2.0),
                            sample("state_requests", &[("type", "block")], 3.0),
                        ],
                    )
                },
                family(
                    "mixed",
                    MetricKind::Gauge,
                    vec![
                        sample("mixed", &[("a", "1")], 1.0),
                        sample("mixed", &[], 5.0),
                    ],
                ),
                family(
                    "h",
                    MetricKind::Histogram,
                    vec![
                        sample("h_bucket", &[("le", "+Inf")], 2.0),
                        sample("h_sum", &[], 1.0),
                        sample("h_count", &[], 2.0),
                    ],
                ),
                family("u", MetricKind::Untyped, vec![sample("u", &[], 7.0)]),
                family("empty", MetricKind::Gauge, Vec::new()),
            ],
            peers: None,
            turned_away: None,
            handshake: None,
        };
        // A gauge with one labelled sample is still a single value.
        assert_eq!(snapshot.gauge("zcash_net_peers"), Some(8.0));
        assert_eq!(snapshot.counter("zcash_net_peers"), None);
        assert_eq!(snapshot.total("zcash_net_peers"), Some(8.0));
        // Several labelled samples: only the total.
        assert_eq!(snapshot.counter("state_requests"), None);
        assert_eq!(snapshot.gauge("state_requests"), None);
        assert_eq!(snapshot.total("state_requests"), Some(5.0));
        // The unlabelled sample wins over labelled ones.
        assert_eq!(snapshot.gauge("mixed"), Some(5.0));
        assert_eq!(snapshot.total("mixed"), Some(6.0));
        // Histograms have parts, not a value.
        assert_eq!(snapshot.gauge("h"), None);
        assert_eq!(snapshot.total("h"), None);
        assert_eq!(snapshot.family("h").map(|f| f.samples.len()), Some(3));
        assert_eq!(snapshot.family("h_sum"), None);
        // Untyped families answer as either.
        assert_eq!(snapshot.gauge("u"), Some(7.0));
        assert_eq!(snapshot.counter("u"), Some(7.0));
        assert_eq!(snapshot.gauge("empty"), None);
        assert_eq!(snapshot.total("empty"), None);
        assert_eq!(snapshot.gauge("missing"), None);
        assert_eq!(
            snapshot
                .family("state_requests")
                .and_then(|f| f.help.as_deref()),
            Some("Requests")
        );
    }
}
