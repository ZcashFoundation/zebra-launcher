//! When to restart zebrad after an unexpected exit, and when to revive a node that gave up.

use std::time::{Duration, Instant};

use launcher_types::ExitClass;

/// Restart policy parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Delay before the first restart; doubles on each consecutive crash.
    pub initial_backoff: Duration,
    /// Cap on the doubling delay.
    pub max_backoff: Duration,
    /// Crashes within this window count towards `max_crashes`, and a run that
    /// lasts this long resets the backoff.
    pub window: Duration,
    /// Give up after this many crashes inside `window`.
    pub max_crashes: u32,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            window: Duration::from_secs(10 * 60),
            max_crashes: 5,
        }
    }
}

/// What to do after a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Restart after this delay.
    RestartAfter(Duration),
    /// Stop trying: either the cause is deterministic or crashes are too frequent.
    GiveUp,
}

/// Tracks recent crashes and decides whether to restart.
#[derive(Clone, Debug)]
pub struct RestartTracker {
    policy: RestartPolicy,
    crashes: Vec<Instant>,
}

impl RestartTracker {
    /// Creates a tracker with no crash history.
    pub fn new(policy: RestartPolicy) -> Self {
        Self {
            policy,
            crashes: Vec::new(),
        }
    }

    /// Records an unexpected exit at `now` and decides what to do next.
    pub fn on_exit(&mut self, class: ExitClass, now: Instant) -> Decision {
        if class.is_deterministic() {
            return Decision::GiveUp;
        }
        self.forget_old(now);
        self.crashes.push(now);
        let count = u32::try_from(self.crashes.len()).unwrap_or(u32::MAX);
        if count >= self.policy.max_crashes {
            return Decision::GiveUp;
        }
        let doublings = count.saturating_sub(1).min(16);
        let backoff = self
            .policy
            .initial_backoff
            .saturating_mul(1 << doublings)
            .min(self.policy.max_backoff);
        Decision::RestartAfter(backoff)
    }

    /// Call when a run has been healthy for the policy's window, or when the
    /// user started zebrad explicitly: the crash history no longer applies.
    pub fn reset(&mut self) {
        self.crashes.clear();
    }

    /// The number of crashes inside the window as of `now`.
    pub fn recent_crashes(&mut self, now: Instant) -> u32 {
        self.forget_old(now);
        u32::try_from(self.crashes.len()).unwrap_or(u32::MAX)
    }

    fn forget_old(&mut self, now: Instant) {
        let window = self.policy.window;
        self.crashes
            .retain(|at| now.saturating_duration_since(*at) <= window);
    }
}

/// When to start a node again after it gave up ([`crate::supervisor::SupervisorConfig::revive`]):
/// `first` after its first give-up, doubling at each further one up to `max`. A run that is
/// Running for [`REVIVE_RESET`] starts the doubling over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevivePolicy {
    /// The wait after the first give-up.
    pub first: Duration,
    /// Cap on the doubling wait.
    pub max: Duration,
}

impl Default for RevivePolicy {
    /// An hour, doubling to a day.
    fn default() -> Self {
        Self {
            first: Duration::from_secs(3_600),
            max: Duration::from_secs(24 * 3_600),
        }
    }
}

/// How long a run must be Running before its node's revives count from the first again.
pub const REVIVE_RESET: Duration = Duration::from_secs(3_600);

impl RevivePolicy {
    /// A tracker of the give-ups since the last reset: each one doubles the wait up to the cap,
    /// none is forgotten and none ends the revives. It keeps an instant per give-up, so at most
    /// one more a day at the default cap.
    pub fn tracker(&self) -> RestartTracker {
        RestartTracker::new(RestartPolicy {
            initial_backoff: self.first,
            max_backoff: self.max,
            window: Duration::MAX,
            max_crashes: u32::MAX,
        })
    }
}

/// Whether a node that gave up as `class` is revived: not after a clean exit, and not for a
/// configuration error or an end-of-support halt, which waiting cannot change. A port or a
/// database another program holds may be free again, and Zakura reports a held database as
/// `DbOpenFailed`.
pub fn revivable(class: ExitClass) -> bool {
    !matches!(
        class,
        ExitClass::Clean | ExitClass::ConfigError | ExitClass::EosHalt
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RestartPolicy {
        RestartPolicy {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(8),
            window: Duration::from_secs(600),
            max_crashes: 5,
        }
    }

    #[test]
    fn backoff_doubles_until_the_cap_then_gives_up() {
        let mut tracker = RestartTracker::new(policy());
        let start = Instant::now();
        let decisions: Vec<_> = (0..5)
            .map(|i| tracker.on_exit(ExitClass::Crash, start + Duration::from_secs(i)))
            .collect();
        assert_eq!(
            decisions,
            vec![
                Decision::RestartAfter(Duration::from_secs(1)),
                Decision::RestartAfter(Duration::from_secs(2)),
                Decision::RestartAfter(Duration::from_secs(4)),
                Decision::RestartAfter(Duration::from_secs(8)),
                Decision::GiveUp,
            ]
        );
    }

    #[test]
    fn crashes_outside_the_window_are_forgotten() {
        let mut tracker = RestartTracker::new(policy());
        let start = Instant::now();
        for i in 0..4 {
            tracker.on_exit(ExitClass::Crash, start + Duration::from_secs(i));
        }
        let later = start + Duration::from_secs(700);
        assert_eq!(
            tracker.on_exit(ExitClass::Crash, later),
            Decision::RestartAfter(Duration::from_secs(1))
        );
        assert_eq!(tracker.recent_crashes(later), 1);
    }

    #[test]
    fn deterministic_failures_never_restart() {
        let mut tracker = RestartTracker::new(policy());
        for class in [
            ExitClass::ConfigError,
            ExitClass::EosHalt,
            ExitClass::DbLocked,
            ExitClass::DbOpenFailed,
            ExitClass::PortInUse,
        ] {
            assert_eq!(
                tracker.on_exit(class, Instant::now()),
                Decision::GiveUp,
                "{class:?}"
            );
        }
        assert_eq!(tracker.recent_crashes(Instant::now()), 0);
    }

    #[test]
    fn reset_clears_history() {
        let mut tracker = RestartTracker::new(policy());
        let now = Instant::now();
        tracker.on_exit(ExitClass::Crash, now);
        tracker.on_exit(ExitClass::Crash, now);
        tracker.reset();
        assert_eq!(
            tracker.on_exit(ExitClass::Crash, now),
            Decision::RestartAfter(Duration::from_secs(1))
        );
    }

    #[test]
    fn revives_double_from_an_hour_to_a_day_and_go_on() {
        let mut tracker = RevivePolicy::default().tracker();
        let start = Instant::now();
        let hours: Vec<_> = (0..8)
            .map(|day| {
                let at = start + Duration::from_secs(day * 86_400);
                match tracker.on_exit(ExitClass::Crash, at) {
                    Decision::RestartAfter(wait) => wait.as_secs() / 3_600,
                    Decision::GiveUp => panic!("revives never give up"),
                }
            })
            .collect();
        assert_eq!(hours, [1, 2, 4, 8, 16, 24, 24, 24]);
    }

    #[test]
    fn only_what_waiting_cannot_change_is_never_revived() {
        let never = [ExitClass::Clean, ExitClass::ConfigError, ExitClass::EosHalt];
        for class in [
            ExitClass::Crash,
            ExitClass::PortInUse,
            ExitClass::DbLocked,
            ExitClass::DbOpenFailed,
            ExitClass::SpawnFailed,
        ] {
            assert!(revivable(class), "{class:?}");
        }
        for class in never {
            assert!(!revivable(class), "{class:?}");
        }
    }
}
