//! The range row (specification 3.4): the range control, which scopes the Dashboard's charts,
//! and the freshness sentence; and the blocks-per-minute figure the sync line and the verdict
//! share. The sentences are pure functions, tested natively.

use std::time::{Duration, SystemTime};

use launcher_types::Phase;
use leptos::prelude::*;

use crate::{
    charts::{phase_note, widgets::RangeControl},
    format::{named, relative},
    health::STALE_AFTER,
};
use launcher_types::thousands;

use super::{Dash, Icon};

/// The verdict rule that drives the Resources card's Memory tile's tone: the computer's memory
/// nearly exhausted or low (20).
pub const MEMORY_RULES: [u8; 1] = [20];

/// What the freshness sentence says and whether it warns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Freshness {
    pub icon: Option<Icon>,
    pub warning: bool,
    pub text: String,
}

/// The freshness sentence: when the RPC, the metrics page and the log last answered, against
/// `now`; a warning once the RPC is silent for [`STALE_AFTER`] while zebrad runs (the limit of
/// the verdict's rule 7, so the two agree). As rule 7's, the silence counts from the computer's
/// last wake from a sleep, `woke_at` (`AppState::woke_at`), at the earliest: nobody polled the
/// node across it. In any other phase, that phase's note and the last answer.
pub fn freshness(
    phase: &Phase,
    rpc_at: Option<SystemTime>,
    metrics_at: Option<SystemTime>,
    log_at: Option<SystemTime>,
    now: SystemTime,
    woke_at: Option<SystemTime>,
) -> Freshness {
    let plain = |text: String| Freshness {
        icon: None,
        warning: false,
        text,
    };
    if let Some(note) = phase_note(phase) {
        return plain(match rpc_at {
            Some(at) => format!("{note} · last answer {}", relative(at, now)),
            None => note.to_owned(),
        });
    }
    let Some(rpc_at) = rpc_at else {
        return plain("Waiting for the first answer".to_owned());
    };
    let since = |at: SystemTime| now.duration_since(at).unwrap_or(Duration::ZERO);
    let age = since(rpc_at);
    let age = woke_at.map_or(age, |woke| age.min(since(woke)));
    if age > STALE_AFTER {
        return Freshness {
            icon: Some(Icon::Warning),
            warning: true,
            text: format!("No RPC answer for {}", crate::format::rough_duration(age)),
        };
    }
    let mut parts = vec![format!("RPC answered {}", relative(rpc_at, now))];
    if let Some(at) = metrics_at {
        parts.push(format!("metrics {}", relative(at, now)));
    }
    if let Some(at) = log_at {
        parts.push(format!("log {}", relative(at, now)));
    }
    plain(parts.join(" · "))
}

/// A blocks-per-minute figure: whole with separators from 10 up, one decimal below (the
/// chain's own pace at the tip is under one block a minute). The status card's sync line and
/// the verdict's both show it, so a slow pace never reads "0".
pub fn rate_text(rate: f64) -> String {
    let rate = rate.max(0.0);
    if rate >= 9.95 {
        thousands(rate.round() as u64)
    } else {
        format!("{rate:.1}")
    }
}

/// The range control with the freshness sentence at its right.
#[component]
pub(super) fn RangeRow(dash: Dash) -> impl IntoView {
    let state = dash.state;
    let fresh = Memo::new(move |_| {
        let now = state.now.get();
        // A sample from before this run says nothing about this run's RPC: until the first
        // answer the sentence waits, as the verdict's rule 7 does.
        let started = state.node().status.with(|status| status.started_at);
        let rpc_at = dash
            .latest
            .get()
            .map(|sample| sample.at)
            .filter(|at| started.is_none_or(|started| *at >= started));
        let metrics_at = dash.metrics.get().map(|facts| facts.at);
        let log_at = state.node().insights.with(|insights| insights.last_at());
        state.node().status.with(|status| {
            let mut fresh = freshness(
                &status.phase,
                rpc_at,
                metrics_at,
                log_at,
                now,
                state.woke_at.get(),
            );
            fresh.text = named(&fresh.text, status.kind);
            fresh
        })
    });
    view! {
        <div class="dash-range-row">
            <RangeControl value=dash.range />
            <p class=move || {
                if fresh.with(|f| f.warning) { "dash-fresh dash-fresh-warning" } else { "dash-fresh" }
            }>
                {move || fresh.with(|f| f.icon).map(Icon::view)}
                <span>{move || fresh.with(|f| f.text.clone())}</span>
            </p>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn freshness_sentences() {
        let now = at(1000);
        let running = Phase::Running;
        let fresh = freshness(
            &running,
            Some(at(997)),
            Some(at(992)),
            Some(at(999)),
            now,
            None,
        );
        assert_eq!(
            fresh,
            Freshness {
                icon: None,
                warning: false,
                text: "RPC answered 3 s ago · metrics 8 s ago · log just now".into()
            }
        );
        // Sources that have not answered are left out.
        assert_eq!(
            freshness(&running, Some(at(997)), None, None, now, None).text,
            "RPC answered 3 s ago"
        );
        let stale = freshness(&running, Some(at(950)), Some(at(995)), None, now, None);
        assert!(stale.warning);
        assert_eq!(stale.icon, Some(Icon::Warning));
        assert_eq!(stale.text, "No RPC answer for 50 s");
        assert_eq!(
            freshness(&running, Some(at(955)), None, None, now, None).text,
            "RPC answered 45 s ago",
            "exactly the limit is not stale yet"
        );
        assert_eq!(
            freshness(&running, None, None, None, now, None).text,
            "Waiting for the first answer"
        );
        let stopped = freshness(&Phase::Stopped, Some(at(280)), None, None, now, None);
        assert!(!stopped.warning);
        assert_eq!(stopped.text, "zebrad is stopped · last answer 12 min ago");
        assert_eq!(
            freshness(&Phase::Stopped, None, None, None, now, None).text,
            "zebrad is stopped"
        );
        assert_eq!(
            freshness(&Phase::Starting, None, None, None, now, None).text,
            "zebrad is starting"
        );
        assert_eq!(
            freshness(&Phase::Stopping, Some(at(999)), None, None, now, None).text,
            "zebrad is stopping · last answer just now"
        );
        // Sweep 2 T1: after an 8 h sleep, the RPC's last answer from before it is 8 h old until
        // the monitor's first poll after the wake. Its silence counts from the wake, as rule 7's
        // does: no warning right after it, and one for a silence that goes on after it.
        let woke = at(1000 + 8 * 60 * 60);
        let after_wake = |secs: u64| {
            let now = woke + Duration::from_secs(secs);
            freshness(&running, Some(at(997)), None, None, now, Some(woke))
        };
        let said = |fresh: Freshness| (fresh.warning, fresh.text);
        assert_eq!(
            said(after_wake(5)),
            (false, "RPC answered 8 h ago".to_owned())
        );
        assert_eq!(
            said(after_wake(60)),
            (true, "No RPC answer for 1 min".to_owned())
        );
    }

    #[test]
    fn rates() {
        assert_eq!(rate_text(3_747.4), "3,747");
        assert_eq!(rate_text(10.0), "10");
        assert_eq!(rate_text(9.96), "10");
        assert_eq!(rate_text(0.84), "0.8");
        assert_eq!(rate_text(-2.0), "0.0");
    }
}
