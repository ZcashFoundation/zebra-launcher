//! The launcher's clock, formatted the way zebrad formats its log lines:
//! RFC 3339 UTC with microseconds, `tracing-subscriber`'s default timer.
//! The launcher's own lines in the log stream carry these timestamps, so
//! they sort and read like zebrad's. And a thread's CPU clock.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;

/// `at` as `YYYY-MM-DDTHH:MM:SS.ffffffZ`. A time before the epoch formats
/// as the epoch.
pub fn rfc3339(at: SystemTime) -> String {
    let since_epoch = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since_epoch.as_secs();
    let micros = since_epoch.subsec_micros();
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{micros:06}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's days-to-civil algorithm.
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The CPU time the calling thread has used.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn thread_cpu_time() -> Option<Duration> {
    let time = nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID);
    time.ok().map(Duration::from)
}

/// The CPU time the calling thread has used: its kernel plus user time.
#[cfg(windows)]
pub fn thread_cpu_time() -> Option<Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    // Its creation, exit, kernel and user times, in 100 ns units.
    let mut times = [FILETIME::default(); 4];
    let [creation, exit, kernel, user] = times.each_mut().map(std::ptr::from_mut);
    // SAFETY: GetCurrentThread's pseudo-handle names the calling thread and needs no closing,
    // and the four FILETIMEs are writable for the duration of the call.
    let ok = unsafe { GetThreadTimes(GetCurrentThread(), creation, exit, kernel, user) };
    let units = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    let [_, _, kernel, user] = times.map(units);
    let ns = kernel.saturating_add(user).saturating_mul(100);
    (ok != 0).then(|| Duration::from_nanos(ns))
}

/// The CPU time the calling thread has used: not read on other systems.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn thread_cpu_time() -> Option<Duration> {
    None
}

/// How often a task waiting on a [`Due`] reads the wall clock at least. Nothing tells a task
/// that the computer woke, so a refresh, a retry or a revive that came due while it slept
/// comes within this much of the wake: the release task's, the Notifier's (its
/// `Timing::wall_look` by default), a headless node's revive and the GeoIP keeper's retry.
pub(crate) const WALL_CLOCK_LOOK: Duration = Duration::from_secs(60);

/// When a refresh or a retry is due: once either the monotonic clock, which stops while the
/// computer sleeps on Linux, or the wall clock, which goes on, says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Due {
    at: Instant,
    /// `None` past the wall clock's range.
    wall: Option<SystemTime>,
}

impl Due {
    /// `wait` from now, while the wall clock reads `wall`.
    pub(crate) fn after(wait: Duration, wall: SystemTime) -> Self {
        Due {
            at: Instant::now() + wait,
            wall: wall.checked_add(wait),
        }
    }

    /// When it is due by the monotonic clock, read as `now` while the wall clock reads `wall`:
    /// at once if the wall clock is past it.
    pub(crate) fn instant(&self, now: Instant, wall: SystemTime) -> Instant {
        let by_wall = (self.wall)
            .and_then(|due| now.checked_add(due.duration_since(wall).unwrap_or_default()));
        by_wall.map_or(self.at, |by_wall| by_wall.min(self.at))
    }

    /// Waits until it is due by either clock, reading `wall_clock` at least each
    /// [`WALL_CLOCK_LOOK`].
    pub(crate) async fn wait(self, wall_clock: fn() -> SystemTime) {
        loop {
            let (now, wall) = (Instant::now(), wall_clock());
            let due = self.instant(now, wall);
            if due <= now {
                return;
            }
            // Nothing tells the task the computer woke: it reads the wall clock again.
            let look = now.checked_add(WALL_CLOCK_LOOK);
            tokio::time::sleep_until(look.map_or(due, |look| look.min(due))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn at(secs: u64, micros: u32) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_micros(u64::from(micros))
    }

    #[test]
    fn formats_known_instants() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000000Z");
        // The metrics fixture was captured at this second (the capture log).
        assert_eq!(rfc3339(at(1_793_210_144, 0)), "2026-10-28T17:55:44.000000Z");
        // A leap day, with microseconds.
        assert_eq!(
            rfc3339(at(1_582_934_400, 123_456)),
            "2020-02-29T00:00:00.123456Z"
        );
        // The last second of a year.
        assert_eq!(
            rfc3339(at(1_767_225_599, 999_999)),
            "2025-12-31T23:59:59.999999Z"
        );
        // Before the epoch: clamped, never a panic.
        assert_eq!(
            rfc3339(UNIX_EPOCH - Duration::from_secs(5)),
            "1970-01-01T00:00:00.000000Z"
        );
    }

    #[test]
    fn output_parses_as_a_zebrad_timestamp() {
        let line = crate::logs::parse_line(
            0,
            launcher_types::LogStream::Launcher,
            &format!(
                "{}  INFO launcher_core::clock: tick",
                rfc3339(at(1_793_210_144, 7))
            ),
        );
        assert_eq!(
            line.timestamp.as_deref(),
            Some("2026-10-28T17:55:44.000007Z")
        );
        assert_eq!(line.message, "tick");
    }
}
