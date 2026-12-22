//! GeoIP: where an IP is, to a 1° cell and a country, from DB-IP City Lite (CC BY 4.0) reduced to
//! Zeal's own [`table`]. Lookups read that file on this computer, so no IP is sent anywhere
//! ([SECURITY.md](../../../docs/SECURITY.md#untrusted-input)). One task ([`spawn`]) downloads it,
//! only when asked ([MAP.md](../../../docs/MAP.md#geoip)).

pub mod table;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, io::BufReader, pin::Pin, sync::Arc};

use flate2::read::GzDecoder;
use launcher_types::map::{GeoFail, GeoState};
use tokio::sync::{mpsc, watch};

pub use launcher_types::map::GeoCmd;
pub use table::{GeoTable, Limits, TableError};

use crate::{clock::Due, fetch::FetchError, net::public, paths::Paths};

/// Where DB-IP publishes `dbip-city-lite-YYYY-MM.csv.gz`, for this month and the one before.
pub const BASE: &str = "https://download.db-ip.com/free";
/// A download fails past 160 MiB (84.5 MB in December 2026) or once 60 s pass with no byte. The
/// whole has no time limit, so a slow link that keeps sending finishes.
const MAX_DOWNLOAD: u64 = 160 << 20;
const STALL: Duration = Duration::from_secs(60);
const TABLE: &str = "dbip-city-lite-";
/// How often an idle `Ready` reads the clock, to offer a month it has turned to.
const RECHECK: Duration = Duration::from_secs(3600);
/// How long [`keep_current`] waits after a failed download before it asks again: a day, by
/// either clock, so the time the computer sleeps counts.
pub const RETRY: Duration = Duration::from_secs(24 * 3600);

/// Where the table lives, where it comes from and how its request is sent, the download's caps,
/// the build's, and the clock that gives the month; tests replace all but `dir`. An `http:` base
/// is for tests, and so is a `send` that answers within the runtime, not over a socket: a paused
/// clock moves on whenever the runtime waits, a byte still on its way included.
pub struct GeoConfig {
    pub dir: PathBuf,
    pub base: String,
    pub max_download: u64,
    pub stall: Duration,
    pub limits: Limits,
    pub now: fn() -> SystemTime,
    pub send: fn(reqwest_tls::RequestBuilder) -> Sending,
}

/// A download's request on its way.
pub type Sending = Pin<Box<dyn Future<Output = reqwest_tls::Result<reqwest_tls::Response>> + Send>>;

impl GeoConfig {
    pub fn new(paths: &Paths) -> Self {
        Self {
            dir: paths.geoip_dir(),
            base: BASE.into(),
            max_download: MAX_DOWNLOAD,
            stall: STALL,
            limits: table::LIMITS,
            now: SystemTime::now,
            send: |get| Box::pin(get.send()),
        }
    }

    /// The download's client: HTTPS only, a redirect included, unless a test's base is `http:`.
    pub fn client(&self) -> Result<reqwest_tls::Client, String> {
        crate::fetch::client(!self.base.starts_with("http:"))
    }
}

/// The GeoIP job, and the table in use, which stays through a failed or cancelled update.
#[derive(Clone, Debug)]
pub struct GeoView {
    pub state: GeoState,
    pub table: Option<Arc<GeoTable>>,
}

/// The task's view and commands; it stops once every sender of commands is gone.
#[derive(Clone, Debug)]
pub struct GeoHandle {
    pub view: watch::Receiver<GeoView>,
    pub cmds: mpsc::Sender<GeoCmd>,
}

/// Starts the GeoIP task, which first removes what an earlier run left unfinished and every
/// table but the newest that opens, showing `Building` until then, not `Absent`, and then
/// `Ready` or `Absent`. Must run inside a runtime.
pub fn spawn(config: GeoConfig) -> GeoHandle {
    let (out, view) = watch::channel(GeoView {
        state: GeoState::Building,
        table: None,
    });
    let (cmds, rx) = mpsc::channel(8);
    tokio::spawn(run(config, out, rx));
    GeoHandle { view, cmds }
}

type Out = watch::Sender<GeoView>;

async fn run(config: GeoConfig, out: Out, mut cmds: mpsc::Receiver<GeoCmd>) {
    out.send_replace(idle(tidy(&config.dir).await.map(Arc::new), config.now));
    loop {
        let Ok(cmd) = tokio::time::timeout(RECHECK, cmds.recv()).await else {
            out.send_if_modified(|view| {
                let state = idle(view.table.clone(), config.now).state;
                let turned = matches!(view.state, GeoState::Ready { .. }) && state != view.state;
                turned.then(|| view.state = state).is_some()
            });
            continue;
        };
        let Some(cmd) = cmd else { break };
        let GeoCmd::Fetch = cmd else { continue };
        let GeoView { state, table } = out.borrow().clone();
        let built = tokio::select! {
            fetched = download(&config, &out) => {
                match fetched {
                    Ok(Some(month)) => install(&config, &out, month).await.map(Some),
                    other => other.map(|_| None),
                }
            }
            // A Fetch meanwhile is this one; the task's end is a Cancel too.
            () = async { while cmds.recv().await == Some(GeoCmd::Fetch) {} } => {
                tidy(&config.dir).await;
                out.send_modify(|view| view.state = state);
                continue;
            }
        };
        // A Fetch sent during the build is this one too, and the build offers no Cancel.
        while cmds.try_recv().is_ok() {}
        match built {
            // The new table shows before the download and the older tables go.
            Ok(new) => {
                out.send_replace(idle(new.or(table), config.now));
                tidy(&config.dir).await;
            }
            Err(kind) => {
                tracing::info!(?kind, "the GeoIP update failed");
                tidy(&config.dir).await;
                out.send_modify(|view| view.state = GeoState::Failed { kind });
            }
        }
    }
}

/// Downloads the newer of this month and the one before that DB-IP has; `None`: neither is newer.
async fn download(config: &GeoConfig, out: &Out) -> Result<Option<String>, GeoFail> {
    let client = config.client().map_err(|_| GeoFail::Network)?;
    let (table, months) = (out.borrow().table.clone(), months((config.now)()));
    let installed = table.as_deref().map(GeoTable::month);
    let progress = |done, total| {
        out.send_modify(|view| view.state = GeoState::Fetching { done, total });
    };
    for month in months.iter().filter(|m| installed < Some(m.as_str())) {
        progress(0, None);
        let get = client.get(format!("{}/{TABLE}{month}.csv.gz", config.base));
        let sent = crate::fetch::unstalled(config.stall, (config.send)(get)).await;
        let response = sent.map_err(|_| GeoFail::Network)?;
        if response.status() == reqwest_tls::StatusCode::NOT_FOUND {
            continue;
        }
        let response = response.error_for_status().map_err(|_| GeoFail::Network)?;
        fs::create_dir_all(&config.dir).map_err(|_| GeoFail::Disk)?;
        let file = config.dir.join(format!(".download-{month}.csv.gz"));
        let (max, limits) = (config.max_download, (config.stall, Duration::from_secs(1)));
        return match crate::fetch::save(response, &file, max, limits, progress).await {
            Ok(_) => Ok(Some(month.clone())),
            Err(FetchError::TooLarge(_)) => Err(GeoFail::TooLarge),
            Err(FetchError::Io(_)) => Err(GeoFail::Disk),
            Err(FetchError::Stalled(_) | FetchError::Http(_)) => Err(GeoFail::Network),
        };
    }
    match installed {
        _ if installed >= Some(months[0].as_str()) => Ok(None),
        Some(installed) if installed == months[1] => Err(GeoFail::NotYetPublished),
        _ => Err(GeoFail::NotFound),
    }
}

/// Decompresses `month`'s download on a blocking thread into `.build-YYYY-MM.zgeo`, then syncs,
/// renames and opens it. flate2 checks the gzip trailer: the CRC and the length.
async fn install(config: &GeoConfig, out: &Out, month: String) -> Result<Arc<GeoTable>, GeoFail> {
    out.send_modify(|view| view.state = GeoState::Building);
    let (dir, limits) = (config.dir.clone(), Limits { ..config.limits });
    let build = move || -> Result<GeoTable, TableError> {
        let gz = fs::File::open(dir.join(format!(".download-{month}.csv.gz")))?;
        let staged = dir.join(format!(".build-{month}.zgeo"));
        let mut file = fs::File::create(&staged)?;
        let csv = BufReader::new(GzDecoder::new(gz));
        table::build(csv, &mut file, &month, &limits, public)?;
        file.sync_all()?;
        drop(file);
        let path = dir.join(format!("{TABLE}{month}.zgeo"));
        fs::rename(&staged, &path)?;
        GeoTable::open(&path, public)
    };
    match tokio::task::spawn_blocking(build).await {
        Ok(Ok(table)) => Ok(Arc::new(table)),
        Ok(Err(TableError::Io(_))) => Err(GeoFail::Disk),
        Ok(Err(TableError::TooLarge(_))) => Err(GeoFail::TooLarge),
        _ => Err(GeoFail::Invalid),
    }
}

/// Removes unfinished downloads and builds, and every table but the newest that opens, which it
/// gives, on a blocking thread.
async fn tidy(dir: &Path) -> Option<GeoTable> {
    let dir = dir.to_owned();
    let tidy = move || {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        let mut paths: Vec<_> = entries.map(|entry| entry.path()).collect();
        // The newest table first: its name ends with its month.
        paths.sort_unstable_by(|a, b| b.cmp(a));
        let mut kept = None;
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let table = name.starts_with(TABLE) && name.ends_with(".zgeo");
            let leftover = name.starts_with(".download-") || name.starts_with(".build-");
            match (table && kept.is_none()).then(|| GeoTable::open(&path, public)) {
                Some(Ok(open)) => kept = Some(open),
                _ if table || leftover => drop(fs::remove_file(&path)),
                _ => {}
            }
        }
        kept
    };
    tokio::task::spawn_blocking(tidy).await.ok()?
}

/// Keeps the table current with no one to ask, for `zeal-headless` with `[map] geoip = true`
/// (docs/HEADLESS.md): asks for it when there is none and once the clock's month passes the
/// table's, and after a failure, as when DB-IP has not yet published the month, again `retry`
/// later. That wait comes due by either the monotonic clock or `wall_clock`, read at least
/// each minute ([`Due`]): the monotonic clock stops while Linux sleeps, and a server that slept
/// through the day asks within a minute of the wake. Ends with the task. Must run inside a
/// runtime.
pub fn keep_current(geo: GeoHandle, retry: Duration, wall_clock: fn() -> SystemTime) {
    let GeoHandle { mut view, cmds } = geo;
    tokio::spawn(async move {
        loop {
            let state = view.borrow_and_update().state.clone();
            let fetch = match state {
                GeoState::Absent | GeoState::Ready { newer: true } => true,
                GeoState::Failed { .. } => tokio::select! {
                    () = Due::after(retry, wall_clock()).wait(wall_clock) => true,
                    changed = view.changed() => match changed {
                        Ok(()) => continue,
                        Err(_) => return,
                    },
                },
                _ => false,
            };
            if fetch && cmds.send(GeoCmd::Fetch).await.is_err() {
                return;
            }
            if view.changed().await.is_err() {
                return;
            }
        }
    });
}

/// The idle view: `Ready`, newer when the clock's month is past the table's, or `Absent`.
fn idle(table: Option<Arc<GeoTable>>, now: fn() -> SystemTime) -> GeoView {
    let [month, _] = months(now());
    let newer = table.as_ref().map(|table| month.as_str() > table.month());
    let state = newer.map_or(GeoState::Absent, |newer| GeoState::Ready { newer });
    GeoView { state, table }
}

/// This month and the one before, "YYYY-MM", in UTC at `now`.
fn months(now: SystemTime) -> [String; 2] {
    let days = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400;
    // At most u64::MAX / 86,400 days, well within an i64.
    let (year, month, _) = crate::clock::civil_from_days(days as i64);
    // Months since year 0, from a year after 1970 and a month of 1 to 12.
    let months = year * 12 + i64::from(month) - 1;
    [months, months - 1].map(|n| format!("{:04}-{:02}", n / 12, n % 12 + 1))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::clock::WALL_CLOCK_LOOK;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// The keeper asks when there is no table and when the month turns, not while a download
    /// runs or the table is current, and after a failure once more a day later, not sooner.
    #[tokio::test(start_paused = true)]
    async fn keep_current_asks_for_a_missing_or_old_table_and_a_day_after_a_failure() {
        let building = GeoView {
            state: GeoState::Building,
            table: None,
        };
        let (out, view) = watch::channel(building);
        let (cmds, mut asked) = mpsc::channel(8);
        keep_current(GeoHandle { view, cmds }, RETRY, SystemTime::now);
        let set = |state| out.send_modify(|view| view.state = state);
        let second = Duration::from_secs(1);
        tokio::time::sleep(second).await;
        assert!(
            asked.try_recv().is_err(),
            "Zeal's start, which opens the table"
        );
        set(GeoState::Absent);
        assert_eq!(asked.recv().await, Some(GeoCmd::Fetch));
        set(GeoState::Fetching {
            done: 0,
            total: None,
        });
        set(GeoState::Ready { newer: false });
        tokio::time::sleep(second).await;
        assert!(asked.try_recv().is_err(), "a current table");
        set(GeoState::Ready { newer: true });
        assert_eq!(asked.recv().await, Some(GeoCmd::Fetch));
        let kind = GeoFail::NotYetPublished;
        set(GeoState::Failed { kind });
        tokio::time::sleep(RETRY - second).await;
        assert!(asked.try_recv().is_err(), "not before a day");
        tokio::time::sleep(2 * second).await;
        assert_eq!(asked.try_recv(), Ok(GeoCmd::Fetch));
        // The task's end ends the keeper, which drops its commands' sender.
        drop(out);
        assert_eq!(asked.recv().await, None);
    }

    /// How far the sleep test's computer has slept: its wall clock is that far ahead of this
    /// one's.
    static SLEPT: AtomicU64 = AtomicU64::new(0);

    /// The wall clock of the sleep test's computer.
    fn slept_wall() -> SystemTime {
        SystemTime::now() + Duration::from_secs(SLEPT.load(Ordering::SeqCst))
    }

    /// The keeper timed its day after a failure on the monotonic clock alone, which stops while
    /// a Linux computer sleeps: a server that slept through the night asked again a day of
    /// awake time later, as the revive and the Notifier did before 2bb0c8f0 and 343b29d4. It
    /// now comes due by either clock, which the keeper reads at least each minute: here the
    /// minute after a day's sleep asks again.
    #[tokio::test(start_paused = true)]
    async fn keep_current_asks_again_within_a_minute_of_waking_from_a_days_sleep() {
        let failed = GeoView {
            state: GeoState::Failed {
                kind: GeoFail::NotYetPublished,
            },
            table: None,
        };
        let (out, view) = watch::channel(failed);
        let (cmds, mut asked) = mpsc::channel(8);
        keep_current(GeoHandle { view, cmds }, RETRY, slept_wall);
        tokio::time::sleep(WALL_CLOCK_LOOK).await;
        assert!(asked.try_recv().is_err(), "not before a day");
        SLEPT.fetch_add(RETRY.as_secs(), Ordering::SeqCst);
        tokio::time::sleep(WALL_CLOCK_LOOK + Duration::from_secs(1)).await;
        assert_eq!(asked.try_recv(), Ok(GeoCmd::Fetch));
        drop(out);
    }

    #[test]
    fn months_are_this_one_and_the_one_before_across_a_year() {
        // 2026-12-15, 2027-01-15, and the first and last seconds of 2027-01 in UTC.
        assert_eq!(months(at(1_797_292_800)), ["2026-12", "2026-11"]);
        assert_eq!(months(at(1_799_971_200)), ["2027-01", "2026-12"]);
        assert_eq!(months(at(1_798_761_600)), ["2027-01", "2026-12"]);
        assert_eq!(months(at(1_798_761_599)), ["2026-12", "2026-11"]);
        assert_eq!(months(at(1_801_439_999)), ["2027-01", "2026-12"]);
    }
}
