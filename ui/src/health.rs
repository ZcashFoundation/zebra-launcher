//! The dashboard's health verdict: one ordered rule set that turns the node's status, the
//! statistics, the log analysis and the updater state into a level, a headline, a reason and
//! the actions that fix it (the page specification's section 4). Pure Rust, tested natively.
//!
//! Cause comes before symptom: a failed process before a silent RPC, no peers before a stalled
//! sync, so the operator reads the reason, not the consequence. The same facts feed the hero
//! line and the tiles, so they never disagree with the verdict.

pub(crate) mod resources;

use std::time::{Duration, SystemTime};

use launcher_herd::herd::spacing::target_spacing;
use launcher_types::{
    EOS_WARNING_WINDOW, EosInfo, ExitClass, MetricsSnapshot, NodeInfo, NodeStats, Phase,
    RecoveryAction, RpcProblem, RpcProblemKind, StaleProcessInfo, Status, UpdateHealthFailure,
    UpdateInfo, UpdateState, eos_within,
    metrics::{KEPT_FAMILIES, names},
};
pub use launcher_types::{Level, NO_PEERS_FOR, STALE_AFTER};
pub use resources::{ResourceInput, machine_history, memory_carrier};

use crate::{
    backend::Backend,
    charts::{eta_text, percent_1},
    format::{
        bytes, exit_class_text, exit_code_note, local_date_short, local_datetime_short, named,
        relative, rough_duration, start_download,
    },
    insights::{Insights, ProblemLevel, Run, SyncSnapshot, SyncStage, order_problems, pick_filter},
    metrics_history::MetricsHistory,
    pages::dashboard::tiles::rate_text,
    stats_history::{HERO_RATE_WINDOW, Sample, StatsHistory},
};
use launcher_types::thousands;

/// A running zebrad gets this long to bring its first statistics. It is Running from its RPC's
/// first answer, so this counts from then, not from the spawn: a slow start is rule 6's.
pub const RPC_FIRST_ANSWER: Duration = Duration::from_secs(60);
/// A silent RPC this long is a problem, not a warning.
pub const RPC_SILENT_PROBLEM: Duration = Duration::from_secs(5 * 60);
/// A start whose RPC has not answered this long is slow.
pub const SLOW_START: Duration = Duration::from_secs(5 * 60);
/// Fewer peers than this for [`FEW_PEERS_FOR`] wants a look.
pub const FEW_PEERS: u32 = 3;
pub const FEW_PEERS_FOR: Duration = Duration::from_secs(5 * 60);
/// No new block while behind the tip: a warning after this long, a problem after
/// [`STALL_PROBLEM`].
pub const STALL_ATTENTION: Duration = Duration::from_secs(2 * 60);
pub const STALL_PROBLEM: Duration = Duration::from_secs(10 * 60);
/// No new block at the tip this long wants a look. zebrad's tip estimate keeps creeping a
/// block per target spacing meanwhile (25 s from NU7, 75 s before): a frozen height under a
/// moving estimate is what a tip stall looks like.
pub const STALL_AT_TIP: Duration = Duration::from_secs(10 * 60);
/// Errors in the log newer than this want a look.
pub const RECENT_ERRORS: Duration = Duration::from_secs(10 * 60);
/// A crash the node restarted from within this long is still worth a mention.
pub const RECENT_CRASH: Duration = Duration::from_secs(60 * 60);
/// This many crashes in a row is a crash loop.
pub const CRASH_LOOP: u32 = 3;
/// The end of support this close is urgent.
pub const EOS_URGENT: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// The checkpoint verifier is still at work while its height is within this many blocks of
/// the verified height; further behind, it has finished and full validation runs.
pub const CHECKPOINT_NEAR_BLOCKS: u64 = 5_000;

/// The checkpoint verifier's height `checkpoint`, from the metrics read at `read_at`, while the
/// verifier is at work: within [`CHECKPOINT_NEAR_BLOCKS`] of the verified height at that read.
/// `None` once it is further behind, as full validation has taken over.
///
/// The tip is read every 10 s and the metrics every 30 s, and a checkpoint sync can verify
/// more than the margin between two metrics reads (7,500 blocks at 250 blocks/s), so the
/// height compared is the one at the read ([`StatsHistory::height_at`]), not the newest.
/// `height`, the newest, stands in only for a history without a sample.
pub fn checkpoint_at_work(
    checkpoint: u64,
    read_at: SystemTime,
    history: &StatsHistory,
    height: u64,
) -> Option<u64> {
    let height = history.height_at(read_at).unwrap_or(height);
    (height.saturating_sub(checkpoint) <= CHECKPOINT_NEAR_BLOCKS).then_some(checkpoint)
}

/// A log timestamp may run a little ahead of the supervisor's spawn time; a line this close
/// to the start still belongs to the run.
const RUN_SLACK: Duration = Duration::from_secs(2);
/// How many characters a log filter cut from an exit detail keeps.
const FILTER_CHARS: usize = 60;
/// How many problems and run events the summary lists.
const SUMMARY_PROBLEMS: usize = 5;
const SUMMARY_EVENTS: usize = 8;

/// What the verdict offers to fix the situation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Start,
    StartKillingStale,
    StartNow,
    Restart,
    /// Switch to the Logs page with this text filter (empty: no filter).
    ShowInLogs(String),
    OpenConfigure,
    /// The node's Settings tab, where its ports and program change.
    OpenNodeSettings,
    ResetConfig,
    CheckForUpdates,
    Install,
    CancelUpdate,
    OpenLogsFolder,
    OpenReleases,
    /// Open the node's data folder, to free space or move it.
    OpenDataFolder,
}

impl Action {
    /// The button text.
    pub fn label(&self) -> &'static str {
        match self {
            Action::Start => "Start",
            Action::StartKillingStale => "Stop it and start",
            Action::StartNow => "Start now",
            Action::Restart => "Restart",
            Action::ShowInLogs(_) => "Show in logs",
            Action::OpenConfigure => "Edit the configuration",
            Action::OpenNodeSettings => "Open Settings",
            Action::ResetConfig => "Reset the configuration",
            Action::CheckForUpdates => "Check for updates",
            Action::Install => "Install",
            Action::CancelUpdate => "Cancel",
            Action::OpenLogsFolder => "Open logs folder",
            Action::OpenReleases => "Open the releases page",
            Action::OpenDataFolder => "Open data folder",
        }
    }

    /// Whether the card offers the action on `backend` to a session that may change things or
    /// not (`can_write`, [`crate::backend::writes`]): the website opens no folder on the server
    /// and installs no update, and a viewer starts, restarts and resets nothing.
    pub fn shown(&self, backend: Backend, can_write: bool) -> bool {
        match self {
            Action::OpenLogsFolder
            | Action::OpenDataFolder
            | Action::Install
            | Action::CancelUpdate
            | Action::CheckForUpdates => backend != Backend::Web,
            Action::Start
            | Action::StartNow
            | Action::Restart
            | Action::StartKillingStale
            | Action::ResetConfig => can_write,
            Action::ShowInLogs(_)
            | Action::OpenConfigure
            | Action::OpenNodeSettings
            | Action::OpenReleases => true,
        }
    }

    fn from_recovery(recovery: RecoveryAction) -> Self {
        match recovery {
            RecoveryAction::OpenLogs => Action::OpenLogsFolder,
            RecoveryAction::ResetConfig => Action::ResetConfig,
            RecoveryAction::OpenReleasesPage => Action::OpenReleases,
        }
    }
}

/// The verdict the dashboard shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub level: Level,
    /// The rule that fired: 1 to 18 in the specification's order, 19 to 21 the resource rules
    /// of docs/RESOURCES.md (0 while nothing is loaded).
    pub rule: u8,
    /// The condition, such as `At the chain tip` or `Sync stalled`.
    pub headline: String,
    /// One sentence with the since or for time and the evidence.
    pub reason: String,
    pub actions: Vec<Action>,
}

impl Verdict {
    fn new(
        level: Level,
        rule: u8,
        headline: impl Into<String>,
        reason: impl Into<String>,
        actions: Vec<Action>,
    ) -> Self {
        Verdict {
            level,
            rule,
            headline: headline.into(),
            reason: reason.into(),
            actions,
        }
    }

    /// The verdict before the launcher's first status arrives: rule 0, no actions. The page
    /// shows it until then; [`health_verdict`] needs a status.
    pub fn connecting() -> Self {
        Verdict::new(Level::Neutral, 0, "Connecting to Zeal…", "", Vec::new())
    }

    /// True when the reason is only the sync figures (`94.6 % · 3,747 blocks/min · about
    /// 44 min left`): rule 13, "Syncing slowly", and rule 17's "Syncing". The Dashboard's status
    /// card shows those figures beside its meter, so it leaves such a reason out.
    pub fn reason_is_sync_figures(&self) -> bool {
        self.rule == 13 || (self.rule == 17 && self.headline == "Syncing")
    }

    /// The chip and the headline as one line: `Problem · Sync stalled`, or `Syncing`.
    pub fn title(&self) -> String {
        match self.level.word() {
            Some(word) => format!("{word} · {}", self.headline),
            None => self.headline.clone(),
        }
    }
}

/// Everything the rules read, borrowed, so tests build it without signals.
pub struct HealthInput<'a> {
    pub status: &'a Status,
    pub stats: Option<&'a NodeStats>,
    /// Why Zeal's calls to the node's RPC are failing, while they are: apart from the
    /// statistics, so it shows before their first answer too.
    pub rpc_error: Option<&'a RpcProblem>,
    pub history: &'a StatsHistory,
    pub metrics: Option<&'a MetricsSnapshot>,
    pub metrics_history: &'a MetricsHistory,
    pub insights: &'a Insights,
    pub update: Option<&'a UpdateInfo>,
    /// What the node's processes and the computer use.
    pub resources: ResourceInput<'a>,
    pub now: SystemTime,
    /// When the current phase began, for "for N min" and "stop requested N s ago".
    pub phase_since: SystemTime,
    /// When the computer last woke from a sleep, as the page noticed it (`AppState::woke_at`).
    /// A silent RPC and a stalled sync count from it at the earliest, as the herd's timers do.
    pub woke_at: Option<SystemTime>,
}

/// What a node's end of support asks of the user: its program's name, the advice and the
/// action. A Zeal update moves only a bundled zebrad on; a release or a picked file, of either
/// kind, is replaced in the node's Settings.
pub fn eos_advice(info: &NodeInfo) -> (&'static str, &'static str, Action) {
    match info.program.channel() {
        Some(_) => (
            "zebrad",
            "Update Zeal before then.",
            Action::CheckForUpdates,
        ),
        None => (
            info.kind.program(),
            "Pick a newer release or file in the node's Settings before then.",
            Action::OpenNodeSettings,
        ),
    }
}

/// Whether the post-update `failure` is the verdict of `input`'s node. An update that did not
/// complete concerns every node. A node that did not come back concerns only itself, until it
/// runs with RPC and its channel's zebrad, which is what the post-update check waited for.
fn update_failure_applies(failure: &UpdateHealthFailure, input: &HealthInput<'_>) -> bool {
    let info = input.resources.info;
    let Some(node) = &failure.node else {
        return true;
    };
    if *node != info.id {
        return false;
    }
    let back = input.status.phase == Phase::Running
        && input.status.rpc_addr.is_some()
        && input.stats.is_some_and(|stats| {
            // A release or a picked file is not the update's: no version to wait for.
            info.program
                .channel()
                .is_none_or(|channel| channel.version_matches(&stats.zebrad_version))
        });
    !back
}

/// The verdict for `input`, about its node's program ([`named`]).
pub fn health_verdict(input: &HealthInput<'_>) -> Verdict {
    let mut verdict = first_rule(input);
    let kind = input.status.kind;
    verdict.headline = named(&verdict.headline, kind);
    verdict.reason = named(&verdict.reason, kind);
    for action in &mut verdict.actions {
        if let Action::ShowInLogs(filter) = action {
            *filter = named(filter, kind);
        }
    }
    verdict
}

/// The verdict for `input`: the first rule that matches, in the specification's order.
fn first_rule(input: &HealthInput<'_>) -> Verdict {
    let facts = Facts::new(input);
    // 1: the launcher itself, or this node, did not come back healthy from an update.
    if let Some(failure) = input
        .update
        .and_then(|update| update.health_failure.as_ref())
        .filter(|failure| update_failure_applies(failure, input))
    {
        let actions = failure
            .recovery
            .iter()
            .map(|recovery| Action::from_recovery(*recovery))
            .collect();
        return Verdict::new(
            Level::Problem,
            1,
            "Zeal update failed",
            failure.message.clone(),
            actions,
        );
    }
    // 2 to 6: every phase but running has its own row. A start that downloads its release
    // first is starting (6), in the stopped or failed phase it waits in.
    if let Some(tag) = start_download(input.status) {
        return Facts::downloading(tag);
    }
    match &input.status.phase {
        Phase::Failed { class } => return facts.failed(*class),
        Phase::Backoff { until, crashes } => return facts.backoff(*until, *crashes),
        Phase::Stopping => return facts.stopping(),
        Phase::Stopped => return facts.stopped(),
        Phase::Starting => return facts.starting(),
        Phase::Running => {}
    }
    // 19 and 20 at their problem level first: a full disk or exhausted memory is what makes
    // the RPC go quiet and the sync stall. Then 7 to 16, what can be wrong while running, cause
    // before symptom, with 19 and 20 at their warning level, which cause none of that, and 21,
    // a forward-looking warning like the end of support, after 15 and before 16; then 17 and
    // 18, running as it should.
    facts
        .disk_full()
        .or_else(|| facts.memory_exhausted())
        .or_else(|| facts.rpc_silent())
        .or_else(|| facts.no_peers())
        .or_else(|| facts.stalled())
        .or_else(|| facts.quiet_at_tip())
        .or_else(|| facts.urgent())
        .or_else(|| facts.few_peers())
        .or_else(|| facts.slow())
        .or_else(|| facts.recent_errors())
        .or_else(|| facts.restarted_after_crash())
        .or_else(|| facts.disk_space_low())
        .or_else(|| facts.memory_low())
        .or_else(|| facts.chain_may_not_fit())
        .or_else(|| facts.eos_warning())
        .unwrap_or_else(|| facts.running())
}

/// The facts the rules share, read once.
struct Facts<'a> {
    input: &'a HealthInput<'a>,
    /// The newest statistics of the current run: the published value, or the last sample
    /// once zebrad stopped publishing. `None` before the run's first answer.
    latest: Option<Sample>,
}

impl<'a> Facts<'a> {
    fn new(input: &'a HealthInput<'a>) -> Self {
        let mut facts = Facts {
            input,
            latest: None,
        };
        let latest = input
            .history
            .sample_for(input.stats)
            .filter(|sample| facts.this_run(sample.at));
        facts.latest = latest;
        facts
    }

    fn now(&self) -> SystemTime {
        self.input.now
    }

    fn status(&self) -> &'a Status {
        self.input.status
    }

    fn started_at(&self) -> Option<SystemTime> {
        self.status().started_at
    }

    /// How long ago `since` was; zero for a time still to come.
    fn ago(&self, since: SystemTime) -> Duration {
        self.now().duration_since(since).unwrap_or(Duration::ZERO)
    }

    /// `quiet`, a silence up to now, counted from the computer's last wake at the earliest:
    /// across a sleep nobody polled the node, so the timers start again, as the herd's do.
    fn awake(&self, quiet: Duration) -> Duration {
        self.input
            .woke_at
            .map_or(quiet, |woke| quiet.min(self.ago(woke)))
    }

    /// How long the current phase has been going.
    fn phase_for(&self) -> Duration {
        self.ago(self.input.phase_since)
    }

    /// How long the run has been going (the phase, without a start time).
    fn run_for(&self) -> Duration {
        self.ago(self.started_at().unwrap_or(self.input.phase_since))
    }

    /// [`this_run`] for the current run.
    fn this_run(&self, at: SystemTime) -> bool {
        this_run(self.started_at(), at)
    }

    /// The log's current run, when it is this run.
    fn run(&self) -> Option<&'a Run> {
        self.input
            .insights
            .current_run()
            .filter(|run| self.this_run(run.started_at))
    }

    /// The newest progress line, when it is this run's.
    fn sync_snapshot(&self) -> Option<&'a SyncSnapshot> {
        self.input
            .insights
            .sync()
            .filter(|sync| self.this_run(sync.at))
    }

    fn stage(&self) -> Option<SyncStage> {
        self.sync_snapshot().map(|sync| sync.stage)
    }

    /// [`Facts::stage`] for the stall rules: a line whose silence began before the computer
    /// last woke says nothing, since zebrad times it on the wall clock too, so its first stall
    /// lines after a sleep count the sleep. Nor does a line older than the last rise in the
    /// height: zebrad writes one a minute, so its stall line stays the newest for up to a
    /// minute after the node gets a block, as [`Facts::quiet_for`] knows.
    fn stage_since_wake(&self) -> Option<SyncStage> {
        let sync = self.sync_snapshot()?;
        if self.last_block_at().is_some_and(|rise| rise > sync.at) {
            return None;
        }
        if let Some(woke) = self.input.woke_at {
            let said = sync
                .since_last_block
                .as_deref()
                .and_then(humantime_secs)
                .unwrap_or(0);
            let began = sync.at.checked_sub(Duration::from_secs(said));
            if began.is_none_or(|began| began < woke) {
                return None;
            }
        }
        Some(sync.stage)
    }

    /// When the height last went up in this run.
    fn last_block_at(&self) -> Option<SystemTime> {
        self.input
            .history
            .last_height_change_at()
            .filter(|at| self.this_run(*at))
    }

    /// Since when the height has not changed in this run, as far as the samples show: its last
    /// rise, or else the run's oldest sample (a lower bound).
    fn height_unchanged_since(&self) -> Option<SystemTime> {
        self.last_block_at().or_else(|| {
            self.input
                .history
                .oldest_from(self.started_at())
                .map(|sample| sample.at)
        })
    }

    /// How long no new block has arrived: from the samples, or longer when zebrad's own
    /// progress line, newer than the last rise we saw, says so; from the last wake at most.
    fn quiet_for(&self) -> Option<Duration> {
        let own = self.height_unchanged_since().map(|since| self.ago(since));
        let rise = self.last_block_at();
        let zebrad = self
            .sync_snapshot()
            .filter(|sync| rise.is_none_or(|rise| sync.at >= rise))
            .and_then(|sync| {
                let said = humantime_secs(sync.since_last_block.as_deref()?)?;
                Some(Duration::from_secs(said) + self.ago(sync.at))
            });
        let quiet = match (own, zebrad) {
            (Some(own), Some(zebrad)) => Some(own.max(zebrad)),
            (own, zebrad) => own.or(zebrad),
        };
        quiet.map(|quiet| self.awake(quiet))
    }

    /// A metric from the newest snapshot, with when that snapshot was read: the published one,
    /// or the history's newest when it is this run's. A snapshot withdrawn from an earlier
    /// process says nothing about this one. Both hold only the families in [`KEPT_FAMILIES`],
    /// so `name` must be one of them.
    fn metric_read(&self, name: &str) -> Option<(f64, SystemTime)> {
        debug_assert!(
            KEPT_FAMILIES.contains(&name),
            "{name} is not kept: the backend drops it"
        );
        self.input
            .metrics
            .and_then(|snapshot| {
                let value = snapshot.family(name)?.single()?;
                value.is_finite().then_some((value, snapshot.at))
            })
            .or_else(|| {
                let history = self.input.metrics_history;
                let newest = history.latest().filter(|newest| self.this_run(newest.at))?;
                Some((history.newest_value(name)?, newest.at))
            })
    }

    /// [`Facts::metric_count_read`] without the time.
    fn metric_count(&self, name: &str) -> Option<u64> {
        self.metric_count_read(name).map(|(count, _)| count)
    }

    /// [`Facts::metric_read`] as a count.
    fn metric_count_read(&self, name: &str) -> Option<(u64, SystemTime)> {
        // The value is finite, rounded and not negative, and a float's `as` saturates at
        // `u64::MAX`, so the cast is the count.
        self.metric_read(name)
            .map(|(value, at)| (value.round().max(0.0) as u64, at))
    }

    fn downloads_in_flight(&self) -> Option<u64> {
        self.metric_count(names::DOWNLOADS_IN_FLIGHT)
    }

    fn ready_peers(&self) -> Option<u64> {
        self.metric_count(names::READY_PEERS)
    }

    /// The sync hero's figures: `94.6 % · 3,747 blocks/min · about 44 min left`, on the fixed
    /// [`HERO_RATE_WINDOW`] over this run's samples, so the downtime before a restart does not
    /// dilute the pace.
    fn sync_line(&self) -> String {
        let Some(latest) = self.latest else {
            return "Waiting for zebrad's RPC".to_owned();
        };
        let history = self.input.history;
        let (started, now) = (self.started_at(), self.now());
        let mut parts = vec![percent_1(latest.verification_progress)];
        match history.block_rate_from(Some(HERO_RATE_WINDOW), started, now) {
            // Only a running node is estimating anything.
            None if self.status().phase == Phase::Running => parts.push("estimating…".to_owned()),
            None => {}
            Some(rate) => {
                parts.push(format!("{} blocks/min", rate_text(rate)));
                parts.push(
                    history
                        .eta_to_tip_from(Some(HERO_RATE_WINDOW), started, now)
                        .map_or_else(|| "not catching up".to_owned(), eta_text),
                );
            }
        }
        parts.join(" · ")
    }

    /// [`last_block_text`] for this run.
    fn last_block_text(&self) -> Option<String> {
        last_block_text(
            self.input.history,
            self.input.insights.sync(),
            self.started_at(),
            self.now(),
        )
    }

    /// The running release's end of support, the sentence about it and what to do.
    fn eos(&self) -> Option<(&'a EosInfo, String, Action)> {
        let stats = self.input.stats?;
        let eos = stats.eos.as_ref()?;
        let (program, advice, action) = eos_advice(self.input.resources.info);
        let sentence = format!(
            "{program} {} stops working at block {} (about {}). {advice}",
            stats.zebrad_version,
            thousands(eos.block_height),
            local_date_short(eos.estimated_time)
        );
        Some((eos, sentence, action))
    }

    fn eos_headline(&self, eos: &EosInfo) -> String {
        if eos.estimated_time <= self.now() {
            "End of support reached".to_owned()
        } else {
            format!(
                "End of support {}",
                relative(eos.estimated_time, self.now())
            )
        }
    }

    // Rule 2.
    fn failed(&self, class: ExitClass) -> Verdict {
        let status = self.status();
        let exit = status.last_exit.as_ref();
        let detail = exit.and_then(|exit| exit.detail.as_deref());
        let mut parts = Vec::new();
        match (class, &status.stale) {
            // A node from an earlier run that still holds the folder is the likely cause of
            // a database Zakura could not open too.
            (ExitClass::DbLocked | ExitClass::DbOpenFailed, Some(stale)) => {
                parts.push(stale_text(stale))
            }
            _ => {
                if let Some(detail) = detail {
                    parts.push(first_line(detail).to_owned());
                }
            }
        }
        parts.push(match exit {
            Some(exit) => format!(
                "{} {}{}",
                if exit.spawned { "exited" } else { "tried" },
                relative(exit.at, self.now()),
                exit_code_note(exit)
            ),
            None => for_text(self.phase_for()),
        });
        parts.extend(exit.and_then(|exit| self.exit_context(exit)));
        let actions = match class {
            ExitClass::ConfigError => vec![Action::OpenConfigure, Action::ResetConfig],
            ExitClass::EosHalt => Vec::new(),
            ExitClass::DbLocked | ExitClass::DbOpenFailed if status.stale.is_some() => {
                vec![Action::StartKillingStale]
            }
            ExitClass::DbLocked | ExitClass::Clean => vec![Action::Start],
            ExitClass::DbOpenFailed => vec![
                Action::Start,
                Action::ShowInLogs(log_filter(detail, "state database")),
            ],
            // The ports change in the node's Settings; its Advanced section shows them read-only.
            ExitClass::PortInUse => vec![
                Action::OpenNodeSettings,
                Action::ShowInLogs(log_filter(detail, "already in use")),
            ],
            ExitClass::SpawnFailed => {
                vec![
                    Action::Start,
                    Action::ShowInLogs(log_filter(detail, "zebrad")),
                ]
            }
            ExitClass::Crash => vec![
                Action::Start,
                Action::ShowInLogs(log_filter(detail, "panicked")),
            ],
        };
        Verdict::new(
            Level::Problem,
            2,
            sentence(exit_class_text(class)),
            parts.join(" · "),
            actions,
        )
    }

    // Rule 3.
    fn backoff(&self, until: SystemTime, crashes: u32) -> Verdict {
        let (level, headline) = if crashes >= CRASH_LOOP {
            (Level::Problem, "Crash loop")
        } else {
            (Level::Attention, "zebrad crashed")
        };
        let restart = match until.duration_since(self.now()) {
            Ok(left) if !left.is_zero() => format!("restarting in {}", rough_duration(left)),
            _ => "restarting now".to_owned(),
        };
        let detail = self
            .status()
            .last_exit
            .as_ref()
            .and_then(|exit| exit.detail.as_deref());
        // The headline already says it crashed; a streak is worth a mention from the second.
        let mut parts = Vec::new();
        if crashes > 1 {
            parts.push(format!("{} in a row", crashes_text(crashes)));
        }
        parts.push(restart);
        if let Some(detail) = detail {
            parts.push(first_line(detail).to_owned());
        }
        if let Some(exit) = &self.status().last_exit {
            parts.extend(self.exit_context(exit));
        }
        Verdict::new(
            level,
            3,
            headline,
            parts.join(" · "),
            vec![
                Action::StartNow,
                Action::ShowInLogs(log_filter(detail, "panicked")),
            ],
        )
    }

    // Rule 4.
    fn stopping(&self) -> Verdict {
        let mut reason = format!(
            "Stop requested {}",
            relative(self.input.phase_since, self.now())
        );
        if !self.status().stop_is_graceful {
            reason.push_str(" · a hard stop: zebrad gets no shutdown");
        }
        Verdict::new(Level::Neutral, 4, "Stopping", reason, Vec::new())
    }

    // Rule 5.
    fn stopped(&self) -> Verdict {
        let status = self.status();
        if let Some(stale) = &status.stale {
            return Verdict::new(
                Level::Attention,
                5,
                "An earlier zebrad is still running",
                stale_text(stale),
                vec![Action::StartKillingStale],
            );
        }
        let reason = match &status.last_exit {
            Some(exit) => format!(
                "{}{}, {}",
                sentence(exit_class_text(exit.class)),
                exit_code_note(exit),
                relative(exit.at, self.now())
            ),
            None => "Not started yet".to_owned(),
        };
        Verdict::new(Level::Neutral, 5, "Stopped", reason, vec![Action::Start])
    }

    // Rule 6, before the spawn: the start downloads its release first. Stop, in the strip,
    // ends it.
    fn downloading(tag: &str) -> Verdict {
        Verdict::new(
            Level::Neutral,
            6,
            "Starting",
            format!("Downloading and verifying {tag} before zebrad starts"),
            Vec::new(),
        )
    }

    // Rule 6.
    fn starting(&self) -> Verdict {
        let elapsed = self.run_for();
        let slow = elapsed >= SLOW_START;
        let step = self
            .run()
            .and_then(|run| run.milestones.last())
            .map_or("Waiting for zebrad's first line", |(milestone, _)| {
                milestone.label()
            });
        let reason = format!("{step} · {}", for_text(elapsed));
        if slow {
            Verdict::new(
                Level::Attention,
                6,
                "Slow start",
                reason,
                vec![Action::ShowInLogs(String::new())],
            )
        } else {
            Verdict::new(Level::Neutral, 6, "Starting", reason, Vec::new())
        }
    }

    // Rule 7.
    fn rpc_silent(&self) -> Option<Verdict> {
        let age = match self.latest {
            Some(sample) => {
                let age = self.awake(self.ago(sample.at));
                if age <= STALE_AFTER {
                    return None;
                }
                age
            }
            // Running is the RPC's first answer: a slow start is not silence.
            None => {
                let age = self.awake(self.phase_for());
                if age < RPC_FIRST_ANSWER {
                    return None;
                }
                age
            }
        };
        let level = if age >= RPC_SILENT_PROBLEM {
            Level::Problem
        } else {
            Level::Attention
        };
        let pid = self
            .status()
            .pid
            .map_or_else(String::new, |pid| format!(" (pid {pid})"));
        let silent = format!(
            "no answer for {} · zebrad is still running{pid}",
            rough_duration(age)
        );
        let reason = match self.input.rpc_error {
            Some(problem) => sentence(&format!("{} · {silent}", rpc_kind_text(problem.kind))),
            None => sentence(&silent),
        };
        let actions = if level == Level::Problem {
            vec![Action::Restart]
        } else {
            Vec::new()
        };
        Some(Verdict::new(level, 7, "RPC not answering", reason, actions))
    }

    // Rule 8.
    fn no_peers(&self) -> Option<Verdict> {
        self.latest?;
        let since = self.input.history.low_peers_since(1, self.started_at())?;
        let quiet = self.ago(since);
        if quiet < NO_PEERS_FOR {
            return None;
        }
        let peers = self.input.insights.peers();
        let mut parts = vec![
            format!("No peers {}", for_text(quiet)),
            format!("{} outbound connections failed", peers.failed_connections),
            format!("{} initial peers failed", peers.initial_errors),
        ];
        if let Some(ready) = self.ready_peers() {
            parts.push(format!("ready peers {ready}"));
        }
        Some(Verdict::new(
            Level::Problem,
            8,
            "No peers",
            parts.join(" · "),
            vec![Action::ShowInLogs("peer".to_owned()), Action::OpenConfigure],
        ))
    }

    // Rule 9.
    fn stalled(&self) -> Option<Verdict> {
        let latest = self.latest?;
        if latest.at_tip() {
            return None;
        }
        let stage_stalled = matches!(
            self.stage_since_wake(),
            Some(SyncStage::Stalled | SyncStage::GenesisStalled)
        );
        let quiet = self.quiet_for();
        let level = if stage_stalled || quiet.is_some_and(|quiet| quiet >= STALL_PROBLEM) {
            Level::Problem
        } else if quiet.is_some_and(|quiet| quiet >= STALL_ATTENTION) {
            Level::Attention
        } else {
            return None;
        };
        let no_block = match quiet {
            Some(quiet) => format!("No new block {}", for_text(quiet)),
            None => "No new block".to_owned(),
        };
        let mut facts = vec![
            format!("height {}", thousands(latest.height)),
            peers_text(latest.peers),
        ];
        if let Some(downloads) = self.downloads_in_flight() {
            facts.push(format!("{downloads} downloads in flight"));
        }
        let facts = facts.join(" · ");
        let mut actions = vec![Action::ShowInLogs("sync".to_owned())];
        if level == Level::Problem {
            actions.push(Action::Restart);
            Some(Verdict::new(
                level,
                9,
                "Sync stalled",
                format!("{no_block} at {facts}"),
                actions,
            ))
        } else {
            Some(Verdict::new(level, 9, no_block, sentence(&facts), actions))
        }
    }

    // Rule 10. zebrad's own stall line counts too, since rule 9 leaves the tip to this rule.
    fn quiet_at_tip(&self) -> Option<Verdict> {
        let latest = self.latest?;
        if !latest.at_tip() || latest.peers == 0 {
            return None;
        }
        let quiet = self.quiet_for()?;
        let stage_stalled = self.stage_since_wake() == Some(SyncStage::Stalled);
        if quiet < STALL_AT_TIP && !stage_stalled {
            return None;
        }
        // The target spacing of the block the node waits for: 25 s from NU7, 75 s before.
        // Heights stay far below u32::MAX; a larger one counts as the newest era's.
        let next = u32::try_from(latest.height.saturating_add(1)).unwrap_or(u32::MAX);
        let spacing = target_spacing(self.input.resources.info.network, next).as_secs();
        let reason = match latest.remaining() {
            0 | 1 => {
                format!("Blocks usually arrive every {spacing} s · the tip estimate has not moved")
            }
            behind => format!(
                "Blocks usually arrive every {spacing} s · the tip estimate is {} blocks ahead",
                thousands(behind)
            ),
        };
        Some(Verdict::new(
            Level::Attention,
            10,
            format!("No new block {}", for_text(quiet)),
            reason,
            vec![Action::ShowInLogs("sync".to_owned())],
        ))
    }

    // Rule 11.
    fn urgent(&self) -> Option<Verdict> {
        if let Some((eos, sentence, action)) = self.eos()
            && eos_within(eos.estimated_time, self.now(), EOS_URGENT)
        {
            return Some(Verdict::new(
                Level::Urgent,
                11,
                self.eos_headline(eos),
                sentence,
                vec![action],
            ));
        }
        if let Some(UpdateState::ReadyToInstall {
            version,
            countdown_secs: Some(secs),
        }) = self.input.update.map(|update| &update.state)
        {
            // The seconds go in the reason: the headline is in the live region, which would
            // otherwise re-announce the countdown every second.
            return Some(Verdict::new(
                Level::Urgent,
                11,
                "Update installs automatically",
                format!(
                    "Zeal {version} installs in {secs} s · Zeal restarts and brings zebrad back"
                ),
                vec![Action::Install, Action::CancelUpdate],
            ));
        }
        None
    }

    // Rule 12.
    fn few_peers(&self) -> Option<Verdict> {
        let latest = self.latest?;
        let since = self
            .input
            .history
            .low_peers_since(FEW_PEERS, self.started_at())?;
        let quiet = self.ago(since);
        if quiet < FEW_PEERS_FOR {
            return None;
        }
        Some(Verdict::new(
            Level::Attention,
            12,
            "Few peers",
            format!("{} {}", peers_text(latest.peers), for_text(quiet)),
            vec![Action::ShowInLogs("peer".to_owned())],
        ))
    }

    // Rule 13.
    fn slow(&self) -> Option<Verdict> {
        (self.stage() == Some(SyncStage::Slow)).then(|| {
            Verdict::new(
                Level::Attention,
                13,
                "Syncing slowly",
                self.sync_line(),
                Vec::new(),
            )
        })
    }

    // Rule 14.
    fn recent_errors(&self) -> Option<Verdict> {
        let problems = self.input.insights.problems(usize::MAX);
        let recent: Vec<_> = problems
            .iter()
            .filter(|problem| {
                problem.level >= ProblemLevel::Error
                    && self.this_run(problem.last)
                    && problem
                        .last
                        .checked_add(RECENT_ERRORS)
                        .is_none_or(|until| until >= self.now())
            })
            .collect();
        let newest = recent.first()?;
        // Lines, not distinct patterns, of this run only: the count the This run rows show
        // as ×N. A pattern's lines of an earlier run are the session's, not this run's.
        let total: u64 = recent
            .iter()
            .map(|problem| u64::from(problem.run_count))
            .sum();
        let headline = match total {
            1 => "1 error in the log".to_owned(),
            n => format!("{n} errors in the log"),
        };
        Some(Verdict::new(
            Level::Attention,
            14,
            headline,
            newest.sample.clone(),
            vec![Action::ShowInLogs(pick_filter(newest))],
        ))
    }

    // Rule 15. Only a crash: the supervisor never retries the other classes, so a run after
    // one of them was started by the user (or by the config editor's rollback), not restarted.
    fn restarted_after_crash(&self) -> Option<Verdict> {
        let exit = self.status().last_exit.as_ref()?;
        if exit.requested || exit.class != ExitClass::Crash || self.started_at()? <= exit.at {
            return None;
        }
        if self.now().duration_since(exit.at).ok()? > RECENT_CRASH {
            return None;
        }
        let mut reason = sentence(&format!(
            "{} {}",
            exit_class_text(exit.class),
            relative(exit.at, self.now())
        ));
        let detail = exit.detail.as_deref();
        if let Some(detail) = detail {
            reason.push_str(" · ");
            reason.push_str(first_line(detail));
        }
        if let Some(context) = self.exit_context(exit) {
            reason.push_str(" · ");
            reason.push_str(&context);
        }
        Some(Verdict::new(
            Level::Attention,
            15,
            "Restarted after a crash",
            reason,
            vec![Action::ShowInLogs(log_filter(detail, "panicked"))],
        ))
    }

    // Rule 16.
    fn eos_warning(&self) -> Option<Verdict> {
        let (eos, sentence, action) = self.eos()?;
        eos_within(eos.estimated_time, self.now(), EOS_WARNING_WINDOW).then(|| {
            Verdict::new(
                Level::Attention,
                16,
                self.eos_headline(eos),
                sentence,
                vec![action],
            )
        })
    }

    // Rules 17 and 18.
    fn running(&self) -> Verdict {
        match self.latest {
            None => {
                let mut parts = vec!["Waiting for zebrad's RPC".to_owned()];
                parts.extend(
                    self.input
                        .rpc_error
                        .map(|problem| rpc_kind_text(problem.kind)),
                );
                parts.push(for_text(self.phase_for()));
                Verdict::new(Level::Neutral, 17, "Running", parts.join(" · "), Vec::new())
            }
            Some(latest) if !latest.at_tip() => {
                Verdict::new(Level::Neutral, 17, "Syncing", self.sync_line(), Vec::new())
            }
            Some(latest) => {
                let mut parts = vec![peers_text(latest.peers)];
                parts.extend(self.last_block_text());
                parts.push(format!("RPC answered {}", relative(latest.at, self.now())));
                Verdict::new(
                    Level::Healthy,
                    18,
                    "At the chain tip",
                    parts.join(" · "),
                    Vec::new(),
                )
            }
        }
    }
}

/// Whether a time belongs to the run started at `started_at`: not before it, give or take
/// [`RUN_SLACK`] for zebrad's own clock stamps. Everything counts without a start time. The
/// verdict's facts and the page's latest sample are filtered with it, so they agree on which
/// run a figure belongs to.
pub fn this_run(started_at: Option<SystemTime>, at: SystemTime) -> bool {
    started_at.is_none_or(|started| at.checked_add(RUN_SLACK).is_none_or(|at| at >= started))
}

/// `last block 48 s ago`: the newest height rise among this run's samples or, while they show
/// none, zebrad's own words in its progress line (`5s`, `1m 2s`, stamped when it said so) aged
/// to `now` and written in the page's units. The hero line and the verdict both read it, so
/// they never disagree.
pub fn last_block_text(
    history: &StatsHistory,
    sync: Option<&SyncSnapshot>,
    started_at: Option<SystemTime>,
    now: SystemTime,
) -> Option<String> {
    if let Some(at) = history
        .last_height_change_at()
        .filter(|at| this_run(started_at, *at))
    {
        return Some(format!("last block {}", relative(at, now)));
    }
    let sync = sync.filter(|sync| this_run(started_at, sync.at))?;
    let said = Duration::from_secs(humantime_secs(sync.since_last_block.as_deref()?)?);
    let since = said + now.duration_since(sync.at).unwrap_or(Duration::ZERO);
    Some(format!("last block {} ago", rough_duration(since)))
}

/// What kind of failure Zeal's calls to a node meet, in a few words to go inside a line:
/// `connection refused`, `cannot read the RPC cookie`.
pub fn rpc_kind_text(kind: RpcProblemKind) -> String {
    match kind {
        RpcProblemKind::Cookie => "cannot read the RPC cookie".to_owned(),
        RpcProblemKind::Refused => "connection refused".to_owned(),
        RpcProblemKind::Timeout => "no answer in time".to_owned(),
        RpcProblemKind::Http => "connection failed".to_owned(),
        RpcProblemKind::Status(401) => "cookie refused (HTTP 401)".to_owned(),
        RpcProblemKind::Status(status) => format!("HTTP status {status}"),
        RpcProblemKind::Empty => "empty answer".to_owned(),
        RpcProblemKind::Rpc(code) => format!("RPC error {code}"),
        RpcProblemKind::Invalid => "unexpected answer".to_owned(),
        RpcProblemKind::TooLarge => "answer too large".to_owned(),
    }
}

/// An RPC problem in one line: its kind, the newest error's text and how many calls failed:
/// `Connection refused · RPC request failed: … · 3 failed calls`.
pub fn rpc_problem_text(problem: &RpcProblem) -> String {
    let mut parts = vec![
        sentence(&rpc_kind_text(problem.kind)),
        problem.message.clone(),
    ];
    if problem.failures > 1 {
        parts.push(format!(
            "{} failed calls",
            thousands(u64::from(problem.failures))
        ));
    }
    parts.join(" · ")
}

/// zebrad's own warning (`getinfo.errors`), said to be its: `zebrad reports: …`. Never an
/// error of Zeal's calls, which [`rpc_problem_text`] gives.
pub fn warning_text(warning: &str) -> String {
    format!("zebrad reports: {warning}")
}

/// `for 12 min`.
fn for_text(duration: Duration) -> String {
    format!("for {}", rough_duration(duration))
}

/// `12 peers`, `1 peer`.
fn peers_text(peers: u32) -> String {
    match peers {
        1 => "1 peer".to_owned(),
        n => format!("{n} peers"),
    }
}

/// `3 crashes`, `1 crash`.
fn crashes_text(crashes: u32) -> String {
    match crashes {
        1 => "1 crash".to_owned(),
        n => format!("{n} crashes"),
    }
}

/// `pid 4242, /opt/zebrad, from an earlier launcher run`.
fn stale_text(stale: &StaleProcessInfo) -> String {
    format!(
        "pid {}, {}, from an earlier Zeal run",
        stale.pid, stale.binary
    )
}

/// The first line of an exit detail, trimmed.
fn first_line(detail: &str) -> &str {
    detail.lines().next().unwrap_or("").trim()
}

/// A Logs page filter from an exit detail: its first line cut to [`FILTER_CHARS`], or
/// `fallback` without one.
fn log_filter(detail: Option<&str>, fallback: &str) -> String {
    let line = detail.map(first_line).unwrap_or("");
    if line.is_empty() {
        return fallback.to_owned();
    }
    line.chars()
        .take(FILTER_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// `text` as a sentence: its first letter upper case, unless it starts with a name written
/// in lower case (`zebrad`).
fn sentence(text: &str) -> String {
    if text.starts_with("zebrad") {
        return text.to_owned();
    }
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The seconds in a `humantime` duration as zebrad logs it: `5s`, `7m 2s`, `1h 2m`,
/// `2days 3h`. Parts under a second count as nothing; an unknown unit is no duration.
pub fn humantime_secs(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut any = false;
    for part in text.split_whitespace() {
        let digits = part.find(|c: char| !c.is_ascii_digit())?;
        let (number, unit) = part.split_at(digits);
        let number: u64 = number.parse().ok()?;
        let seconds = match unit {
            "s" | "sec" | "secs" => 1,
            "m" | "min" | "mins" => 60,
            "h" | "hr" | "hours" | "hour" => 3600,
            "d" | "day" | "days" => 86_400,
            "month" | "months" => 30 * 86_400,
            "y" | "year" | "years" => 365 * 86_400,
            "ms" | "us" | "µs" | "ns" => 0,
            _ => return None,
        };
        total = total.saturating_add(number.saturating_mul(seconds));
        any = true;
    }
    any.then_some(total)
}

/// The plain-text report "Copy summary" puts on the clipboard: the verdict, versions, phase,
/// sync, peers, mempool, disk, ports, end of support, the newest problems and the run's events,
/// with absolute local times.
pub fn summary_text(input: &HealthInput<'_>, verdict: &Verdict) -> String {
    let facts = Facts::new(input);
    let now = input.now;
    let status = input.status;
    let mut lines = vec![format!("Zeal · {}", local_datetime_short(now))];

    lines.push(format!("Verdict: {}", verdict.title()));
    if !verdict.reason.is_empty() {
        lines.push(format!("  {}", verdict.reason));
    }

    let run = input.insights.current_run();
    let mut versions = Vec::new();
    if let Some(update) = input.update {
        versions.push(format!("Zeal {}", update.current_version));
    }
    let zebrad = input
        .stats
        .map(|stats| stats.zebrad_version.clone())
        .or_else(|| run.and_then(|run| run.version.clone()));
    if let Some(zebrad) = zebrad {
        versions.push(format!("zebrad {zebrad}"));
    }
    let network = input
        .stats
        .map(|stats| stats.chain.clone())
        .or_else(|| run.and_then(|run| run.network.clone()));
    if let Some(network) = network {
        versions.push(format!("chain {network}"));
    }
    if !versions.is_empty() {
        lines.push(format!("Versions: {}", versions.join(" · ")));
    }

    let mut phase = match &status.phase {
        Phase::Stopped => "Stopped".to_owned(),
        Phase::Starting => "Starting".to_owned(),
        Phase::Running => "Running".to_owned(),
        Phase::Stopping => "Stopping".to_owned(),
        Phase::Backoff { until, crashes } => format!(
            "Restarting {} ({})",
            match until.duration_since(now) {
                Ok(left) if !left.is_zero() => format!("in {}", rough_duration(left)),
                _ => "now".to_owned(),
            },
            crashes_text(*crashes)
        ),
        Phase::Failed { class } => format!("Failed: {}", exit_class_text(*class)),
    };
    if let Some(started) = status.started_at {
        phase.push_str(&format!(" since {}", local_datetime_short(started)));
    }
    if let Some(pid) = status.pid {
        phase.push_str(&format!(" (pid {pid})"));
    }
    if let Some(stale) = &status.stale {
        phase.push_str(&format!(
            " · an earlier zebrad is still running: {}",
            stale_text(stale)
        ));
    }
    lines.push(format!("Phase: {phase}"));
    if let Some(exit) = &status.last_exit {
        let mut text = format!(
            "{}{}, {}",
            exit_class_text(exit.class),
            exit_code_note(exit),
            local_datetime_short(exit.at)
        );
        if let Some(detail) = &exit.detail {
            text.push_str(" · ");
            text.push_str(first_line(detail));
        }
        lines.push(format!("Last exit: {text}"));
    }

    match facts.latest.or_else(|| input.history.sample_for(None)) {
        None => lines.push("Sync: no answer from zebrad's RPC yet".to_owned()),
        Some(sample) => {
            let mut parts = if sample.at_tip() {
                vec![format!(
                    "at the chain tip · height {}",
                    thousands(sample.height)
                )]
            } else {
                vec![
                    format!(
                        "{} of {}",
                        thousands(sample.height),
                        thousands(sample.estimated_height)
                    ),
                    facts.sync_line(),
                ]
            };
            if let Some(at) = facts.last_block_at() {
                parts.push(format!("last block {}", local_datetime_short(at)));
            }
            // The page's rule: the checkpoint verifier is at work while its height is near
            // the verified height; further behind, full validation has taken over.
            let checkpoint = facts.metric_count_read(names::CHECKPOINT_HEIGHT).and_then(
                |(checkpoint, read_at)| {
                    checkpoint_at_work(checkpoint, read_at, input.history, sample.height)
                },
            );
            match checkpoint {
                Some(checkpoint) => {
                    parts.push(format!("checkpoints verified to {}", thousands(checkpoint)));
                }
                None => {
                    if let Some(since) = input.insights.checkpoints().final_reached {
                        parts.push(format!(
                            "full validation since {}",
                            local_datetime_short(since)
                        ));
                    }
                }
            }
            parts.push(format!("RPC answered {}", local_datetime_short(sample.at)));
            lines.push(format!("Sync: {}", parts.join(" · ")));

            let mut peers = vec![peers_text(sample.peers)];
            if let Some((inbound, outbound)) = input.history.peer_split_at(sample.at) {
                peers.push(format!("{outbound} outbound · {inbound} inbound"));
            }
            if let Some(ready) = facts.ready_peers() {
                peers.push(format!("{ready} ready"));
            }
            lines.push(format!("Peers: {}", peers.join(" · ")));

            let mut mempool = vec![format!(
                "{} transactions",
                thousands(sample.mempool_transactions)
            )];
            if let Some(size) = facts.metric_count(names::MEMPOOL_BYTES) {
                mempool.push(bytes(size));
            }
            lines.push(format!("Mempool: {}", mempool.join(" · ")));
        }
    }
    if let Some(disk) = facts.metric_count(names::DISK_BYTES) {
        lines.push(format!("Chain size: {}", bytes(disk)));
    }
    lines.extend(input.resources.summary_lines(now, status.pid));

    let mut ports = Vec::new();
    if let Some(addr) = status.rpc_addr {
        ports.push(format!("RPC {addr}"));
    }
    if let Some(addr) = status.metrics_addr {
        ports.push(format!("metrics {addr}"));
    }
    if !ports.is_empty() {
        lines.push(format!("Ports: {}", ports.join(" · ")));
    }
    if let Some((eos, ..)) = facts.eos() {
        lines.push(format!(
            "End of support: block {}, about {} ({})",
            thousands(eos.block_height),
            local_date_short(eos.estimated_time),
            relative(eos.estimated_time, now)
        ));
    }
    if let Some(problem) = input.rpc_error {
        lines.push(format!(
            "Last RPC error: {} · since {}",
            rpc_problem_text(problem),
            local_datetime_short(problem.since)
        ));
    }
    if let Some(warning) = input.stats.and_then(|stats| stats.warning.as_deref()) {
        lines.push(warning_text(warning));
    }

    // The newest problems in the Recent problems card's order: errors ahead of warnings
    // within a minute, so the pasted list reads as the card does.
    let mut problems = input.insights.problems(SUMMARY_PROBLEMS);
    order_problems(&mut problems);
    if problems.is_empty() {
        lines.push("Recent problems: none in this session".to_owned());
    } else {
        lines.push("Recent problems:".to_owned());
        for problem in &problems {
            let mut text = format!(
                "  {} {}",
                local_datetime_short(problem.last),
                problem.level.label()
            );
            if let Some(target) = &problem.target {
                text.push_str(&format!(" {target}"));
            }
            text.push_str(&format!(" · {}", problem.sample));
            if problem.count > 1 {
                text.push_str(&format!(" ×{}", problem.count));
            }
            lines.push(text);
        }
    }

    let events = input.insights.events(SUMMARY_EVENTS, input.status.kind);
    if !events.is_empty() {
        lines.push("This run:".to_owned());
        for event in &events {
            lines.push(format!(
                "  {} {}",
                local_datetime_short(event.at),
                event.text
            ));
        }
    } else if let Some(run) = run {
        lines.push("This run:".to_owned());
        for (milestone, at) in run.milestones.iter().rev().take(SUMMARY_EVENTS) {
            lines.push(format!(
                "  {} {}",
                local_datetime_short(*at),
                milestone.label()
            ));
        }
    }

    let mut text = named(&lines.join("\n"), status.kind);
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use launcher_types::{
        EosInfo, ExitInfo, LogLevel, LogLine, LogStream, MachineResources, MetricFamily,
        MetricKind, MetricSample, NodeInfo, NodeResources, Platform, ProcessUsage, UpdateMode,
        ZebradChannel,
    };

    use super::*;
    use crate::{
        components::status_strip::strip_error,
        machine_history::MachineHistory,
        node_state::NodeState,
        resource_history::{RATE_WINDOW, ResourceHistory},
    };
    use launcher_types::{MemoryPressure, NodeId, NodeTick, RpcProblemKind};
    use leptos::prelude::{GetUntracked, Owner};

    /// 2026-10-23 19:00:00 UTC: the run started.
    const START: u64 = 1_792_782_000;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// M8: the website opens no folder and installs nothing for anyone, and a viewer gets no
    /// action that writes; the desktop and the mock keep every action.
    #[test]
    fn the_website_shows_an_admin_no_desktop_action_and_a_viewer_no_write() {
        let every = [
            Action::Start,
            Action::StartKillingStale,
            Action::StartNow,
            Action::Restart,
            Action::ShowInLogs(String::new()),
            Action::OpenConfigure,
            Action::OpenNodeSettings,
            Action::ResetConfig,
            Action::CheckForUpdates,
            Action::Install,
            Action::CancelUpdate,
            Action::OpenLogsFolder,
            Action::OpenReleases,
            Action::OpenDataFolder,
        ];
        let shown = |backend, admin| -> Vec<&'static str> {
            let can_write = crate::backend::writes(backend, admin);
            every
                .iter()
                .filter(|action| action.shown(backend, can_write))
                .map(Action::label)
                .collect()
        };
        for backend in [Backend::Tauri, Backend::Mock] {
            assert_eq!(shown(backend, false).len(), every.len(), "{backend:?}");
        }
        let reads = [
            "Show in logs",
            "Edit the configuration",
            "Open Settings",
            "Open the releases page",
        ];
        let writes = [
            "Start",
            "Stop it and start",
            "Start now",
            "Restart",
            "Reset the configuration",
        ];
        let mut admin = shown(Backend::Web, true);
        admin.sort_unstable();
        let mut expected = [&reads[..], &writes[..]].concat();
        expected.sort_unstable();
        assert_eq!(admin, expected);
        assert_eq!(shown(Backend::Web, false), reads);
    }

    /// `secs` after the start.
    fn t(secs: u64) -> SystemTime {
        at(START + secs)
    }

    fn running() -> Status {
        Status {
            phase: Phase::Running,
            pid: Some(4242),
            started_at: Some(t(0)),
            run: 1,
            rpc_addr: "127.0.0.1:8232".parse().ok(),
            metrics_addr: "127.0.0.1:9999".parse().ok(),
            ..Status::default()
        }
    }

    fn stats(secs: u64, height: u64, peers: u32) -> NodeStats {
        NodeStats {
            best: None,
            height,
            estimated_height: 3_120_000,
            verification_progress: height as f64 / 3_120_000.0,
            peers,
            mempool_transactions: 24,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: t(secs),
        }
    }

    /// Samples every 5 s from `from` to `to` seconds after the start, heights rising by
    /// `step` per sample from `height`, with `peers`.
    fn history(from: u64, to: u64, height: u64, step: u64, peers: u32) -> StatsHistory {
        let mut history = StatsHistory::default();
        let mut secs = from;
        let mut index = 0;
        while secs <= to {
            history.push(&stats(secs, height + index * step, peers));
            secs += 5;
            index += 1;
        }
        history
    }

    fn stamp(secs: u64) -> String {
        let (y, mo, d, h, mi) = {
            // 2026-10-23 19:00:00 UTC plus `secs`, written by hand for the log lines.
            let total = 19 * 3600 + secs;
            (
                2026,
                10,
                23 + total / 86_400,
                total % 86_400 / 3600,
                total % 3600 / 60,
            )
        };
        format!("{y}-{mo:02}-{d:02}T{h:02}:{mi:02}:{:02}Z", secs % 60)
    }

    fn line(seq: u64, secs: u64, level: LogLevel, target: &str, message: &str) -> LogLine {
        LogLine {
            seq,
            stream: LogStream::Stdout,
            timestamp: Some(stamp(secs)),
            level: Some(level),
            spans: None,
            target: Some(target.into()),
            message: message.into(),
            dropped: None,
            event: None,
        }
    }

    fn tracing_started(seq: u64, secs: u64) -> LogLine {
        line(
            seq,
            secs,
            LogLevel::Info,
            "zebrad::components::tracing::component",
            "started tracing component filter=\"info\"",
        )
    }

    fn progress(seq: u64, secs: u64, message: &str) -> LogLine {
        line(
            seq,
            secs,
            LogLevel::Info,
            "zebrad::components::sync::progress",
            message,
        )
    }

    fn insights(lines: &[LogLine]) -> Insights {
        let mut insights = Insights::default();
        insights.ingest(lines, t(0));
        insights
    }

    fn metrics(secs: u64, pairs: &[(&str, f64)]) -> MetricsSnapshot {
        MetricsSnapshot {
            at: t(secs),
            families: pairs
                .iter()
                .map(|(name, value)| MetricFamily {
                    name: (*name).into(),
                    kind: MetricKind::Gauge,
                    help: None,
                    samples: vec![MetricSample {
                        name: (*name).into(),
                        labels: Vec::new(),
                        value: *value,
                    }],
                })
                .collect(),
            peers: None,
            turned_away: None,
            handshake: None,
        }
    }

    fn update(state: UpdateState) -> UpdateInfo {
        UpdateInfo {
            state,
            mode: UpdateMode::Notify,
            current_version: "0.2.0".into(),
            last_successful_check: None,
            stale_check_warning: false,
            can_install: true,
            releases_url: "https://example.test/releases".into(),
            health_failure: None,
        }
    }

    /// The inputs of one scenario, owned, so a test can tweak them and borrow them as a
    /// [`HealthInput`].
    struct Scene {
        status: Status,
        stats: Option<NodeStats>,
        rpc_error: Option<RpcProblem>,
        history: StatsHistory,
        metrics: Option<MetricsSnapshot>,
        metrics_history: MetricsHistory,
        insights: Insights,
        update: Option<UpdateInfo>,
        info: NodeInfo,
        carries_memory: bool,
        resources: Option<NodeResources>,
        resource_history: ResourceHistory,
        machine: Option<MachineResources>,
        machine_history: MachineHistory,
        now: SystemTime,
        phase_since: SystemTime,
        woke_at: Option<SystemTime>,
    }

    impl Scene {
        /// A node that started at `t(0)`, polled since, syncing at 90 blocks a minute with
        /// 12 peers, looked at `now` seconds after the start.
        fn syncing(now: u64) -> Self {
            let history = history(5, now, 2_950_000, 8, 12);
            let stats = history.latest().map(|s| stats(now, s.height, s.peers));
            Scene {
                status: running(),
                stats,
                rpc_error: None,
                history,
                metrics: Some(metrics(now, &[(names::DOWNLOADS_IN_FLIGHT, 40.0)])),
                metrics_history: MetricsHistory::default(),
                insights: insights(&[tracing_started(0, 1)]),
                update: Some(update(UpdateState::Idle)),
                info: crate::node_state::placeholder(),
                carries_memory: true,
                resources: None,
                resource_history: ResourceHistory::default(),
                machine: None,
                machine_history: resources::machine_history(),
                now: t(now),
                phase_since: t(0),
                woke_at: None,
            }
        }

        /// A node at the tip for `now` seconds, a block every 75 s: Mainnet before NU7.
        fn at_tip(now: u64) -> Self {
            let mut scene = Scene::syncing(now);
            let mut history = StatsHistory::default();
            let mut secs = 5;
            while secs <= now {
                let blocks = secs / 75;
                history.push(&NodeStats {
                    estimated_height: 3_120_000 + blocks,
                    verification_progress: 1.0,
                    ..stats(secs, 3_120_000 + blocks, 12)
                });
                secs += 5;
            }
            scene.stats = history.latest().map(|s| NodeStats {
                estimated_height: s.estimated_height,
                verification_progress: 1.0,
                ..stats(now, s.height, s.peers)
            });
            scene.history = history;
            scene
        }

        fn input(&self) -> HealthInput<'_> {
            HealthInput {
                status: &self.status,
                stats: self.stats.as_ref(),
                rpc_error: self.rpc_error.as_ref(),
                history: &self.history,
                metrics: self.metrics.as_ref(),
                metrics_history: &self.metrics_history,
                insights: &self.insights,
                update: self.update.as_ref(),
                resources: ResourceInput {
                    info: &self.info,
                    carries_memory: self.carries_memory,
                    node: self.resources.as_ref(),
                    history: &self.resource_history,
                    machine: self.machine.as_ref(),
                    machine_history: &self.machine_history,
                },
                now: self.now,
                phase_since: self.phase_since,
                woke_at: self.woke_at,
            }
        }

        fn verdict(&self) -> Verdict {
            health_verdict(&self.input())
        }

        fn summary(&self) -> String {
            let input = self.input();
            summary_text(&input, &health_verdict(&input))
        }

        /// Every sample's peers set to `peers` from `from` seconds on.
        fn peers_from(&mut self, from: u64, peers: u32) {
            let samples: Vec<Sample> = self.history.window(None, self.now).to_vec();
            let mut history = StatsHistory::default();
            for sample in samples {
                let secs = sample.at.duration_since(t(0)).unwrap().as_secs();
                let peers = if secs >= from { peers } else { sample.peers };
                history.push(&stats(secs, sample.height, peers));
            }
            self.history = history;
            if let Some(stats) = &mut self.stats {
                stats.peers = peers;
            }
        }

        /// The height frozen from `from` seconds on.
        fn frozen_from(&mut self, from: u64) {
            let samples: Vec<Sample> = self.history.window(None, self.now).to_vec();
            let mut history = StatsHistory::default();
            let mut frozen = None;
            for sample in samples {
                let secs = sample.at.duration_since(t(0)).unwrap().as_secs();
                let height = if secs >= from {
                    *frozen.get_or_insert(sample.height)
                } else {
                    sample.height
                };
                history.push(&stats(secs, height, sample.peers));
            }
            self.history = history;
            if let (Some(stats), Some(frozen)) = (&mut self.stats, frozen) {
                stats.height = frozen;
                stats.verification_progress = frozen as f64 / 3_120_000.0;
            }
        }
    }

    const GIB: u64 = 1 << 30;

    /// zebrad's tree `secs` after the start: 5.6 cores, 6.1 GiB (peak 6.4), 35 MB/s read and
    /// 95 MB/s written since the spawn.
    fn node_sample(secs: u64) -> NodeResources {
        NodeResources {
            run: 1,
            at: t(secs),
            spawned_at: t(0),
            run_secs: secs as f64,
            platform: Platform::Linux,
            cpu_secs: 5.6 * secs as f64,
            cpu_cores: Some(5.6),
            memory_bytes: 6_549_000_000,
            peak_memory_bytes: 6_871_947_673,
            committed_bytes: None,
            read_bytes: Some(35_000_000 * secs),
            written_bytes: Some(95_000_000 * secs),
            processes: 1,
            threads: Some(68),
            descriptors: Some(412),
            fd_limit: None,
            members: vec![ProcessUsage {
                pid: 4242,
                parent: None,
                name: "zebrad".into(),
                started_at: t(0),
                cpu_secs: 5.6 * secs as f64,
                memory_bytes: Some(6_549_000_000),
                read_bytes: None,
                written_bytes: None,
                threads: Some(68),
            }],
        }
    }

    /// The computer `secs` after the start: 8 CPUs, 6.5 of them busy, 16 GiB with `available`
    /// bytes available, 0.3 of 2 GiB swap.
    fn computer(secs: u64, available: u64) -> MachineResources {
        MachineResources {
            at: t(secs),
            logical_cpus: 8,
            cpu_busy_cores: Some(6.5),
            memory_total_bytes: 16 * GIB,
            memory_available_bytes: Some(available),
            swap_total_bytes: Some(2 * GIB),
            swap_used_bytes: Some(322_122_547),
            commit_bytes: None,
            commit_limit_bytes: None,
            pressure: None,
            volumes: Vec::new(),
        }
    }

    /// The volume that holds this node's data, read `measured` seconds after the start, with
    /// `free` bytes of 1 TB free.
    fn volume(measured: u64, free: u64) -> launcher_types::VolumeUsage {
        launcher_types::VolumeUsage {
            label: "/mnt/zcash".into(),
            total_bytes: 1_000_000_000_000,
            free_bytes: free,
            nodes: vec![NodeId::new("zebrad-mainnet").unwrap()],
            measured_at: t(measured),
        }
    }

    impl Scene {
        /// The computer every 5 s from `from` to `to` seconds after the start, as `edit` makes
        /// each sample from [`computer`] with 4.7 GiB available.
        fn machine_with(&mut self, from: u64, to: u64, edit: impl Fn(u64, &mut MachineResources)) {
            for secs in (from..=to).step_by(5) {
                let mut machine = computer(secs, 5_046_586_573);
                edit(secs, &mut machine);
                self.machine_history.push(&machine);
                self.machine = Some(machine);
            }
        }

        /// The syncing node polled on to `to` seconds after the start, looked at then.
        fn until(&mut self, to: u64) {
            let last = self.history.latest().expect("a syncing scene");
            let from = last.at.duration_since(t(0)).unwrap().as_secs() + 5;
            let mut height = last.height;
            for secs in (from..=to).step_by(5) {
                height += 8;
                self.history.push(&stats(secs, height, 12));
            }
            self.stats = Some(stats(to, height, 12));
            self.now = t(to);
        }

        /// Its volume read every 30 s from `from` to `to`, with `free(secs)` bytes free.
        fn disk(&mut self, from: u64, to: u64, free: impl Fn(u64) -> u64) {
            self.machine_with(from, to, |secs, machine| {
                let measured = secs / 30 * 30;
                machine.volumes = vec![volume(measured, free(measured))];
            });
        }

        /// zebrad's samples and the computer's every 5 s from `from` to `to` seconds after the
        /// start, the computer with `available` bytes available.
        fn sampled(&mut self, from: u64, to: u64, available: u64) {
            for secs in (from..=to).step_by(5) {
                let sample = node_sample(secs);
                self.resource_history.push(&sample);
                self.resources = Some(sample);
                let machine = computer(secs, available);
                self.machine_history.push(&machine);
                self.machine = Some(machine);
            }
        }
    }

    fn exit(class: ExitClass, code: Option<i32>, secs: u64, requested: bool) -> ExitInfo {
        ExitInfo {
            code,
            class,
            detail: Some(
                "thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:\nboom".into(),
            ),
            at: t(secs),
            requested,
            spawned: true,
        }
    }

    #[test]
    fn rule_0_connecting() {
        let verdict = Verdict::connecting();
        assert_eq!(verdict.rule, 0);
        assert_eq!(verdict.level, Level::Neutral);
        assert_eq!(verdict.title(), "Connecting to Zeal…");
        assert!(verdict.actions.is_empty());
    }

    #[test]
    fn rule_1_update_health_failure_beats_everything() {
        let mut scene = Scene::syncing(600);
        scene.status.phase = Phase::Failed {
            class: ExitClass::Crash,
        };
        scene.update = Some(UpdateInfo {
            health_failure: Some(UpdateHealthFailure {
                expected_version: "0.3.0".into(),
                running_version: "0.2.0".into(),
                message: "Zeal 0.3.0 did not start".into(),
                recovery: vec![
                    RecoveryAction::OpenLogs,
                    RecoveryAction::ResetConfig,
                    RecoveryAction::OpenReleasesPage,
                ],
                releases_url: "https://example.test/releases".into(),
                // The launcher's own failure: every node's verdict.
                node: None,
            }),
            ..update(UpdateState::Idle)
        });
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (1, Level::Problem));
        assert_eq!(verdict.headline, "Zeal update failed");
        assert_eq!(verdict.reason, "Zeal 0.3.0 did not start");
        assert_eq!(
            verdict.actions,
            vec![
                Action::OpenLogsFolder,
                Action::ResetConfig,
                Action::OpenReleases
            ]
        );
        assert_eq!(verdict.title(), "Problem · Zeal update failed");
    }

    /// An update info whose post-update gate failed for the node with `id`.
    fn gate_failed_for(id: &str) -> UpdateInfo {
        UpdateInfo {
            health_failure: Some(UpdateHealthFailure {
                expected_version: "0.3.0".into(),
                running_version: "0.3.0".into(),
                message: format!(
                    "{id}: zebrad did not reach Running with RPC within 5 minutes after the update."
                ),
                recovery: vec![
                    RecoveryAction::OpenLogs,
                    RecoveryAction::ResetConfig,
                    RecoveryAction::OpenReleasesPage,
                ],
                releases_url: "https://example.test/releases".into(),
                node: Some(NodeId::new(id).unwrap()),
            }),
            ..update(UpdateState::Idle)
        }
    }

    #[test]
    fn rule_1_one_nodes_update_failure_is_not_another_nodes_verdict() {
        let healthy = Scene::syncing(600).verdict();
        assert_ne!(healthy.rule, 1);
        // The Testnet node did not come back; this Mainnet node runs as it should.
        let mut scene = Scene::syncing(600);
        scene.update = Some(gate_failed_for("zebrad-testnet"));
        assert_eq!(scene.verdict(), healthy);
        // Its own problems still show, with their own actions.
        scene.status.phase = Phase::Failed {
            class: ExitClass::ConfigError,
        };
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 2, "{verdict:?}");
    }

    #[test]
    fn rule_1_a_nodes_update_failure_ends_once_it_runs_its_version() {
        let mut scene = Scene::syncing(600);
        let id = scene.info.id.to_string();
        scene.update = Some(gate_failed_for(&id));
        // Not back yet: stopped, failed, or running another zebrad than its channel's.
        for phase in [
            Phase::Stopped,
            Phase::Failed {
                class: ExitClass::ConfigError,
            },
        ] {
            let mut scene = Scene::syncing(600);
            scene.update = Some(gate_failed_for(&id));
            scene.status.phase = phase;
            assert_eq!(scene.verdict().rule, 1);
        }
        let mut wrong = Scene::syncing(600);
        wrong.update = Some(gate_failed_for(&id));
        if let Some(stats) = wrong.stats.as_mut() {
            stats.zebrad_version = "6.0.0".into();
        }
        assert_eq!(wrong.verdict().rule, 1);
        // Running with RPC and its channel's zebrad, as the gate checks: its own verdict.
        if let Some(stats) = scene.stats.as_mut() {
            stats.zebrad_version = ZebradChannel::Stable.version().into();
        }
        let healthy = Scene::syncing(600).verdict();
        assert_eq!(scene.verdict(), healthy);
    }

    #[test]
    fn rule_2_failed_by_class() {
        let mut scene = Scene::syncing(600);
        let cases = [
            (
                ExitClass::ConfigError,
                "zebrad rejected its configuration",
                vec![Action::OpenConfigure, Action::ResetConfig],
            ),
            (
                ExitClass::EosHalt,
                "This zebrad release is past its end of support",
                vec![],
            ),
            (
                ExitClass::DbLocked,
                "Another zebrad is using the state database",
                vec![Action::Start],
            ),
            (
                ExitClass::PortInUse,
                "A port zebrad needs is already in use",
                // M4 review: the config editor shows the ports read-only; Ports changes them.
                vec![
                    Action::OpenNodeSettings,
                    Action::ShowInLogs(
                        "thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:".into(),
                    ),
                ],
            ),
            (
                ExitClass::Crash,
                "zebrad crashed",
                vec![
                    Action::Start,
                    Action::ShowInLogs(
                        "thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:".into(),
                    ),
                ],
            ),
        ];
        for (class, headline, actions) in cases {
            scene.status.phase = Phase::Failed { class };
            scene.status.last_exit = Some(exit(class, Some(101), 300, false));
            let verdict = scene.verdict();
            assert_eq!(
                (verdict.rule, verdict.level),
                (2, Level::Problem),
                "{class:?}"
            );
            assert_eq!(verdict.headline, headline);
            assert_eq!(
                verdict.reason,
                "thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27: · exited 5 min ago (code 101)"
            );
            assert_eq!(verdict.actions, actions, "{class:?}");
        }
        // M4 review: a Zakura node's verdicts named zebrad.
        scene.status.kind = launcher_types::NodeKind::Zakura;
        let verdict = scene.verdict();
        assert_eq!(verdict.headline, "zakurad crashed");
        scene.status.kind = launcher_types::NodeKind::Zebrad;
        // A spawn failure has no detail: the fallback filter.
        scene.status.phase = Phase::Failed {
            class: ExitClass::SpawnFailed,
        };
        scene.status.last_exit = Some(ExitInfo {
            detail: None,
            code: None,
            spawned: false,
            ..exit(ExitClass::SpawnFailed, None, 590, false)
        });
        let verdict = scene.verdict();
        assert_eq!(verdict.headline, "zebrad could not be started");
        assert_eq!(verdict.reason, "tried 10 s ago");
        assert_eq!(
            verdict.actions,
            vec![Action::Start, Action::ShowInLogs("zebrad".into())]
        );
        // A locked database with the stale process known: name it and offer to stop it.
        scene.status.phase = Phase::Failed {
            class: ExitClass::DbLocked,
        };
        scene.status.last_exit = Some(exit(ExitClass::DbLocked, Some(1), 300, false));
        scene.status.stale = Some(StaleProcessInfo {
            pid: 999,
            binary: "/opt/zebrad".into(),
        });
        let verdict = scene.verdict();
        assert_eq!(
            verdict.reason,
            "pid 999, /opt/zebrad, from an earlier Zeal run · exited 5 min ago (code 1)"
        );
        assert_eq!(verdict.actions, vec![Action::StartKillingStale]);
        // No exit info at all: how long the phase has lasted.
        scene.status.last_exit = None;
        scene.status.stale = None;
        scene.phase_since = t(540);
        assert_eq!(scene.verdict().reason, "for 1 min");
        assert_eq!(scene.verdict().actions, vec![Action::Start]);
    }

    #[test]
    fn rule_3_backoff_and_crash_loop() {
        let mut scene = Scene::syncing(600);
        scene.status.last_exit = Some(exit(ExitClass::Crash, Some(101), 590, false));
        scene.status.phase = Phase::Backoff {
            until: t(625),
            crashes: 1,
        };
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (3, Level::Attention));
        assert_eq!(verdict.headline, "zebrad crashed");
        assert_eq!(
            verdict.reason,
            "restarting in 25 s · thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:",
            "the first crash is no streak"
        );
        assert_eq!(
            verdict.actions,
            vec![
                Action::StartNow,
                Action::ShowInLogs(
                    "thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:".into()
                )
            ]
        );
        scene.status.phase = Phase::Backoff {
            until: t(590),
            crashes: CRASH_LOOP,
        };
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (3, Level::Problem));
        assert_eq!(verdict.headline, "Crash loop");
        assert!(
            verdict
                .reason
                .starts_with("3 crashes in a row · restarting now · ")
        );
    }

    #[test]
    fn rule_4_stopping() {
        let mut scene = Scene::syncing(600);
        scene.status.phase = Phase::Stopping;
        scene.phase_since = t(595);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (4, Level::Neutral));
        assert_eq!(verdict.title(), "Stopping");
        assert_eq!(verdict.reason, "Stop requested 5 s ago");
        assert!(verdict.actions.is_empty());
        scene.status.stop_is_graceful = false;
        assert_eq!(
            scene.verdict().reason,
            "Stop requested 5 s ago · a hard stop: zebrad gets no shutdown"
        );
    }

    #[test]
    fn rule_5_stopped_and_stale() {
        let mut scene = Scene::syncing(600);
        scene.status = Status::default();
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (5, Level::Neutral));
        assert_eq!(verdict.headline, "Stopped");
        assert_eq!(verdict.reason, "Not started yet");
        assert_eq!(verdict.actions, vec![Action::Start]);
        scene.status.last_exit = Some(ExitInfo {
            detail: None,
            ..exit(ExitClass::Clean, Some(0), 0, true)
        });
        assert_eq!(
            scene.verdict().reason,
            "Stopped cleanly (code 0), 10 min ago"
        );
        scene.status.stale = Some(StaleProcessInfo {
            pid: 999,
            binary: "/opt/zebrad".into(),
        });
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (5, Level::Attention));
        assert_eq!(verdict.headline, "An earlier zebrad is still running");
        assert_eq!(
            verdict.reason,
            "pid 999, /opt/zebrad, from an earlier Zeal run"
        );
        assert_eq!(verdict.actions, vec![Action::StartKillingStale]);
    }

    /// Sweep 2 T14: while a start downloaded its release, its phase still stopped, the verdict
    /// read "Stopped · Not started yet" with Start under a strip that offered Stop alone, and
    /// a node that had failed before stayed red. The start is under way: rule 6, nothing to
    /// press.
    #[test]
    fn rule_6_a_start_that_downloads_its_release() {
        let mut scene = Scene::syncing(600);
        scene.status = Status {
            downloading: Some("v1.9.1".into()),
            kind: launcher_types::NodeKind::Zakura,
            ..Status::default()
        };
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (6, Level::Neutral));
        assert_eq!(verdict.title(), "Starting");
        assert_eq!(
            verdict.reason,
            "Downloading and verifying v1.9.1 before zakurad starts"
        );
        assert!(verdict.actions.is_empty());
        scene.status.phase = Phase::Failed {
            class: ExitClass::Crash,
        };
        assert_eq!(scene.verdict(), verdict);
        // A restart downloads before it stops the node: the running node keeps its verdict.
        let mut running = Scene::syncing(600);
        let before = running.verdict();
        running.status.downloading = Some("v1.9.1".into());
        assert_eq!(running.verdict(), before);
    }

    #[test]
    fn rule_6_starting_and_slow_start() {
        let mut scene = Scene::syncing(20);
        scene.status.phase = Phase::Starting;
        scene.status.rpc_addr = None;
        scene.stats = None;
        scene.history = StatsHistory::default();
        scene.insights = insights(&[
            tracing_started(0, 1),
            line(
                1,
                3,
                LogLevel::Info,
                "zebra_state::service::finalized_state::disk_db",
                "Opened Zebra state cache at /data",
            ),
        ]);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (6, Level::Neutral));
        assert_eq!(verdict.title(), "Starting");
        assert_eq!(verdict.reason, "State database opened · for 20 s");
        assert!(verdict.actions.is_empty());
        // Five minutes without an answer from its RPC is slow.
        scene.now = t(5 * 60);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (6, Level::Attention));
        assert_eq!(verdict.headline, "Slow start");
        assert_eq!(verdict.reason, "State database opened · for 5 min");
        assert_eq!(verdict.actions, vec![Action::ShowInLogs(String::new())]);
        // Four minutes is not slow; a run from before this start lends no milestone.
        scene.insights = insights(&[tracing_started(0, 0)]);
        scene.status.started_at = Some(t(10));
        let verdict = scene.verdict();
        assert_eq!(verdict.level, Level::Neutral);
        assert_eq!(
            verdict.reason,
            "Waiting for zebrad's first line · for 4 min"
        );
    }

    #[test]
    fn rule_7_rpc_not_answering() {
        // Within the first minute nothing is wrong yet.
        let mut scene = Scene::syncing(30);
        scene.stats = None;
        scene.history = StatsHistory::default();
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (17, Level::Neutral));
        assert_eq!(verdict.title(), "Running");
        assert_eq!(verdict.reason, "Waiting for zebrad's RPC · for 30 s");
        // After it, attention; after five minutes, a problem with a restart.
        scene.now = t(90);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (7, Level::Attention));
        assert_eq!(verdict.headline, "RPC not answering");
        assert_eq!(
            verdict.reason,
            "No answer for 1 min · zebrad is still running (pid 4242)"
        );
        assert!(verdict.actions.is_empty());
        scene.now = t(5 * 60);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (7, Level::Problem));
        assert_eq!(verdict.actions, vec![Action::Restart]);
        // A sample from the previous run does not count for this one, Running from `t(610)`.
        let mut scene = Scene::syncing(600);
        scene.status.started_at = Some(t(610));
        scene.phase_since = t(610);
        scene.now = t(620);
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 17, "{verdict:?}");
        assert_eq!(verdict.reason, "Waiting for zebrad's RPC · for 10 s");
        scene.now = t(680);
        assert_eq!(scene.verdict().rule, 7);
        // A stale sample while running, with what Zeal's calls meet in the reason.
        let mut scene = Scene::syncing(600);
        scene.now = t(655);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (7, Level::Attention));
        assert_eq!(
            verdict.reason,
            "No answer for 55 s · zebrad is still running (pid 4242)"
        );
        scene.rpc_error = Some(RpcProblem {
            message: "RPC request failed: error sending request".into(),
            since: t(610),
            failures: 9,
            kind: RpcProblemKind::Refused,
        });
        assert_eq!(
            scene.verdict().reason,
            "Connection refused · no answer for 55 s · zebrad is still running (pid 4242)"
        );
        // `STALE_AFTER` exactly is still fresh.
        scene.now = t(600) + STALE_AFTER;
        assert_ne!(scene.verdict().rule, 7);
    }

    #[test]
    fn rule_7_times_the_silence_from_running_not_from_the_spawn() {
        // A state that took 6 min to open: the RPC answered its first tip at `t(360)`, which
        // made the node Running, and the statistics come with a later tick. Until then the
        // RPC problem still holds the refusals of the start.
        let mut scene = Scene::syncing(362);
        scene.stats = None;
        scene.history = StatsHistory::default();
        scene.phase_since = t(360);
        scene.rpc_error = Some(RpcProblem {
            message: "RPC request failed: error sending request".into(),
            since: t(30),
            failures: 40,
            kind: RpcProblemKind::Refused,
        });
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level),
            (17, Level::Neutral),
            "{verdict:?}"
        );
        assert_eq!(verdict.title(), "Running");
        assert_eq!(
            verdict.reason,
            "Waiting for zebrad's RPC · connection refused · for 2 s"
        );
        assert!(verdict.actions.is_empty());
        // No statistics a minute and more after that first answer: the RPC went quiet.
        scene.now = t(360 + 90);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (7, Level::Attention));
        assert_eq!(
            verdict.reason,
            "Connection refused · no answer for 1 min · zebrad is still running (pid 4242)"
        );
        scene.now = t(360 + 5 * 60);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (7, Level::Problem));
        assert_eq!(verdict.actions, vec![Action::Restart]);
    }

    #[test]
    fn rule_8_no_peers() {
        let mut scene = Scene::syncing(600);
        scene.peers_from(500, 0);
        // 100 s without peers: not yet.
        assert_ne!(scene.verdict().rule, 8);
        scene.peers_from(470, 0);
        scene.insights = insights(&[
            tracing_started(0, 1),
            line(
                1,
                2,
                LogLevel::Info,
                "zebra_network::peer_set::initialize",
                "finished connecting to initial seed and disk cache peers handshake_success_total=0 handshake_error_total=5 outbound_connections=0",
            ),
            line(
                2,
                3,
                LogLevel::Info,
                "zebra_network::peer_set::initialize",
                "failed to make outbound connection to peer error=timeout candidate.addr=203.0.113.9:8233",
            ),
            line(
                3,
                4,
                LogLevel::Info,
                "zebra_network::peer_set::initialize",
                "failed to make outbound connection to peer error=timeout candidate.addr=203.0.113.10:8233",
            ),
        ]);
        scene.metrics = Some(metrics(600, &[(names::READY_PEERS, 0.0)]));
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (8, Level::Problem));
        assert_eq!(verdict.headline, "No peers");
        assert_eq!(
            verdict.reason,
            "No peers for 2 min · 2 outbound connections failed · 5 initial peers failed · ready peers 0"
        );
        assert_eq!(
            verdict.actions,
            vec![Action::ShowInLogs("peer".into()), Action::OpenConfigure]
        );
        // Without the gauge the ready count is left out, even while an earlier run's snapshot
        // is still in the history.
        scene.metrics = None;
        scene.metrics_history.push(&MetricsSnapshot {
            at: t(0) - Duration::from_secs(30),
            ..metrics(0, &[(names::READY_PEERS, 11.0)])
        });
        assert!(scene.verdict().reason.ends_with("5 initial peers failed"));
        // This run's newest snapshot in the history stands in for a missing publication.
        scene
            .metrics_history
            .push(&metrics(590, &[(names::READY_PEERS, 3.0)]));
        assert!(scene.verdict().reason.ends_with("ready peers 3"));
        // No peers before a stalled sync: the cause first.
        scene.frozen_from(0);
        assert_eq!(scene.verdict().rule, 8);
    }

    #[test]
    fn rule_9_stall_from_samples_and_from_the_log() {
        // Two minutes without a block: attention.
        let mut scene = Scene::syncing(600);
        scene.frozen_from(470);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (9, Level::Attention));
        assert_eq!(verdict.headline, "No new block for 2 min");
        assert_eq!(
            verdict.reason,
            "Height 2,950,744 · 12 peers · 40 downloads in flight"
        );
        assert_eq!(verdict.actions, vec![Action::ShowInLogs("sync".into())]);
        // Ten minutes: a problem, with a restart.
        let mut scene = Scene::syncing(900);
        scene.frozen_from(290);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (9, Level::Problem));
        assert_eq!(verdict.headline, "Sync stalled");
        assert_eq!(
            verdict.reason,
            "No new block for 10 min at height 2,950,456 · 12 peers · 40 downloads in flight"
        );
        assert_eq!(
            verdict.actions,
            vec![Action::ShowInLogs("sync".into()), Action::Restart]
        );
        // Under two minutes: nothing.
        let mut scene = Scene::syncing(600);
        scene.frozen_from(500);
        assert_eq!(scene.verdict().rule, 17);
        // zebrad's own stall line makes it a problem at once, and its time wins when longer.
        scene.insights = insights(&[
            tracing_started(0, 1),
            progress(
                1,
                590,
                "chain updates have stalled, state height has not increased for 7 minutes. Hint: check your network connection sync_percent=94.567% current_height=Height(2950000) time_since_last_state_block=7m 2s",
            ),
        ]);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (9, Level::Problem));
        assert!(
            verdict
                .reason
                .starts_with("No new block for 7 min at height"),
            "{}",
            verdict.reason
        );
        // A stall line from the previous run says nothing about this one.
        scene.insights = insights(&[progress(
            0,
            0,
            "chain updates have stalled, state height has not increased for 7 minutes. sync_percent=94.567% current_height=Height(2950000) time_since_last_state_block=7m 2s",
        )]);
        scene.status.started_at = Some(t(5));
        assert_eq!(scene.verdict().rule, 17);
        // A block after zebrad's line makes our own, shorter, time the truth.
        let mut scene = Scene::syncing(600);
        scene.insights = insights(&[
            tracing_started(0, 1),
            progress(
                1,
                500,
                "estimated progress to chain tip sync_percent=94.5% current_height=Height(2950000) time_since_last_state_block=1m 50s",
            ),
        ]);
        assert_eq!(scene.verdict().rule, 17);
        // Behind the tip, the launcher just opened: the oldest sample bounds the stall.
        let mut scene = Scene::syncing(600);
        scene.frozen_from(0);
        scene.history = history(300, 600, 2_950_000, 0, 12);
        assert_eq!(scene.verdict().headline, "No new block for 5 min");
    }

    #[test]
    fn rule_10_quiet_at_tip() {
        let mut scene = Scene::at_tip(1200);
        assert_eq!(scene.verdict().rule, 18);
        // The shape of a tip stall: the height freezes at 3,120,008 after ten minutes while
        // zebrad's time-based estimate keeps rising a block every 75 s, so the node stays
        // "at the tip" (99.99 % or more) for hours. Attention after ten quiet minutes.
        let frozen = Scene::at_tip(600);
        scene.history = frozen.history.clone();
        let creeping = |secs: u64| {
            let estimate = 3_120_008 + (secs - 600) / 75;
            NodeStats {
                estimated_height: estimate,
                verification_progress: 3_120_008.0 / estimate as f64,
                ..stats(secs, 3_120_008, 12)
            }
        };
        for secs in (605..=1200).step_by(5) {
            scene.history.push(&creeping(secs));
        }
        scene.stats = Some(creeping(1200));
        assert!(scene.stats.as_ref().unwrap().verification_progress < 1.0);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (10, Level::Attention));
        assert_eq!(verdict.headline, "No new block for 10 min");
        assert_eq!(
            verdict.reason,
            "Blocks usually arrive every 75 s · the tip estimate is 8 blocks ahead"
        );
        assert_eq!(verdict.actions, vec![Action::ShowInLogs("sync".into())]);
        // A minute short of the threshold: still healthy.
        scene.now = t(1140);
        scene.stats = Some(creeping(1140));
        assert_eq!(scene.verdict().rule, 18);
        // An estimate that stands still with the height reads as "has not moved".
        let mut still = Scene::at_tip(600);
        for secs in (605..=1200).step_by(5) {
            still.history.push(&NodeStats {
                estimated_height: 3_120_008,
                verification_progress: 1.0,
                ..stats(secs, 3_120_008, 12)
            });
        }
        still.stats = Some(NodeStats {
            estimated_height: 3_120_008,
            verification_progress: 1.0,
            ..stats(1200, 3_120_008, 12)
        });
        still.now = t(1200);
        let verdict = still.verdict();
        assert_eq!(verdict.rule, 10);
        assert_eq!(
            verdict.reason,
            "Blocks usually arrive every 75 s · the tip estimate has not moved"
        );
        // zebrad's own stall line fires the rule before the ten minutes are up, since rule 9
        // leaves the tip alone; its time wins when longer than ours.
        let mut stalled = Scene::at_tip(600);
        stalled.frozen_from(300);
        stalled.insights = insights(&[
            tracing_started(0, 1),
            progress(
                1,
                590,
                "chain updates have stalled, state height has not increased for 5 minutes. Hint: check your network connection sync_percent=99.999% current_height=Height(3120003) time_since_last_state_block=5m 0s",
            ),
        ]);
        let verdict = stalled.verdict();
        assert_eq!((verdict.rule, verdict.level), (10, Level::Attention));
        assert_eq!(verdict.headline, "No new block for 5 min");
        // Without peers the stall is rule 8's, not this one's.
        stalled.peers_from(0, 0);
        assert_eq!(stalled.verdict().rule, 8);
    }

    /// Sweep 3 U4: rule 10 said "Blocks usually arrive every 75 s" on every network at every
    /// height, but from NU7 (Mainnet 3,543,405, Testnet 4,465,026) a block comes every 25 s,
    /// so ten quiet minutes are 24 blocks, not 8, and the sentence contradicted its own count.
    /// It names the target spacing at the node's height on its network.
    #[test]
    fn rule_10_names_the_block_spacing_at_the_nodes_height() {
        // A node at the tip from `base` on `network`, a block every `spacing` s until 600 s,
        // then none until 1200 s while zebrad's estimate creeps on a block per `spacing` s.
        let quiet = |network, chain: &str, base: u64, spacing: u64| {
            let sample = |secs: u64| {
                let height = base + secs.min(600) / spacing;
                let estimate = height + secs.saturating_sub(600) / spacing;
                NodeStats {
                    estimated_height: estimate,
                    verification_progress: height as f64 / estimate as f64,
                    chain: chain.into(),
                    ..stats(secs, height, 12)
                }
            };
            let mut scene = Scene::at_tip(1200);
            scene.info.network = network;
            scene.history = StatsHistory::default();
            for secs in (5..=1200).step_by(5) {
                scene.history.push(&sample(secs));
            }
            scene.stats = Some(sample(1200));
            scene.verdict()
        };
        for (network, chain, base, spacing) in [
            (launcher_types::Network::Mainnet, "main", 3_600_000, 25),
            (launcher_types::Network::Testnet, "test", 4_700_000, 25),
            // Before NU7, a block every 75 s: Testnet reaches NU7 later than Mainnet.
            (launcher_types::Network::Mainnet, "main", 3_120_000, 75),
            (launcher_types::Network::Testnet, "test", 3_600_000, 75),
        ] {
            let verdict = quiet(network, chain, base, spacing);
            assert_eq!(
                (verdict.rule, verdict.level, verdict.headline.as_str()),
                (10, Level::Attention, "No new block for 10 min"),
                "{verdict:?}"
            );
            assert_eq!(
                verdict.reason,
                format!(
                    "Blocks usually arrive every {spacing} s · the tip estimate is {} blocks ahead",
                    600 / spacing
                ),
                "{network:?} at {base}"
            );
        }
    }

    /// Sweep 3 U2: zebrad writes a progress line once a minute, so its "chain updates have
    /// stalled" line stays the newest for up to a minute after the node gets a block. Behind
    /// the tip that old line kept the verdict at "Problem · Sync stalled · No new block for
    /// 5 s" with Restart, on a node that had just recovered; at the tip, at rule 10's "No new
    /// block for 5 s". A stall line older than the last rise in the height says nothing.
    #[test]
    fn a_stall_line_says_nothing_once_a_block_follows_it() {
        // The height stands still from 300 s on, zebrad's line at 550 s says so, and a block
        // comes at 565 s.
        let stall = |scene: Scene, percent: &str| {
            let mut scene = scene;
            scene.frozen_from(300);
            scene.insights = insights(&[
                tracing_started(0, 1),
                progress(
                    1,
                    550,
                    &format!(
                        "chain updates have stalled, state height has not increased for 4 minutes. Hint: check your network connection sync_percent={percent}% current_height=Height(2950000) time_since_last_state_block=4m 10s"
                    ),
                ),
            ]);
            let stalled = scene.verdict();
            let height = scene.stats.as_ref().unwrap().height + 1;
            scene.history.push(&stats(565, height, 12));
            scene.history.push(&stats(570, height, 12));
            scene.stats = Some(stats(570, height, 12));
            scene.now = t(570);
            (stalled, scene.verdict())
        };
        // Behind the tip: the line makes it a problem until the block, then it is a sync again.
        let (stalled, resumed) = stall(Scene::syncing(560), "94.567");
        assert_eq!(
            (stalled.rule, stalled.level, stalled.headline.as_str()),
            (9, Level::Problem, "Sync stalled"),
            "{stalled:?}"
        );
        assert_eq!(
            (resumed.rule, resumed.level),
            (17, Level::Neutral),
            "{resumed:?}"
        );
        // At the tip: the line fires rule 10 before ten quiet minutes, and the block ends it.
        let (stalled, resumed) = stall(Scene::at_tip(560), "99.999");
        assert_eq!(
            (stalled.rule, stalled.level, stalled.headline.as_str()),
            (10, Level::Attention, "No new block for 4 min"),
            "{stalled:?}"
        );
        assert_eq!(
            (resumed.rule, resumed.level),
            (18, Level::Healthy),
            "{resumed:?}"
        );
    }

    #[test]
    fn a_node_alone_on_its_network_gets_its_stall_verdicts_without_the_herd() {
        // With one running node the network's herd runs no rounds and is Off (docs/HERD.md, A
        // round): no herd words on the node's card or on its network's tab.
        let off = launcher_types::herd::HerdView::off(launcher_types::Network::Mainnet, t(1200));
        let id = NodeId::new("zebrad-mainnet").unwrap();
        assert_eq!(crate::herd_view::node_state(Some(&off), &id), None);
        assert_eq!(crate::herd_view::glyph(Some(&off)), None);
        // The node's own samples still find a stalled sync (rule 9) ...
        let mut syncing = Scene::syncing(600);
        syncing.frozen_from(470);
        let verdict = syncing.verdict();
        assert_eq!((verdict.rule, verdict.level), (9, Level::Attention));
        // ... and a tip with no new block for ten minutes (rule 10).
        let mut quiet = Scene::at_tip(600);
        let still = |secs: u64| NodeStats {
            estimated_height: 3_120_008,
            verification_progress: 1.0,
            ..stats(secs, 3_120_008, 12)
        };
        for secs in (605..=1200).step_by(5) {
            quiet.history.push(&still(secs));
        }
        quiet.stats = Some(still(1200));
        quiet.now = t(1200);
        let verdict = quiet.verdict();
        assert_eq!((verdict.rule, verdict.level), (10, Level::Attention));
        assert_eq!(verdict.headline, "No new block for 10 min");
    }

    /// Sweep 2 T1: a laptop with the Dashboard open sleeps 8 h while its zebrad is at the tip.
    /// The rules timed the silence on the wall clock across the sleep: until the monitor's
    /// first poll after the wake, the statistics from before it read "RPC not answering · no
    /// answer for 8 h" (rule 7, a problem, with Restart); then, zebrad's time-based estimate
    /// having moved 384 blocks on while the height had not, "Sync stalled · No new block for
    /// 8 h" (rule 9, the same), until zebrad verified its first block. Both count from the
    /// wake, as the herd's timers do, and so does zebrad's own stall line.
    #[test]
    fn a_sleep_is_neither_a_silent_rpc_nor_a_stall() {
        const WOKE: u64 = 1200 + 8 * 60 * 60;
        let mut scene = Scene::at_tip(1200);
        let height = scene.stats.as_ref().unwrap().height;
        scene.woke_at = Some(t(WOKE));
        // The page's first step after the wake: the statistics are still from before the sleep.
        scene.now = t(WOKE);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level),
            (18, Level::Healthy),
            "{verdict:?}"
        );
        // The monitor's first poll after the wake: the same height, the estimate 384 blocks on.
        let woken = |secs: u64| NodeStats {
            estimated_height: height + 384 + (secs - WOKE) / 75,
            verification_progress: height as f64 / (height + 384 + (secs - WOKE) / 75) as f64,
            ..stats(secs, height, 12)
        };
        scene.history.push(&woken(WOKE + 10));
        scene.stats = Some(woken(WOKE + 10));
        scene.now = t(WOKE + 15);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level),
            (17, Level::Neutral),
            "{verdict:?}"
        );
        // zebrad's own stall line after the wake counts the sleep too: it says nothing.
        for secs in (WOKE + 20..=WOKE + 60).step_by(10) {
            scene.history.push(&woken(secs));
        }
        scene.stats = Some(woken(WOKE + 60));
        scene.insights = insights(&[
            tracing_started(0, 1),
            progress(
                1,
                WOKE + 60,
                "chain updates have stalled, state height has not increased for 481 minutes. Hint: check your network connection sync_percent=99.988% current_height=Height(3120016) time_since_last_state_block=8h 1m",
            ),
        ]);
        scene.now = t(WOKE + 65);
        assert_eq!(scene.verdict().rule, 17, "{:?}", scene.verdict());

        // Still no block ten minutes after the wake: the stall is found, timed from the wake.
        for secs in (WOKE + 70..=WOKE + 600).step_by(10) {
            scene.history.push(&woken(secs));
        }
        scene.stats = Some(woken(WOKE + 600));
        scene.now = t(WOKE + 600);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level),
            (9, Level::Problem),
            "{verdict:?}"
        );
        assert!(
            verdict
                .reason
                .starts_with("No new block for 10 min at height"),
            "{}",
            verdict.reason
        );
        // Blocks after the wake, then none from 170 s on: our own timer says attention, and
        // zebrad's stall line, whose silence began after the wake, makes it a problem.
        let mut scene = Scene::syncing(600);
        scene.woke_at = Some(t(100));
        scene.frozen_from(170);
        assert_eq!(scene.verdict().level, Level::Attention);
        scene.insights = insights(&[
            tracing_started(0, 1),
            progress(
                1,
                590,
                "chain updates have stalled, state height has not increased for 7 minutes. Hint: check your network connection sync_percent=94.567% current_height=Height(2950000) time_since_last_state_block=7m 2s",
            ),
        ]);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level),
            (9, Level::Problem),
            "{verdict:?}"
        );

        // An RPC that stays silent after the wake is found, timed from the wake too.
        let mut scene = Scene::at_tip(1200);
        scene.woke_at = Some(t(WOKE));
        scene.now = t(WOKE + 60);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level),
            (7, Level::Attention),
            "{verdict:?}"
        );
        assert!(
            verdict.reason.starts_with("No answer for 1 min"),
            "{}",
            verdict.reason
        );
        scene.now = t(WOKE) + RPC_SILENT_PROBLEM;
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level),
            (7, Level::Problem),
            "{verdict:?}"
        );
        assert_eq!(verdict.actions, vec![Action::Restart]);
    }

    #[test]
    fn rule_11_urgent_end_of_support_and_install_countdown() {
        let mut scene = Scene::syncing(600);
        let eos = |days: u64| EosInfo {
            block_height: 3_160_000,
            estimated_time: t(600 + days * 86_400),
        };
        scene.stats.as_mut().unwrap().eos = Some(eos(2));
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (11, Level::Urgent));
        assert_eq!(verdict.headline, "End of support in 2 days");
        assert_eq!(
            verdict.reason,
            "zebrad 7.0.0 stops working at block 3,160,000 (about 25 Oct 2026). Update Zeal before then."
        );
        assert_eq!(verdict.actions, vec![Action::CheckForUpdates]);
        assert_eq!(verdict.title(), "Attention · End of support in 2 days");
        // Past the estimate.
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(0),
        });
        assert_eq!(scene.verdict().headline, "End of support reached");
        // The countdown of an automatic install.
        scene.stats.as_mut().unwrap().eos = None;
        scene.update = Some(update(UpdateState::ReadyToInstall {
            version: "0.3.0".into(),
            countdown_secs: Some(42),
        }));
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (11, Level::Urgent));
        assert_eq!(verdict.headline, "Update installs automatically");
        assert_eq!(
            verdict.reason,
            "Zeal 0.3.0 installs in 42 s · Zeal restarts and brings zebrad back"
        );
        assert_eq!(verdict.actions, vec![Action::Install, Action::CancelUpdate]);
        // Ready without a countdown waits for the user: the shell's banner, not the verdict.
        scene.update = Some(update(UpdateState::ReadyToInstall {
            version: "0.3.0".into(),
            countdown_secs: None,
        }));
        assert_eq!(scene.verdict().rule, 17);
    }

    #[test]
    fn rule_12_few_peers() {
        let mut scene = Scene::syncing(600);
        scene.peers_from(0, 2);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (12, Level::Attention));
        assert_eq!(verdict.headline, "Few peers");
        assert_eq!(verdict.reason, "2 peers for 9 min");
        assert_eq!(verdict.actions, vec![Action::ShowInLogs("peer".into())]);
        scene.peers_from(0, 1);
        assert_eq!(scene.verdict().reason, "1 peer for 9 min");
        // Three peers are enough; a short dip is not yet few.
        scene.peers_from(0, 3);
        assert_eq!(scene.verdict().rule, 17);
        scene.peers_from(400, 1);
        assert_eq!(scene.verdict().rule, 17);
    }

    #[test]
    fn rule_13_slow_sync() {
        let mut scene = Scene::syncing(600);
        scene.insights = insights(&[
            tracing_started(0, 1),
            progress(
                1,
                590,
                "initial sync is very slow, or estimated tip is wrong. Hint: check your network connection sync_percent=94.5% current_height=Height(2950000)",
            ),
        ]);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (13, Level::Attention));
        assert_eq!(verdict.headline, "Syncing slowly");
        assert_eq!(verdict.reason, "94.5 % · 96 blocks/min · about 29 h left");
        assert!(verdict.actions.is_empty());
        assert!(verdict.reason_is_sync_figures());
    }

    #[test]
    fn only_the_sync_verdicts_have_the_sync_figures_as_their_reason() {
        let verdict = Scene::syncing(600).verdict();
        assert_eq!((verdict.rule, verdict.headline.as_str()), (17, "Syncing"));
        assert!(verdict.reason_is_sync_figures());
        let mut stopped = Scene::syncing(600);
        stopped.status = Status::default();
        assert!(!stopped.verdict().reason_is_sync_figures());
        assert!(!Verdict::connecting().reason_is_sync_figures());
    }

    #[test]
    fn rule_13_slow_sync_under_a_block_a_minute() {
        // 2,000 blocks behind, 6 blocks verified in the 15 min window, the last one just now:
        // 0.4 a minute, not the stuck wording "0 blocks/min" beside a finite ETA.
        let mut scene = Scene::syncing(900);
        let mut history = StatsHistory::default();
        for secs in (0..=900).step_by(5) {
            history.push(&stats(secs, 3_118_000 + secs / 150, 12));
        }
        scene.stats = history.latest().map(|s| stats(900, s.height, s.peers));
        scene.history = history;
        scene.insights = insights(&[
            tracing_started(0, 1),
            progress(
                1,
                890,
                "initial sync is very slow, or estimated tip is wrong. Hint: check your network connection sync_percent=99.9% current_height=Height(3118006)",
            ),
        ]);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.headline.as_str()),
            (13, "Syncing slowly")
        );
        assert_eq!(
            verdict.reason,
            "99.9 % · 0.4 blocks/min · about 3 days left"
        );
    }

    #[test]
    fn rule_14_recent_errors() {
        let mut scene = Scene::syncing(600);
        scene.insights = insights(&[
            tracing_started(0, 1),
            line(
                1,
                500,
                LogLevel::Error,
                "zebrad::components::sync",
                "block download failed hash=block::Hash(\"abc\")",
            ),
            line(
                2,
                550,
                LogLevel::Warn,
                "zebra_network::peer_set::set",
                "dropping stalled peer addr=203.0.113.5:8233",
            ),
            LogLine {
                stream: LogStream::Stderr,
                timestamp: None,
                level: None,
                target: None,
                ..line(
                    3,
                    560,
                    LogLevel::Error,
                    "",
                    "thread 'main' panicked at x.rs",
                )
            },
        ]);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (14, Level::Attention));
        assert_eq!(
            verdict.headline, "2 errors in the log",
            "WARN does not count"
        );
        assert_eq!(verdict.reason, "thread 'main' panicked at x.rs");
        assert_eq!(
            verdict.actions,
            vec![Action::ShowInLogs("thread 'main' panicked at x.rs".into())]
        );
        // A repeat of a pattern is another error line, as the ×N on its row says.
        scene.insights.ingest(
            &[line(
                4,
                570,
                LogLevel::Error,
                "zebrad::components::sync",
                "block download failed hash=block::Hash(\"def\")",
            )],
            t(0),
        );
        assert_eq!(scene.verdict().headline, "3 errors in the log");
        // Older than ten minutes: nothing.
        scene.now = t(1200);
        scene.stats = Some(stats(1200, 2_951_000, 12));
        scene.history.push(scene.stats.as_ref().unwrap());
        assert_eq!(scene.verdict().rule, 17);
        // One error reads in the singular; errors of the previous run do not count.
        let mut scene = Scene::syncing(600);
        scene.insights = insights(&[
            tracing_started(0, 1),
            line(
                1,
                590,
                LogLevel::Error,
                "zebrad::components::sync",
                "block download failed hash=block::Hash(\"abc\")",
            ),
        ]);
        assert_eq!(scene.verdict().headline, "1 error in the log");
        scene.status.started_at = Some(t(595));
        assert_eq!(scene.verdict().rule, 17);
    }

    #[test]
    fn rule_14_counts_this_runs_errors_only() {
        // 300 errors of a pattern in the previous run, once more in this one.
        let failed = |seq, secs| {
            line(
                seq,
                secs,
                LogLevel::Error,
                "zebrad::components::sync",
                "block download failed hash=block::Hash(\"abc\")",
            )
        };
        let mut lines = vec![tracing_started(0, 1)];
        lines.extend((1..=300).map(|seq| failed(seq, 10)));
        lines.push(tracing_started(301, 500));
        lines.push(failed(302, 590));
        let mut scene = Scene::syncing(600);
        scene.status.started_at = Some(t(500));
        scene.insights = insights(&lines);
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 14);
        assert_eq!(verdict.headline, "1 error in the log");
    }

    #[test]
    fn rule_15_restarted_after_a_crash() {
        let mut scene = Scene::syncing(600);
        scene.status.started_at = Some(t(0));
        scene.status.last_exit = Some(ExitInfo {
            at: t(0) - Duration::from_secs(20 * 60),
            ..exit(ExitClass::Crash, Some(101), 0, false)
        });
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (15, Level::Attention));
        assert_eq!(verdict.headline, "Restarted after a crash");
        assert_eq!(
            verdict.reason,
            "zebrad crashed 30 min ago · thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:"
        );
        assert_eq!(
            verdict.actions,
            vec![Action::ShowInLogs(
                "thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:".into()
            )]
        );
        // A requested stop, a clean exit, or a crash over an hour ago: nothing to say.
        scene.status.last_exit.as_mut().unwrap().requested = true;
        assert_eq!(scene.verdict().rule, 17);
        scene.status.last_exit = Some(ExitInfo {
            at: t(0) - Duration::from_secs(60),
            ..exit(ExitClass::Clean, Some(0), 0, false)
        });
        assert_eq!(scene.verdict().rule, 17);
        scene.status.last_exit = Some(ExitInfo {
            at: t(0) - Duration::from_secs(2 * 3600),
            ..exit(ExitClass::Crash, Some(101), 0, false)
        });
        assert_eq!(scene.verdict().rule, 17);
    }

    #[test]
    fn rule_15_not_after_an_exit_that_is_never_retried() {
        // The config editor's rollback after zebrad rejected a new file, or Start pressed after a
        // port, lock or spawn failure: the supervisor gave up on that exit and the user
        // started zebrad again. Nothing crashed and nothing restarted on its own.
        for (class, code) in [
            (ExitClass::ConfigError, Some(1)),
            (ExitClass::EosHalt, None),
            (ExitClass::DbLocked, Some(1)),
            (ExitClass::PortInUse, None),
            (ExitClass::SpawnFailed, None),
        ] {
            let mut scene = Scene::syncing(600);
            scene.status.started_at = Some(t(0));
            scene.status.last_exit = Some(ExitInfo {
                at: t(0) - Duration::from_secs(5),
                ..exit(class, code, 0, false)
            });
            let verdict = scene.verdict();
            assert_eq!(verdict.rule, 17, "{class:?}: {}", verdict.headline);
        }
    }

    #[test]
    fn rule_16_end_of_support_warning() {
        let mut scene = Scene::syncing(600);
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(600 + 12 * 86_400),
        });
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (16, Level::Attention));
        assert_eq!(verdict.headline, "End of support in 12 days");
        assert_eq!(
            verdict.reason,
            "zebrad 7.0.0 stops working at block 3,160,000 (about 4 Nov 2026). Update Zeal before then."
        );
        assert_eq!(verdict.actions, vec![Action::CheckForUpdates]);
        // M4 review: a Zeal update does not move a node on a release or a picked file on.
        scene.info.program = launcher_types::NodeProgram::Release {
            tag: "v7.0.0".into(),
        };
        let verdict = scene.verdict();
        assert_eq!(
            verdict.reason,
            "zebrad 7.0.0 stops working at block 3,160,000 (about 4 Nov 2026). Pick a newer release or file in the node's Settings before then."
        );
        assert_eq!(verdict.actions, vec![Action::OpenNodeSettings]);
        scene.info.program = launcher_types::NodeProgram::Bundled;
        // Outside the window the date is a detail row, not a verdict.
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(600 + 40 * 86_400),
        });
        assert_eq!(scene.verdict().rule, 17);
    }

    #[test]
    fn rule_17_syncing() {
        let scene = Scene::syncing(600);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (17, Level::Neutral));
        assert_eq!(verdict.title(), "Syncing");
        assert_eq!(verdict.reason, "94.5 % · 96 blocks/min · about 29 h left");
        assert!(verdict.actions.is_empty());
        // Too short a history for a rate.
        let mut scene = Scene::syncing(20);
        scene.status.started_at = Some(t(0));
        assert_eq!(scene.verdict().reason, "94.5 % · estimating…");
        // After five minutes down, a run syncing at 3,000 blocks/min for a minute reads its
        // own pace, not one diluted by the downtime still inside the hero's window.
        let mut scene = Scene::syncing(60);
        for secs in (360..=420).step_by(5) {
            scene
                .history
                .push(&stats(secs, 2_950_088 + (secs - 360) / 5 * 250, 12));
        }
        scene.stats = scene
            .history
            .latest()
            .map(|s| stats(420, s.height, s.peers));
        scene.status.started_at = Some(t(355));
        scene.now = t(420);
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 17);
        assert_eq!(
            verdict.reason,
            "94.6 % · 3,000 blocks/min · about 55 min left"
        );
        // Too little of the run for a rate: estimating, not the earlier run's pace.
        scene.status.started_at = Some(t(400));
        assert_eq!(scene.verdict().reason, "94.6 % · estimating…");
    }

    #[test]
    fn rule_18_healthy() {
        let scene = Scene::at_tip(630);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (18, Level::Healthy));
        assert_eq!(verdict.title(), "Healthy · At the chain tip");
        assert_eq!(
            verdict.reason,
            "12 peers · last block 30 s ago · RPC answered just now"
        );
        assert!(verdict.actions.is_empty());
        assert_eq!(Level::Healthy.tone(), "good");
        assert_eq!(Level::Problem.tone(), "critical");
        assert_eq!(Level::Urgent.tone(), "serious");
        // No height rise sampled yet (the launcher just opened at the tip): zebrad's own words
        // from its progress line, aged to now and in the page's units, as the hero shows them.
        let at_tip_line = |secs, since| {
            progress(
                1,
                secs,
                &format!(
                    "finished initial sync to chain tip, using gossiped blocks sync_percent=100.000% current_height=Height(3120000) time_since_last_state_block={since}"
                ),
            )
        };
        let mut scene = Scene::at_tip(630);
        scene.history = history(300, 630, 3_120_000, 0, 12);
        scene.stats = Some(stats(630, 3_120_000, 12));
        scene.insights = insights(&[tracing_started(0, 1), at_tip_line(590, "1m 20s")]);
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 18);
        assert_eq!(
            verdict.reason,
            "12 peers · last block 2 min ago · RPC answered just now"
        );
        scene.insights = insights(&[tracing_started(0, 1), at_tip_line(580, "5s")]);
        assert_eq!(
            scene.verdict().reason,
            "12 peers · last block 55 s ago · RPC answered just now"
        );
        // A progress line from before this run says nothing about it.
        scene.status.started_at = Some(t(600));
        assert_eq!(scene.verdict().reason, "12 peers · RPC answered just now");
    }

    #[test]
    fn rule_19_disk_full_and_disk_space_low() {
        // 1.4 GB free on one reading: a problem at once.
        let mut scene = Scene::syncing(1200);
        scene.disk(1170, 1200, |_| 1_400_000_000);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (19, Level::Problem));
        assert_eq!(verdict.headline, "Disk almost full");
        assert_eq!(
            verdict.reason,
            "1.4 GB free on the disk with this node's data (/mnt/zcash). zebrad stops when a write fails; free some space or move the data folder."
        );
        assert_eq!(verdict.actions, vec![Action::OpenDataFolder]);
        assert_eq!(Action::OpenDataFolder.label(), "Open data folder");
        // 2.5 GB is inside the margin; above 3 GB it clears, and the low space shows, since
        // it has been under 20 GB for long enough.
        scene.disk(1205, 1205, |_| 2_500_000_000);
        scene.until(1205);
        assert_eq!(scene.verdict().level, Level::Problem);
        scene.disk(1230, 1230, |_| 3_500_000_000);
        scene.until(1230);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (19, Level::Attention));
        assert_eq!(verdict.headline, "Disk space low");
        assert_eq!(
            verdict.reason,
            "3.5 GB free of 1,000.0 GB on the disk with this node's data (/mnt/zcash) for 1 min. zebrad stops when a write fails."
        );

        // Low space needs a minute: 15 GB on one reading is not enough.
        let mut scene = Scene::syncing(1200);
        scene.disk(1100, 1200, |secs| {
            if secs < 1200 {
                25_000_000_000
            } else {
                15_000_000_000
            }
        });
        assert_eq!(scene.verdict().rule, 17);
        scene.disk(1205, 1260, |_| 15_000_000_000);
        scene.until(1260);
        assert_eq!(scene.verdict().rule, 19);
        // 20.5 GB is inside the margin of 1 GB; 21.5 GB clears it.
        scene.disk(1265, 1290, |_| 20_500_000_000);
        scene.until(1290);
        assert_eq!(scene.verdict().rule, 19);
        scene.disk(1295, 1320, |_| 21_500_000_000);
        scene.until(1320);
        assert_eq!(scene.verdict().rule, 17);

        // Another node's volume says nothing about this one.
        let mut scene = Scene::syncing(1200);
        scene.machine_with(1170, 1200, |secs, machine| {
            let mut other = volume(secs, 1_400_000_000);
            other.nodes = vec![NodeId::new("zebrad-testnet").unwrap()];
            machine.volumes = vec![other];
        });
        assert_eq!(scene.verdict().rule, 17);

        // A reading that stopped coming (its folder's read hangs, and the samples carry it on)
        // says nothing once it is more than 180 s old, three of the sampler's intervals.
        let mut scene = Scene::syncing(1200);
        scene.disk(1170, 1200, |_| 1_400_000_000);
        let stale = |_: u64, machine: &mut MachineResources| {
            machine.volumes = vec![volume(1200, 1_400_000_000)];
        };
        scene.machine_with(1205, 1380, stale);
        scene.until(1380);
        assert_eq!(scene.verdict().rule, 19, "180 s old");
        scene.machine_with(1385, 1385, stale);
        scene.until(1385);
        assert_eq!(scene.verdict().rule, 17);

        // The data folder moved from a nearly full disk to one with 2.5 GB free: the first
        // disk's readings do not keep its problem going on the second, which is low.
        let mut scene = Scene::syncing(1200);
        scene.disk(1170, 1200, |_| 1_400_000_000);
        assert_eq!(scene.verdict().level, Level::Problem);
        scene.machine_with(1205, 1290, |secs, machine| {
            // Read at once after the move, at 1215 s, and every 30 s from then.
            if secs >= 1215 {
                let measured = 1215 + (secs - 1215) / 30 * 30;
                machine.volumes = vec![launcher_types::VolumeUsage {
                    label: "/mnt/b".into(),
                    ..volume(measured, 2_500_000_000)
                }];
            }
        });
        scene.until(1290);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (19, Level::Attention));
        assert_eq!(
            verdict.reason,
            "2.5 GB free of 1,000.0 GB on the disk with this node's data (/mnt/b) for 1 min. zebrad stops when a write fails."
        );
    }

    #[test]
    fn rule_20_memory_nearly_exhausted_and_low() {
        const AVAILABLE_4: u64 = 644_245_094; // 0.6 GiB of 16: 4 %
        const AVAILABLE_9: u64 = 1_546_188_227; // 1.44 GiB: 9 %
        let mut scene = Scene::syncing(1200);
        scene.sampled(1000, 1200, AVAILABLE_4);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (20, Level::Problem));
        assert_eq!(verdict.headline, "Memory nearly exhausted");
        assert_eq!(
            verdict.reason,
            "This computer has 0.6 of 16 GiB available (4 %) for 3 min; Zebra · Mainnet uses 6.1 GiB of it"
        );
        assert!(verdict.actions.is_empty(), "the node uses under half of it");
        // A node that uses half the memory or more is offered a restart (zebra#9699).
        scene.resources.as_mut().unwrap().memory_bytes = 9 << 30;
        assert_eq!(scene.verdict().actions, vec![Action::Restart]);
        // Only the node that carries the memory verdict shows it.
        scene.carries_memory = false;
        assert_eq!(scene.verdict().rule, 17);
        scene.carries_memory = true;
        // A computer sample older than `STALE_AFTER` says nothing.
        scene.now = t(1200) + STALE_AFTER + Duration::from_secs(1);
        assert_ne!(scene.verdict().rule, 20);

        // Under 10 % for 5 min, and under 5 % for less than 2: low.
        let mut scene = Scene::syncing(1200);
        scene.sampled(800, 1140, AVAILABLE_9);
        scene.sampled(1145, 1200, AVAILABLE_4);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (20, Level::Attention));
        assert_eq!(verdict.headline, "Memory low");
        assert!(verdict.reason.contains("for 6 min"), "{}", verdict.reason);
        // Above 12 % it clears.
        scene.sampled(1205, 1205, 2_147_483_648);
        scene.now = t(1205);
        assert_eq!(scene.verdict().rule, 17);

        // macOS: the pressure level, not the estimate of what is available.
        let mut scene = Scene::syncing(1200);
        scene.sampled(1000, 1200, AVAILABLE_4);
        scene.machine_history = resources::machine_history();
        scene.machine_with(1100, 1200, |secs, machine| {
            machine.pressure = Some(if secs >= 1130 {
                MemoryPressure::Critical
            } else {
                MemoryPressure::Warning
            });
        });
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (20, Level::Problem));
        assert_eq!(
            verdict.reason,
            "macOS reports critical memory pressure for 1 min; Zebra · Mainnet uses 6.1 GiB of it"
        );
        scene.machine_history = resources::machine_history();
        scene.machine_with(1100, 1200, |_, machine| {
            machine.memory_available_bytes = Some(AVAILABLE_4);
            machine.pressure = Some(MemoryPressure::Normal);
        });
        assert_eq!(scene.verdict().rule, 17, "normal pressure");

        // Windows: the commit charge too.
        let mut scene = Scene::syncing(1200);
        scene.sampled(1000, 1200, 5_046_586_573);
        scene.resources.as_mut().unwrap().committed_bytes = Some(7 << 30);
        scene.machine_history = resources::machine_history();
        scene.machine_with(1000, 1200, |_, machine| {
            machine.commit_bytes = Some(23 << 30);
            machine.commit_limit_bytes = Some(24 << 30);
        });
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (20, Level::Problem));
        assert_eq!(
            verdict.reason,
            "Windows has committed 23 of 24 GiB (96 %) for 3 min; Zebra · Mainnet commits 7 GiB of it"
        );
    }

    #[test]
    fn resource_episodes_outlast_the_four_hours_kept() {
        const AVAILABLE_4: u64 = 644_245_094; // 0.6 GiB of 16: 4 %
        const AVAILABLE_6: u64 = 1 << 30; // 1 GiB: 6 %, inside the problem's margin
        // Under 5 % for 3 min, then 6 % for more than the 4 h of samples kept: the problem
        // holds, as memory never went above 7 %.
        let mut scene = Scene::syncing(1200);
        scene.sampled(1000, 1200, AVAILABLE_4);
        assert_eq!(scene.verdict().level, Level::Problem);
        scene.sampled(1205, 15_660, AVAILABLE_6);
        scene.until(15_660);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (20, Level::Problem));
        assert_eq!(
            verdict.reason,
            "This computer has 1 of 16 GiB available (6 %) for 4 h; Zebra · Mainnet uses 6.1 GiB of it"
        );
        // Above 7 % it clears, to the warning it has been in all along.
        scene.sampled(15_665, 15_665, 1_288_490_189); // 1.2 GiB: 7.5 %
        scene.until(15_665);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (20, Level::Attention));
        assert!(verdict.reason.contains("for 4 h"), "{}", verdict.reason);

        // Under 2 GB free on one reading, then 2.5 GB for more than 4 h: the disk's problem
        // holds too.
        let mut scene = Scene::syncing(1200);
        scene.disk(1170, 1200, |_| 1_400_000_000);
        scene.disk(1205, 15_660, |_| 2_500_000_000);
        scene.until(15_660);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level, verdict.headline.as_str()),
            (19, Level::Problem, "Disk almost full")
        );
        scene.disk(15_665, 15_690, |_| 3_500_000_000);
        scene.until(15_690);
        let verdict = scene.verdict();
        assert_eq!(
            (verdict.rule, verdict.level, verdict.headline.as_str()),
            (19, Level::Attention, "Disk space low")
        );
        assert!(verdict.reason.contains("for 4 h"), "{}", verdict.reason);
    }

    #[test]
    fn the_largest_consumer_carries_the_memory_verdict() {
        let id = |text: &str| NodeId::new(text).unwrap();
        let memory = [
            (id("zebrad-mainnet"), Some(6 << 30)),
            (id("zakura-mainnet"), Some(9 << 30)),
            (id("zcashd-mainnet"), None),
            (id("zebrad-testnet"), Some(9 << 30)),
        ];
        let zakura = Some(id("zakura-mainnet"));
        assert_eq!(memory_carrier(&memory, None), zakura, "the first of equals");
        assert_eq!(memory_carrier(&[], None), None);
        // The carrier keeps it within the margin, also as the second of equals.
        let testnet = id("zebrad-testnet");
        assert_eq!(memory_carrier(&memory, Some(&testnet)), Some(testnet));
        let zebrad = id("zebrad-mainnet");
        assert_eq!(memory_carrier(&memory, Some(&zebrad)), zakura, "overtaken");
        // A carrier without a run passes it on.
        let zcashd = id("zcashd-mainnet");
        assert_eq!(memory_carrier(&memory, Some(&zcashd)), zakura);
        // The margin: 5 % of the carrier's, and at least 256 MiB.
        let pair = |carrier: u64, other: u64| {
            memory_carrier(
                &[
                    (zebrad.clone(), Some(carrier)),
                    (id("zakura-mainnet"), Some(other)),
                ],
                Some(&zebrad),
            )
        };
        assert_eq!(pair(8 << 30, (8 << 30) + (409 << 20)), Some(zebrad.clone()));
        assert_eq!(pair(8 << 30, (8 << 30) + (410 << 20)), zakura);
        assert_eq!(pair(1 << 30, (1 << 30) + (256 << 20)), Some(zebrad.clone()));
        assert_eq!(pair(1 << 30, (1 << 30) + (257 << 20)), zakura);
    }

    #[test]
    fn two_nodes_that_use_about_as_much_do_not_pass_the_memory_verdict_around() {
        // A's samples alternate between 6.0 and 6.2 GiB, B's stay at 6.1 GiB, on clocks 2 s
        // apart: their newest samples take turns being the largest, and the carrier stays.
        let id = |text: &str| NodeId::new(text).unwrap();
        let (a, b) = (id("zebrad-mainnet"), id("zakura-mainnet"));
        let gib = |tenths: u64| (tenths << 30) / 10;
        let sample = |secs: u64, memory: u64| NodeResources {
            memory_bytes: memory,
            ..node_sample(secs)
        };
        let (mut history_a, mut history_b) =
            (ResourceHistory::default(), ResourceHistory::default());
        let mut carrier = None;
        let mut carriers = Vec::new();
        let mut newest_largest = Vec::new();
        for step in 0..60u64 {
            let secs = 5 * step;
            let memory_a = if step % 2 == 0 { gib(60) } else { gib(62) };
            history_a.push(&sample(secs, memory_a));
            history_b.push(&sample(secs + 2, gib(61)));
            newest_largest.push(memory_a > gib(61));
            let memory = [
                (a.clone(), history_a.memory_mean(RATE_WINDOW)),
                (b.clone(), history_b.memory_mean(RATE_WINDOW)),
            ];
            carrier = memory_carrier(&memory, carrier.as_ref());
            carriers.push(carrier.clone());
        }
        assert!(newest_largest.contains(&true) && newest_largest.contains(&false));
        // B's first sample was the larger, and B keeps it.
        assert!(
            carriers.iter().all(|carrier| *carrier == Some(b.clone())),
            "{carriers:?}"
        );
        // With the memory low, the verdict stays on that node's page throughout.
        let mut scene = Scene::syncing(1200);
        scene.sampled(1000, 1200, 644_245_094);
        for carrier in &carriers {
            scene.carries_memory = carrier.as_ref() == Some(&scene.info.id);
            let rule = scene.verdict().rule;
            assert_eq!(rule == 20, carriers[0].as_ref() == Some(&scene.info.id));
        }
        // A overtakes clearly: it takes the verdict.
        for step in 60..80u64 {
            let secs = 5 * step;
            history_a.push(&sample(secs, gib(70)));
            history_b.push(&sample(secs + 2, gib(61)));
            let memory = [
                (a.clone(), history_a.memory_mean(RATE_WINDOW)),
                (b.clone(), history_b.memory_mean(RATE_WINDOW)),
            ];
            carrier = memory_carrier(&memory, carrier.as_ref());
        }
        assert_eq!(carrier, Some(a));
    }

    #[test]
    fn rule_21_the_chain_may_not_fit() {
        let state = (names::DISK_BYTES, 248_300_000_000.0);
        let mut scene = Scene::syncing(1200);
        scene.metrics = Some(metrics(1200, &[state]));
        scene.disk(1100, 1200, |_| 40_000_000_000);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (21, Level::Attention));
        assert_eq!(verdict.headline, "The chain may not fit");
        assert_eq!(
            verdict.reason,
            "Mainnet needs about 300 GB. This node holds 248.3 GB and its disk has 40.0 GB free."
        );
        assert_eq!(verdict.actions, vec![Action::OpenDataFolder]);
        // 75 GB more is inside the margin; 85 GB clears it.
        scene.disk(1205, 1230, |_| 75_000_000_000);
        scene.until(1230);
        assert_eq!(scene.verdict().rule, 21);
        scene.disk(1235, 1260, |_| 85_000_000_000);
        scene.until(1260);
        assert_eq!(scene.verdict().rule, 17);
        // Not for one reading.
        let mut scene = Scene::syncing(1200);
        scene.metrics = Some(metrics(1200, &[state]));
        scene.disk(1200, 1200, |_| 40_000_000_000);
        assert_eq!(scene.verdict().rule, 17);
        // Not at the tip, nor on Testnet.
        let mut scene = Scene::at_tip(1200);
        scene.metrics = Some(metrics(1200, &[state]));
        scene.disk(1100, 1200, |_| 40_000_000_000);
        assert_eq!(scene.verdict().rule, 18);
        let mut scene = Scene::syncing(1200);
        scene.metrics = Some(metrics(1200, &[state]));
        scene.disk(1100, 1200, |_| 40_000_000_000);
        scene.info.network = launcher_types::Network::Testnet;
        assert_eq!(scene.verdict().rule, 17);
        // Nor from a reading that stopped coming, once it is more than 180 s old.
        let mut scene = Scene::syncing(1200);
        scene.disk(1100, 1200, |_| 40_000_000_000);
        let stale = |_: u64, machine: &mut MachineResources| {
            machine.volumes = vec![volume(1200, 40_000_000_000)];
        };
        scene.machine_with(1205, 1380, stale);
        scene.until(1380);
        scene.metrics = Some(metrics(1380, &[state]));
        assert_eq!(scene.verdict().rule, 21, "180 s old");
        scene.machine_with(1385, 1385, stale);
        scene.until(1385);
        scene.metrics = Some(metrics(1385, &[state]));
        assert_eq!(scene.verdict().rule, 17);
        scene.disk(1390, 1390, |_| 40_000_000_000);
        scene.until(1390);
        scene.metrics = Some(metrics(1390, &[state]));
        assert_eq!(scene.verdict().rule, 21, "a fresh reading again");
    }

    #[test]
    fn exits_say_what_the_computer_was_short_of() {
        const AVAILABLE_4: u64 = 644_245_094;
        // Killed by signal 9 while the computer had 4 % available.
        let killed = ExitInfo {
            code: None,
            detail: Some("killed by signal 9".into()),
            ..exit(ExitClass::Crash, None, 1100, false)
        };
        let mut scene = Scene::syncing(1200);
        scene.status.phase = Phase::Failed {
            class: ExitClass::Crash,
        };
        scene.status.last_exit = Some(killed.clone());
        scene.machine_with(1040, 1100, |_, machine| {
            machine.memory_available_bytes = Some(AVAILABLE_4)
        });
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 2);
        assert_eq!(
            verdict.reason,
            "killed by signal 9 · exited 1 min ago (killed by a signal) · the computer was almost out of memory just before; the system may have stopped it"
        );
        // Another signal, an exit code, a stop that was asked for, or memory that was short
        // only before the minute: nothing.
        scene.status.last_exit = Some(ExitInfo {
            detail: Some("killed by signal 15".into()),
            ..killed.clone()
        });
        assert!(!scene.verdict().reason.contains("memory"));
        scene.status.last_exit = Some(ExitInfo {
            code: Some(101),
            ..killed.clone()
        });
        assert!(!scene.verdict().reason.contains("memory"));
        scene.status.last_exit = Some(ExitInfo {
            requested: true,
            ..killed.clone()
        });
        assert!(!scene.verdict().reason.contains("memory"));
        scene.status.last_exit = Some(ExitInfo {
            at: t(1200),
            ..killed.clone()
        });
        assert!(!scene.verdict().reason.contains("memory"));

        // A crash in backoff, with Windows' commit charge at its limit and the disk full.
        let mut scene = Scene::syncing(1200);
        scene.status.phase = Phase::Backoff {
            until: t(1210),
            crashes: 1,
        };
        scene.status.last_exit = Some(ExitInfo {
            detail: None,
            ..exit(ExitClass::Crash, Some(101), 1190, false)
        });
        scene.machine_with(1150, 1190, |secs, machine| {
            machine.commit_bytes = Some(97);
            machine.commit_limit_bytes = Some(100);
            machine.volumes = vec![volume(secs / 30 * 30, 1_200_000_000)];
        });
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 3);
        assert_eq!(
            verdict.reason,
            "restarting in 10 s · Windows was almost out of memory to commit just before · only 1.2 GB was free on its disk"
        );

        // Restarted after such a crash.
        let mut scene = Scene::syncing(1200);
        scene.status.started_at = Some(t(5));
        scene.status.last_exit = Some(ExitInfo {
            detail: None,
            ..exit(ExitClass::Crash, Some(101), 0, false)
        });
        scene.machine_with(0, 0, |_, machine| {
            machine.volumes = vec![volume(0, 1_200_000_000)];
        });
        // Space was freed since.
        scene.disk(1150, 1200, |_| 50_000_000_000);
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 15);
        assert_eq!(
            verdict.reason,
            "zebrad crashed 20 min ago · only 1.2 GB was free on its disk"
        );

        // A port in use has a cause of its own: neither a full disk nor the commit charge
        // at its limit is mentioned.
        let mut scene = Scene::syncing(1200);
        scene.status.phase = Phase::Failed {
            class: ExitClass::PortInUse,
        };
        scene.status.last_exit = Some(ExitInfo {
            detail: None,
            ..exit(ExitClass::PortInUse, Some(1), 1190, false)
        });
        scene.machine_with(1150, 1190, |secs, machine| {
            machine.commit_bytes = Some(97);
            machine.commit_limit_bytes = Some(100);
            machine.memory_available_bytes = Some(AVAILABLE_4);
            machine.volumes = vec![volume(secs / 30 * 30, 1_400_000_000)];
        });
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 2);
        assert!(
            !verdict.reason.contains("free on its disk"),
            "{}",
            verdict.reason
        );
        assert!(!verdict.reason.contains("memory"), "{}", verdict.reason);
    }

    #[test]
    fn disk_full_beats_rpc_silent_and_the_fit_comes_after_a_crash() {
        // The RPC has been quiet for 3 min, and the disk is full: the disk is the cause.
        let mut scene = Scene::syncing(1020);
        scene.stats = None;
        scene.now = t(1200);
        assert_eq!(scene.verdict().rule, 7);
        scene.disk(1170, 1200, |_| 1_400_000_000);
        assert_eq!(scene.verdict().rule, 19);
        // Exhausted memory beats a stall too.
        let mut scene = Scene::syncing(1020);
        scene.stats = None;
        scene.now = t(1200);
        scene.sampled(1000, 1200, 644_245_094);
        assert_eq!(scene.verdict().rule, 20);
        // The chain that may not fit comes after a restart from a crash, before the end of
        // support's warning.
        let mut scene = Scene::syncing(1200);
        scene.metrics = Some(metrics(1200, &[(names::DISK_BYTES, 248_300_000_000.0)]));
        scene.disk(1100, 1200, |_| 40_000_000_000);
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(1200 + 10 * 86_400),
        });
        assert_eq!(scene.verdict().rule, 21);
        scene.status.last_exit = Some(ExitInfo {
            at: t(0) - Duration::from_secs(60),
            ..exit(ExitClass::Crash, Some(101), 0, false)
        });
        assert_eq!(scene.verdict().rule, 15);
    }

    #[test]
    fn low_disk_or_memory_leaves_the_running_problems_their_verdict() {
        // No peers for two minutes: rule 8.
        let no_peers = || {
            let mut scene = Scene::syncing(600);
            scene.peers_from(470, 0);
            scene
        };
        assert_eq!(no_peers().verdict().rule, 8);
        // 15 GB free of 1 TB is low, but it is not why there are no peers.
        let mut scene = no_peers();
        scene.disk(400, 600, |_| 15_000_000_000);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (8, Level::Problem));
        // Nor is 9 % of the memory available for 5 min, usual during a Mainnet sync.
        let mut scene = no_peers();
        scene.sampled(200, 600, 1_546_188_227);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (8, Level::Problem));
        // A disk under 2 GB is the cause, as is exhausted memory.
        let mut scene = no_peers();
        scene.disk(570, 600, |_| 1_400_000_000);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (19, Level::Problem));
        let mut scene = no_peers();
        scene.sampled(200, 600, 644_245_094);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (20, Level::Problem));
        // Low space comes after a restart from a crash, and before the chain that may not fit
        // and the end of support's warning.
        let mut scene = Scene::syncing(1200);
        scene.metrics = Some(metrics(1200, &[(names::DISK_BYTES, 248_300_000_000.0)]));
        scene.disk(1100, 1200, |_| 15_000_000_000);
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(1200 + 10 * 86_400),
        });
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (19, Level::Attention));
        scene.status.last_exit = Some(ExitInfo {
            at: t(0) - Duration::from_secs(60),
            ..exit(ExitClass::Crash, Some(101), 0, false)
        });
        assert_eq!(scene.verdict().rule, 15);
    }

    #[test]
    fn ordering_puts_the_cause_first() {
        // A failed process with a stale RPC and a stall in the data: the failure.
        let mut scene = Scene::syncing(900);
        scene.frozen_from(0);
        scene.now = t(1200);
        scene.status.phase = Phase::Failed {
            class: ExitClass::Crash,
        };
        assert_eq!(scene.verdict().rule, 2);
        // Running with a stale RPC and no peers in the samples: the silent RPC.
        scene.status.phase = Phase::Running;
        scene.peers_from(0, 0);
        assert_eq!(scene.verdict().rule, 7);
        // Fresh RPC, no peers, stalled: no peers.
        scene.now = t(900);
        assert_eq!(scene.verdict().rule, 8);
        // Peers back: the stall.
        scene.peers_from(0, 12);
        assert_eq!(scene.verdict().rule, 9);
        // A stall beats an urgent end of support, which beats few peers, which beats errors.
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(900 + 86_400),
        });
        assert_eq!(scene.verdict().rule, 9);
        let mut scene = Scene::syncing(900);
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(900 + 86_400),
        });
        scene.peers_from(0, 1);
        scene.insights = insights(&[
            tracing_started(0, 1),
            line(1, 890, LogLevel::Error, "t", "block download failed"),
        ]);
        assert_eq!(scene.verdict().rule, 11);
        scene.stats.as_mut().unwrap().eos = None;
        assert_eq!(scene.verdict().rule, 12);
        scene.peers_from(0, 12);
        assert_eq!(scene.verdict().rule, 14);
    }

    #[test]
    fn text_helpers() {
        assert_eq!(humantime_secs("5s"), Some(5));
        assert_eq!(humantime_secs("7m 2s"), Some(422));
        assert_eq!(humantime_secs("1h 2m 3s"), Some(3723));
        assert_eq!(humantime_secs("2days 3h"), Some(2 * 86_400 + 3 * 3600));
        assert_eq!(humantime_secs("350ms"), Some(0));
        assert_eq!(humantime_secs(""), None);
        assert_eq!(humantime_secs("soon"), None);
        assert_eq!(humantime_secs("5 s"), None);
        assert_eq!(sentence("zebrad crashed"), "zebrad crashed");
        assert_eq!(sentence("a port zebrad needs"), "A port zebrad needs");
        assert_eq!(sentence(""), "");
        assert_eq!(first_line("one\ntwo"), "one");
        assert_eq!(log_filter(None, "panicked"), "panicked");
        assert_eq!(log_filter(Some("  \n"), "panicked"), "panicked");
        assert_eq!(log_filter(Some(&"x".repeat(80)), ""), "x".repeat(60));
        assert_eq!(peers_text(1), "1 peer");
        assert_eq!(crashes_text(2), "2 crashes");
        // A run's time: everything without a start, else from the start less the slack.
        assert!(this_run(None, t(0)));
        assert!(this_run(Some(t(10)), t(10)));
        assert!(this_run(Some(t(10)), t(8)), "within the slack");
        assert!(!this_run(Some(t(10)), t(7)));
        assert_eq!(Level::Neutral.word(), None);
        assert_eq!(Level::Attention.word(), Some("Attention"));
        assert_eq!(Action::StartKillingStale.label(), "Stop it and start");
    }

    #[test]
    fn summary_has_the_resource_lines() {
        let mut scene = Scene::syncing(1200);
        scene.sampled(1100, 1200, 5_046_586_573);
        let summary = scene.summary();
        let lines: Vec<&str> = summary.lines().collect();
        let at = lines
            .iter()
            .position(|line| line.starts_with("Resources: "))
            .expect("a resources line");
        assert_eq!(
            &lines[at - 1..=at + 2],
            [
                "Mempool: 24 transactions",
                "Resources: 5.6 cores (70 % of 8) · 6.1 GiB, peak 6.4 GiB · 1 process · Disk I/O 35.0 MB/s read, 95.0 MB/s written",
                "This computer: 8 CPUs, 81 % busy · 16 GiB, 4.7 GiB available · swap 0.3 of 2 GiB",
                "Ports: RPC 127.0.0.1:8232 · metrics 127.0.0.1:9999",
            ]
        );
        // Stopped: the last run, and the computer as it is.
        scene.status.phase = Phase::Stopped;
        scene.status.pid = None;
        scene.resources = None;
        let summary = scene.summary();
        assert!(
            summary.contains(
                "Resources: last run: average 5.6 cores · peak 6.4 GiB · read 42.0 GB, wrote 114.0 GB · 20 min\n"
            ),
            "{summary}"
        );
        // Running on after the resource reader panicked: not measured, as the card says, and
        // not a last run.
        let mut scene = Scene::syncing(1200);
        scene.sampled(1100, 1200, 5_046_586_573);
        scene.resources = None;
        assert_eq!(scene.status.pid, Some(4242));
        let summary = scene.summary();
        assert!(
            summary.contains("Resources: Not measured until zebrad's next run\n"),
            "{summary}"
        );
        assert!(!summary.contains("last run"), "{summary}");
        // Nothing measured: no lines.
        let summary = Scene::syncing(1200).summary();
        assert!(!summary.contains("Resources:"), "{summary}");
        assert!(!summary.contains("This computer:"), "{summary}");
    }

    #[test]
    fn summary_lists_the_facts_with_local_times() {
        let mut scene = Scene::syncing(1200);
        scene.status.last_exit = Some(ExitInfo {
            at: t(0) - Duration::from_secs(60),
            ..exit(ExitClass::Crash, Some(101), 0, false)
        });
        scene.stats.as_mut().unwrap().eos = Some(EosInfo {
            block_height: 3_160_000,
            estimated_time: t(1200 + 40 * 86_400),
        });
        scene.metrics = Some(metrics(
            1200,
            &[
                (names::READY_PEERS, 11.0),
                (names::CHECKPOINT_HEIGHT, 2_950_000.0),
                (names::MEMPOOL_BYTES, 44_400.0),
                (names::DISK_BYTES, 312_400_000_000.0),
            ],
        ));
        scene.insights = insights(&[
            tracing_started(0, 1),
            line(
                1,
                3,
                LogLevel::Info,
                "zebrad::commands::start",
                "Starting zebrad",
            ),
            line(
                2,
                500,
                LogLevel::Error,
                "zebrad::components::sync",
                "block download failed hash=block::Hash(\"abc\")",
            ),
            line(
                3,
                510,
                LogLevel::Error,
                "zebrad::components::sync",
                "block download failed hash=block::Hash(\"abc\")",
            ),
            // A newer WARN in the same minute: listed after the ERROR, as the card does.
            line(
                4,
                515,
                LogLevel::Warn,
                "zebra_network::peer_set::set",
                "dropping stalled peer addr=203.0.113.5:8233",
            ),
        ]);
        let summary = scene.summary();
        let expected = "\
Zeal · 23 Oct, 19:20
Verdict: Attention · Restarted after a crash
  zebrad crashed 21 min ago · thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:
Versions: Zeal 0.2.0 · zebrad 7.0.0 · chain main
Phase: Running since 23 Oct, 19:00 (pid 4242)
Last exit: zebrad crashed (code 101), 23 Oct, 18:59 · thread 'tokio-rt-worker' panicked at zebrad/src/x.rs:38:27:
Sync: 2,951,912 of 3,120,000 · 94.6 % · 96 blocks/min · about 29 h left · last block 23 Oct, 19:20 · checkpoints verified to 2,950,000 · RPC answered 23 Oct, 19:20
Peers: 12 peers · 11 ready
Mempool: 24 transactions · 44.4 kB
Chain size: 312.4 GB
Ports: RPC 127.0.0.1:8232 · metrics 127.0.0.1:9999
End of support: block 3,160,000, about 2 Dec 2026 (in 40 days)
Recent problems:
  23 Oct, 19:08 ERROR zebrad::components::sync · block download failed hash=block::Hash(\"abc\") ×2
  23 Oct, 19:08 WARN zebra_network::peer_set::set · dropping stalled peer addr=203.0.113.5:8233
This run:
  23 Oct, 19:08 ERROR: block download failed ×2
  23 Oct, 19:00 zebrad started
";
        assert_eq!(summary, expected);
        // The checkpoint gauge far behind the height, with the final checkpoint logged: full
        // validation, as the hero and the Chain card say, not a verifier still at work.
        scene.metrics = Some(metrics(1200, &[(names::CHECKPOINT_HEIGHT, 2_500_000.0)]));
        scene.insights.ingest(
            &[line(
                5,
                60,
                LogLevel::Info,
                "zebra_consensus::checkpoint",
                "verified final checkpoint: starting full validation final_checkpoint_height=Height(2500000)",
            )],
            t(0),
        );
        let sync_line = scene
            .summary()
            .lines()
            .find(|line| line.starts_with("Sync: "))
            .map(str::to_owned)
            .unwrap();
        assert!(
            sync_line.contains(" · full validation since 23 Oct, 19:01 · "),
            "{sync_line}"
        );
        assert!(!sync_line.contains("checkpoints verified"));
        // Stopped before any answer: the shorter report.
        let mut scene = Scene::syncing(1200);
        scene.status = Status::default();
        scene.stats = None;
        scene.history = StatsHistory::default();
        scene.metrics = None;
        scene.insights = Insights::default();
        scene.update = None;
        let summary = scene.summary();
        assert_eq!(
            summary,
            "Zeal · 23 Oct, 19:20\nVerdict: Stopped\n  Not started yet\nPhase: Stopped\nSync: no answer from zebrad's RPC yet\nRecent problems: none in this session\n"
        );
        // Stopped after a short run: the last numbers, with nothing being estimated.
        let mut scene = Scene::syncing(20);
        scene.status = Status::default();
        scene.stats = None;
        scene.metrics = None;
        scene.now = t(1200);
        let sync_line = scene
            .summary()
            .lines()
            .find(|line| line.starts_with("Sync: "))
            .map(str::to_owned)
            .unwrap();
        assert_eq!(
            sync_line,
            "Sync: 2,950,024 of 3,120,000 · 94.5 % · last block 23 Oct, 19:00 · RPC answered 23 Oct, 19:00"
        );
    }

    /// The height of a checkpoint sync at 250 blocks/s, `secs` after the start.
    fn checkpoint_sync_height(secs: u64) -> u64 {
        2_000_000 + 250 * secs
    }

    /// That sync's tip, read every 10 s from 900 s to 1,230 s after the start.
    fn checkpoint_sync() -> StatsHistory {
        let mut history = StatsHistory::default();
        for secs in (900..=1_230).step_by(10) {
            history.push(&stats(secs, checkpoint_sync_height(secs), 12));
        }
        history
    }

    /// The metrics are read every 30 s and the tip every 10 s: a checkpoint height is judged
    /// against the height when it was read, not against a tip up to 30 s newer, which a fast
    /// checkpoint sync puts more than [`CHECKPOINT_NEAR_BLOCKS`] ahead.
    #[test]
    fn checkpoints_are_compared_with_the_height_at_their_read() {
        let history = checkpoint_sync();
        let (read, newest) = (checkpoint_sync_height(1_200), checkpoint_sync_height(1_230));
        assert!(newest - (read - 1_000) > CHECKPOINT_NEAR_BLOCKS);
        let at_work = |checkpoint, history: &StatsHistory| {
            checkpoint_at_work(checkpoint, t(1_200), history, newest)
        };
        assert_eq!(at_work(read - 1_000, &history), Some(read - 1_000));
        assert_eq!(
            at_work(read - CHECKPOINT_NEAR_BLOCKS, &history),
            Some(read - CHECKPOINT_NEAR_BLOCKS)
        );
        // Further behind at its read: the verifier has finished.
        assert_eq!(at_work(read - CHECKPOINT_NEAR_BLOCKS - 1, &history), None);
        // A checkpoint height ahead of the verified height is still the verifier at work.
        assert_eq!(at_work(read + 400, &history), Some(read + 400));
        // Without a sample, the newest height stands in.
        let empty = StatsHistory::default();
        assert_eq!(at_work(read - 1_000, &empty), None);
        assert_eq!(at_work(newest - 1_000, &empty), Some(newest - 1_000));
    }

    #[test]
    fn the_summary_names_the_checkpoints_of_a_metrics_read_30_s_old() {
        let mut scene = Scene::syncing(1_230);
        scene.stats = Some(stats(1_230, checkpoint_sync_height(1_230), 12));
        scene.history = checkpoint_sync();
        // Read at 1,200 s, 1,000 blocks behind the height then, and 8,500 behind the newest.
        assert_eq!(checkpoint_sync_height(1_200), 2_300_000);
        scene.metrics = Some(metrics(1_200, &[(names::CHECKPOINT_HEIGHT, 2_299_000.0)]));
        let summary = scene.summary();
        assert!(
            summary.contains(" · checkpoints verified to 2,299,000 · "),
            "{summary}"
        );
    }

    /// zebrad's own warning, which `getinfo.errors` keeps for the whole run, is not Zeal's
    /// calls failing (bugs-deferred row 6): the summary gives it as zebrad's, and a silent
    /// RPC's verdict does not give it as the reason.
    #[test]
    fn an_old_zebrad_warning_is_not_an_rpc_error() {
        let mut scene = Scene::syncing(600);
        scene.stats.as_mut().unwrap().warning = Some("some old warning".into());
        assert_eq!(scene.rpc_error, None);
        let summary = scene.summary();
        assert!(!summary.contains("Last RPC error"), "{summary}");
        assert!(
            summary.contains("\nzebrad reports: some old warning\n"),
            "{summary}"
        );
        // The answers go stale: the RPC is silent, and the warning is not why.
        scene.now = t(655);
        let verdict = scene.verdict();
        assert_eq!(verdict.rule, 7);
        assert_eq!(
            verdict.reason,
            "No answer for 55 s · zebrad is still running (pid 4242)"
        );
    }

    /// Zeal's calls fail before zebrad ever answered, as with a cookie it cannot read
    /// (bugs-deferred row 5): the tick brings the problem to the node's state, and the strip,
    /// the verdict and the summary show it with no statistics yet.
    #[test]
    fn an_rpc_problem_before_the_first_poll_is_shown() {
        let problem = RpcProblem {
            message: "could not read the RPC cookie /data/.cookie: permission denied".into(),
            since: t(5),
            failures: 4,
            kind: RpcProblemKind::Cookie,
        };
        let owner = Owner::new();
        let delivered = owner.with(|| {
            let node = NodeState::new_at(crate::node_state::placeholder(), t(0));
            node.apply_tick(NodeTick {
                id: node.id(),
                stats: None,
                details: None,
                rpc_error: Some(Some(problem.clone())),
                metrics: None,
                resources: None,
                ended: None,
                logs: None,
            });
            assert_eq!(node.stats.get_untracked(), None);
            node.rpc_error.get_untracked()
        });
        assert_eq!(delivered.as_ref(), Some(&problem));

        let mut scene = Scene::syncing(30);
        scene.stats = None;
        scene.history = StatsHistory::default();
        scene.rpc_error = delivered;
        let text = "Cannot read the RPC cookie · could not read the RPC cookie /data/.cookie: \
                    permission denied · 4 failed calls";
        assert_eq!(
            strip_error(&scene.status, scene.rpc_error.as_ref()),
            Some(("RPC error", text.to_owned()))
        );
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (17, Level::Neutral));
        assert_eq!(
            verdict.reason,
            "Waiting for zebrad's RPC · cannot read the RPC cookie · for 30 s"
        );
        let summary = scene.summary();
        assert!(
            summary.contains(&format!("\nLast RPC error: {text} · since 23 Oct, 19:00\n")),
            "{summary}"
        );
        scene.now = t(90);
        let verdict = scene.verdict();
        assert_eq!((verdict.rule, verdict.level), (7, Level::Attention));
        assert_eq!(
            verdict.reason,
            "Cannot read the RPC cookie · no answer for 1 min · zebrad is still running (pid 4242)"
        );
    }
}
