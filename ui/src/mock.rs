//! A fake backend used when the page is not running inside Tauri (`trunk serve` in a browser),
//! so every page can be developed and demonstrated without zebrad.
//!
//! The fake state lives in reference-counted signals; commands change it after short delays to
//! mimic zebrad starting and stopping. The log corpus is in [`log_lines`], the updater in
//! [`updates`], the `zebrad.toml` simulation in [`config`], the resource samples and the
//! stored history `get_series` reads in [`resources`], and the Compare page in [`perf`].
//!
//! # URL flags
//!
//! The page URL's query picks the state the mock starts in. [`Flags`] reads every flag once,
//! when the page loads, and flags combine (`?firstrun&stale`). ui/README.md describes what
//! each state looks like.
//!
//! | Flag | Effect |
//! | --- | --- |
//! | `?firstrun` | The first run is not done: the wizard opens and zebrad stays stopped until Finish. |
//! | `?storeddir` | With `?firstrun`: a data folder was chosen in an earlier, unfinished first run. |
//! | `?running` | zebrad runs from the start, even with `?firstrun`, and Start fails while it runs. |
//! | `?stale` | A zebrad from an earlier launcher run is still running: Start fails until "Stop it and start". |
//! | `?configfail` | The first `read_config` fails, as for an unreadable file. |
//! | `?eos=soon` | The end of support is 10 days away, inside the warning window, instead of 41. |
//! | `?eos=halt` | zebrad refuses to run past its end of support and fails. |
//! | `?update=available`, `downloading`, `ready`, `countdown`, `error`, `health` | The updater starts in that state, with the mode that goes with it ([`updates::UpdateFlag`]). |
//! | `?deb` | This installation cannot update itself: "Open releases page" instead of Install. |
//! | `?stalecheck` | No successful update check for 20 days: the stale-check warning. |
//! | `?stalled` | The sync stalls: the height stops moving while the tip estimate creeps on, no blocks are committed, and zebrad's progress lines report the stall (the verdict's "Sync stalled"). |
//! | `?nopeers` | zebrad finds no peers: 0 peers in every sample and gauge, an empty peer list, the initial connections fail and the log waits for ready peers (the verdict's "No peers" once two minutes of samples agree). |
//! | `?rpcfail` | Zeal cannot read zebrad's RPC cookie: every poll of the tip fails, 10 s apart, so no statistics, details or metrics come, and the RPC problem counts up from the first failure ("Waiting for zebrad's RPC · cannot read the RPC cookie", then "RPC not answering" after a minute). |
//! | `?crashloop` | zebrad panics about 15 s after every start and the launcher restarts it after a backoff that doubles (5, 10, 20 s): "zebrad crashed", then "Crash loop" from the third crash, with the exits and restarts in the log and on the timeline. |
//! | `?os=macos`, `?os=windows` | The resource samples report that platform's figures: memory pressure on macOS; commit, handles, and no thread counts or parent links on Windows ([`resources`]). Linux is the default. Off Linux no release is listed or fetched, so the add-node dialog offers no Release. |
//! | `?children` | zebrad runs a `block_notify_command` in cycles of three resource samples: an `sh` with `notify-block` under it, then also 40 `curl`s, more than a sample lists ("and 11 more"), then `notify-block` alone, orphaned ([`resources::block_notify`]). |
//! | `?unreadable` | The resource samples report CPU and I/O as refused by the OS: the CPU tile reads "not available" and the Disk tile "the system does not report them". |
//! | `?readerpanic` | The resource reader panics 30 s into the first run: the samples stop while zebrad keeps running, so the Resources card says it is not measured until zebrad's next run, which Restart starts ([`resources::reader_panicked`]). |
//! | `?backfill` | zebrad's run started 45 minutes before the page loaded, and its resource samples and the computer's of the 40 minutes before the load reach the page at once, so the Resources card's charts have history from the start ([`resources::backfill`]). |
//! | `?lowdisk` | The volume with the main node's data has 1.4 GB free: "Disk almost full", and the Disk tile's warning tone ([`resources::volumes`]). With `?crashloop` each crash says so. |
//! | `?lowdisk=low` | That volume has 12 GB free: "Disk space low" after a minute, at once with `?backfill`. |
//! | `?lowmem` | Other programs leave 4 % of the memory available (critical pressure on macOS, the commit charge at 96 % of its limit on Windows), with `?backfill`'s history: "Memory nearly exhausted", and the Memory tile's warning tone ([`resources::short_of_memory`]). On Windows the available memory gives the reason. With `?crashloop`, zebrad is killed by signal 9 instead of panicking (on Windows it still crashes), and each exit says the memory was almost out. |
//! | `?lowmem=low` | 8 % available (warning pressure on macOS), with `?backfill`'s history: "Memory low". |
//! | `?lowmem=commit` | Windows (it brings `?os=windows` along): the memory available as usual and the commit charge at 96 % of its limit, with `?backfill`'s history: "Memory nearly exhausted" for the commit charge ("Windows has committed 23 of 24 GiB (96 %)"). With `?crashloop` each crash says Windows was almost out of memory to commit. |
//! | `?lowmem=restart` | As `?lowmem`, on an 8 GiB computer whose syncing zebrad holds most of it, as in zebra#9699: the verdict offers Restart. |
//! | `?nofit` | The volume with the main node's data has 40 GB free beside its 248.3 GB of state while it syncs Mainnet: "The chain may not fit" after a minute, at once with `?backfill`. |
//! | `?leftover` | Removing a node with its chain state deleted takes it off the list but leaves its folder behind, as when the backend cannot delete a file: the error banner names the folder. |
//! | `?herd` | Three more nodes run beside zebrad (Zebra and a pruned Zakura on Testnet, Zakura on Mainnet), so the sidebar, the Overview and the node pages show several nodes, and the add-node dialog adds more ([`herd`], docs/MULTI-NODE.md). Each node's process tree has samples of its own, and the computer has 16 CPUs and 32 GiB ([`resources`]). The status document's alerts and peer sets give the Overview's problems strip and both of Churn's captions ([`nodes::status_doc`]). Its nodes sync, so the Compare page has no block timings and says why; with `?attip` or `?agree` they are at the tip and it has them ([`perf`]). |
//! | `?map` | The map's GeoIP table is installed from the start; without it the map offers its download, which the mock runs in 10 s ([`peers`]). |
//! | `?viewer` | The page plays a website viewer's session: [`backend::can_write`](crate::backend::can_write) is false, so the pages show what a viewer sees (plain values in Zeal settings, no save bars or node commands). The commands still reach the mock. |
//! | `?declared` | The page plays the website of a zeal-headless whose `headless.toml` owns the nodes the page starts with and every setting it can set ([`file_owns`]): node Settings and Zeal settings show those read-only, with no Remove node or "Change…". `update_node`, `remove_node` and `choose_data_dir` refuse a change to them as the server does. |
//! | `?crawl` | Network crawling is on, so the map has reachable nodes and the crawler's cost, Block origins a Mainnet block every 25 s ([`peers`]), and Zeal settings the crawler's cost. |
//! | `?beta=unavailable` | Beta is disabled in the add-node picker and mock `add_node` rejects a Beta draft, even when its pin is newer than Stable. Without this mock-only override, channel availability follows the actual pins. |
//! | `?attip` | zebrad is at the tip near 3,551,000 (past NU7) and mines a block every 25 s. The end of support keeps its distance above the tip. |
//! | `?tip=<h>` | Like `?attip`, at height `h`, a block per the era's target spacing. |
//! | `?herd&agree` | The herd's agreement ([`agreement`], docs/HERD.md): Zebra · Mainnet 2 joins, zebrad and Zakura · Mainnet are at the tip, and the three agree. Implies `?herd` and `?attip`. |
//! | `&agree=behind`, `stall`, `fork`, `race`, `split`, `impl`, `channels`, `restart`, `deepfork`, `silent`, `herdstall`, `replaced`, `pair`, `otherchain` | A scenario: a node lagging, stuck, on a chain of its own, racing; a split without a majority; Zakura on its own chain (implementations disagree); Zebra · Mainnet 3 on Beta on its own chain (channels disagree); a node restarting; a fork past the rollback window; a node that does not answer probes; no new block on any node (the herd stalls); a node stuck on a block the others replaced; zebrad and Zakura alone, each on a chain of its own; Zakura catching up on another chain ([`agreement`]). |
//!
//! The launcher's own notes (`zebrad started (pid N)`, `stop requested (SIGTERM)`,
//! `zebrad exited (exit code 0, Clean, stop requested)`, `restarting zebrad in 5s`) join the
//! log stream as they do in the real backend, each with its typed `event`
//! ([`SupervisorEvent`]): the Dashboard's "This run" reads those events, not the notes' text.

mod config;
mod details;
mod log_lines;
mod metrics;
mod resources;
mod status;
mod updates;

pub mod agreement;
pub mod docs;
pub mod herd;
pub mod nodes;
pub mod peers;
pub mod perf;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_types::{
    ConfigDocument, EosInfo, ExitClass, ExitInfo, FirstRunInfo, LogCounts, LogLevel, LogLine,
    LogStream, MachineResources, MetricsSnapshot, Network, NodeDataDirChoice, NodeDetails, NodeId,
    NodeInfo, NodeResources, NodeStats, OpenTarget, Phase, RpcProblem, RpcProblemKind, Settings,
    StaleProcessInfo, Status, StopHow, SupervisorEvent, UpdateHealthFailure, UpdateInfo,
    UpdateMode, UpdateState,
    history::{CompareReply, NodeRange},
    metrics::METRICS_INTERVAL,
    web::FileOwns,
};
use leptos::prelude::*;

use crate::{
    clock::{self, sleep},
    format,
};

use config::SAMPLE_CONFIG;
use log_lines::{sample_line, startup_left};
use metrics::MetricsInput;
pub use resources::get_series;
use resources::{LowDisk, LowMemory, MockTree, OsFlag};
use updates::{MOCK_RELEASES_URL, MOCK_VERSION, UpdateFlag, health_failure};
pub use updates::{
    cancel_update, check_for_update, get_update_info, install_update, on_update_health_failed,
    on_update_info, on_update_state,
};

/// The launcher's own data directory in the mock.
const DEFAULT_DATA_DIR: &str = "/home/user/.local/share/org.zfnd.zeal";

/// What the mock folder picker returns.
const PICKED_DATA_DIR: &str = "/mnt/storage/zebra";

/// Free space at [`DEFAULT_DATA_DIR`]: below the 300 GB warning, so the warning shows.
const FREE_AT_DEFAULT: u64 = 212_400_000_000;

/// Free space at [`PICKED_DATA_DIR`].
const FREE_AT_PICKED: u64 = 1_834_500_000_000;

/// The data directory `?firstrun&storeddir` starts with, as if chosen in an earlier, unfinished
/// first run.
const STORED_DATA_DIR: &str = "/media/small-disk/zebra";

/// Free space at any other folder, such as [`STORED_DATA_DIR`]: below the warning.
const FREE_ELSEWHERE: u64 = 120_000_000_000;

/// The size of the chain state outside first-run mode.
const SYNCED_STATE_BYTES: u64 = 248_300_000_000;

/// The height the first mock run starts at.
const FIRST_HEIGHT: u64 = 2_950_000;

/// zebrad's estimate of the chain tip when the mock starts.
const FIRST_TIP: u64 = 3_120_000;

/// The warning the mock's zebrad reports in `getinfo.errors`.
const MOCK_WARNING: &str = "(mock) no initial peers in the network config";

/// What `?rpcfail`'s failed polls say, as the backend's cookie error does.
const MOCK_COOKIE_ERROR: &str = "could not read the RPC cookie \
    /home/user/.local/share/org.zfnd.zeal/zebrad-mainnet/.cookie: (mock) Permission denied";

/// Where `?attip` puts zebrad: past NU7 (3,543,405), so Ironwood, the burn and the shielded
/// budget show.
const AT_TIP_HEIGHT: u64 = 3_551_000;

/// How long a `?crashloop` run lives before it panics.
const CRASH_AFTER: Duration = Duration::from_secs(15);

/// Stats ticks, one a second, from one metrics snapshot to the next: the backend reads the
/// page every [`METRICS_INTERVAL`], and the UI's metrics history is sized for that.
const METRICS_TICKS: u64 = METRICS_INTERVAL.as_secs();

/// The metrics snapshot stats tick `tick` publishes, counted from the first: one every
/// [`METRICS_TICKS`].
fn metrics_tick(tick: u64) -> Option<u64> {
    tick.is_multiple_of(METRICS_TICKS)
        .then_some(tick / METRICS_TICKS)
}

/// The first restart delay of `?crashloop`; it doubles with every crash up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(20);

/// The panic a `?crashloop` run dies of, as zebrad prints it on stderr.
const PANIC_LINE: &str =
    "thread 'tokio-rt-worker' (210439) panicked at zebra-network/src/peer/connection.rs:1313:23:";
const PANIC_DETAIL: &str = "(mock) called `Option::unwrap()` on a `None` value";

/// A query string such as `?firstrun&eos=halt` as `(key, value)` pairs.
fn query_params(search: &str) -> Vec<(String, String)> {
    search
        .trim_start_matches('?')
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.to_owned(), value.to_owned())
        })
        .collect()
}

/// The `?flag`s of the page URL; the module doc says what each does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Flags {
    /// `?firstrun`.
    first_run: bool,
    /// `?storeddir`.
    stored_dir: bool,
    /// `?running`.
    running: bool,
    /// `?stale`.
    stale: bool,
    /// `?configfail`.
    config_fail: bool,
    /// `?eos=…`.
    eos: EosFlag,
    /// `?update=…`.
    update: Option<UpdateFlag>,
    /// `?deb`.
    deb: bool,
    /// `?stalecheck`.
    stale_check: bool,
    /// `?stalled`.
    stalled: bool,
    /// `?nopeers`.
    no_peers: bool,
    /// `?rpcfail`.
    rpc_fail: bool,
    /// `?crashloop`.
    crash_loop: bool,
    /// `?attip` or `?tip=<h>`: zebrad at the tip at that height.
    tip: Option<u64>,
    /// `?os=…`.
    os: OsFlag,
    /// `?children`.
    children: bool,
    /// `?unreadable`.
    unreadable: bool,
    /// `?readerpanic`.
    reader_panic: bool,
    /// `?backfill`, or `?lowmem`, which brings it along.
    backfill: bool,
    /// `?lowdisk` or `?lowdisk=low`.
    low_disk: Option<LowDisk>,
    /// `?lowmem`, `?lowmem=low`, `commit` or `restart`.
    low_memory: Option<LowMemory>,
    /// `?nofit`.
    no_fit: bool,
    /// `?leftover`.
    leftover: bool,
    /// `?herd`.
    herd: bool,
    /// `?agree=…`: a scenario of the herd's agreement.
    agree: Option<agreement::Agree>,
    /// `?beta=unavailable`.
    beta_unavailable: bool,
    /// `?map`.
    map: bool,
    /// `?crawl`.
    crawl: bool,
    /// `?viewer`.
    viewer: bool,
    /// `?declared`.
    declared: bool,
}

impl Flags {
    /// The flags in the page URL.
    fn from_url() -> Self {
        let search = web_sys::window()
            .and_then(|window| window.location().search().ok())
            .unwrap_or_default();
        Self::parse(&search)
    }

    /// The flags in a query string such as `?firstrun&eos=halt`. Unknown flags and values
    /// are ignored.
    fn parse(search: &str) -> Self {
        let params = query_params(search);
        let flag = |name: &str| params.iter().any(|(key, _)| key == name);
        let value = |name: &str| {
            params
                .iter()
                .find_map(|(key, value)| (key == name).then_some(value.as_str()))
        };
        let low_memory = flag("lowmem").then(|| LowMemory::parse(value("lowmem")));
        Flags {
            first_run: flag("firstrun"),
            stored_dir: flag("storeddir"),
            running: flag("running"),
            stale: flag("stale"),
            config_fail: flag("configfail"),
            eos: EosFlag::parse(value("eos")),
            update: value("update").and_then(UpdateFlag::parse),
            deb: flag("deb"),
            stale_check: flag("stalecheck"),
            stalled: flag("stalled"),
            no_peers: flag("nopeers"),
            rpc_fail: flag("rpcfail"),
            crash_loop: flag("crashloop"),
            // `?lowmem=commit` is about Windows' commit charge.
            os: match value("os") {
                None if low_memory == Some(LowMemory::Commit) => OsFlag::Windows,
                os => OsFlag::parse(os),
            },
            children: flag("children"),
            unreadable: flag("unreadable"),
            reader_panic: flag("readerpanic"),
            backfill: flag("backfill") || flag("lowmem"),
            low_disk: flag("lowdisk").then(|| LowDisk::parse(value("lowdisk"))),
            low_memory,
            no_fit: flag("nofit"),
            leftover: flag("leftover"),
            herd: flag("herd") || flag("agree"),
            agree: value("agree").map(agreement::Agree::parse),
            beta_unavailable: value("beta") == Some("unavailable"),
            map: flag("map"),
            crawl: flag("crawl"),
            viewer: flag("viewer"),
            declared: flag("declared"),
            tip: value("tip")
                .and_then(|tip| tip.parse().ok())
                .or_else(|| (flag("attip") || flag("agree")).then_some(AT_TIP_HEIGHT)),
        }
    }

    /// What the node's sync looks like: `?nopeers` wins over `?stalled`, since a node without
    /// peers cannot help stalling.
    fn scenario(self) -> Scenario {
        if self.no_peers {
            Scenario::NoPeers
        } else if self.stalled {
            Scenario::Stalled
        } else {
            Scenario::Normal
        }
    }
}

/// How the mock node's sync goes, from the flags; the log lines, statistics, details and
/// metrics all follow it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Scenario {
    /// Catching up at a steady pace with 8 to 12 peers.
    #[default]
    Normal,
    /// `?stalled`: the height does not move.
    Stalled,
    /// `?nopeers`: no peer answers.
    NoPeers,
}

/// What `?eos=…` simulates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EosFlag {
    /// No flag: the end of support is 41 days away.
    #[default]
    Later,
    /// `soon`: 10 days away, inside the 14-day warning.
    Soon,
    /// `halt`: zebrad refuses to run.
    Halt,
}

impl EosFlag {
    /// The value of `?eos=`; anything else is the default.
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("soon") => EosFlag::Soon,
            Some("halt") => EosFlag::Halt,
            _ => EosFlag::Later,
        }
    }
}

#[derive(Clone)]
struct Mock {
    /// The main node: who it is and where it keeps its files.
    info: ArcRwSignal<NodeInfo>,
    status: ArcRwSignal<Status>,
    stats: ArcRwSignal<Option<NodeStats>>,
    /// The details behind the statistics, published with every stats tick. The peer list is
    /// not among them: `get_node_peers` builds it from the statistics when asked.
    details: ArcRwSignal<Option<NodeDetails>>,
    /// Why Zeal's calls to the RPC fail, with `?rpcfail`.
    rpc_error: ArcRwSignal<Option<RpcProblem>>,
    /// zebrad's metrics page, refreshed every tenth stats tick while running.
    metrics: ArcRwSignal<Option<MetricsSnapshot>>,
    /// zebrad's process tree, every 5 s while it has a pid ([`resources`]).
    resources: ArcRwSignal<Option<NodeResources>>,
    /// The current or last run behind `resources`.
    tree: ArcRwSignal<Option<MockTree>>,
    /// The computer, every 5 s.
    machine: ArcRwSignal<Option<MachineResources>>,
    /// Seconds of resource ticks so far, for their 5 s cadence.
    resource_seconds: Arc<AtomicU64>,
    /// Stats ticks so far, for the metrics cadence and its moving values.
    ticks: Arc<AtomicU64>,
    settings: ArcRwSignal<Settings>,
    config: ArcRwSignal<ConfigDocument>,
    /// The next log sequence number.
    next_seq: Arc<AtomicU64>,
    /// The sequence number of the current run's first zebrad line: every run replays the
    /// startup sequence.
    run_first_seq: Arc<AtomicU64>,
    /// The height the current run started at: a run continues where the last one stopped.
    height_base: Arc<AtomicU64>,
    /// The lines the main node logged, as its supervisor keeps them: the generated lines, and
    /// the launcher's notes and zebrad's shutdown and panic lines between them.
    log: nodes::LogRing,
    /// The current run's counts of the lines the mock logged, as the supervisor keeps them:
    /// every line counted as it is made, and 0 again under the next run's id at each start.
    log_counts: ArcRwSignal<LogCounts>,
    /// Crashes so far, for `?crashloop`'s backoff and `Phase::Backoff::crashes`.
    crashes: Arc<AtomicU32>,
    /// Bumped by every command, so a delayed transition from an older command is skipped.
    generation: Arc<AtomicU64>,
    next_pid: Arc<AtomicU32>,
    /// Makes the next `read_config` fail, see `config::READ_FAILURE_MARKER`.
    fail_next_read: Arc<AtomicBool>,
    /// The size of the chain state, freed by `delete_node_data`.
    state_bytes: Arc<AtomicU64>,
    /// The URL flags the page was loaded with.
    flags: Flags,
    /// The updater, as `get_update_info` returns it. `mode` follows the settings.
    update: ArcRwSignal<UpdateInfo>,
    /// Bumped by every updater command, so a delayed step of an older one is skipped.
    update_generation: Arc<AtomicU64>,
    /// The `update_health_failed` event, sent a moment after load with `?update=health`.
    health_event: ArcRwSignal<Option<UpdateHealthFailure>>,
    /// The user clicked Install, so the download ends in an install (Auto mode's background
    /// download waits instead).
    install_requested: Arc<AtomicBool>,
    /// When Settings turned perf measuring off, in ms since 1970; 0 while it is on. The perf
    /// pages' blocks stop there, as the backend's records do.
    perf_off_at: Arc<AtomicU64>,
}

thread_local! {
    static MOCK: Mock = Mock::new(Flags::from_url());
}

fn mock() -> Mock {
    MOCK.with(Mock::clone)
}

/// Whether `?beta=unavailable` overrides Beta's pin in the browser mock.
pub fn force_beta_unavailable() -> bool {
    mock().flags.beta_unavailable
}

/// What `?declared` makes `headless.toml` own: the nodes the page starts with, and every setting
/// the file can set. Without the flag, nothing, as on the desktop.
pub fn file_owns() -> FileOwns {
    if !mock().flags.declared {
        return FileOwns::default();
    }
    FileOwns {
        nodes: nodes::declared(),
        status_addr: true,
        alerts: true,
        perf: true,
        crawl: true,
        geoip: true,
    }
}

/// Whether `?viewer` makes the browser mock play a website viewer.
pub fn plays_viewer() -> bool {
    mock().flags.viewer
}

impl Mock {
    fn new(flags: Flags) -> Self {
        // `?firstrun` shows the first-run flow. Like the real
        // backend, zebrad is then not started until the flow is finished.
        let first_run = flags.first_run;
        let update_mode = flags.update.map_or(UpdateMode::Off, UpdateFlag::mode);
        let mock = Self {
            info: ArcRwSignal::new(nodes::first_node(
                if flags.stored_dir {
                    STORED_DATA_DIR
                } else {
                    DEFAULT_DATA_DIR
                },
                Network::Mainnet,
            )),
            status: ArcRwSignal::new(Status::default()),
            stats: ArcRwSignal::new(None),
            details: ArcRwSignal::new(None),
            rpc_error: ArcRwSignal::new(None),
            metrics: ArcRwSignal::new(None),
            resources: ArcRwSignal::new(None),
            tree: ArcRwSignal::new(None),
            machine: ArcRwSignal::new(None),
            resource_seconds: Arc::new(AtomicU64::new(0)),
            ticks: Arc::new(AtomicU64::new(0)),
            settings: ArcRwSignal::new(Settings {
                first_run_done: !first_run,
                update_mode,
                crawl_network: flags.crawl,
                ..Settings::default()
            }),
            config: ArcRwSignal::new(ConfigDocument {
                text: SAMPLE_CONFIG.into(),
                token: "mock-1".into(),
                path: "/home/user/.local/share/org.zfnd.zeal/zebrad.toml".into(),
            }),
            next_seq: Arc::new(AtomicU64::new(0)),
            run_first_seq: Arc::new(AtomicU64::new(0)),
            height_base: Arc::new(AtomicU64::new(flags.tip.unwrap_or(FIRST_HEIGHT))),
            log: nodes::LogRing::new(),
            log_counts: ArcRwSignal::new(LogCounts::default()),
            crashes: Arc::new(AtomicU32::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            next_pid: Arc::new(AtomicU32::new(4242)),
            // `?configfail`: the first `read_config` fails, as for an unreadable file.
            fail_next_read: Arc::new(AtomicBool::new(flags.config_fail)),
            state_bytes: Arc::new(AtomicU64::new(if first_run {
                0
            } else {
                SYNCED_STATE_BYTES
            })),
            flags,
            update: ArcRwSignal::new(UpdateInfo {
                state: flags
                    .update
                    .map_or(UpdateState::Idle, UpdateFlag::initial_state),
                mode: update_mode,
                current_version: MOCK_VERSION.into(),
                last_successful_check: if flags.stale_check {
                    Some(clock::now() - Duration::from_secs(20 * 86_400))
                } else {
                    flags
                        .update
                        .map(|_| clock::now() - Duration::from_secs(5 * 3600))
                },
                stale_check_warning: flags.stale_check,
                can_install: !flags.deb,
                releases_url: MOCK_RELEASES_URL.into(),
                health_failure: (flags.update == Some(UpdateFlag::Health)).then(health_failure),
            }),
            update_generation: Arc::new(AtomicU64::new(0)),
            health_event: ArcRwSignal::new(None),
            install_requested: Arc::new(AtomicBool::new(false)),
            perf_off_at: Arc::new(AtomicU64::new(0)),
        };
        // `?stale` simulates a zebrad left behind by an earlier launcher run.
        if flags.stale {
            mock.status.update(|status| {
                status.stale = Some(StaleProcessInfo {
                    pid: 1234,
                    binary: "/opt/zeal/zebrad".into(),
                })
            });
        } else if !first_run || flags.running {
            if flags.backfill {
                mock.backfill();
            } else {
                mock.start();
            }
        }
        let ticker = mock.clone();
        set_interval(move || ticker.tick_stats(), Duration::from_secs(1));
        log_lines(mock.clone());
        mock.tick_resources();
        let ticker = mock.clone();
        set_interval(move || ticker.tick_resources(), Duration::from_secs(1));
        set_interval(resources::record_rows, resources::ROW_INTERVAL);
        match flags.update {
            Some(UpdateFlag::Downloading) => mock.download(),
            Some(UpdateFlag::Countdown) => mock.count_down(),
            Some(UpdateFlag::Health) => {
                let event = mock.health_event.clone();
                set_timeout(
                    move || event.set(Some(health_failure())),
                    Duration::from_millis(1500),
                );
            }
            _ => {}
        }
        mock
    }

    fn phase(&self) -> Phase {
        self.status.with_untracked(|status| status.phase.clone())
    }

    /// Whether Start begins a run: the node is settled, or it waits in backoff and Start
    /// brings the restart forward, as `format::controls` allows.
    fn start_allowed(&self) -> bool {
        matches!(
            self.phase(),
            Phase::Stopped | Phase::Failed { .. } | Phase::Backoff { .. }
        )
    }

    /// Like the backend's guard for data changes, with its message.
    fn require_stopped(&self) -> Result<(), String> {
        if format::data_change_allowed(&self.phase()) {
            Ok(())
        } else {
            Err("stop the node first".into())
        }
    }

    /// The main node's state directory, as the backend derives it.
    fn state_dir(&self) -> String {
        self.info
            .with_untracked(|info| format::state_dir(&info.data_dir))
    }

    /// Runs `step` after `delay` unless another command was issued in between.
    fn after(&self, delay: Duration, step: impl FnOnce(&Mock) + 'static) {
        let generation = self.generation.load(Ordering::Relaxed);
        let mock = self.clone();
        set_timeout(
            move || {
                if mock.generation.load(Ordering::Relaxed) == generation {
                    step(&mock);
                }
            },
            delay,
        );
    }

    /// Queues a line for the next log batch, with the next sequence number.
    fn push_line(
        &self,
        stream: LogStream,
        level: Option<LogLevel>,
        target: Option<&str>,
        message: String,
    ) {
        self.push_line_at(stream, level, target, message, clock::now(), None);
    }

    /// [`Mock::push_line`], stamped `at` rather than now.
    fn push_line_at(
        &self,
        stream: LogStream,
        level: Option<LogLevel>,
        target: Option<&str>,
        message: String,
        at: SystemTime,
        event: Option<SupervisorEvent>,
    ) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let line = LogLine {
            seq,
            stream,
            timestamp: level.is_some().then(|| clock::iso(at)),
            level,
            spans: None,
            target: target.map(Into::into),
            message,
            dropped: None,
            event,
        };
        self.count_line(&line);
        self.log.push(line);
    }

    /// Counts `line` in the run's counts, as the supervisor counts every line it records.
    fn count_line(&self, line: &LogLine) {
        let mut counts = self.log_counts.get_untracked();
        if counts.count(line) {
            self.log_counts.set(counts);
        }
    }

    /// Adds a launcher note to the log stream, as the supervisor's `note` does: stamped now,
    /// at INFO, from the supervisor's target, with the typed `event` it tells of.
    fn note(&self, text: impl Into<String>, event: SupervisorEvent) {
        self.note_at(clock::now(), text, event);
    }

    /// [`Mock::note`], stamped `at`.
    fn note_at(&self, at: SystemTime, text: impl Into<String>, event: SupervisorEvent) {
        self.push_line_at(
            LogStream::Launcher,
            Some(LogLevel::Info),
            Some("launcher_core::supervisor"),
            text.into(),
            at,
            Some(event),
        );
    }

    /// One of zebrad's own INFO lines, stamped now.
    fn stdout(&self, target: &str, message: &str) {
        self.push_line(
            LogStream::Stdout,
            Some(LogLevel::Info),
            Some(target),
            message.to_owned(),
        );
    }

    fn start(&self) {
        self.start_at(clock::now());
    }

    /// Starts a run as if zebrad had been spawned at `started_at`: now, or for `?backfill`
    /// before the page loaded, so the status, the launcher's note and the run agree.
    fn start_at(&self, started_at: SystemTime) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let pid = self.next_pid.fetch_add(1, Ordering::Relaxed);
        let program = self.info.with_untracked(|info| info.program.clone());
        self.status.update(|status| {
            status.phase = Phase::Starting;
            status.run = status.run.saturating_add(1);
            status.program = Some(program);
            status.pid = Some(pid);
            status.started_at = Some(started_at);
            status.rpc_addr = None;
            status.metrics_addr = None;
        });
        self.log_counts
            .update(|counts| *counts = counts.next_run(counts.run.saturating_add(1)));
        self.note_at(
            started_at,
            format!("zebrad started (pid {pid})"),
            SupervisorEvent::Started { pid },
        );
        // The run's own lines start after the note, from the startup sequence.
        self.run_first_seq
            .store(self.next_seq.load(Ordering::Relaxed), Ordering::Relaxed);
        if self.flags.eos == EosFlag::Halt {
            // zebrad 7.0.0 refuses to run past its end of support and exits with code 1.
            self.after(Duration::from_millis(1500), |mock| {
                mock.note(
                    "zebrad exited (exit code 1, EosHalt)",
                    SupervisorEvent::Exited {
                        code: Some(1),
                        class: ExitClass::EosHalt,
                        requested: false,
                    },
                );
                mock.note(
                    "not restarting zebrad (EosHalt)",
                    SupervisorEvent::NotRestarting {
                        class: ExitClass::EosHalt,
                    },
                );
                mock.status.update(|status| {
                    status.phase = Phase::Failed {
                        class: ExitClass::EosHalt,
                    };
                    status.pid = None;
                    status.started_at = None;
                    status.last_exit = Some(ExitInfo {
                        code: Some(1),
                        class: ExitClass::EosHalt,
                        detail: Some(
                            "(mock) Zebra refuses to run if the release date is older than \
                             end of support"
                                .into(),
                        ),
                        at: clock::now(),
                        requested: false,
                        spawned: true,
                    });
                });
            });
            return;
        }
        self.after(Duration::from_millis(2500), |mock| {
            mock.status.update(|status| {
                status.phase = Phase::Running;
                status.rpc_addr = "127.0.0.1:8232".parse().ok();
                status.metrics_addr = "127.0.0.1:9999".parse().ok();
            });
        });
        if self.flags.crash_loop {
            self.after(CRASH_AFTER, Mock::crash);
        }
    }

    /// zebrad is gone: the readings stop and the next run continues from this height.
    fn clear_run(&self) {
        if let Some(height) = self.stats.get_untracked().map(|stats| stats.height) {
            self.height_base.store(height, Ordering::Relaxed);
        }
        self.stats.set(None);
        self.details.set(None);
        self.rpc_error.set(None);
        self.metrics.set(None);
    }

    /// `?rpcfail`: a poll of the tip every 10 s fails; the first failure starts the problem
    /// and the others count on it.
    fn fail_rpc(&self) {
        if !self
            .ticks
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(10)
        {
            return;
        }
        self.rpc_error.update(|problem| match problem {
            Some(problem) => problem.failures = problem.failures.saturating_add(1),
            None => {
                *problem = Some(RpcProblem {
                    message: MOCK_COOKIE_ERROR.into(),
                    since: clock::now(),
                    failures: 1,
                    kind: RpcProblemKind::Cookie,
                });
            }
        });
    }

    fn stop(&self, then_start: bool) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        // A stop ends a start that downloads its release.
        if self.status.with_untracked(|s| s.downloading.is_some()) {
            self.status.update(|status| status.downloading = None);
            return;
        }
        self.status.update(|status| status.phase = Phase::Stopping);
        self.note(
            "stop requested (SIGTERM)",
            SupervisorEvent::StopRequested {
                how: StopHow::Graceful,
            },
        );
        self.after(Duration::from_millis(1500), move |mock| {
            mock.stdout("zebrad::signal", "received SIGTERM, starting shutdown");
            mock.stdout("zebrad::components::tokio", "shutting down Zebra");
            mock.stdout("zebrad::commands::start", "stopping zebrad");
            mock.note(
                "zebrad exited (exit code 0, Clean, stop requested)",
                SupervisorEvent::Exited {
                    code: Some(0),
                    class: ExitClass::Clean,
                    requested: true,
                },
            );
            mock.status.update(|status| {
                status.phase = Phase::Stopped;
                status.pid = None;
                status.started_at = None;
                status.rpc_addr = None;
                status.metrics_addr = None;
                status.last_exit = Some(ExitInfo {
                    code: Some(0),
                    class: ExitClass::Clean,
                    detail: None,
                    at: clock::now(),
                    requested: true,
                    spawned: true,
                });
            });
            mock.clear_run();
            if then_start {
                mock.start();
            }
        });
    }

    /// `?crashloop`: zebrad panics, the launcher notes the exit and schedules a restart with a
    /// backoff that doubles with every crash. With `?lowmem` (or `=restart`) on Linux and macOS
    /// the system kills it with signal 9 instead, as the OOM killer and jetsam do, and it says
    /// nothing.
    fn crash(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let crashes = self.crashes.fetch_add(1, Ordering::Relaxed) + 1;
        let delay = (FIRST_BACKOFF * 2u32.pow(crashes - 1)).min(MAX_BACKOFF);
        let killed =
            self.flags.low_memory.is_some_and(LowMemory::kills) && self.flags.os != OsFlag::Windows;
        if killed {
            self.note(
                "zebrad exited (no exit code, Crash)",
                SupervisorEvent::Exited {
                    code: None,
                    class: ExitClass::Crash,
                    requested: false,
                },
            );
        } else {
            self.push_line(LogStream::Stderr, None, None, PANIC_LINE.to_owned());
            self.push_line(LogStream::Stderr, None, None, PANIC_DETAIL.to_owned());
            self.note(
                "zebrad exited (exit code 101, Crash)",
                SupervisorEvent::Exited {
                    code: Some(101),
                    class: ExitClass::Crash,
                    requested: false,
                },
            );
        }
        self.note(
            format!("restarting zebrad in {delay:?}"),
            SupervisorEvent::Restarting {
                delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                crashes,
            },
        );
        self.status.update(|status| {
            status.phase = Phase::Backoff {
                until: clock::now() + delay,
                crashes,
            };
            status.pid = None;
            status.started_at = None;
            status.rpc_addr = None;
            status.metrics_addr = None;
            status.last_exit = Some(if killed {
                ExitInfo {
                    code: None,
                    class: ExitClass::Crash,
                    detail: Some("killed by signal 9".into()),
                    at: clock::now(),
                    requested: false,
                    spawned: true,
                }
            } else {
                ExitInfo {
                    code: Some(101),
                    class: ExitClass::Crash,
                    detail: Some(format!("{PANIC_LINE} {PANIC_DETAIL}")),
                    at: clock::now(),
                    requested: false,
                    spawned: true,
                }
            });
        });
        self.clear_run();
        self.after(delay, |mock| {
            // The supervisor counts an automatic restart when the backoff expires.
            mock.status.update(|status| status.restarts += 1);
            mock.start();
        });
    }

    fn tick_stats(&self) {
        if self.phase() != Phase::Running {
            return;
        }
        if self.flags.rpc_fail {
            self.fail_rpc();
            return;
        }
        let scenario = self.flags.scenario();
        let jitter = (js_sys::Math::random() * 3.0) as u64;
        let eos_days = if self.flags.eos == EosFlag::Soon {
            10
        } else {
            41
        };
        let height_base = self.height_base.load(Ordering::Relaxed);
        let at_tip = self.flags.tip;
        // A run starts on the node's network and keeps it until zebrad stops, as zebrad does.
        let network = self.info.with_untracked(|info| info.network);
        let mut stats = self.stats.get_untracked().unwrap_or_else(|| NodeStats {
            best: None,
            height: height_base,
            estimated_height: if at_tip.is_some() {
                height_base
            } else {
                FIRST_TIP.max(height_base)
            },
            verification_progress: 0.0,
            peers: 8,
            mempool_transactions: 0,
            chain: match network {
                Network::Mainnet => "main".into(),
                Network::Testnet => "test".into(),
            },
            zebrad_version: self.info.with_untracked(herd::version),
            // zebrad's own warning, as `getinfo.errors` reports it.
            warning: Some(MOCK_WARNING.into()),
            ready: None,
            eos: Some(EosInfo {
                // At the tip, the end of support keeps its distance: that many days of
                // blocks above it.
                block_height: match at_tip {
                    Some(_) => {
                        height_base + eos_days * 24 * 3600 / target_spacing(network, height_base)
                    }
                    None => 3_160_000,
                },
                estimated_time: clock::now() + Duration::from_secs(eos_days * 24 * 3600),
            }),
            updated_at: clock::now(),
        });
        let network = match stats.chain.as_str() {
            "main" => Network::Mainnet,
            "test" => Network::Testnet,
            _ => network,
        };
        let tick = self.ticks.fetch_add(1, Ordering::Relaxed);
        match scenario {
            Scenario::Normal if at_tip.is_some() => {
                // At the tip: a block per target spacing, unless the herd's scenario stopped
                // the chain.
                if !agreement::chain_stopped()
                    && (tick + 1).is_multiple_of(target_spacing(network, stats.height + 1))
                {
                    stats.height += 1;
                }
                stats.estimated_height = stats.height;
                stats.peers = 8 + jitter as u32 * 2;
                stats.mempool_transactions = 10 + jitter * 7;
            }
            Scenario::Normal => {
                stats.height = (stats.height + 40 + jitter * 20).min(stats.estimated_height);
                stats.estimated_height += jitter / 2;
                stats.peers = 8 + jitter as u32 * 2;
                stats.mempool_transactions = 10 + jitter * 7;
            }
            Scenario::Stalled => {
                // The network goes on at a block per target spacing (25 s from NU7, 75 s
                // before); this node does not.
                if network_moves_on(network, tick, stats.estimated_height) {
                    stats.estimated_height += 1;
                }
                stats.peers = 8 + jitter as u32 * 2;
                stats.mempool_transactions = 0;
            }
            Scenario::NoPeers => {
                stats.peers = 0;
                stats.mempool_transactions = 0;
            }
        }
        stats.verification_progress = stats.height as f64 / stats.estimated_height as f64;
        stats.best = self
            .info
            .with_untracked(|info| agreement::best(&info.id, info.network, stats.height));
        stats.updated_at = clock::now();
        let state_bytes = self.state_bytes.load(Ordering::Relaxed);
        if let Some(metrics_tick) = metrics_tick(tick) {
            self.metrics.set(Some(metrics::snapshot(&MetricsInput {
                stats: &stats,
                tick: metrics_tick,
                run_height_base: height_base,
                state_bytes,
                scenario,
                at: clock::now(),
            })));
        }
        self.details
            .set(Some(details::details(&stats, network, tick, state_bytes)));
        self.stats.set(Some(stats));
    }

    /// Whether zebrad's own lines flow: it was spawned and has not exited.
    fn zebrad_logs(&self) -> bool {
        matches!(
            self.phase(),
            Phase::Starting | Phase::Running | Phase::Stopping
        )
    }

    /// When line `seq_in_run` of the run happened, if that was before the page saw it: a line
    /// of the startup sequence of a run that began well before its lines flow (`?backfill`'s,
    /// started before the page loaded) is stamped from the run's start, a line every 200 ms
    /// as the live mock writes them, so the run begins in the log when its status and the
    /// launcher's note say. `None` for every other line, which is stamped now.
    fn backfilled_at(&self, seq_in_run: u64) -> Option<SystemTime> {
        if startup_left(seq_in_run) == 0 {
            return None;
        }
        let started_at = self.status.with_untracked(|status| status.started_at)?;
        let at = started_at + Duration::from_millis(200 * seq_in_run);
        (clock::now().duration_since(at).unwrap_or_default() > Duration::from_secs(60))
            .then_some(at)
    }

    fn line(&self, seq: u64) -> LogLine {
        let seq_in_run = seq.saturating_sub(self.run_first_seq.load(Ordering::Relaxed));
        // The log tells of the same height the RPC does; before the first poll, the run's start.
        let height = self
            .stats
            .with_untracked(|stats| stats.as_ref().map(|stats| stats.height))
            .unwrap_or_else(|| self.height_base.load(Ordering::Relaxed));
        let version = self.info.with_untracked(herd::version);
        let (stream, level, spans, target, message) =
            sample_line(seq_in_run, height, self.flags.scenario(), &version);
        let has_prefix = level.is_some();
        LogLine {
            seq,
            stream,
            timestamp: has_prefix
                .then(|| clock::iso(self.backfilled_at(seq_in_run).unwrap_or_else(clock::now))),
            level,
            spans: spans.map(Into::into),
            target: target.map(Into::into),
            message,
            dropped: None,
            event: None,
        }
    }
}

/// Whether the network's tip moves on a block at `tick` while a stalled node stays put: a
/// block per target spacing at the tip estimate, which tracks the network's tip.
fn network_moves_on(network: Network, tick: u64, estimated_height: u64) -> bool {
    tick.is_multiple_of(target_spacing(network, estimated_height + 1))
}

/// The target seconds between blocks on `network` at `height`.
fn target_spacing(network: Network, height: u64) -> u64 {
    let heights = launcher_herd::herd::upgrades::UpgradeHeights::defaults(network);
    u64::from(heights.target_spacing(u32::try_from(height).unwrap_or(u32::MAX)))
}

async fn get_status() -> Status {
    sleep(50).await;
    mock().status.get_untracked()
}

async fn start_zebrad() -> Result<(), String> {
    sleep(100).await;
    let mock = mock();
    if let Some(stale) = mock.status.with_untracked(|status| status.stale.clone()) {
        return Err(format!(
            "a zebrad from an earlier Zeal run is still running (pid {})",
            stale.pid
        ));
    }
    if mock.flags.running && matches!(mock.phase(), Phase::Starting | Phase::Running) {
        return Err("(mock) another start is in progress".into());
    }
    if !mock.start_allowed() || mock.status.with_untracked(|s| s.downloading.is_some()) {
        return Ok(());
    }
    let generation = mock.generation.fetch_add(1, Ordering::Relaxed) + 1;
    let (kind, program) = mock
        .info
        .with_untracked(|info| (info.kind, info.program.clone()));
    let current = || mock.generation.load(Ordering::Relaxed) == generation;
    if nodes::fetch_for_start(kind, program, &mock.status, current).await? {
        mock.start();
    }
    Ok(())
}

async fn start_zebrad_killing_stale() {
    sleep(500).await;
    let mock = mock();
    mock.status.update(|status| status.stale = None);
    if mock.start_allowed() {
        mock.start();
    }
}

async fn stop_zebrad() {
    sleep(100).await;
    mock().stop(false);
}

async fn restart_zebrad() {
    sleep(100).await;
    mock().stop(true);
}

/// Logs sample lines every 400 ms while zebrad is "running", whether or not the page
/// streams them, skipping a few sequence numbers now and then to show the dropped-lines
/// marker. The launcher's notes and zebrad's shutdown and panic lines join the log as the
/// commands make them, whatever the phase.
fn log_lines(mock: Mock) {
    let rounds = AtomicU64::new(0);
    set_interval(
        move || {
            if !mock.zebrad_logs() {
                return;
            }
            let round = rounds.fetch_add(1, Ordering::Relaxed);
            if round % 60 == 59 {
                // Like the bridge after lagging: the lost lines are replaced by one gap
                // marker that takes the seq of the last of them. They were never logged, so
                // `log_history` cannot fill the gap.
                const DROPPED: u64 = 7;
                let first_dropped = mock.next_seq.fetch_add(DROPPED, Ordering::Relaxed);
                mock.log
                    .push(LogLine::gap_marker(DROPPED, first_dropped + DROPPED - 1));
            }
            // A backfilled run's startup happened before the page loaded: it is logged at
            // once.
            let next = mock.next_seq.load(Ordering::Relaxed);
            let seq_in_run = next.saturating_sub(mock.run_first_seq.load(Ordering::Relaxed));
            let count = if mock.backfilled_at(seq_in_run).is_some() {
                startup_left(seq_in_run)
            } else {
                // `random()` is below 1, so this is 1 to 3.
                1 + (js_sys::Math::random() * 3.0) as u64
            };
            let first = mock.next_seq.fetch_add(count, Ordering::Relaxed);
            for seq in first..first + count {
                let line = mock.line(seq);
                mock.count_line(&line);
                mock.log.push(line);
            }
        },
        Duration::from_millis(400),
    );
}

/// `names`' mock nodes compared over a made-up 100,000 blocks they all synced, every one with
/// the same round figures, so the mock (and a screenshot of it) compares no node, nor any
/// implementation, with another; a name of no node is left out, as the backend leaves it.
pub async fn compare_nodes(names: &[String]) -> CompareReply {
    sleep(50).await;
    // As the backend: the named nodes of the first one's network.
    let list = nodes::list();
    let info = |name: &String| list.iter().find(|info| info.id.as_str() == *name);
    let network = names.iter().find_map(info).map(|info| info.network);
    let known = names
        .iter()
        .filter(|name| info(name).is_some_and(|info| Some(info.network) == network));
    let (lo, hi) = (1_000_000, 1_100_000);
    let nodes = known.map(|name| NodeRange {
        node: name.clone(),
        heights: (lo, hi),
        cpu_secs: Some(10_000.0),
        written: Some(10_000_000_000),
        net_in: Some(10_000_000_000),
        wall_secs: Some(10_000),
        up_secs: Some(10_000),
        sibling_cores: Some(1.0),
        elsewhere_cores: Some(0.5),
    });
    CompareReply {
        range: Some((lo, hi)),
        nodes: nodes.collect(),
    }
}

pub async fn get_settings() -> Settings {
    sleep(50).await;
    mock().settings.get_untracked()
}

pub async fn set_settings(settings: Settings) -> Settings {
    sleep(200).await;
    let mock = mock();
    // Like the real backend: `first_run_done` is only set by `complete_first_run`.
    let stored = mock.settings.with_untracked(|current| Settings {
        first_run_done: current.first_run_done,
        schema_version: current.schema_version,
        ..settings
    });
    mock.settings.set(stored.clone());
    // Like the backend: no perf record arrives while measuring is off.
    if stored.perf.enabled {
        mock.perf_off_at.store(0, Ordering::Relaxed);
    } else if let Some(now) = perf::clock_ms() {
        let off = &mock.perf_off_at;
        let _ = off.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
    }
    // Like the updater actor: turning updates off stops everything but an install.
    let mode = stored.update_mode;
    if mode == UpdateMode::Off && !matches!(mock.update_state(), UpdateState::Installing { .. }) {
        mock.update_generation.fetch_add(1, Ordering::Relaxed);
        mock.update.update(|info| {
            info.mode = mode;
            info.state = UpdateState::Idle;
        });
    } else {
        mock.update.update(|info| info.mode = mode);
    }
    stored
}

pub async fn get_first_run_info() -> FirstRunInfo {
    // The real backend reads the free space here, which takes a moment.
    sleep(600).await;
    let mock = mock();
    FirstRunInfo {
        is_first_run: !mock.settings.with_untracked(|s| s.first_run_done),
        default_data_dir: DEFAULT_DATA_DIR.into(),
        free_bytes_at_default: Some(FREE_AT_DEFAULT),
    }
}

pub async fn pick_data_dir() -> Option<String> {
    sleep(300).await;
    Some(PICKED_DATA_DIR.into())
}

/// The main node's data folder, as `choose_data_dir` sets it.
async fn choose_data_dir(path: String) -> Result<NodeDataDirChoice, String> {
    sleep(200).await;
    let mock = mock();
    mock.require_stopped()?;
    let chosen = path.trim().trim_end_matches('/').to_string();
    if chosen.is_empty() {
        return Err("cannot use \"\" as the data folder: no such directory".into());
    }
    mock.info.update(|info| info.data_dir = chosen.clone());
    Ok(NodeDataDirChoice {
        node: mock.info.get_untracked(),
        free_bytes: Some(match chosen.as_str() {
            DEFAULT_DATA_DIR => FREE_AT_DEFAULT,
            PICKED_DATA_DIR => FREE_AT_PICKED,
            _ => FREE_ELSEWHERE,
        }),
    })
}

pub async fn free_space(path: String) -> Option<u64> {
    // Slower than `get_first_run_info`, so the wizard's data step shows "checking" while Next
    // is already enabled.
    sleep(1500).await;
    // A folder inside one of the mock's folders is on the same drive, as a new node's own
    // folder in the launcher's data folder is.
    let path = std::path::Path::new(path.trim());
    if path.starts_with(DEFAULT_DATA_DIR) {
        Some(FREE_AT_DEFAULT)
    } else if path.starts_with(PICKED_DATA_DIR) {
        Some(FREE_AT_PICKED)
    } else if path.is_absolute() {
        Some(FREE_ELSEWHERE)
    } else {
        None
    }
}

async fn delete_node_data() -> Result<u64, String> {
    sleep(700).await;
    let mock = mock();
    mock.require_stopped()?;
    Ok(mock.state_bytes.swap(0, Ordering::Relaxed))
}

pub async fn copy_diagnostics() -> String {
    sleep(200).await;
    let mock = mock();
    let phase = mock.phase();
    let settings = mock.settings.get_untracked();
    let user_agent = web_sys::window()
        .and_then(|window| window.navigator().user_agent().ok())
        .unwrap_or_default();
    let config = mock.config.with_untracked(|config| config.text.clone());
    let rpc_error = mock.rpc_error.get_untracked();
    let nodes: Vec<String> = nodes::list_nodes()
        .await
        .into_iter()
        .map(|node| format!("{} ({}, {})", node.name, node.id, node.network))
        .collect();
    let stable = launcher_types::ZebradChannel::Stable.version();
    format!(
        "Zeal 0.1.0 (stable zebrad {stable}) [mock]\n\
         OS: {user_agent}\n\
         Nodes: {}\n\
         Settings: {settings:?}\n\
         \n\
         --- {}: phase ---\n\
         {phase:?}\n\
         --- {}: RPC problem ---\n\
         {rpc_error:?}\n\
         --- {}: zebrad.toml ---\n\
         {config}\n\
         --- launcher log (last lines) ---\n\
         (mock) INFO zeal: started\n\
         --- zebrad log (last lines) ---\n\
         (mock) INFO zebrad::commands::start: Starting zebrad\n",
        nodes.join(", "),
        nodes.first().map_or("", String::as_str),
        nodes.first().map_or("", String::as_str),
        nodes.first().map_or("", String::as_str),
    )
}

pub async fn complete_first_run() {
    sleep(200).await;
    mock()
        .settings
        .update(|settings| settings.first_run_done = true);
}

pub async fn open_path(target: OpenTarget, node: Option<&NodeId>) {
    sleep(50).await;
    leptos::logging::log!("(mock) open_path({target:?}, {node:?})");
}

/// Shown, the page gets what changed since the last tick at once, as the backend sends a full
/// tick then: a value's first state is queued as the value starts, a new node's included. The
/// mock sends its ticks and herd events whether the page is shown or not.
pub fn set_ui_visible(visible: bool) {
    if visible {
        nodes::send_tick();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics_history::MAX_SNAPSHOTS;

    #[test]
    fn metrics_come_as_often_as_the_backend_reads_them() {
        assert_eq!(metrics_tick(0), Some(0));
        assert_eq!(metrics_tick(29), None);
        assert_eq!(metrics_tick(30), Some(1));
        assert_eq!(metrics_tick(31), None);
        // So the metrics history's cap holds the 4 h range of the mock's snapshots too.
        let ticks = usize::try_from(METRICS_TICKS).expect("30 fits a usize");
        assert_eq!(MAX_SNAPSHOTS * ticks, 4 * 60 * 60);
    }

    /// `?stalled&attip` previews rule 10, so its network goes on at the target spacing that
    /// rule names: 10 minutes stalled past NU7 on Mainnet leave the estimate 24 blocks ahead.
    #[test]
    fn a_stalled_nodes_network_moves_on_at_the_target_spacing() {
        let ahead_after_10_min = |network, height| {
            let mut estimate = height;
            for tick in 0..600 {
                if network_moves_on(network, tick, estimate) {
                    estimate += 1;
                }
            }
            estimate - height
        };
        assert_eq!(ahead_after_10_min(Network::Mainnet, AT_TIP_HEIGHT), 24);
        assert_eq!(ahead_after_10_min(Network::Mainnet, 3_100_000), 8);
        assert_eq!(ahead_after_10_min(Network::Testnet, AT_TIP_HEIGHT), 8);
    }

    #[test]
    fn flags_are_read_from_the_query() {
        assert_eq!(Flags::parse(""), Flags::default());
        assert_eq!(Flags::parse("?"), Flags::default());
        assert_eq!(
            Flags::parse("?running"),
            Flags {
                running: true,
                ..Flags::default()
            }
        );
        // Every flag in the module doc's table, combined.
        assert_eq!(
            Flags::parse(
                "?firstrun&storeddir&running&stale&configfail&eos=halt&update=countdown&deb&stalecheck&stalled&nopeers&rpcfail&crashloop&attip&os=windows&children&unreadable&readerpanic&backfill&lowdisk&lowmem&nofit&leftover&herd&agree=fork&beta=unavailable&map&crawl&viewer&declared"
            ),
            Flags {
                first_run: true,
                stored_dir: true,
                running: true,
                stale: true,
                config_fail: true,
                eos: EosFlag::Halt,
                update: Some(UpdateFlag::Countdown),
                deb: true,
                stale_check: true,
                stalled: true,
                no_peers: true,
                rpc_fail: true,
                crash_loop: true,
                tip: Some(AT_TIP_HEIGHT),
                os: OsFlag::Windows,
                children: true,
                unreadable: true,
                reader_panic: true,
                backfill: true,
                low_disk: Some(LowDisk::Full),
                low_memory: Some(LowMemory::Exhausted),
                no_fit: true,
                leftover: true,
                herd: true,
                agree: Some(agreement::Agree::Fork),
                beta_unavailable: true,
                map: true,
                crawl: true,
                viewer: true,
                declared: true,
            }
        );
        // A scenario of the herd's agreement brings the herd and the tip along.
        let agree = Flags::parse("?agree");
        assert!(agree.herd);
        assert_eq!(agree.agree, Some(agreement::Agree::Agreed));
        assert_eq!(agree.tip, Some(AT_TIP_HEIGHT));
        assert_eq!(Flags::parse("?tip=3100000").tip, Some(3_100_000));
        assert_eq!(Flags::parse("?tip=3100000&attip").tip, Some(3_100_000));
        assert_eq!(Flags::parse("?tip=lots").tip, None);
        assert_eq!(target_spacing(Network::Mainnet, 3_543_405), 25);
        assert_eq!(target_spacing(Network::Mainnet, 3_100_000), 75);
        assert_eq!(target_spacing(Network::Testnet, 3_543_405), 75);
        assert_eq!(Flags::parse("?stalled").scenario(), Scenario::Stalled);
        assert_eq!(
            Flags::parse("?nopeers&stalled").scenario(),
            Scenario::NoPeers
        );
        assert_eq!(Flags::parse("?crashloop").scenario(), Scenario::Normal);
        assert_eq!(Flags::parse("?eos=soon").eos, EosFlag::Soon);
        assert_eq!(Flags::parse("?os=macos").os, OsFlag::Macos);
        // The values of `?lowdisk` and `?lowmem`; `?lowmem` brings `?backfill` along.
        assert_eq!(Flags::parse("?lowdisk=low").low_disk, Some(LowDisk::Low));
        assert_eq!(Flags::parse("?lowdisk=lots").low_disk, Some(LowDisk::Full));
        for (value, low) in [
            ("", LowMemory::Exhausted),
            ("=low", LowMemory::Low),
            ("=commit", LowMemory::Commit),
            ("=restart", LowMemory::Restart),
        ] {
            let flags = Flags::parse(&format!("?lowmem{value}"));
            assert_eq!(flags.low_memory, Some(low), "{value}");
            assert!(flags.backfill, "{value}");
        }
        // `?lowmem=commit` is about Windows, unless the query names another OS.
        assert_eq!(Flags::parse("?lowmem=commit").os, OsFlag::Windows);
        assert_eq!(Flags::parse("?lowmem").os, OsFlag::Linux);
        assert_eq!(Flags::parse("?lowmem=commit&os=macos").os, OsFlag::Macos);
        // Unknown values and flags are ignored.
        assert_eq!(
            Flags::parse("?eos=never&update=bogus&os=plan9&beta=available&other"),
            Flags::default()
        );
        for (value, flag) in [
            ("available", UpdateFlag::Available),
            ("downloading", UpdateFlag::Downloading),
            ("ready", UpdateFlag::Ready),
            ("countdown", UpdateFlag::Countdown),
            ("error", UpdateFlag::Error),
            ("health", UpdateFlag::Health),
        ] {
            assert_eq!(Flags::parse(&format!("?update={value}")).update, Some(flag));
        }
    }
}
