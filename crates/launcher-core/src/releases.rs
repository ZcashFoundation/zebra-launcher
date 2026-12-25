//! Zebra and Zakura releases, which Zeal downloads and runs only after it has verified them
//! (docs/SECURITY.md, Releases Zeal downloads; docs/MULTI-NODE.md, Releases). Linux only:
//! neither project publishes binaries for another system.
//!
//! One task ([`spawn`]) owns `<data>/programs` and `<data>/zeal/releases.json`. It keeps each
//! kind's release list from GitHub, fetched every 6 hours, the time the computer sleeps
//! included, again after 5 minutes, 30 minutes, then every 2 hours while one cannot be fetched,
//! and on demand, downloads and verifies ([`verify`]) one release at a time, in the
//! order asked, and keeps its program in `<data>/programs/<kind>/<tag>/`. A refresh asked for
//! during a download waits for it.
//!
//! ```text
//!   ReleasesHandle ──Cmd──▶ task ──▶ watch<Arc<Vec<ReleaseInfo>>>
//!   set_in_use ──watch<InUse>──▶  (cleanup keeps what nodes use)
//! ```

pub mod verify;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error as _,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{NodeKind, ReleaseInfo, ReleaseState};
use reqwest_tls::{
    Client, RequestBuilder, Response, StatusCode,
    header::{ACCEPT, ETAG, IF_NONE_MATCH},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::Instant,
};

use crate::{
    clock::{Due, WALL_CLOCK_LOOK},
    fetch::{self, FetchError},
    fsutil,
    geo::Sending,
    impls::{self, NoVersion},
    paths::Paths,
};

/// How often the release lists are fetched again.
pub const REFRESH_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How many of the newest stable releases of a kind Zeal offers ([`window`]).
pub const KEEP: usize = 2;
/// A release published longer ago than this leaves the window.
pub const MAX_AGE_DAYS: u64 = 120;
/// The largest archive Zeal downloads. A release archive is tens of MB.
pub const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;
/// How long a release's download may go with nothing arriving. The whole has no limit, so a
/// slow link that keeps sending finishes.
pub const DOWNLOAD_STALL: Duration = Duration::from_secs(60);
/// The record beside each verified program.
pub const VERIFIED_FILE: &str = "verified.json";
/// This Zeal, which keeps the releases it rejected ([`Rejection`]).
const ZEAL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// After a release's first, second and later failed download in a row, or failed refresh of the
/// lists, the next try waits this many seconds.
const RETRY_AFTER: [u64; 3] = [5 * 60, 30 * 60, 2 * 60 * 60];
/// The largest release list read: Zebra's 100 newest, notes included, are a few MB.
const MAX_LIST: usize = 16 * 1024 * 1024;
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// Downloads go to a folder named so in `<data>/programs`, and nowhere else until verified.
const TEMP_PREFIX: &str = ".tmp-";
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
const DAY_SECS: u64 = 86_400;
/// How long an out-of-window release fetched directly (e.g. "Download now" before saving a node)
/// is kept before cleanup may evict it if no node claims it.
const UNCLAIMED_KEEP: Duration = Duration::from_secs(15 * 60);

/// The releases the nodes run, which cleanup keeps.
pub type InUse = BTreeSet<(NodeKind, String)>;

/// Where a kind's releases come from and how they are checked: data, as the rest of
/// [`impls::Impl`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseSource {
    /// The GitHub repository, `owner/name`.
    pub repo: &'static str,
    /// The archive's name, where `{tag}` is the tag, `{ver}` the tag without its `v` and
    /// `{arch}` `x86_64` or `aarch64`.
    pub asset: &'static str,
    /// The program in the archive; its file name is the kind's program.
    pub member: &'static str,
    /// The checksums file, and the signature over it.
    pub sums: &'static str,
    pub signature: &'static str,
    pub verifier: Verifier,
    /// Its x86-64 build needs a CPU with BMI2 and ADX, as Zakura's does.
    pub needs_bmi2_adx: bool,
}

/// How a kind's checksums are signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verifier {
    /// Keyless Sigstore, by Zebra's release workflow at the tag ([`verify::zebra_sums`]).
    Sigstore,
    /// minisign with `key`, the trusted comment naming the tag ([`verify::zakura_sums`]).
    Minisign { key: &'static str },
}

impl ReleaseSource {
    /// The archive of `tag` for this computer, or why there is none: no build for its
    /// architecture or CPU, or none in the `listed` release, or no signed checksums there.
    fn asset_for(&self, tag: &str, listed: Option<&GhRelease>) -> Result<String, String> {
        let arch = std::env::consts::ARCH;
        if !matches!(arch, "x86_64" | "aarch64") {
            return Err(format!("there is no build for {arch}"));
        }
        #[cfg(target_arch = "x86_64")]
        if self.needs_bmi2_adx
            && !(std::arch::is_x86_feature_detected!("bmi2")
                && std::arch::is_x86_feature_detected!("adx"))
        {
            return Err("its x86-64 build needs a CPU with BMI2 and ADX".into());
        }
        let ver = tag.strip_prefix('v').unwrap_or(tag);
        let asset = (self.asset.replace("{tag}", tag))
            .replace("{ver}", ver)
            .replace("{arch}", arch);
        let has = |name: &str| listed.is_none_or(|r| r.assets.iter().any(|f| f.name == name));
        if !has(&asset) {
            Err(format!("{tag} has no {asset}"))
        } else if !has(self.sums) || !has(self.signature) {
            Err(format!("{tag} is not signed"))
        } else {
            Ok(asset)
        }
    }
}

/// A release as GitHub's API lists it, with the fields Zeal reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhRelease {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    /// `2026-12-07T15:22:10Z`; none for a draft.
    pub published_at: Option<String>,
    #[serde(default)]
    pub assets: Vec<GhAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhAsset {
    pub name: String,
}

impl GhRelease {
    /// When it was published, in seconds since the Unix epoch.
    pub fn published(&self) -> Option<u64> {
        self.published_at.as_deref().and_then(unix_seconds)
    }
}

/// The tags of the newest `keep` stable releases in `rels`, newest first by semver: a
/// `vX.Y.Z` tag, not a draft or a prerelease, published at most `max_age_days` before `now`
/// (seconds since the Unix epoch). Pure: the download list and the follow mode share it.
/// Retired releases stay in it ([`is_retired`]): they still run on the test networks.
pub fn window(rels: &[GhRelease], now: u64, keep: usize, max_age_days: u64) -> Vec<String> {
    let oldest = now.saturating_sub(max_age_days.saturating_mul(DAY_SECS));
    let mut stable: Vec<_> = rels
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter(|r| r.published().is_some_and(|at| at >= oldest))
        .filter_map(|r| Some((version(&r.tag_name)?, &r.tag_name)))
        .collect();
    stable.sort_unstable_by_key(|(version, _)| std::cmp::Reverse(*version));
    stable.dedup_by_key(|(version, _)| *version);
    stable
        .into_iter()
        .take(keep)
        .map(|(_, tag)| tag.clone())
        .collect()
}

/// Whether `tag` is retired on Mainnet, `retired` holding the tags a Mainnet node of its kind
/// halted on at their end of support (zebrad halts there on Mainnet only). An older `vX.Y.Z`
/// release is retired too: its end of support comes no later.
pub fn is_retired(tag: &str, retired: &BTreeSet<String>) -> bool {
    let newest = retired.iter().filter_map(|tag| version(tag)).max();
    retired.contains(tag)
        || version(tag)
            .zip(newest)
            .is_some_and(|(v, newest)| v <= newest)
}

/// The numbers of a `vX.Y.Z` tag.
fn version(tag: &str) -> Option<[u64; 3]> {
    let number = |part: &str| {
        let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| part.parse().ok())?
    };
    match tag.strip_prefix('v')?.split('.').collect::<Vec<_>>()[..] {
        [a, b, c] => Some([number(a)?, number(b)?, number(c)?]),
        _ => None,
    }
}

/// Whether `tag` can name a folder: up to 64 ASCII letters, digits, `.`, `_`, `+` and `-`,
/// starting with a letter or a digit.
pub fn is_tag(tag: &str) -> bool {
    tag.len() <= 64
        && tag.starts_with(|c: char| c.is_ascii_alphanumeric())
        && (tag.bytes()).all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// GitHub's `2026-12-07T15:22:10Z` in seconds since the Unix epoch. What follows the seconds
/// is not read: GitHub's times are UTC.
fn unix_seconds(at: &str) -> Option<u64> {
    let field = |from: usize, len: usize| {
        let text = at.get(from..from.checked_add(len)?)?;
        (text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse::<u64>().ok())?
    };
    let (y, m, d) = (field(0, 4)?, field(5, 2)?, field(8, 2)?);
    let (h, min, s) = (field(11, 2)?, field(14, 2)?, field(17, 2)?);
    if y < 1970 || !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || min > 59 || s > 60
    {
        return None;
    }
    // Howard Hinnant's days from civil. From 1970 on nothing goes below zero, and fields of
    // at most four digits keep every product far from overflowing.
    let y = if m <= 2 { y - 1 } else { y };
    let day_of_year = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let year_of_era = y % 400;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = (y / 400) * 146_097 + day_of_era - 719_468;
    Some(days * DAY_SECS + h * 3600 + min * 60 + s)
}

/// Why a fetch gave no program.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    /// The download, or a kind's release list, failed; it is tried again later.
    #[error("{0}")]
    Failed(String),
    /// The release failed verification: it is never run, nor downloaded again by this Zeal.
    #[error("{0}")]
    Rejected(String),
    /// There is no build of it for this computer, or its build does not run here.
    #[error("{0}")]
    Unsupported(String),
    #[error("the releases task has stopped")]
    Closed,
}

impl From<verify::VerifyError> for ReleaseError {
    fn from(err: verify::VerifyError) -> Self {
        match err {
            verify::VerifyError::Rejected(why) => ReleaseError::Rejected(why),
            verify::VerifyError::ClockSkew(why) => ReleaseError::Failed(why),
            verify::VerifyError::Io(err) => err.into(),
        }
    }
}

impl From<io::Error> for ReleaseError {
    fn from(err: io::Error) -> Self {
        ReleaseError::Failed(format!("on this computer: {err}"))
    }
}

impl From<FetchError> for ReleaseError {
    fn from(err: FetchError) -> Self {
        match err {
            FetchError::Http(err) => failed(err),
            FetchError::Io(err) => err.into(),
            stalled @ FetchError::Stalled(_) => ReleaseError::Failed(stalled.to_string()),
            over @ FetchError::TooLarge(_) => {
                ReleaseError::Failed(format!("the archive is {over}"))
            }
        }
    }
}

/// A network error with its causes, which say what failed ("Connection refused").
fn failed(err: reqwest_tls::Error) -> ReleaseError {
    let mut why = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        why = format!("{why}: {cause}");
        source = cause.source();
    }
    ReleaseError::Failed(why)
}

/// Whether the release folder `dir` of a `kind` holds anything besides the release's own
/// files, its program and `verified.json`: a node's data folder chosen as it, or inside it,
/// whose chain must not go with the release. True when it cannot be listed.
fn holds_more_than_a_release(dir: &Path, kind: NodeKind) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    entries.into_iter().any(|entry| match entry {
        Ok(entry) => {
            let name = entry.file_name();
            name != kind.program() && name != VERIFIED_FILE
        }
        Err(_) => true,
    })
}

/// Removes the file at `path`; one already gone is no error.
fn remove_existing(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Removes the kept release in `dir`, of a `kind`: the whole folder, or when it holds more
/// than the release ([`holds_more_than_a_release`]) only the release's own files,
/// `verified.json` first.
fn remove_release(dir: &Path, kind: NodeKind) -> io::Result<()> {
    if !holds_more_than_a_release(dir, kind) {
        return fs::remove_dir_all(dir);
    }
    remove_existing(&dir.join(VERIFIED_FILE))?;
    remove_existing(&dir.join(kind.program()))
}

/// `verified.json`, beside a verified program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified {
    /// The program's sha256 in lowercase hex, and its size in bytes.
    pub sha256: String,
    pub size: u64,
    /// The archive's sha256, as the signed checksums give it.
    pub archive_sha256: String,
    /// The commit the release was built from, when its signature names one (Zebra's).
    pub commit: Option<String>,
    /// The sha256 of the signature: Zebra's Sigstore bundle or Zakura's minisig.
    pub bundle_digest: String,
    /// When Zeal verified it, in seconds since the Unix epoch.
    pub verified_at: u64,
}

impl Verified {
    /// The record in the release folder `dir`, if it has one that reads.
    pub fn read(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(dir.join(VERIFIED_FILE)).ok()?).ok()
    }
}

/// The `verified.json` beside `program`, a kept release's, if the program is still the file
/// Zeal verified: the size and sha256 it records, read no further than that size. `None` for a
/// mismatch or a missing record, and a `NotFound` error for a missing program. About 100 ms
/// for 50 MB, so it runs on a blocking thread.
pub fn verified(program: &Path) -> io::Result<Option<Verified>> {
    let file = fs::File::open(program)?;
    let Some(verified) = program.parent().and_then(Verified::read) else {
        return Ok(None);
    };
    let mut hasher = Sha256::new();
    let size = io::copy(
        &mut io::Read::take(file, verified.size.saturating_add(1)),
        &mut hasher,
    )?;
    let same = size == verified.size && format!("{:x}", hasher.finalize()) == verified.sha256;
    Ok(same.then_some(verified))
}

/// Whether `program` is still the file Zeal verified ([`verified`]), checked on a blocking
/// thread.
async fn still_verified(program: &Path) -> bool {
    let program = program.to_owned();
    let checked = tokio::task::spawn_blocking(move || verified(&program)).await;
    matches!(checked, Ok(Ok(Some(_))))
}

/// How the releases task runs.
#[derive(Clone, Debug)]
pub struct ReleasesConfig {
    /// `<data>/programs`.
    pub programs: PathBuf,
    /// `<data>/zeal/releases.json`.
    pub state_file: PathBuf,
    /// GitHub's API.
    pub api: String,
    /// Where release files are downloaded from: `<downloads>/<repo>/releases/download/<tag>/`.
    pub downloads: String,
    /// The kinds whose releases Zeal downloads.
    pub sources: Vec<(NodeKind, ReleaseSource)>,
    /// The largest archive, and how long a download may go with nothing arriving.
    pub max_download: u64,
    pub download_stall: Duration,
    /// The wall clock, which counts the time the computer sleeps; tests move it.
    pub wall_clock: fn() -> SystemTime,
    /// How a list's or a release file's request is sent. Tests answer within the runtime, not
    /// over a socket: a paused clock moves on whenever the runtime waits, a byte still on its way
    /// included.
    pub send: fn(RequestBuilder) -> Sending,
    /// How many of each kind's newest stable releases are offered: [`KEEP`].
    pub keep: usize,
}

impl ReleasesConfig {
    /// Zebra's and Zakura's releases from GitHub, kept in `paths`.
    pub fn new(paths: &Paths) -> Self {
        Self {
            programs: paths.programs_dir(),
            state_file: paths.releases_file(),
            api: "https://api.github.com".into(),
            downloads: "https://github.com".into(),
            sources: (NodeKind::ALL.iter())
                .map(|&kind| (kind, impls::of(kind).release.clone()))
                .collect(),
            max_download: MAX_DOWNLOAD,
            download_stall: DOWNLOAD_STALL,
            wall_clock: SystemTime::now,
            send: |get| Box::pin(get.send()),
            keep: KEEP,
        }
    }
}

/// Where the program of `kind`'s release `tag` is kept.
fn program_path(programs: &Path, kind: NodeKind, tag: &str) -> PathBuf {
    programs.join(kind.slug()).join(tag).join(kind.program())
}

type Key = (NodeKind, String);

enum Cmd {
    Fetch {
        key: Key,
        reply: oneshot::Sender<Result<PathBuf, ReleaseError>>,
    },
    Refresh {
        reply: oneshot::Sender<Result<(), ReleaseError>>,
    },
    Retire(Key),
}

/// Keeps a release's folder from being removed by [`Task::clean_up`] while a start, a supervisor
/// command or a running child process still uses it, even if the node's spec moves to another
/// program meanwhile.
#[derive(Debug)]
pub struct ReleaseLease {
    key: Key,
    held: Arc<watch::Sender<BTreeMap<Key, usize>>>,
}

impl Drop for ReleaseLease {
    fn drop(&mut self) {
        let key = self.key.clone();
        self.held.send_if_modified(|held| {
            let Some(count) = held.get_mut(&key) else {
                return false;
            };
            *count = count.saturating_sub(1);
            if *count == 0 {
                held.remove(&key);
            }
            true
        });
    }
}

/// A cloneable handle to the releases task.
#[derive(Clone, Debug)]
pub struct ReleasesHandle {
    cmd: mpsc::Sender<Cmd>,
    info: watch::Receiver<Arc<Vec<ReleaseInfo>>>,
    programs: PathBuf,
    /// What the nodes run; `None` until [`Self::set_in_use`], and nothing is removed before.
    in_use: Arc<watch::Sender<Option<InUse>>>,
    /// Active leases held by in-flight starts, armed supervisors, or running nodes.
    held: Arc<watch::Sender<BTreeMap<Key, usize>>>,
    /// Out-of-window releases fetched while no node listed them yet ("Download now" in the
    /// picker before the node is saved), kept until claimed or expired.
    unclaimed: Arc<watch::Sender<BTreeMap<Key, Instant>>>,
}

impl ReleasesHandle {
    /// Pins `kind`'s release `tag` against cleanup until the returned [`ReleaseLease`] is dropped.
    pub fn hold(&self, kind: NodeKind, tag: &str) -> ReleaseLease {
        let key = (kind, tag.to_owned());
        self.unclaimed
            .send_if_modified(|unclaimed| unclaimed.remove(&key).is_some());
        self.hold_raw(key)
    }

    fn hold_raw(&self, key: Key) -> ReleaseLease {
        let add = key.clone();
        self.held.send_modify(|held| {
            let entry = held.entry(add).or_insert(0);
            *entry = entry.saturating_add(1);
        });
        ReleaseLease {
            key,
            held: self.held.clone(),
        }
    }

    /// Like [`Self::fetch`], also returning a [`ReleaseLease`] acquired before checking or
    /// downloading the release so cleanup cannot remove it before the caller spawns it.
    pub async fn fetch_leased(
        &self,
        kind: NodeKind,
        tag: &str,
    ) -> Result<(PathBuf, ReleaseLease), ReleaseError> {
        let lease = self.hold(kind, tag);
        let path = self.fetch_inner(kind, tag).await?;
        Ok((path, lease))
    }

    /// The program of `kind`'s release `tag`, downloaded and verified first, after the
    /// downloads asked for before it, unless Zeal keeps it and it is still the file Zeal
    /// verified: one changed or gone since is downloaded again.
    pub async fn fetch(&self, kind: NodeKind, tag: &str) -> Result<PathBuf, ReleaseError> {
        let key = (kind, tag.to_owned());
        let _lease = self.hold_raw(key.clone());
        let path = self.fetch_inner(kind, tag).await?;
        let claimed = self
            .in_use
            .borrow()
            .as_ref()
            .is_some_and(|in_use| in_use.contains(&key));
        if !claimed {
            let until = Instant::now() + UNCLAIMED_KEEP;
            self.unclaimed.send_modify(|unclaimed| {
                unclaimed.insert(key, until);
            });
        }
        Ok(path)
    }

    async fn fetch_inner(&self, kind: NodeKind, tag: &str) -> Result<PathBuf, ReleaseError> {
        if let Some(path) = self.cached(kind, tag)
            && still_verified(&path).await
        {
            return Ok(path);
        }
        let (reply, answer) = oneshot::channel();
        let key = (kind, tag.to_owned());
        (self.cmd.send(Cmd::Fetch { key, reply }).await).map_err(|_| ReleaseError::Closed)?;
        answer.await.map_err(|_| ReleaseError::Closed)?
    }

    /// The program of `kind`'s release `tag`, if it is verified and kept.
    pub fn cached(&self, kind: NodeKind, tag: &str) -> Option<PathBuf> {
        let verified = self.info.borrow().iter().any(|release| {
            (release.kind, release.tag.as_str()) == (kind, tag)
                && matches!(release.state, ReleaseState::Verified { .. })
        });
        verified.then(|| program_path(&self.programs, kind, tag))
    }

    /// Fetches the release lists now, then removes the releases no longer kept. Fails with each
    /// kind whose list was not fetched and why: its last good list is kept, and the lists are
    /// fetched again after 5 minutes, then 30 minutes, then every 2 hours until they are.
    pub async fn refresh(&self) -> Result<(), ReleaseError> {
        let (reply, done) = oneshot::channel();
        (self.cmd.send(Cmd::Refresh { reply }).await).map_err(|_| ReleaseError::Closed)?;
        done.await.map_err(|_| ReleaseError::Closed)?
    }

    /// Each kind's window and every release with a state, by kind, newest first.
    pub fn watch(&self) -> watch::Receiver<Arc<Vec<ReleaseInfo>>> {
        self.info.clone()
    }

    /// Tells which releases the nodes run. Cleanup keeps them, and at once removes a kept one
    /// no node runs any more that is outside its kind's window.
    pub fn set_in_use(&self, in_use: InUse) {
        self.unclaimed.send_if_modified(|unclaimed| {
            let before = unclaimed.len();
            unclaimed.retain(|key, _| !in_use.contains(key));
            unclaimed.len() != before
        });
        self.in_use.send_if_modified(|now| {
            let changed = now.as_ref() != Some(&in_use);
            *now = Some(in_use);
            changed
        });
    }

    /// `kind`'s release `tag` halted a Mainnet node at its end of support: it and every older
    /// release are retired for good ([`is_retired`]), as `releases.json` keeps.
    pub async fn retire(&self, kind: NodeKind, tag: &str) {
        let _ = self.cmd.send(Cmd::Retire((kind, tag.to_owned()))).await;
    }
}

/// Starts the releases task: it removes the downloads an earlier run left unfinished, then
/// fetches the lists.
pub fn spawn(config: ReleasesConfig) -> ReleasesHandle {
    let client = fetch::client(config.api.starts_with("https:"));
    let (cmd, cmds) = mpsc::channel(16);
    let (info, watch) = watch::channel(Arc::new(Vec::new()));
    let (in_use, in_use_rx) = watch::channel(None);
    let (held, held_rx) = watch::channel(BTreeMap::new());
    let (unclaimed, _) = watch::channel(BTreeMap::new());
    let unclaimed = Arc::new(unclaimed);
    let programs = config.programs.clone();
    let task = Task {
        // Only a cache of the lists: one that does not read is fetched again.
        stored: (fs::read(&config.state_file).ok())
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default(),
        config,
        client,
        states: BTreeMap::new(),
        failures: BTreeMap::new(),
        list_failures: 0,
        info,
        in_use: in_use_rx,
        held: held_rx,
        unclaimed: unclaimed.clone(),
    };
    tokio::spawn(task.run(cmds));
    ReleasesHandle {
        cmd,
        info: watch,
        programs,
        in_use: Arc::new(in_use),
        held: Arc::new(held),
        unclaimed,
    }
}

/// `releases.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    lists: Vec<KindList>,
    /// The releases a node halted on at their end of support, out of the window for good.
    #[serde(default)]
    retired: BTreeSet<Key>,
    #[serde(default)]
    rejected: Vec<Rejection>,
}

/// A release that failed verification, which the Zeal that rejected it never downloads again.
/// Another Zeal tries it once more: it may carry a newer Sigstore root.
#[derive(Debug, Serialize, Deserialize)]
struct Rejection {
    kind: NodeKind,
    tag: String,
    why: String,
    /// The version of the Zeal that rejected it.
    zeal: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct KindList {
    kind: NodeKind,
    /// GitHub's ETag for `releases`, sent back so that an unchanged list costs nothing.
    etag: Option<String>,
    releases: Vec<GhRelease>,
}

struct Task {
    config: ReleasesConfig,
    client: Result<Client, String>,
    stored: Stored,
    /// Every release with a state other than listed.
    states: BTreeMap<Key, ReleaseState>,
    /// Failed downloads: how many in a row, and when the next try is due.
    failures: BTreeMap<Key, (usize, Due)>,
    /// How many refreshes of the lists in a row failed.
    list_failures: usize,
    info: watch::Sender<Arc<Vec<ReleaseInfo>>>,
    in_use: watch::Receiver<Option<InUse>>,
    held: watch::Receiver<BTreeMap<Key, usize>>,
    unclaimed: Arc<watch::Sender<BTreeMap<Key, Instant>>>,
}

impl Task {
    async fn run(mut self, mut cmds: mpsc::Receiver<Cmd>) {
        self.start_up();
        let mut refresh_due = self.due_after(Duration::ZERO);
        let mut in_use = self.in_use.clone();
        let mut held = self.held.clone();
        let mut unclaimed_rx = self.unclaimed.subscribe();
        loop {
            let (now, wall) = (Instant::now(), (self.config.wall_clock)());
            // A key no node uses any more and outside the window is not tried again.
            let retry = (self.failures.iter())
                .filter(|(key, _)| self.wanted(key))
                .map(|(key, (_, due))| (due.instant(now, wall), key.clone()))
                .min();
            let refresh_at = refresh_due.instant(now, wall);
            let retry_at = retry.as_ref().map_or(refresh_at, |(due, _)| *due);
            let unclaimed_at = self.unclaimed.borrow().values().copied().min();
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(Cmd::Fetch { key, reply }) => {
                        let _ = reply.send(self.fetch(key).await);
                    }
                    Some(Cmd::Refresh { reply }) => {
                        let refreshed = self.refresh().await;
                        refresh_due = self.next_refresh(refreshed.is_ok());
                        let _ = reply.send(refreshed);
                    }
                    Some(Cmd::Retire(key)) => if self.stored.retired.insert(key) {
                        self.store();
                        self.clean_up();
                        self.publish();
                    },
                    None => break,
                },
                Ok(()) = in_use.changed() => {
                    self.clean_up();
                    self.publish();
                }
                Ok(()) = held.changed() => {
                    self.clean_up();
                    self.publish();
                }
                Ok(()) = unclaimed_rx.changed() => {}
                () = async {
                    match unclaimed_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.clean_up();
                    self.publish();
                }
                () = tokio::time::sleep_until(refresh_at) => {
                    let refreshed = self.refresh().await;
                    refresh_due = self.next_refresh(refreshed.is_ok());
                }
                () = tokio::time::sleep_until(retry_at), if retry.is_some() => {
                    if let Some((_, key)) = retry {
                        let _ = self.fetch(key).await;
                    }
                }
                // Nothing tells the task the computer woke: it reads the wall clock again.
                () = tokio::time::sleep(WALL_CLOCK_LOOK) => {}
            }
        }
    }

    /// `wait` from now, by both clocks.
    fn due_after(&self, wait: Duration) -> Due {
        Due::after(wait, (self.config.wall_clock)())
    }

    /// When the lists are fetched next, after a refresh that fetched them all or not: after
    /// [`REFRESH_EVERY`], or after [`RETRY_AFTER`] while they fail.
    fn next_refresh(&mut self, fetched: bool) -> Due {
        let wait = if fetched {
            self.list_failures = 0;
            REFRESH_EVERY
        } else {
            let wait = RETRY_AFTER[self.list_failures.min(RETRY_AFTER.len() - 1)];
            self.list_failures = self.list_failures.saturating_add(1);
            Duration::from_secs(wait)
        };
        self.due_after(wait)
    }

    /// Removes the downloads a crash or a quit cut short, and reads which releases are kept and
    /// which this Zeal rejected.
    fn start_up(&mut self) {
        for entry in fs::read_dir(&self.config.programs).into_iter().flatten() {
            let Ok(entry) = entry else { continue };
            let temp = entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX);
            if temp
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && let Err(err) = fs::remove_dir_all(entry.path())
            {
                tracing::warn!("{} was not removed: {err}", entry.path().display());
            }
        }
        for (kind, _) in &self.config.sources {
            let dir = self.config.programs.join(kind.slug());
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let Some(tag) = name.to_str().filter(|tag| is_tag(tag)) else {
                    continue;
                };
                if let Some(verified) = Verified::read(&entry.path()) {
                    let state = ReleaseState::Verified {
                        sha256: verified.sha256,
                        commit: verified.commit,
                    };
                    self.states.insert((*kind, tag.to_owned()), state);
                }
            }
        }
        (self.stored.rejected).retain(|rejection| rejection.zeal == ZEAL_VERSION);
        for Rejection { kind, tag, why, .. } in &self.stored.rejected {
            let state = ReleaseState::Rejected { why: why.clone() };
            self.states.insert((*kind, tag.clone()), state);
        }
        self.publish();
    }

    /// Whether a node uses `key` or it is in its kind's window and not retired: only those are
    /// downloaded again by themselves.
    fn wanted(&self, key: &Key) -> bool {
        let used = self
            .in_use
            .borrow()
            .as_ref()
            .is_some_and(|in_use| in_use.contains(key));
        used || self.kept(key.0).contains(&key.1)
    }

    fn list(&self, kind: NodeKind) -> Option<&KindList> {
        self.stored.lists.iter().find(|list| list.kind == kind)
    }

    fn listed(&self, kind: NodeKind, tag: &str) -> Option<&GhRelease> {
        (self.list(kind)?.releases.iter()).find(|release| release.tag_name == tag)
    }

    /// `key`'s program: kept already and still the file Zeal verified, or downloaded and
    /// verified now. Its state and any retry follow from the outcome.
    async fn fetch(&mut self, key: Key) -> Result<PathBuf, ReleaseError> {
        if let Some(ReleaseState::Verified { .. }) = self.states.get(&key) {
            let program = program_path(&self.config.programs, key.0, &key.1);
            if still_verified(&program).await {
                return Ok(program);
            }
            // Its folder is replaced once it is verified again.
            tracing::warn!(
                kind = key.0.slug(),
                tag = key.1,
                "a kept release changed or went; downloading it again"
            );
            self.states.remove(&key);
        }
        let source = match self.states.get(&key) {
            _ if !is_tag(&key.1) => {
                let why = format!("{:?} is not a release tag", key.1);
                return Err(ReleaseError::Unsupported(why));
            }
            Some(ReleaseState::Rejected { why }) => {
                return Err(ReleaseError::Rejected(why.clone()));
            }
            Some(ReleaseState::Unsupported { why }) => {
                return Err(ReleaseError::Unsupported(why.clone()));
            }
            _ => (self.config.sources.iter())
                .find(|(kind, _)| *kind == key.0)
                .map(|(_, source)| source.clone())
                .ok_or_else(|| {
                    let kind = key.0.label();
                    ReleaseError::Unsupported(format!("Zeal does not download {kind} releases"))
                })?,
        };
        let result = match source.asset_for(&key.1, self.listed(key.0, &key.1)) {
            Err(why) => Err(ReleaseError::Unsupported(why)),
            Ok(asset) => {
                let downloading = ReleaseState::Downloading {
                    done: 0,
                    total: None,
                };
                self.states.insert(key.clone(), downloading);
                self.publish();
                self.download(&key, &source, &asset).await
            }
        };
        self.finish(key, result)
    }

    /// Downloads `key`'s `asset` into a temporary folder in `<data>/programs`, verifies it, then
    /// moves its program to `<data>/programs/<kind>/<tag>/`. The folder goes whatever fails.
    async fn download(
        &self,
        key: &Key,
        source: &ReleaseSource,
        asset: &str,
    ) -> Result<Verified, ReleaseError> {
        let (kind, tag, programs) = (key.0, key.1.as_str(), &self.config.programs);
        let client = self.client()?;
        fs::create_dir_all(programs)?;
        let temp = (tempfile::Builder::new().prefix(TEMP_PREFIX)).tempdir_in(programs)?;
        let archive = temp.path().join("archive");
        let base = format!(
            "{}/{}/releases/download/{tag}/",
            self.config.downloads, source.repo
        );
        let stall = self.config.download_stall;
        let send = self.config.send;
        let get = |name: &str| request(client, send, format!("{base}{name}"), stall);
        let signed = async {
            let sums = body(get(source.sums).await?, verify::MAX_SIGNED, stall).await?;
            let signature = body(get(source.signature).await?, verify::MAX_SIGNED, stall).await?;
            let commit = match source.verifier {
                Verifier::Sigstore => verify::zebra_sums(&sums, &signature, tag)?,
                Verifier::Minisign { key } => {
                    verify::zakura_sums(&sums, &signature, key, tag).map(|()| None)?
                }
            };
            let expected = verify::sum_of(&sums, asset)?;
            let publish = |done, total| {
                self.info.send_modify(|releases| {
                    let releases = Arc::make_mut(releases).iter_mut();
                    for release in releases.filter(|r| (r.kind, &r.tag) == (key.0, &key.1)) {
                        release.state = ReleaseState::Downloading { done, total };
                    }
                });
            };
            let max = self.config.max_download;
            let limits = (stall, PROGRESS_EVERY);
            let archive_sha256 =
                fetch::save(get(asset).await?, &archive, max, limits, publish).await?;
            if archive_sha256 != expected {
                let why = format!("{asset} does not match its signed checksum");
                return Err(ReleaseError::Rejected(why));
            }
            let bundle_digest = format!("{:x}", Sha256::digest(&signature));
            Ok((archive_sha256, commit, bundle_digest))
        };
        let (archive_sha256, commit, bundle_digest) = signed.await?;
        let (dir, member) = (temp.path().to_path_buf(), source.member);
        let (sha256, size) = tokio::task::spawn_blocking(move || -> Result<_, ReleaseError> {
            let program = verify::extract(fs::File::open(&archive)?, member, &dir)?;
            fs::remove_file(&archive)?;
            let (mut hasher, mut program) = (Sha256::new(), fs::File::open(program)?);
            let size = io::copy(&mut program, &mut hasher)?;
            program.sync_all()?;
            Ok((format!("{:x}", hasher.finalize()), size))
        })
        .await
        .map_err(|err| ReleaseError::Failed(err.to_string()))??;
        check_version(kind, tag, &temp.path().join(kind.program())).await?;
        let verified = Verified {
            sha256,
            size,
            archive_sha256,
            commit,
            bundle_digest,
            verified_at: unix_now(),
        };
        let json = serde_json::to_vec_pretty(&verified).expect("plain data serializes");
        // The program, verified.json and the folder's entries are on disk before the rename,
        // so a power cut leaves a temporary folder or a whole release, never a short program
        // Zeal would take as verified.
        let (record, dir) = (temp.path().join(VERIFIED_FILE), temp.path().to_path_buf());
        tokio::task::spawn_blocking(move || {
            fsutil::write_atomic(&record, &json)?;
            fs::File::open(dir)?.sync_all()
        })
        .await
        .map_err(|err| ReleaseError::Failed(err.to_string()))??;
        fs::create_dir_all(programs.join(kind.slug()))?;
        let dest = programs.join(kind.slug()).join(tag);
        // A folder there without a readable `verified.json` is not a kept release.
        match fs::symlink_metadata(&dest) {
            // A node's data folder chosen as the release's, or inside it: only the release's own
            // files are replaced, `verified.json` gone first and back last, so a power cut leaves
            // no record of another program.
            Ok(meta) if meta.is_dir() && holds_more_than_a_release(&dest, kind) => {
                remove_existing(&dest.join(VERIFIED_FILE))?;
                for name in [kind.program(), VERIFIED_FILE] {
                    fs::rename(temp.path().join(name), dest.join(name))?;
                }
                fs::File::open(&dest)?.sync_all()?;
                return Ok(verified);
            }
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&dest)?,
            Ok(_) => fs::remove_file(&dest)?,
            Err(_) => {}
        }
        let temp = temp.keep();
        fs::rename(&temp, &dest).inspect_err(|_| {
            let _ = fs::remove_dir_all(&temp);
        })?;
        Ok(verified)
    }

    fn client(&self) -> Result<&Client, ReleaseError> {
        (self.client.as_ref()).map_err(|why| ReleaseError::Failed(why.clone()))
    }

    /// Records how `key`'s download ended, and the answer to its fetch.
    fn finish(
        &mut self,
        key: Key,
        result: Result<Verified, ReleaseError>,
    ) -> Result<PathBuf, ReleaseError> {
        let (kind, tag) = (key.0.slug(), key.1.as_str());
        let failures = self.failures.remove(&key).map_or(0, |(count, _)| count);
        let state = match &result {
            Ok(verified) => {
                tracing::info!(kind, tag, "release verified");
                ReleaseState::Verified {
                    sha256: verified.sha256.clone(),
                    commit: verified.commit.clone(),
                }
            }
            Err(ReleaseError::Rejected(why)) => {
                tracing::warn!(kind, tag, "release rejected: {why}");
                (self.stored.rejected).retain(|r| (r.kind, &r.tag) != (key.0, &key.1));
                self.stored.rejected.push(Rejection {
                    kind: key.0,
                    tag: key.1.clone(),
                    why: why.clone(),
                    zeal: ZEAL_VERSION.into(),
                });
                self.store();
                ReleaseState::Rejected { why: why.clone() }
            }
            Err(ReleaseError::Unsupported(why)) => ReleaseState::Unsupported { why: why.clone() },
            Err(err) if !self.wanted(&key) => {
                let why = err.to_string();
                tracing::warn!(kind, tag, "release download failed: {why}");
                ReleaseState::Failed {
                    why,
                    retry_at: None,
                }
            }
            Err(err) => {
                let why = err.to_string();
                let wait = RETRY_AFTER[failures.min(RETRY_AFTER.len() - 1)];
                tracing::warn!(kind, tag, wait, "release download failed: {why}");
                let wall = (self.config.wall_clock)();
                let due = Due::after(Duration::from_secs(wait), wall);
                self.failures
                    .insert(key.clone(), (failures.saturating_add(1), due));
                let since_epoch = wall.duration_since(UNIX_EPOCH).map_or(0, |at| at.as_secs());
                let retry_at = Some(since_epoch.saturating_add(wait));
                ReleaseState::Failed { why, retry_at }
            }
        };
        let path = program_path(&self.config.programs, key.0, &key.1);
        self.states.insert(key, state);
        self.publish();
        result.map(|_| path)
    }

    /// Fetches every kind's list, keeping the last good one, then removes the releases no
    /// longer kept. Fails with each kind whose list was not fetched and why.
    async fn refresh(&mut self) -> Result<(), ReleaseError> {
        let mut changed = false;
        let mut failed = Vec::new();
        for (kind, source) in self.config.sources.clone() {
            let etag = self.list(kind).and_then(|list| list.etag.clone());
            match self.fetch_list(source.repo, etag).await {
                Ok(None) => {}
                Ok(Some((releases, etag))) => {
                    changed = true;
                    // A release listed before its archives were uploaded may have them now.
                    let unsupported = |state: &_| matches!(state, ReleaseState::Unsupported { .. });
                    (self.states).retain(|key, state| key.0 != kind || !unsupported(state));
                    self.stored.lists.retain(|list| list.kind != kind);
                    (self.stored.lists).push(KindList {
                        kind,
                        etag,
                        releases,
                    });
                }
                Err(why) => {
                    tracing::warn!(kind = kind.slug(), "release list not fetched: {why}");
                    failed.push(format!("{}: {why}", kind.label()));
                }
            }
        }
        if changed {
            self.store();
        }
        self.clean_up();
        self.publish();
        if failed.is_empty() {
            Ok(())
        } else {
            Err(ReleaseError::Failed(failed.join("; ")))
        }
    }

    /// Writes `releases.json`.
    fn store(&self) {
        let file = &self.config.state_file;
        let json = serde_json::to_vec_pretty(&self.stored).expect("plain data serializes");
        let written = (file.parent().map_or(Ok(()), fs::create_dir_all))
            .and_then(|()| fsutil::write_atomic(file, &json));
        if let Err(err) = written {
            tracing::warn!("{} was not written: {err}", file.display());
        }
    }

    /// `kind`'s window now.
    fn window(&self, kind: NodeKind) -> Vec<String> {
        let Some(list) = self.list(kind) else {
            return Vec::new();
        };
        window(&list.releases, unix_now(), self.config.keep, MAX_AGE_DAYS)
    }

    /// The tags of `kind` a Mainnet node halted on at their end of support.
    fn retired(&self, kind: NodeKind) -> BTreeSet<String> {
        (self.stored.retired.iter())
            .filter(|key| key.0 == kind)
            .map(|(_, tag)| tag.clone())
            .collect()
    }

    /// `kind`'s window less its retired releases: the ones kept downloaded with no node using
    /// them.
    fn kept(&self, kind: NodeKind) -> Vec<String> {
        let retired = self.retired(kind);
        let mut window = self.window(kind);
        window.retain(|tag| !is_retired(tag, &retired));
        window
    }

    /// The releases of `repo`, with their ETag, or `None` when they did not change since
    /// `etag`.
    async fn fetch_list(
        &self,
        repo: &str,
        etag: Option<String>,
    ) -> Result<Option<(Vec<GhRelease>, Option<String>)>, ReleaseError> {
        let url = format!("{}/repos/{repo}/releases?per_page=100", self.config.api);
        let mut request = (self.client()?.get(url))
            .header(ACCEPT, "application/vnd.github+json")
            .timeout(LIST_TIMEOUT);
        if let Some(etag) = etag {
            request = request.header(IF_NONE_MATCH, etag);
        }
        let response = (self.config.send)(request).await.map_err(failed)?;
        if response.status() == StatusCode::NOT_MODIFIED {
            return Ok(None);
        }
        let response = response.error_for_status().map_err(failed)?;
        let etag = (response.headers().get(ETAG))
            .and_then(|etag| etag.to_str().ok())
            .filter(|etag| etag.len() <= 256)
            .map(str::to_owned);
        let list = body(response, MAX_LIST, LIST_TIMEOUT).await?;
        let mut releases: Vec<GhRelease> = serde_json::from_slice(&list)
            .map_err(|err| ReleaseError::Failed(format!("the list does not parse: {err}")))?;
        releases.retain(|release| is_tag(&release.tag_name));
        releases.truncate(100);
        Ok(Some((releases, etag)))
    }

    /// Removes each kept release that no node uses and that is outside its kind's window, and
    /// forgets the failed or unsupported fetches of the others. A kind whose list was never
    /// fetched keeps all of its releases, and nothing goes before the nodes' releases are known.
    /// A kept release is a folder named as a tag with a readable `verified.json`: anything else
    /// in `<data>/programs/<kind>`, such as a node's data folder chosen there, stays. A release
    /// folder that holds more than the release (a node's data folder chosen as it, or inside
    /// it) loses only the release's own files ([`remove_release`]).
    fn clean_up(&mut self) {
        let now = Instant::now();
        self.unclaimed.send_if_modified(|unclaimed| {
            let before = unclaimed.len();
            unclaimed.retain(|_, until| now < *until);
            unclaimed.len() != before
        });
        let Some(in_use) = self.in_use.borrow().clone() else {
            return;
        };
        let held = self.held.borrow().clone();
        let unclaimed = self.unclaimed.borrow().clone();
        let unwanted: Vec<Key> = (self.states.iter())
            .filter(|(_, state)| {
                matches!(
                    state,
                    ReleaseState::Failed { .. } | ReleaseState::Unsupported { .. }
                )
            })
            .map(|(key, _)| key.clone())
            .chain(self.failures.keys().cloned())
            .filter(|key| !self.wanted(key))
            .collect();
        for key in unwanted {
            self.states.remove(&key);
            self.failures.remove(&key);
        }
        for list in &self.stored.lists {
            let window = self.kept(list.kind);
            let dir = self.config.programs.join(list.kind.slug());
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let key = (list.kind, entry.file_name().to_string_lossy().into_owned());
                if window.contains(&key.1)
                    || in_use.contains(&key)
                    || held.contains_key(&key)
                    || unclaimed.contains_key(&key)
                    || !entry.file_type().is_ok_and(|kind| kind.is_dir())
                    || !is_tag(&key.1)
                    || Verified::read(&entry.path()).is_none()
                {
                    continue;
                }
                match remove_release(&entry.path(), list.kind) {
                    Ok(()) => {
                        tracing::info!(kind = list.kind.slug(), tag = key.1, "release removed");
                        // A rejection outlives the folder of the copy Zeal verified before.
                        if let Some(ReleaseState::Verified { .. }) = self.states.get(&key) {
                            self.states.remove(&key);
                        }
                    }
                    Err(err) => tracing::warn!("{} was not removed: {err}", entry.path().display()),
                }
            }
        }
    }

    /// Publishes each kind's window and every release with a state, newest first.
    fn publish(&self) {
        let mut releases = Vec::new();
        for (kind, source) in &self.config.sources {
            let (window, retired) = (self.window(*kind), self.retired(*kind));
            let with_state = self.states.keys().filter(|key| key.0 == *kind);
            let tags: BTreeSet<&String> = (window.iter())
                .chain(with_state.map(|(_, tag)| tag))
                .collect();
            for tag in tags {
                let listed = self.listed(*kind, tag);
                let state = match self.states.get(&(*kind, tag.clone())) {
                    Some(state) => state.clone(),
                    None => match source.asset_for(tag, listed) {
                        Ok(_) => ReleaseState::Listed,
                        Err(why) => ReleaseState::Unsupported { why },
                    },
                };
                releases.push(ReleaseInfo {
                    kind: *kind,
                    tag: tag.clone(),
                    published_at: listed.and_then(GhRelease::published).unwrap_or(0),
                    in_window: window.contains(tag),
                    retired: is_retired(tag, &retired),
                    state,
                });
            }
        }
        releases.sort_by(|a, b| {
            (a.kind.cmp(&b.kind))
                .then(b.published_at.cmp(&a.published_at))
                .then(b.tag.cmp(&a.tag))
        });
        self.info.send_if_modified(|info| {
            let changed = **info != releases;
            if changed {
                *info = Arc::new(releases);
            }
            changed
        });
    }
}

/// `response`'s body, refused past `max` bytes or once nothing arrives for `stall`.
async fn body(
    mut response: Response,
    max: usize,
    stall: Duration,
) -> Result<Vec<u8>, ReleaseError> {
    let over = || ReleaseError::Failed(format!("the answer is over {} KiB", max / 1024));
    if (response.content_length()).is_some_and(|len| u64::try_from(max).is_ok_and(|max| len > max))
    {
        return Err(over());
    }
    let mut body = Vec::new();
    while let Some(chunk) = fetch::unstalled(stall, response.chunk()).await? {
        if body.len().saturating_add(chunk.len()) > max {
            return Err(over());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A release file, sent by `send`, whose answer must start within `stall`. One that is not
/// there is Unsupported, not tried again: the tag does not exist, or its release does not publish
/// the file.
async fn request(
    client: &Client,
    send: fn(RequestBuilder) -> Sending,
    url: String,
    stall: Duration,
) -> Result<Response, ReleaseError> {
    let response = fetch::unstalled(stall, send(client.get(&url))).await?;
    if response.status() == StatusCode::NOT_FOUND {
        let file = url.rsplit('/').next().unwrap_or_default();
        let why = format!("there is no such release, or it has no {file}");
        return Err(ReleaseError::Unsupported(why));
    }
    response.error_for_status().map_err(failed)
}

/// Whether `version`, a program's answer, is `ver` itself, or `ver` with a prerelease suffix
/// (`-`) or build metadata (`+`).
fn names_version(version: &str, ver: &str) -> bool {
    version
        .strip_prefix(ver)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['+', '-']))
}

/// `program`'s `--version`, in the environment `kind`'s nodes get, must name `tag`'s version.
/// Its archive matched the signed checksum, so only a program that answers as another program
/// or version is rejected. One that does not run here (a newer C library, a CPU it was not
/// built for, a folder that may not run programs) is unsupported, with its own words, and one
/// too slow to answer, or that the system could not run for the moment
/// ([`NoVersion::Busy`]), is tried again later.
async fn check_version(kind: NodeKind, tag: &str, program: &Path) -> Result<(), ReleaseError> {
    let ver = tag.strip_prefix('v').unwrap_or(tag);
    let asked = impls::ask_version(impls::of(kind), program);
    match tokio::time::timeout(impls::VERSION_LIMIT, asked).await {
        Ok(Ok(version)) if names_version(&version, ver) => Ok(()),
        Ok(Ok(version)) => Err(ReleaseError::Rejected(format!(
            "its program is version {version}, not {ver}"
        ))),
        Ok(Err(NoVersion::Answered(why))) => Err(ReleaseError::Rejected(format!(
            "its program did not answer --version: {why}"
        ))),
        Ok(Err(NoVersion::DidNotRun(why))) => Err(ReleaseError::Unsupported(format!(
            "its program does not run on this computer: {why}"
        ))),
        Ok(Err(NoVersion::Busy(why))) => Err(ReleaseError::Failed(format!(
            "its program could not be run for the moment: {why}"
        ))),
        Err(_) => Err(ReleaseError::Failed(
            "its program did not answer --version in time".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{NodeKind, ReleaseError, check_version, names_version};

    /// A program the system cannot run for the moment (on Linux, one still open for writing:
    /// ETXTBSY) is tried again later, not marked unsupported until the list changes.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_program_busy_for_the_moment_is_tried_again() {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().expect("tempdir");
        let program = dir.path().join("zebrad");
        let mut open = std::fs::File::create(&program).expect("create");
        open.write_all(b"#!/bin/sh\necho zebrad 1.0.0\n")
            .expect("write");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        // `open` is still open for writing, so running the file fails with ETXTBSY.
        let checked = check_version(NodeKind::Zebrad, "v1.0.0", &program).await;
        assert!(
            matches!(checked, Err(ReleaseError::Failed(_))),
            "{checked:?}"
        );
        drop(open);
        let checked = check_version(NodeKind::Zebrad, "v1.0.0", &program).await;
        assert_eq!(checked, Ok(()));
    }

    /// M4 review: `--version` was a substring test, so for v1.9.1 a program answering 1.9.10
    /// or 11.9.1 passed.
    #[test]
    fn a_program_must_answer_the_tags_version_itself() {
        for version in ["1.9.1", "1.9.1+abc123", "1.9.1-rc.1"] {
            assert!(names_version(version, "1.9.1"), "{version}");
        }
        for version in ["1.9.10", "11.9.1", "1.9.1.2", "v1.9.1", ""] {
            assert!(!names_version(version, "1.9.1"), "{version}");
        }
    }
}
