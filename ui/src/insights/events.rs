//! The sentences of the "This run" timeline that do not come from zebrad's milestones: the
//! supervisor's typed events on its notes ([`launcher_types::SupervisorEvent`]), the status
//! changes the log cannot tell (a stale zebrad found), the updater's steps and the
//! configuration changes. Each happening has one source, so nothing is merged. Pure Rust,
//! tested natively.

use std::{
    mem::discriminant,
    time::{Duration, SystemTime},
};

use launcher_types::{
    ApplyError, ApplyOutcome, ExitClass, Status, StopHow, SupervisorEvent, UpdateInfo, UpdateState,
};

use crate::{
    format::{exit_class_text, exit_code_words, named, rough_duration},
    update_text::update_failure_title,
};

use super::{EventKind, Problem, ProblemLevel, RunEvent, Tone, fields::message_text};

/// Milestones this close together share one row.
pub const COLLAPSE_WINDOW: Duration = Duration::from_secs(2);

/// How many characters of a problem's message the timeline keeps.
const PROBLEM_CHARS: usize = 100;

fn event(at: SystemTime, kind: EventKind, text: impl Into<String>, tone: Tone) -> RunEvent {
    RunEvent {
        at,
        kind,
        text: text.into(),
        tone,
    }
}

/// How a run ended, as the supervisor's exit event told it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunExit {
    pub code: Option<i32>,
    pub class: ExitClass,
    /// A stop was requested before the exit.
    pub requested: bool,
}

/// A short name for how a run ended, for `zebrad exited: crash (code 101)`.
pub fn exit_words(class: ExitClass) -> &'static str {
    match class {
        ExitClass::Clean => "clean exit",
        ExitClass::ConfigError => "configuration rejected",
        ExitClass::EosHalt => "end of support reached",
        ExitClass::DbLocked => "state database locked",
        ExitClass::DbOpenFailed => "state database not opened",
        ExitClass::PortInUse => "port in use",
        ExitClass::SpawnFailed => "could not start",
        ExitClass::Crash => "crash",
    }
}

/// `clean exit (code 0)`, `crash (code 101)`, `crash (killed by a signal)`.
pub fn ending_words(class: ExitClass, code: Option<i32>) -> String {
    format!(
        "{} ({})",
        exit_words(class),
        exit_code_words(code, Some(class))
    )
}

/// A clean exit is neutral, a crash during a requested stop a warning, any other exit critical.
fn exit_tone(exit: RunExit) -> Tone {
    match exit.class {
        ExitClass::Clean => Tone::Neutral,
        _ if exit.requested => Tone::Warning,
        _ => Tone::Critical,
    }
}

/// The one line an earlier run gets: `Run 1 ended: SIGTERM` from zebrad's own signal line
/// (`signal`), else `Run 2 ended: crash (code 101)` from the supervisor's exit event.
pub fn earlier_run_event(
    number: usize,
    signal: Option<&str>,
    exit: Option<RunExit>,
    ended_at: SystemTime,
) -> RunEvent {
    let (text, tone) = match (signal, exit) {
        (Some(signal), _) => (format!("Run {number} ended: {signal}"), Tone::Neutral),
        (None, Some(exit)) => (
            format!(
                "Run {number} ended: {}",
                ending_words(exit.class, exit.code)
            ),
            exit_tone(exit),
        ),
        (None, None) => (format!("Run {number} ended"), Tone::Neutral),
    };
    event(ended_at, EventKind::EarlierRun, text, tone)
}

/// The timeline row of a supervisor event at `at`, told of zebrad: the caller names the
/// node's program ([`crate::format::named`]).
pub fn supervisor_event(supervisor: &SupervisorEvent, at: SystemTime) -> RunEvent {
    let ms = |ms: u64| rough_duration(Duration::from_millis(ms));
    match supervisor {
        SupervisorEvent::Started { pid } => event(
            at,
            EventKind::Started,
            format!("zebrad started (pid {pid})"),
            Tone::Neutral,
        ),
        SupervisorEvent::NotStarted { class, detail } => event(
            at,
            EventKind::Problem,
            if *class == ExitClass::SpawnFailed {
                format!("zebrad could not be started: {detail}")
            } else {
                format!("zebrad did not start: {}", exit_words(*class))
            },
            Tone::Critical,
        ),
        SupervisorEvent::StopRequested { how } => {
            let (text, tone) = match how {
                StopHow::Graceful => ("Stop requested (graceful)", Tone::Neutral),
                StopHow::Terminated => (
                    "Stop requested (hard stop: zebrad gets no shutdown)",
                    Tone::Warning,
                ),
                StopHow::Killed => (
                    "Stop requested; zebrad could not be asked to stop and was killed",
                    Tone::Warning,
                ),
                StopHow::AfterExit => ("Stop requested; zebrad is not restarted", Tone::Neutral),
            };
            event(at, EventKind::StopRequested, text, tone)
        }
        SupervisorEvent::KilledAfterGrace { grace_ms } => event(
            at,
            EventKind::Problem,
            format!(
                "zebrad did not stop within {} and was killed",
                ms(*grace_ms)
            ),
            Tone::Warning,
        ),
        SupervisorEvent::KillFailed { error } => event(
            at,
            EventKind::Problem,
            format!("zebrad could not be killed: {error}"),
            Tone::Critical,
        ),
        &SupervisorEvent::Exited {
            code,
            class,
            requested,
        } => event(
            at,
            EventKind::Exited,
            format!("zebrad exited: {}", ending_words(class, code)),
            exit_tone(RunExit {
                code,
                class,
                requested,
            }),
        ),
        SupervisorEvent::Restarting { delay_ms, crashes } => event(
            at,
            EventKind::Restarting,
            format!("Restarting in {} (crash {crashes})", ms(*delay_ms)),
            Tone::Warning,
        ),
        SupervisorEvent::NotRestarting { class } => event(
            at,
            EventKind::Problem,
            format!("Not restarting: {}", exit_class_text(*class)),
            Tone::Critical,
        ),
        SupervisorEvent::RestartCancelled => event(
            at,
            EventKind::Restarting,
            "Scheduled restart cancelled",
            Tone::Neutral,
        ),
        SupervisorEvent::StaleTerminated { pid } => event(
            at,
            EventKind::Started,
            format!("Stopped an earlier zebrad (pid {pid})"),
            Tone::Neutral,
        ),
    }
}

/// The events of a status change the UI observed that the log does not tell: a stale zebrad
/// found, dated `now`. Starts, stops, exits and restarts come from the supervisor's events in
/// the log ([`supervisor_event`]).
pub fn status_events(previous: &Status, next: &Status, now: SystemTime) -> Vec<RunEvent> {
    let mut events = Vec::new();
    if let Some(stale) = &next.stale
        && previous.stale.is_none()
    {
        events.push(event(
            now,
            EventKind::Problem,
            named(
                &format!("An earlier zebrad is still running (pid {})", stale.pid),
                next.kind,
            ),
            Tone::Warning,
        ));
    }
    events
}

/// The events of a change in what the updater reports: a step of the updater (found,
/// downloading, ready, installing, failed) or a new launcher version running. The first info
/// after loading describes a state, not a change, so `previous` `None` gives nothing.
pub fn update_events(
    previous: Option<&UpdateInfo>,
    next: &UpdateInfo,
    now: SystemTime,
) -> Vec<RunEvent> {
    let Some(previous) = previous else {
        return Vec::new();
    };
    let mut events = Vec::new();
    if previous.current_version != next.current_version {
        events.push(event(
            now,
            EventKind::Update,
            format!("Launcher updated to {}", next.current_version),
            Tone::Good,
        ));
    }
    if discriminant(&previous.state) == discriminant(&next.state) {
        return events;
    }
    match &next.state {
        UpdateState::Idle | UpdateState::Checking | UpdateState::UpToDate { .. } => {}
        UpdateState::Available { version, .. } => events.push(event(
            now,
            EventKind::Update,
            format!("Launcher update available: {version}"),
            Tone::Neutral,
        )),
        UpdateState::Downloading { version, .. } => events.push(event(
            now,
            EventKind::Update,
            format!("Downloading launcher {version}"),
            Tone::Neutral,
        )),
        UpdateState::ReadyToInstall { version, .. } => events.push(event(
            now,
            EventKind::Update,
            format!("Launcher {version} ready to install"),
            Tone::Neutral,
        )),
        UpdateState::Installing { version } => events.push(event(
            now,
            EventKind::Update,
            format!("Installing launcher {version}"),
            Tone::Neutral,
        )),
        UpdateState::Error { step, message, at } => events.push(event(
            *at,
            EventKind::Update,
            format!("{}: {message}", update_failure_title(*step)),
            Tone::Warning,
        )),
    }
    events
}

/// `zebrad.toml` was replaced outside the config editor's own save (a reset).
pub fn config_replaced_event(now: SystemTime) -> RunEvent {
    event(
        now,
        EventKind::ConfigApplied,
        "Configuration replaced",
        Tone::Neutral,
    )
}

/// The outcome of a save on the config editor.
pub fn config_outcome_event(outcome: &ApplyOutcome, now: SystemTime) -> RunEvent {
    match outcome {
        // The file is kept either way; a zebrad that did not start has its own events.
        ApplyOutcome::Applied { .. } | ApplyOutcome::NotStarted { .. } => event(
            now,
            EventKind::ConfigApplied,
            "Configuration applied",
            Tone::Neutral,
        ),
        ApplyOutcome::RolledBack { .. } => event(
            now,
            EventKind::ConfigRolledBack,
            "Configuration rolled back: zebrad rejected it",
            Tone::Warning,
        ),
    }
}

/// A save on the config editor that failed while the page showed another node, so it did not
/// show why: `Configuration change failed: <the launcher's message>`.
pub fn config_failure_event(error: &ApplyError, now: SystemTime) -> RunEvent {
    event(
        now,
        EventKind::ConfigFailed,
        format!("Configuration change failed: {}", error.message),
        Tone::Warning,
    )
}

/// A problem's first appearance in the current run as a timeline row:
/// `ERROR: block download failed ×3`.
pub fn problem_event(problem: &Problem) -> RunEvent {
    let text = message_text(&problem.sample);
    let text = if text.is_empty() {
        problem.sample.as_str()
    } else {
        text
    };
    // Only a cut message gets the ellipsis; the fields left off are not a cut.
    let truncated = text.chars().count() > PROBLEM_CHARS;
    let mut text: String = text.chars().take(PROBLEM_CHARS).collect();
    if truncated {
        text.push('…');
    }
    let mut text = format!("{}: {}", problem.level.label(), text.trim());
    if problem.run_count > 1 {
        text.push_str(&format!(" ×{}", problem.run_count));
    }
    let tone = match problem.level {
        ProblemLevel::Warn => Tone::Warning,
        ProblemLevel::Error | ProblemLevel::Stderr => Tone::Critical,
    };
    event(problem.run_first, EventKind::Problem, text, tone)
}

/// `Metrics opened` as `metrics opened` for the middle of a row; an acronym such as `RPC
/// opened` keeps its case.
pub fn lower_first(text: &str) -> String {
    let first_word = text.split(' ').next().unwrap_or(text);
    let acronym = first_word.chars().skip(1).any(char::is_uppercase);
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if !acronym => first.to_lowercase().chain(chars).collect(),
        _ => text.to_owned(),
    }
}

/// Folds milestones within [`COLLAPSE_WINDOW`] of a row's first into that row:
/// `Listening for peers · RPC opened · metrics opened`. `events` is oldest first; other kinds
/// pass through and end a group.
pub fn collapse_milestones(events: Vec<RunEvent>) -> Vec<RunEvent> {
    let mut out: Vec<RunEvent> = Vec::with_capacity(events.len());
    for event in events {
        if event.kind == EventKind::Milestone
            && let Some(last) = out.last_mut()
            && last.kind == EventKind::Milestone
            && event
                .at
                .duration_since(last.at)
                .is_ok_and(|gap| gap <= COLLAPSE_WINDOW)
        {
            last.text.push_str(" · ");
            last.text.push_str(&lower_first(&event.text));
            continue;
        }
        out.push(event);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use launcher_types::{
        ApplyErrorKind, ExitInfo, NodeKind, Phase, StaleProcessInfo, UpdateMode, UpdateStep,
    };

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn ev(secs: u64, kind: EventKind, text: &str) -> RunEvent {
        event(at(secs), kind, text, Tone::Neutral)
    }

    #[test]
    fn supervisor_events_become_rows() {
        let now = at(100);
        let exited = |code, class, requested| SupervisorEvent::Exited {
            code,
            class,
            requested,
        };
        let stop = |how| SupervisorEvent::StopRequested { how };
        let cases = [
            (
                SupervisorEvent::Started { pid: 4242 },
                EventKind::Started,
                "zebrad started (pid 4242)",
                Tone::Neutral,
            ),
            (
                stop(StopHow::Graceful),
                EventKind::StopRequested,
                "Stop requested (graceful)",
                Tone::Neutral,
            ),
            (
                stop(StopHow::Terminated),
                EventKind::StopRequested,
                "Stop requested (hard stop: zebrad gets no shutdown)",
                Tone::Warning,
            ),
            (
                stop(StopHow::Killed),
                EventKind::StopRequested,
                "Stop requested; zebrad could not be asked to stop and was killed",
                Tone::Warning,
            ),
            (
                stop(StopHow::AfterExit),
                EventKind::StopRequested,
                "Stop requested; zebrad is not restarted",
                Tone::Neutral,
            ),
            (
                exited(Some(0), ExitClass::Clean, true),
                EventKind::Exited,
                "zebrad exited: clean exit (code 0)",
                Tone::Neutral,
            ),
            (
                exited(Some(101), ExitClass::Crash, false),
                EventKind::Exited,
                "zebrad exited: crash (code 101)",
                Tone::Critical,
            ),
            (
                exited(None, ExitClass::Crash, true),
                EventKind::Exited,
                "zebrad exited: crash (killed by a signal)",
                Tone::Warning,
            ),
            (
                SupervisorEvent::Restarting {
                    delay_ms: 25_000,
                    crashes: 2,
                },
                EventKind::Restarting,
                "Restarting in 25 s (crash 2)",
                Tone::Warning,
            ),
            (
                SupervisorEvent::NotRestarting {
                    class: ExitClass::ConfigError,
                },
                EventKind::Problem,
                "Not restarting: zebrad rejected its configuration",
                Tone::Critical,
            ),
            (
                SupervisorEvent::RestartCancelled,
                EventKind::Restarting,
                "Scheduled restart cancelled",
                Tone::Neutral,
            ),
            (
                SupervisorEvent::StaleTerminated { pid: 1234 },
                EventKind::Started,
                "Stopped an earlier zebrad (pid 1234)",
                Tone::Neutral,
            ),
            (
                SupervisorEvent::NotStarted {
                    class: ExitClass::SpawnFailed,
                    detail: "No such file or directory (os error 2)".into(),
                },
                EventKind::Problem,
                "zebrad could not be started: No such file or directory (os error 2)",
                Tone::Critical,
            ),
            (
                SupervisorEvent::NotStarted {
                    class: ExitClass::PortInUse,
                    detail: "the RPC port is already in use by another program".into(),
                },
                EventKind::Problem,
                "zebrad did not start: port in use",
                Tone::Critical,
            ),
            (
                SupervisorEvent::KilledAfterGrace { grace_ms: 60_000 },
                EventKind::Problem,
                "zebrad did not stop within 1 min and was killed",
                Tone::Warning,
            ),
            (
                SupervisorEvent::KillFailed {
                    error: "permission denied".into(),
                },
                EventKind::Problem,
                "zebrad could not be killed: permission denied",
                Tone::Critical,
            ),
        ];
        for (supervisor, kind, text, tone) in cases {
            let event = supervisor_event(&supervisor, now);
            assert_eq!(event.kind, kind, "{supervisor:?}");
            assert_eq!(event.text, text, "{supervisor:?}");
            assert_eq!(event.tone, tone, "{supervisor:?}");
            assert_eq!(event.at, now);
        }
        // A delay under a second reads as one.
        let soon = SupervisorEvent::Restarting {
            delay_ms: 1500,
            crashes: 1,
        };
        assert_eq!(
            supervisor_event(&soon, now).text,
            "Restarting in 1 s (crash 1)"
        );
    }

    #[test]
    fn the_status_only_adds_what_the_log_cannot_tell() {
        let now = at(100);
        let stopped = Status::default();
        assert!(status_events(&stopped, &stopped, now).is_empty());
        // Starts, stops, exits and backoffs are the supervisor's events in the log.
        let running = Status {
            phase: Phase::Running,
            pid: Some(7),
            started_at: Some(at(10)),
            run: 1,
            ..Status::default()
        };
        assert!(status_events(&stopped, &running, now).is_empty());
        let backoff = Status {
            phase: Phase::Backoff {
                until: at(125),
                crashes: 2,
            },
            last_exit: Some(ExitInfo {
                code: Some(101),
                class: ExitClass::Crash,
                detail: None,
                at: at(99),
                requested: false,
                spawned: true,
            }),
            ..Status::default()
        };
        assert!(status_events(&running, &backoff, now).is_empty());
        // A stale zebrad found; its removal says nothing.
        let stale = Status {
            stale: Some(StaleProcessInfo {
                pid: 1234,
                binary: "/opt/zebrad".into(),
            }),
            ..Status::default()
        };
        let events = status_events(&stopped, &stale, now);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Problem);
        assert_eq!(
            events[0].text,
            "An earlier zebrad is still running (pid 1234)"
        );
        assert_eq!(events[0].tone, Tone::Warning);
        assert!(status_events(&stale, &stopped, now).is_empty());
        // Told of the node's program.
        let zakura = Status {
            kind: NodeKind::Zakura,
            ..stale
        };
        assert_eq!(
            status_events(&stopped, &zakura, now)[0].text,
            "An earlier zakurad is still running (pid 1234)"
        );
    }

    fn info(state: UpdateState, version: &str) -> UpdateInfo {
        UpdateInfo {
            state,
            mode: UpdateMode::Notify,
            current_version: version.into(),
            last_successful_check: None,
            stale_check_warning: false,
            can_install: true,
            releases_url: String::new(),
            health_failure: None,
        }
    }

    #[test]
    fn updater_steps_become_events() {
        let now = at(100);
        let idle = info(UpdateState::Idle, "0.1.0");
        let available = info(
            UpdateState::Available {
                version: "0.2.0".into(),
                notes: None,
                pub_date: None,
            },
            "0.1.0",
        );
        // The first info is a state, not a change.
        assert!(update_events(None, &available, now).is_empty());
        assert!(update_events(Some(&idle), &info(UpdateState::Checking, "0.1.0"), now).is_empty());
        let events = update_events(Some(&idle), &available, now);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Update);
        assert_eq!(events[0].text, "Launcher update available: 0.2.0");
        let downloading = |downloaded| {
            info(
                UpdateState::Downloading {
                    version: "0.2.0".into(),
                    downloaded,
                    total: Some(100),
                },
                "0.1.0",
            )
        };
        let events = update_events(Some(&available), &downloading(0), now);
        assert_eq!(events[0].text, "Downloading launcher 0.2.0");
        // Progress keeps the state: no event per chunk.
        assert!(update_events(Some(&downloading(0)), &downloading(50), now).is_empty());
        let ready = |countdown| {
            info(
                UpdateState::ReadyToInstall {
                    version: "0.2.0".into(),
                    countdown_secs: countdown,
                },
                "0.1.0",
            )
        };
        let events = update_events(Some(&downloading(100)), &ready(Some(60)), now);
        assert_eq!(events[0].text, "Launcher 0.2.0 ready to install");
        assert!(update_events(Some(&ready(Some(60))), &ready(Some(59)), now).is_empty());
        let installing = info(
            UpdateState::Installing {
                version: "0.2.0".into(),
            },
            "0.1.0",
        );
        let events = update_events(Some(&ready(None)), &installing, now);
        assert_eq!(events[0].text, "Installing launcher 0.2.0");
        let failed = info(
            UpdateState::Error {
                step: UpdateStep::Check,
                message: "could not fetch latest.json".into(),
                at: at(95),
            },
            "0.1.0",
        );
        let events = update_events(Some(&info(UpdateState::Checking, "0.1.0")), &failed, now);
        assert_eq!(
            events[0].text,
            "Launcher update check failed: could not fetch latest.json"
        );
        assert_eq!(events[0].tone, Tone::Warning);
        assert_eq!(events[0].at, at(95));
        let failed = info(
            UpdateState::Error {
                step: UpdateStep::Download,
                message: "connection reset".into(),
                at: at(95),
            },
            "0.1.0",
        );
        let events = update_events(Some(&downloading(100)), &failed, now);
        assert_eq!(events[0].text, "Launcher update failed: connection reset");
        // The new version running: the update landed.
        let events = update_events(Some(&installing), &info(UpdateState::Idle, "0.2.0"), now);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "Launcher updated to 0.2.0");
        assert_eq!(events[0].tone, Tone::Good);
        assert!(
            update_events(
                Some(&idle),
                &info(UpdateState::UpToDate { checked_at: now }, "0.1.0"),
                now
            )
            .is_empty()
        );
    }

    #[test]
    fn config_and_problem_events() {
        let now = at(100);
        let replaced = config_replaced_event(now);
        assert_eq!(replaced.kind, EventKind::ConfigApplied);
        assert_eq!(replaced.text, "Configuration replaced");
        for outcome in [
            ApplyOutcome::Applied { restarted: true },
            ApplyOutcome::NotStarted {
                error: "zebrad is still starting".into(),
            },
        ] {
            let applied = config_outcome_event(&outcome, now);
            assert_eq!(applied.kind, EventKind::ConfigApplied);
            assert_eq!(applied.text, "Configuration applied");
        }
        let rolled_back = config_outcome_event(
            &ApplyOutcome::RolledBack {
                error: "bad key".into(),
            },
            now,
        );
        assert_eq!(rolled_back.kind, EventKind::ConfigRolledBack);
        assert_eq!(
            rolled_back.text,
            "Configuration rolled back: zebrad rejected it"
        );
        assert_eq!(rolled_back.tone, Tone::Warning);
        let failed = config_failure_event(
            &ApplyError {
                kind: ApplyErrorKind::Io,
                message: "zebrad refused the new configuration (bad key), and the previous one could not be restored: disk full".into(),
            },
            now,
        );
        assert_eq!(failed.kind, EventKind::ConfigFailed);
        assert_eq!(
            failed.text,
            "Configuration change failed: zebrad refused the new configuration (bad key), and the previous one could not be restored: disk full"
        );
        assert_eq!(failed.tone, Tone::Warning);

        let problem = Problem {
            level: ProblemLevel::Error,
            target: Some("zebrad::components::sync".into()),
            pattern: "block download failed hash=_".into(),
            sample: "block download failed hash=block::Hash(\"abc\")".into(),
            count: 7,
            run_count: 3,
            first: at(20),
            run_first: at(50),
            last: at(90),
            last_seq: 9,
        };
        let event = problem_event(&problem);
        assert_eq!(event.kind, EventKind::Problem);
        assert_eq!(event.text, "ERROR: block download failed ×3");
        assert_eq!(event.tone, Tone::Critical);
        assert_eq!(
            event.at,
            at(50),
            "dated at the first appearance in this run"
        );
        // A short message with long fields is whole: no ellipsis for the fields left off.
        let long_fields = Problem {
            sample: format!(
                "block download failed hash=block::Hash(\"{}\") height=Height(2950000) error=timeout",
                "0".repeat(64)
            ),
            ..problem.clone()
        };
        assert_eq!(
            problem_event(&long_fields).text,
            "ERROR: block download failed ×3"
        );
        let stderr = Problem {
            level: ProblemLevel::Stderr,
            sample: "thread 'main' panicked at x.rs:1:1:".into(),
            count: 1,
            run_count: 1,
            ..problem.clone()
        };
        assert_eq!(
            problem_event(&stderr).text,
            "stderr: thread 'main' panicked at x.rs:1:1:"
        );
        let warn = Problem {
            level: ProblemLevel::Warn,
            sample: format!("{} tail=1", "w".repeat(150)),
            count: 1,
            run_count: 1,
            ..problem
        };
        let event = problem_event(&warn);
        assert_eq!(event.tone, Tone::Warning);
        assert!(event.text.starts_with("WARN: www"));
        assert!(event.text.ends_with('…'), "{}", event.text);
        assert_eq!(
            event.text.chars().count(),
            "WARN: ".len() + PROBLEM_CHARS + 1
        );
    }

    #[test]
    fn earlier_runs_get_one_line() {
        let crash = RunExit {
            code: Some(101),
            class: ExitClass::Crash,
            requested: false,
        };
        let event = earlier_run_event(2, None, Some(crash), at(5));
        assert_eq!(event.kind, EventKind::EarlierRun);
        assert_eq!(event.text, "Run 2 ended: crash (code 101)");
        assert_eq!(event.tone, Tone::Critical);
        assert_eq!(event.at, at(5));
        // zebrad's own signal line says more than the exit it led to.
        let event = earlier_run_event(1, Some("SIGTERM"), Some(crash), at(5));
        assert_eq!(event.text, "Run 1 ended: SIGTERM");
        assert_eq!(event.tone, Tone::Neutral);
        assert_eq!(earlier_run_event(3, None, None, at(5)).text, "Run 3 ended");
        let clean = RunExit {
            code: Some(0),
            class: ExitClass::Clean,
            requested: true,
        };
        assert_eq!(
            earlier_run_event(4, None, Some(clean), at(5)).text,
            "Run 4 ended: clean exit (code 0)"
        );
    }

    #[test]
    fn milestones_collapse_within_two_seconds() {
        assert_eq!(lower_first("Metrics opened"), "metrics opened");
        assert_eq!(lower_first("RPC opened"), "RPC opened");
        assert_eq!(lower_first("zebrad started"), "zebrad started");
        assert_eq!(lower_first(""), "");
        let events = vec![
            ev(0, EventKind::Started, "zebrad started (pid 1)"),
            ev(1, EventKind::Milestone, "State database opened"),
            ev(4, EventKind::Milestone, "Listening for peers"),
            ev(5, EventKind::Milestone, "RPC opened"),
            ev(6, EventKind::Milestone, "Metrics opened"),
            ev(
                7,
                EventKind::Milestone,
                "Initial peers connected (12 of 15)",
            ),
            ev(8, EventKind::Problem, "ERROR: x"),
            ev(8, EventKind::Milestone, "Mempool active"),
        ];
        let rows: Vec<String> = collapse_milestones(events)
            .into_iter()
            .map(|e| {
                format!(
                    "{} {}",
                    e.at.duration_since(UNIX_EPOCH).unwrap().as_secs(),
                    e.text
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                "0 zebrad started (pid 1)",
                "1 State database opened",
                // 6 is two seconds after 4; 7 is not.
                "4 Listening for peers · RPC opened · metrics opened",
                "7 Initial peers connected (12 of 15)",
                "8 ERROR: x",
                "8 Mempool active",
            ]
        );
    }
}
