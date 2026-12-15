//! A node's state in a few words, for the sidebar and the overview's cards: the same rule in
//! both places. Pure Rust, tested natively. The dashboard's full verdict is
//! [`crate::health`]; this is the line that fits beside a name.

use std::time::SystemTime;

use launcher_types::{NodeStats, Phase, Status};

use crate::{
    format::{exit_class_text, is_synced, named, relative, start_download, sync_percent},
    health::{RPC_SILENT_PROBLEM, STALE_AFTER},
};

/// How a node is doing, as a colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Running and where it should be.
    Ok,
    /// Running and working towards it: syncing, starting, stopping.
    Busy,
    /// Not running, by choice.
    Idle,
    /// Not running, or not well, against the user's wishes.
    Problem,
}

impl Tone {
    /// The CSS class of the status dot.
    pub fn class(self) -> &'static str {
        match self {
            Tone::Ok => "tone-ok",
            Tone::Busy => "tone-busy",
            Tone::Idle => "tone-idle",
            Tone::Problem => "tone-problem",
        }
    }
}

/// A node's state: a sentence for its card and a word or two for the sidebar.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub tone: Tone,
    /// "Syncing 94.5 %", "At the tip", "Stopped 2 days ago".
    pub text: String,
    /// "94 %", "at tip", "stopped".
    pub short: String,
    /// The sync progress as a percentage, for a meter: running nodes only.
    pub progress: Option<f64>,
}

/// The summary of a node with `status` and its newest `stats`, at `now`, the computer having
/// last woken from a sleep at `woke_at` (`AppState::woke_at`).
pub fn summarize(
    status: &Status,
    stats: Option<&NodeStats>,
    now: SystemTime,
    woke_at: Option<SystemTime>,
) -> Summary {
    let summary = |tone, text: String, short: &str| Summary {
        tone,
        text,
        short: short.to_owned(),
        progress: None,
    };
    // A start that downloads its release is under way, in the stopped or failed phase it
    // waits in, as the verdict's rule 6.
    if let Some(tag) = start_download(status) {
        return summary(Tone::Busy, format!("Downloading {tag}"), "downloading");
    }
    match &status.phase {
        Phase::Running => running(stats, now, woke_at),
        Phase::Starting => summary(Tone::Busy, "Starting".into(), "starting"),
        Phase::Stopping => summary(Tone::Busy, "Stopping".into(), "stopping"),
        Phase::Backoff { .. } => summary(
            Tone::Problem,
            "Restarting after a crash".into(),
            "restarting",
        ),
        Phase::Failed { class } => {
            let mut why = named(exit_class_text(*class), status.kind);
            if let Some(first) = why.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            summary(Tone::Problem, why, "failed")
        }
        // A start refused while a zebrad from an earlier launcher run still holds the node,
        // as the verdict's rule 5: Start is refused again until that zebrad exits.
        Phase::Stopped if status.stale.is_some() => summary(
            Tone::Problem,
            named("An earlier zebrad is still running", status.kind),
            "blocked",
        ),
        Phase::Stopped => {
            let text = match &status.last_exit {
                Some(exit) => format!("Stopped {}", relative(exit.at, now)),
                None => "Stopped".to_owned(),
            };
            summary(Tone::Idle, text, "stopped")
        }
    }
}

fn running(stats: Option<&NodeStats>, now: SystemTime, woke_at: Option<SystemTime>) -> Summary {
    let Some(stats) = stats else {
        return Summary {
            tone: Tone::Busy,
            text: "Running, waiting for its RPC".to_owned(),
            short: "running".to_owned(),
            progress: None,
        };
    };
    // The monitor keeps the last answer when a poll fails: an old one is the dashboard's
    // rule 7, a warning after 30 s and a problem after 5 min, not the progress it froze at.
    // A sample stamped ahead of the clock is fresh. The age counts from the computer's last
    // wake at the earliest, as the verdict's does: the monitor polls again within 10 s of it.
    let since = |at: SystemTime| now.duration_since(at).unwrap_or_default();
    let age = since(stats.updated_at);
    let age = woke_at.map_or(age, |woke| age.min(since(woke)));
    if age > STALE_AFTER {
        let tone = if age >= RPC_SILENT_PROBLEM {
            Tone::Problem
        } else {
            Tone::Busy
        };
        return Summary {
            tone,
            text: "RPC not answering".to_owned(),
            short: "no answer".to_owned(),
            progress: None,
        };
    }
    let percent = sync_percent(stats.verification_progress);
    // Rounded down to the tenth, like the dashboard's hero, so 99.97 % never reads 100.0 %
    // before the tip.
    let tenths = (percent * 10.0 + 1e-6).floor() / 10.0;
    if is_synced(stats.verification_progress) {
        Summary {
            tone: Tone::Ok,
            text: "At the tip".to_owned(),
            short: "at tip".to_owned(),
            progress: Some(percent),
        }
    } else {
        Summary {
            tone: Tone::Busy,
            text: format!("Syncing {tenths:.1} %"),
            short: format!("{} %", percent.floor()),
            progress: Some(percent),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use launcher_types::{ExitClass, ExitInfo, NodeKind, StaleProcessInfo};

    use super::*;

    fn stats(progress: f64) -> NodeStats {
        NodeStats {
            best: None,
            height: 100,
            estimated_height: 120,
            verification_progress: progress,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: SystemTime::UNIX_EPOCH,
        }
    }

    fn status(phase: Phase) -> Status {
        Status {
            phase,
            ..Status::default()
        }
    }

    const NOW: SystemTime = SystemTime::UNIX_EPOCH;

    #[test]
    fn a_running_full_node_says_how_far_it_is() {
        let syncing = summarize(&status(Phase::Running), Some(&stats(0.9456)), NOW, None);
        assert_eq!(
            (syncing.tone, syncing.text.as_str()),
            (Tone::Busy, "Syncing 94.5 %")
        );
        let almost = summarize(&status(Phase::Running), Some(&stats(0.999_7)), NOW, None);
        assert_eq!(
            almost.text, "Syncing 99.9 %",
            "never 100.0 % before the tip"
        );
        assert_eq!(syncing.short, "94 %");
        assert!(syncing.progress.is_some_and(|p| (p - 94.56).abs() < 1e-9));
        let tip = summarize(&status(Phase::Running), Some(&stats(1.0)), NOW, None);
        assert_eq!((tip.tone, tip.short.as_str()), (Tone::Ok, "at tip"));
        let silent = summarize(&status(Phase::Running), None, NOW, None);
        assert_eq!(silent.tone, Tone::Busy);
        assert_eq!(silent.progress, None);
    }

    #[test]
    fn a_running_full_node_whose_rpc_went_quiet_says_so() {
        let running = status(Phase::Running);
        let at =
            |progress, age: Duration| summarize(&running, Some(&stats(progress)), NOW + age, None);
        let fresh = at(1.0, Duration::from_secs(20));
        assert_eq!((fresh.tone, fresh.text.as_str()), (Tone::Ok, "At the tip"));
        // Older than rule 7's 30 s: a warning, like the dashboard's verdict.
        let quiet = at(0.451, STALE_AFTER + Duration::from_secs(1));
        assert_eq!(
            (quiet.tone, quiet.text.as_str(), quiet.progress),
            (Tone::Busy, "RPC not answering", None)
        );
        // Five minutes and more: a problem, like the verdict.
        let silent = at(1.0, RPC_SILENT_PROBLEM + Duration::from_secs(60));
        assert_eq!(
            (silent.tone, silent.text.as_str(), silent.progress),
            (Tone::Problem, "RPC not answering", None)
        );
        assert_eq!(silent.short, "no answer");
        // A sample stamped ahead of the clock is fresh, not silent.
        let mut ahead = stats(1.0);
        ahead.updated_at = NOW + Duration::from_secs(600);
        let skewed = summarize(&running, Some(&ahead), NOW, None);
        assert_eq!(skewed.tone, Tone::Ok);
    }

    /// Sweep 2 T1: after an 8 h sleep, the statistics from before it are 8 h old until the
    /// monitor's first poll after the wake, and the sidebar's dot turned red. Their age counts
    /// from the wake, so a silence after it still shows.
    #[test]
    fn a_sleep_is_not_a_silent_rpc() {
        let running = status(Phase::Running);
        let woke = NOW + Duration::from_secs(8 * 60 * 60);
        let at = |since_wake: Duration| {
            let summary = summarize(&running, Some(&stats(1.0)), woke + since_wake, Some(woke));
            (summary.tone, summary.text)
        };
        assert_eq!(
            at(Duration::from_secs(5)),
            (Tone::Ok, "At the tip".to_owned())
        );
        assert_eq!(
            at(RPC_SILENT_PROBLEM),
            (Tone::Problem, "RPC not answering".to_owned())
        );
    }

    #[test]
    fn a_stopped_or_failed_node_says_why() {
        let mut stopped = status(Phase::Stopped);
        stopped.last_exit = Some(ExitInfo {
            code: Some(0),
            class: ExitClass::Clean,
            detail: None,
            at: NOW,
            requested: true,
            spawned: true,
        });
        let later = NOW + Duration::from_secs(2 * 86_400 + 60);
        let summary = summarize(&stopped, None, later, None);
        assert_eq!(
            (summary.tone, summary.text.as_str()),
            (Tone::Idle, "Stopped 2 days ago")
        );
        let failed = summarize(
            &status(Phase::Failed {
                class: ExitClass::PortInUse,
            }),
            None,
            NOW,
            None,
        );
        assert_eq!(failed.tone, Tone::Problem);
        assert_eq!(failed.text, "A port zebrad needs is already in use");
        assert_eq!(
            summarize(
                &status(Phase::Backoff {
                    until: NOW,
                    crashes: 2
                }),
                None,
                NOW,
                None
            )
            .short,
            "restarting"
        );
    }

    /// Sweep 2 T14: a start that downloads its release, its phase still stopped or failed,
    /// read "Stopped" or the old failure on the sidebar and the overview's card, beside the
    /// card's Stop button.
    #[test]
    fn a_start_that_downloads_its_release_is_busy() {
        let failed = Phase::Failed {
            class: ExitClass::Crash,
        };
        for phase in [Phase::Stopped, failed] {
            let downloading = Status {
                downloading: Some("v1.9.1".into()),
                ..status(phase)
            };
            let summary = summarize(&downloading, None, NOW, None);
            assert_eq!(
                (summary.tone, summary.text.as_str(), summary.short.as_str()),
                (Tone::Busy, "Downloading v1.9.1", "downloading")
            );
        }
    }

    /// Sweep 4 V1: a start refused because a zebrad from an earlier launcher run still holds
    /// the node leaves it stopped, with the status naming that zebrad. The sidebar, the
    /// overview's card and the node's header read it as an idle "Stopped", where its
    /// Dashboard's verdict (rule 5) says an earlier zebrad is still running.
    #[test]
    fn a_node_an_earlier_run_still_holds_is_a_problem() {
        let held = Status {
            stale: Some(StaleProcessInfo {
                pid: 4242,
                binary: "/opt/zebrad".into(),
            }),
            ..status(Phase::Stopped)
        };
        let summary = summarize(&held, None, NOW, None);
        assert_eq!(
            (summary.tone, summary.text.as_str(), summary.short.as_str()),
            (
                Tone::Problem,
                "An earlier zebrad is still running",
                "blocked"
            )
        );
        let zakura = Status {
            kind: NodeKind::Zakura,
            ..held
        };
        assert_eq!(
            summarize(&zakura, None, NOW, None).text,
            "An earlier zakurad is still running"
        );
    }
}
