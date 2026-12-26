//! A scripted stand-in for `zebrad`, used by the supervisor and RPC monitor
//! tests, and installed as the development sidecar by `scripts/dev-sidecar.sh`
//! so `tauri-build` and `cargo tauri dev` find a binary without downloading
//! the real node. Release bundles never ship it.
//!
//! It accepts the subset of zebrad's command line the launcher uses
//! (`--version`, `-c FILE start`), prints the same log lines the launcher's
//! detectors key on, and shuts down on the same signals. `FAKE_ZEBRAD_VERSION`
//! overrides its reported version; otherwise a beta or nightly sidecar file
//! name selects that channel's pin, and any other name selects stable.
//! `FAKE_ZEBRAD_MODE` selects a scenario:
//!
//! | mode | behaviour |
//! |---|---|
//! | `ok` (default) | starts, logs a heartbeat, shuts down cleanly on request |
//! | `crash` | exits with code 2 once its database would open (after `FAKE_ZEBRAD_STARTUP_DELAY_MS`), before its RPC opens: it logs the metrics lines without binding the endpoint and binds no listener, so a restart 50 ms later never finds its ports still held |
//! | `stop-at-height` | exits with code 0 right after start-up, as zebrad does on its own at `state.debug_stop_at_height` |
//! | `crash-on-stop` | like `ok`, but a shutdown request ends with exit code 3 |
//! | `config-error` | prints zebrad's config error to stderr and exits 1 |
//! | `eos-warn` | like `ok`, plus the end-of-support warning on every heartbeat |
//! | `eos-halt` | aborts with the end-of-support panic after start-up |
//! | `eos-halt-later` | like `ok`, then aborts with the end-of-support panic once `FAKE_ZEBRAD_EXIT_AFTER_MS` has passed, as zebrad's hourly check does on a tip past its end of support |
//! | `port-in-use` | aborts with the metrics-port panic before `Starting zebrad` |
//! | `db-locked` | aborts with the database-lock panic during start-up |
//! | `hang-on-signal` | ignores shutdown requests, so the supervisor must kill it |
//! | `stderr-flood` | writes 20 000 lines to stderr after start-up, then behaves like `ok` |
//! | `non-utf8` | writes a line of invalid UTF-8 to stdout, then behaves like `ok` |
//! | `close-on-wrong-cookie` | like `ok`, but closes an RPC connection with a wrong or missing cookie without an answer, as zebrad 7.0.0 does, where `ok` answers `401` |
//! | `filter-warn` | like `ok`, but prints no INFO line, as zebrad with `[tracing] filter = "warn"`: no `Starting zebrad` and no `Opened` lines, while it still serves RPC and metrics |
//!
//! | `panic` | panics after start-up, before its RPC opens: an abort (134) as zebrad, exit 101 as Zakura |
//! | `quic-in-use` | as Zakura, logs that its QUIC listener's address is in use and exits 1, before its RPC opens |
//! | `config-refused` | as Zakura 1.9.1 refuses a configuration it loaded (`mining.miner_mesh` without the v2 stack): prints its fatal error line to stderr and exits 1, before any log line |
//! | `storage-refused` | as Zakura 1.9.1 refuses a pruned `tx_retention` under its floor: logs the WARN `shutting down Zakura due to an error` line saying `invalid state storage configuration` and exits 1, after `initializing node state` |
//! | `caught-panic` | like `ok`, but prints a panic's report to stderr after start-up and runs on, as Zakura does after a panic it catches; the panic's text says "already in use" |
//!
//! `FAKE_ZEBRAD_IMPL=zakura` plays Zakura: `zakurad 1.9.1 --version`, `zakurad::` and
//! `zakura_` targets, "Zakura" and "zakura" in its configuration and fatal errors, a locked
//! database ended by a WARN `shutting down Zakura due to an error` line and exit 1 (Zakura's
//! line says only that the database could not be opened, as for any RocksDB error), panics
//! that unwind (exit 101), and the page `tests/fixtures/zakura-metrics.txt`. It refuses, as a
//! configuration error, a `ZEBRA_*` or `ZAKURA_*` variable other than the tracing colour ones,
//! as Zakura's loader fails on a key it does not know. A fake whose file name starts with
//! `zakurad` plays Zakura too, so a link to it named so answers `--version` as a picked
//! Zakura program would; one whose file name ends in `-hangs` never answers `--version`.
//!
//! `FAKE_ZEBRAD_STARTUP_DELAY_MS` delays the lines after `Starting zebrad`, and
//! `FAKE_ZEBRAD_HEARTBEAT_MS` sets the heartbeat interval (default 500 ms).
//! `FAKE_ZEBRAD_PRE_HANDLER_DELAY_MS` makes the fake wait that long before it
//! prints anything or handles shutdown requests: zebrad handles signals only
//! once its runtime runs, just after `Starting zebrad`, so a `SIGTERM` before
//! that ends it with the signal's default action.
//! `FAKE_ZEBRAD_STOP_DELAY_MS` makes a graceful shutdown take that long, its
//! RPC, metrics and health ports still bound, as zebrad's does.
//! `FAKE_ZEBRAD_LINGER_MS` makes the fake leave a grandchild behind when it
//! exits (except by a panic) that inherits stdout and stderr and lives that
//! long, the way a zebrad subprocess could keep the pipes open: the
//! supervisor then sits in its exit drain.
//!
//! These give the process tree something for the ResourceHub to measure,
//! right after `Starting zebrad`:
//!
//! | variable | effect |
//! |---|---|
//! | `FAKE_ZEBRAD_BURN_MS=1500` | one thread spins until it has used that much CPU time |
//! | `FAKE_ZEBRAD_ALLOC_MB=128` | allocates that much, touches every page, and holds it until exit |
//! | `FAKE_ZEBRAD_WRITE_MB=32` | writes that much to a file next to the `-c` config, then `sync_all`, then removes the file |
//! | `FAKE_ZEBRAD_CHILD=busy` | starts a `fake-zebrad child` that spins 500 ms of CPU time and lives 10 s, and waits for it |
//! | `FAKE_ZEBRAD_CHILD=session` | the same child, which calls `setsid()` first, like a daemon's helper |
//! | `FAKE_ZEBRAD_CHILD=short` | 300 ms later, a child that spins 100 ms of CPU time and exits, waited for at once |
//! | `FAKE_ZEBRAD_CHILD=late` | a child that spins 500 ms of CPU time and exits; the fake reaps it 15 s later |
//! | `FAKE_ZEBRAD_NOFILE=2000` | Unix: 2 s later, sets its own soft limit of open files to that, under its hard limit, as zebrad raises its own when it opens its database |
//! | `FAKE_ZEBRAD_EXIT_AFTER_MS=300` | exits 0 that long after `Starting zebrad`, once the burn and the write are done |
//!
//! The children's stdio is null, so they never hold the supervisor's pipes.
//!
//! When the `-c` config sets `rpc.listen_addr`, the fake also serves a minimal
//! JSON-RPC endpoint there (port 0 picks a free port, and the bound address is
//! printed in the `Opened RPC endpoint at` line). With `rpc.cookie_dir` set and
//! `rpc.enable_cookie_auth` not `false`, it writes a random cookie to
//! `<cookie_dir>/.cookie` in zebrad's format and answers `401` to requests
//! without the matching Basic credentials. It answers `getblockchaininfo`,
//! `getinfo`, `getmempoolinfo`, `getpeerinfo` and `getdeprecationinfo` with
//! canned values in zebrad's shapes (see [`canned`]: supply and value pools,
//! network upgrades, eight peers with user agents and ping times, and an end
//! of support dated from its tip as zebrad dates it, see [`end_of_service`]),
//! `getblockhash` with a hash derived from the height up to its tip
//! (`fake/chain.rs`, and its chain below) and zebrad's `-8` above it,
//! `getbestblockheightandhash` with its tip, the hash as zebrad 8.0.0 and Zakura 1.10.0 send it:
//! 32 numbers, the bytes in internal order (the reverse of `getblockhash`'s hex),
//! `getblock <hash> 1` with the `hash`, `height`,
//! `size`, `nTx`, `previousblockhash` and `time` of a block up to 1,000 below its tip (`-8`
//! for any other hash), `getblock <hash> 2` with the scripted blocks of `fake/chain.rs` (a
//! benign coinbase, a hostile one and one over 1 MiB, by the hash's first byte) and zebrad's
//! `-5` for any other,
//! `fakegetcallcounts` with what the fake counted so far (below), and
//! `-32601` to anything else, `getnodeaddresses` included, as zebrad 7.3.0 does.
//! `FAKE_ZEBRAD_DEPRECATION_FAILURES=N` makes the first `N` `getdeprecationinfo`
//! calls fail with the JSON-RPC error code in
//! `FAKE_ZEBRAD_DEPRECATION_ERROR_CODE` (default `-32000`).
//! `FAKE_ZEBRAD_NO_TIP_ANSWERS=N` makes the fake answer as zebrad 7.0.0 does
//! before its state has a block, until its tip comes with its `N + 1`th
//! `getblockchaininfo`: that gives height 0, the genesis hash and an
//! estimated height of 0, and `getdeprecationinfo` dates the end of support
//! from the highest checkpoint (see [`end_of_service`]).
//! `FAKE_ZEBRAD_ESTIMATED_HEIGHT=N` makes `getblockchaininfo`'s estimated
//! height `N` (default 2,510,000, 10,000 blocks above the tip) and its
//! verification progress the tip's share of it, as zebrad computes it.
//! `FAKE_ZEBRAD_SYNCED=1` makes it a synced node: `getblockchaininfo` gives its headers and
//! estimates the tip at its own height (a scripted chain's too), with a progress of 1.0, where
//! by default it is still syncing (99.60 %).
//! `FAKE_ZEBRAD_GETINFO_ERRORS='text'` makes `getinfo` report that warning in
//! `errors`, logged 3 hours ago (`errorstimestamp`), where zebrad without a
//! warning reports `no errors`.
//! `FAKE_ZEBRAD_SLOW_METHOD=<method>:<ms>` makes every call of that method
//! wait that long before its answer (the connection is closed after 10 s),
//! and `FAKE_ZEBRAD_FAIL_METHOD=<method>` makes every call of it fail with
//! the JSON-RPC error `-32000`, or `FAKE_ZEBRAD_FAIL_CODE`'s, after the first
//! `FAKE_ZEBRAD_FAIL_AFTER` calls (0 by default); several methods are separated by commas. Such
//! a call is counted as it arrives. `FAKE_ZEBRAD_RPC_DELAY_MS=N` makes every
//! counted call wait `N` ms before its answer, and `FAKE_ZEBRAD_GETBLOCK_DELAY_MS=N`
//! makes `getblock` wait `N` ms more, for the perf prober's tests.
//!
//! `FAKE_ZEBRAD_PEERS=<file>` names a JSON object that the fake reads again at each request
//! (`fake/peers.rs`), so a test can change its peers while it runs. Each key it has replaces
//! a canned answer; an unreadable file fails the call with `-32000`:
//!
//! | key | gives |
//! |---|---|
//! | `peers` | `getpeerinfo`'s answer, as it is |
//! | `book` | `getnodeaddresses`'s answer with `verbose` (`[0, null, true]`), as it is: entries with `connection_state`, `inbound`, times, `subver` and `version`, as Zebra PR #12847 answers. Without `verbose` the method answers the entries that are not `inbound` with their `time`, `services`, `address`, `port` and `network` only: the addresses zebrad gossips. `count` and `network` are not read |
//! | `verbose` | `"refuse"`: `verbose` gets `-8`, as from a zebrad whose RPC has no authentication; `"ignore"`: it gets the answer without `verbose`, as from a node whose method has bitcoind's two parameters only; `"absent"`: no `getnodeaddresses` (`-32601`), as zebrad 7.3.0 |
//! | `gauges` | the values of `candidate_set_recently_live`, `_disconnected`, `_pending`, `_gossiped` and `_failed` on `/metrics`, their labels kept |
//! | `v2` | the value of Zakura's `zakura_p2p_conn_active` on `/metrics` |
//! | `metrics` | text added at the end of `/metrics`, as it is: more families, such as the handshakes' |
//!
//! Without a key, `getpeerinfo` and `getnodeaddresses` answer `[]` and the page keeps its
//! values. As Zakura the fake has no `getnodeaddresses`, file or not.
//!
//! When the config sets `metrics.endpoint_addr`, the fake binds a metrics
//! listener there too (port 0 picks a free port; the bound address is printed
//! in the `Opened metrics endpoint at` line) and answers `GET /metrics` with
//! the captured page `tests/fixtures/zebrad-7.0.0-metrics.txt`, with a peers
//! file's gauges (above). Without the key it only prints the line, with
//! zebrad's default address. When the
//! address is taken it logs a warning and carries on without the listener,
//! where zebrad would abort (the `port-in-use` mode plays that).
//!
//! `FAKE_ZEBRAD_CHAIN="start=H,rate=B/s,headers_ahead=K,stall_at=H,fork_at=H,fork_seed=N,ready_at=H,epoch_ms=T,lag_ms=L,jitter_ms=J,skip=K,sizes=S/S"`
//! scripts its chain (`fake/chain.rs`), for the alert tests: a tip that moves, and forks. Any
//! key may be left out, and lines separate entries as commas do. `FAKE_ZEBRAD_CONTROL=<file>`
//! names a file of the same entries that the fake reads again at each call that needs the
//! chain, over the variable's, so a test can split, heal or stall a chain while it runs (write
//! it whole and rename it in place). A control file over 4,096 bytes, one that cannot be read
//! or a wrong entry fails each such call with `-32000`, and `/ready` with 500:
//!
//! | key | default | gives |
//! |---|---|---|
//! | `start` | 2,500,000 | the tip at `Starting zebrad` |
//! | `rate` | 0 | blocks a second from then, a decimal up to 1,000, `/s` optional; the tip is counted from start-up, so a new `start` or `rate` moves it at once |
//! | `headers_ahead` | 0 | `headers` and `estimatedheight` that far above the tip, and `verificationprogress` their ratio |
//! | `stall_at` | none | the height the tip stops at (`none` clears it); one below the tip takes the tip back |
//! | `fork_at` | 0 | the last block every seed shares |
//! | `fork_seed` | 0 | the blocks above `fork_at`, the best block and `getblockhash`'s: 0 is the unscripted fake's chain, any other seed a fork of its own |
//! | `ready_at` | 0 | the height from which `/ready` answers 200 |
//! | `connections` | 8 | `getinfo`'s `connections` |
//! | `epoch_ms` | start-up | the time in ms the tip moves from, so fakes given one share a schedule: on the monotonic clock on Unix (`chain::schedule_clock`), the Unix time elsewhere |
//! | `lag_ms` | 0 | each block shows that much later on this fake, up to 10,000 |
//! | `jitter_ms` | 0 | and up to that much more, a delay of its own for each height (seeded by `fork_seed`), up to 10,000; a block shows once the blocks below it show |
//! | `skip` | 0 | every `skip`-th height shows only through its child: the tip shows its parent instead |
//! | `sizes` | 1500 | `getblock`'s sizes in bytes, up to 16 `/`-separated, taken in turn by height; `nTx` is one per 2,500 B, plus one |
//!
//! Heights fit zebrad's `u32`. `getbestblockheightandhash` and `getblock` follow the chain
//! with the variables or without. With either variable `getblockchaininfo` answers the chain's
//! `blocks`, `headers`, `estimatedheight`, `verificationprogress` and `bestblockhash`, and
//! `getinfo` its `blocks` and `connections`; without, the tip stays at 2,500,000.
//!
//! When the config sets `health.listen_addr`, the fake binds it as zebrad's
//! health endpoint, the same way, and answers `GET /healthy` with 200 and
//! `GET /ready` with 503 until `FAKE_ZEBRAD_READY_AT_MS` (default 0) have
//! passed since `Starting zebrad` and the tip is at the chain's `ready_at`, then with 200.
//!
//! `fakegetcallcounts` answers an object with one count per key, since the
//! start; its own calls are not counted:
//!
//! | key | counts |
//! |---|---|
//! | `getblockchaininfo`, `getinfo`, `getmempoolinfo`, `getpeerinfo`, `getdeprecationinfo`, `getblockhash`, `getnodeaddresses`, `getbestblockheightandhash`, `getblock` | the calls of that method, answered or refused |
//! | `metrics` | `GET /metrics` requests on the metrics endpoint |
//! | `ready` | `GET /ready` requests on the health endpoint |
//! | `unauthorized` | requests refused for a wrong or missing cookie, answered `401` or closed |
//! | `unknown` | calls of any other method, answered `-32601` |
//!
//! When the config sets `rpc.lightwalletd_listen_addr`, the fake binds it as
//! zebrad's light wallet endpoint, prints the `Opened lightwalletd gRPC
//! endpoint at` line with the bound address and closes every connection it
//! accepts: it speaks no gRPC. When the address is taken it logs zebrad's
//! `shutting down Zebra due to an error` line and exits 1, as zebrad does.

use std::{
    borrow::Cow,
    hash::{BuildHasher, Hasher, RandomState},
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use launcher_core::clock::{rfc3339, thread_cpu_time};
use launcher_types::ZebradChannel;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

#[path = "fake/chain.rs"]
mod chain;
#[path = "fake/peers.rs"]
mod peers;

const RPC_ADDR: &str = "127.0.0.1:8232";
/// Set in `filter-warn` mode: [`log`] prints no INFO line.
static NO_INFO: AtomicBool = AtomicBool::new(false);
const METRICS_ADDR: &str = "127.0.0.1:9999";
/// The page the metrics endpoint serves: a real zebrad's, see the fixtures README.
const METRICS_PAGE: &str = include_str!("../../tests/fixtures/zebrad-7.0.0-metrics.txt");
/// The page it serves as Zakura.
const ZAKURA_METRICS_PAGE: &str = include_str!("../../tests/fixtures/zakura-metrics.txt");
/// Set by `FAKE_ZEBRAD_IMPL=zakura`: the fake plays Zakura.
static ZAKURA: AtomicBool = AtomicBool::new(false);

fn zakura() -> bool {
    ZAKURA.load(Ordering::Relaxed)
}

/// The product's name in its messages.
fn product() -> &'static str {
    if zakura() { "Zakura" } else { "Zebra" }
}
/// When the fake printed `Starting zebrad`, which `/ready` counts from.
static STARTED: OnceLock<Instant> = OnceLock::new();

/// The pin of the channel whose sidecar `file_name` is: its name as Tauri runs it
/// (`zeal-zebrad-beta`), or as bundled, with a target triple after a `-`; Stable otherwise.
fn version_for_file_name(file_name: &str) -> &'static str {
    let stem = file_name.strip_suffix(".exe").unwrap_or(file_name);
    let named = |channel: &ZebradChannel| {
        let name = channel.sidecar_name();
        let rest = stem.strip_prefix(name);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    };
    let channel = [ZebradChannel::Beta, ZebradChannel::Nightly]
        .into_iter()
        .find(named);
    channel.unwrap_or(ZebradChannel::Stable).version()
}

fn pinned_version() -> &'static str {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(version_for_file_name)
        })
        .unwrap_or_else(|| ZebradChannel::Stable.version())
}

fn reported_version() -> String {
    let pinned = if zakura() { "1.9.1" } else { pinned_version() };
    std::env::var("FAKE_ZEBRAD_VERSION").unwrap_or_else(|_| pinned.to_owned())
}

/// Why the fake is shutting down, worded like zebrad's `zebrad::signal` lines.
enum Shutdown {
    Signal { kind: i32, name: &'static str },
}

fn main() -> ExitCode {
    // The name it was run by, as a link: `zakurad` or `zebrad-hangs`.
    let name = std::env::args_os()
        .next()
        .and_then(|path| {
            Some(
                PathBuf::from(path)
                    .file_stem()?
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .unwrap_or_default();
    ZAKURA.store(
        std::env::var("FAKE_ZEBRAD_IMPL").is_ok_and(|name| name == "zakura")
            || name.starts_with("zakurad"),
        Ordering::Relaxed,
    );
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config: Option<PathBuf> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                if name.ends_with("-hangs") {
                    std::thread::sleep(Duration::from_secs(3600));
                }
                let program = if zakura() { "zakurad" } else { "zebrad" };
                println!("{program} {}", reported_version());
                return ExitCode::SUCCESS;
            }
            "-c" | "--config" => config = iter.next().map(PathBuf::from),
            _ => rest.push(arg),
        }
    }

    match rest.first().map(String::as_str) {
        Some("start") | None => start(config),
        // The grandchild of `FAKE_ZEBRAD_LINGER_MS`: holds the inherited
        // pipes open for the given number of milliseconds.
        Some("linger") => {
            let ms = rest.get(1).and_then(|ms| ms.parse().ok()).unwrap_or(0);
            std::thread::sleep(Duration::from_millis(ms));
            ExitCode::SUCCESS
        }
        // The child of `FAKE_ZEBRAD_CHILD`: `child <spin ms> <live ms> [session]`.
        Some("child") => {
            let millis = |i: usize| {
                Duration::from_millis(rest.get(i).and_then(|ms| ms.parse().ok()).unwrap_or(0))
            };
            #[cfg(unix)]
            if rest.get(3).is_some_and(|arg| arg == "session") {
                let _ = nix::unistd::setsid();
            }
            let started = Instant::now();
            spin_for(millis(1));
            if let Some(left) = millis(2).checked_sub(started.elapsed()) {
                std::thread::sleep(left);
            }
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("error: unrecognized subcommand '{other}'");
            ExitCode::from(2)
        }
    }
}

fn start(config: Option<PathBuf>) -> ExitCode {
    let mode = std::env::var("FAKE_ZEBRAD_MODE").unwrap_or_else(|_| "ok".to_string());
    let startup_delay = env_millis("FAKE_ZEBRAD_STARTUP_DELAY_MS", 0);
    let heartbeat = env_millis("FAKE_ZEBRAD_HEARTBEAT_MS", 500);
    NO_INFO.store(mode == "filter-warn", Ordering::Relaxed);

    // Zakura reads both prefixes, and a key it does not know fails its configuration.
    let stray = std::env::vars_os().map(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
    let stray = stray
        .filter(|key| key.starts_with("ZEBRA_") || key.starts_with("ZAKURA_"))
        .find(|key| {
            !key.ends_with("_TRACING__USE_COLOR") && !key.ends_with("_TRACING__FORCE_USE_COLOR")
        })
        .filter(|_| zakura());
    if mode == "config-error" || stray.is_some() {
        let field = stray.unwrap_or_else(|| "bogus".into());
        eprintln!(
            "error: {} could not load the provided configuration file and/or environment variables.This might mean you are using a deprecated format of the file, or are attempting to\n                     configure deprecated or unknown fields via environment variables.You can generate a valid config by running \"zebrad generate\", and diff it against yours to examine any format inconsistencies.",
            product()
        );
        let fatal = if zakura() { "zakura" } else { "zebrad" };
        eprintln!(
            "error: {fatal} fatal error: I/O operation failed: Configuration error: unknown field `{field}`, expected one of `listen_addr`, `indexer_listen_addr`, `lightwalletd_listen_addr`, `parallel_cpu_threads`, `debug_force_finished_sync`, `cookie_dir`, `enable_cookie_auth`, `max_response_body_size` for key `rpc`"
        );
        return ExitCode::from(1);
    }
    if mode == "config-refused" {
        let fatal = if zakura() { "zakura" } else { "zebrad" };
        eprintln!(
            "error: {fatal} fatal error: I/O operation failed: mining.miner_mesh requires the Zakura P2P v2 stack; set network.p2p_stack to \"zakura\" or \"dual\""
        );
        return ExitCode::from(1);
    }
    // No handler is installed yet: a SIGTERM now takes its default action.
    std::thread::sleep(env_millis("FAKE_ZEBRAD_PRE_HANDLER_DELAY_MS", 0));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime can always be built");
    let code = runtime.block_on(run(config, mode, startup_delay, heartbeat));
    spawn_lingerer();
    code
}

/// With `FAKE_ZEBRAD_LINGER_MS` set, starts the `linger` grandchild that keeps
/// this process's stdout and stderr open after it exits.
fn spawn_lingerer() {
    let linger = env_millis("FAKE_ZEBRAD_LINGER_MS", 0);
    if linger.is_zero() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // stdout and stderr are inherited; the handle is dropped so the
    // grandchild outlives this process.
    let _ = std::process::Command::new(exe)
        .arg("linger")
        .arg(linger.as_millis().to_string())
        .stdin(std::process::Stdio::null())
        .spawn();
}

async fn run(
    config: Option<PathBuf>,
    mode: String,
    startup_delay: Duration,
    heartbeat: Duration,
) -> ExitCode {
    // Handle shutdown requests from the very start, so a stop during start-up
    // takes the graceful `zebrad::signal` path. zebrad itself handles them
    // only from just after `Starting zebrad`; `FAKE_ZEBRAD_PRE_HANDLER_DELAY_MS`
    // plays the time before.
    let mut shutdown = shutdown_requests();
    log(
        "INFO",
        None,
        "zebrad::components::tracing::component",
        "started tracing component filter=\"info\" TRACING_STATIC_MAX_LEVEL=LevelFilter::INFO LOG_STATIC_MAX_LEVEL=Info",
    );
    log("INFO", None, "zebrad::application", "Diagnostic metadata:");
    // The rest of that INFO message.
    if !NO_INFO.load(Ordering::Relaxed) {
        println!("version: {}+fake", reported_version());
        println!("Zcash network: Regtest");
        println!("features: fake");
    }
    match &config {
        Some(path) => log(
            "INFO",
            None,
            "zebrad::application",
            &format!("Using config file at: {:?}", path.display().to_string()),
        ),
        None => log(
            "INFO",
            None,
            "zebrad::application",
            "No config file provided, using default configuration",
        ),
    }
    let global = Some("{zebrad=\"fake\" net=\"Regtest\"}");
    // With a configured endpoint the listener is real; otherwise only the
    // lines the log detectors key on are printed.
    // `crash` binds nothing: a restart moments later must never find the ports
    // of the run before still held.
    let listens = mode != "crash";
    let metrics_addr = match config
        .as_deref()
        .filter(|_| listens)
        .and_then(|path| addr_config(path, "metrics", "endpoint_addr"))
    {
        Some(addr) => match start_page_server(addr, metrics_page).await {
            Ok(bound) => bound.to_string(),
            // Unlike zebrad (see the `port-in-use` mode), carry on without
            // the listener: the tests run many fakes on the launcher's
            // managed config, which names one metrics port, at the same time.
            Err(err) => {
                log(
                    "WARN",
                    global,
                    "fake_zebrad",
                    &format!(
                        "could not bind the metrics endpoint at {addr}: {err}; serving no metrics"
                    ),
                );
                addr.to_string()
            }
        },
        None => METRICS_ADDR.to_string(),
    };
    log(
        "INFO",
        global,
        "zebrad::components::metrics",
        &format!("Trying to open metrics endpoint at {metrics_addr}..."),
    );
    if mode == "port-in-use" {
        panic_and_abort(
            "zebrad/src/components/metrics.rs:38:27",
            &format!(
                "Opening metrics endpoint listener {metrics_addr} failed: FailedToCreateHTTPListener(\"Address already in use (os error 98)\"). Hint: Check if another zebrad or zcashd process is running. Try changing the metrics endpoint_addr in the Zebra config."
            ),
        );
    }
    log(
        "INFO",
        global,
        "zebrad::components::metrics",
        &format!("Opened metrics endpoint at {metrics_addr}"),
    );
    log("INFO", None, "zebrad::commands::start", "Starting zebrad");
    let started = *STARTED.get_or_init(Instant::now);
    // The memory is held until the fake exits.
    let Load {
        memory: _memory,
        burn,
    } = start_resource_modes(config.as_deref());
    let exit_after = env_millis("FAKE_ZEBRAD_EXIT_AFTER_MS", 0);
    let exit_at = (!exit_after.is_zero()).then(|| started + exit_after);
    log(
        "INFO",
        None,
        "zebrad::commands::start",
        "initializing node state",
    );
    if mode == "storage-refused" {
        return shut_down_on_error(
            "invalid state storage configuration: invalid pruning configuration: tx_retention (5000) must be at least 10000 on Mainnet so pruning cannot delete data within the reorg/rollback window",
        );
    }
    log(
        "INFO",
        None,
        "zebrad::commands::start",
        "opening database, this may take a few minutes",
    );
    if sleep_unless_shutdown(startup_delay, &mut shutdown, &mode).await {
        return shutdown_exit_code(&mode);
    }
    if mode == "db-locked" && zakura() {
        return shut_down_on_error(
            "state initialization failed: cannot open state database at \"<DATA_DIR>/state/state/v31/regtest\". Hint: check whether another process holds the database lock and whether cache_dir is readable and writable",
        );
    }
    if mode == "db-locked" {
        panic_and_abort(
            "zebra-state/src/service/finalized_state/disk_db.rs:1089:83",
            "Database likely already open \"<DATA_DIR>/state/state/v29/regtest\" Hint: Check if another zebrad process is running.",
        );
    }
    if mode == "panic" {
        panic_and_abort(
            "zebrad/src/commands/start.rs:1:1",
            "fake-zebrad: simulated panic",
        );
    }
    if mode == "quic-in-use" {
        return shut_down_on_error(
            "failed to bind 0.0.0.0:18234: Address already in use (os error 98)",
        );
    }
    if mode == "crash" {
        eprintln!("fake-zebrad: simulated crash");
        return ExitCode::from(2);
    }
    log(
        "INFO",
        Some("open_listener{addr=127.0.0.1:0}"),
        "zebra_network::peer_set::initialize",
        "Opened Zcash protocol endpoint at 127.0.0.1:18233",
    );
    let (rpc_addr, cookie_written) = match config.as_deref().and_then(rpc_config) {
        Some(rpc) => match start_rpc_server(rpc, mode == "close-on-wrong-cookie").await {
            Ok(started) => started,
            Err(err) => panic_and_abort(
                "zebra-rpc/src/server.rs:1:1",
                &format!("Unexpected error starting RPC server: {err}"),
            ),
        },
        // Without a configured listener, only print the lines the log
        // detectors key on.
        None => (RPC_ADDR.to_string(), true),
    };
    if cookie_written {
        log(
            "INFO",
            None,
            "zebra_rpc::server::cookie",
            "RPC auth cookie written to disk",
        );
    }
    log(
        "INFO",
        None,
        "zebra_rpc::server",
        &format!("Opened RPC endpoint at {rpc_addr}"),
    );
    if let Some(addr) = config
        .as_deref()
        .and_then(|path| addr_config(path, "health", "listen_addr"))
    {
        let target = "zebrad::components::health";
        log(
            "INFO",
            None,
            target,
            &format!("opening health endpoint at {addr}..."),
        );
        match start_page_server(addr, health_page).await {
            Ok(bound) => log(
                "INFO",
                None,
                target,
                &format!("opened health endpoint at {bound}"),
            ),
            // As for the metrics: carry on without it.
            Err(err) => log(
                "WARN",
                global,
                "fake_zebrad",
                &format!("could not bind the health endpoint at {addr}: {err}"),
            ),
        }
    }
    if let Some(addr) = config
        .as_deref()
        .and_then(|path| addr_config(path, "rpc", "lightwalletd_listen_addr"))
    {
        log(
            "INFO",
            None,
            "zebrad::commands::start",
            "spawning lightwalletd gRPC server",
        );
        log(
            "INFO",
            Some("init"),
            "zebra_rpc::lightwalletd::server",
            &format!("Trying to open lightwalletd gRPC endpoint at {addr}..."),
        );
        match start_lightwalletd_server(addr).await {
            Ok(bound) => log(
                "INFO",
                Some("init"),
                "zebra_rpc::lightwalletd::server",
                &format!("Opened lightwalletd gRPC endpoint at {bound}"),
            ),
            Err(err) => {
                log(
                    "ERROR",
                    None,
                    "zebrad::components::tokio",
                    &format!("shutting down Zebra due to an error error={err} report="),
                );
                return ExitCode::from(1);
            }
        }
    }
    log(
        "INFO",
        None,
        "zebrad::commands::start",
        "spawned initial Zebra tasks",
    );

    match mode.as_str() {
        "stop-at-height" => {
            log(
                "INFO",
                None,
                "zebra_state::service::finalized_state",
                "stopping at configured height, flushing database to disk height=Height(1000)",
            );
            log(
                "INFO",
                None,
                "zebra_state::service::finalized_state",
                "exiting Zebra",
            );
            return ExitCode::SUCCESS;
        }
        "eos-halt" => eos_halt(),
        // Zakura's panic hook prints the report of a panic it catches, as of a peer's task,
        // and the node runs on.
        "caught-panic" => {
            eprintln!(
                "\nthread 'tokio-runtime-worker' ({}) panicked at zakura-network/src/peer/codec.rs:625:21:",
                std::process::id()
            );
            eprintln!("fake-zebrad: simulated caught panic, whose text says already in use");
        }
        "non-utf8" => {
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(b"\xff\xfe invalid utf-8 bytes on this line\n");
            let _ = stdout.flush();
        }
        "stderr-flood" => {
            let mut stderr = std::io::stderr().lock();
            for i in 0..20_000 {
                let _ = writeln!(stderr, "flood line {i}");
            }
            let _ = stderr.flush();
        }
        _ => {}
    }

    let mut height: u64 = 1_000;
    loop {
        let left = exit_at.map(|at| at.saturating_duration_since(Instant::now()));
        if let Some(left) = left.filter(|&left| left < heartbeat) {
            if sleep_unless_shutdown(left, &mut shutdown, &mode).await {
                return shutdown_exit_code(&mode);
            }
            // `FAKE_ZEBRAD_EXIT_AFTER_MS`: done, once the burn is.
            if let Some(burn) = burn {
                let _ = burn.join();
            }
            if mode == "eos-halt-later" {
                eos_halt();
            }
            log(
                "INFO",
                None,
                "zebrad::commands::start",
                "exiting: FAKE_ZEBRAD_EXIT_AFTER_MS has passed",
            );
            return ExitCode::SUCCESS;
        }
        if sleep_unless_shutdown(heartbeat, &mut shutdown, &mode).await {
            return shutdown_exit_code(&mode);
        }
        height += 1;
        log(
            "INFO",
            None,
            "zebrad::components::sync::progress",
            &format!(
                "estimated progress to chain tip sync_percent=12.345 % current_height=Height({height}) network_upgrade=Nu6 remaining_sync_blocks=2500000 time_since_last_state_block=0s"
            ),
        );
        if mode == "eos-warn" {
            log(
                "WARN",
                None,
                "zebrad::components::sync::end_of_support",
                "Your Zebra release is too old and it will stop running at block 3706000. Hint: Download and install the latest Zebra release from: https://github.com/ZcashFoundation/zebra/releases/latest",
            );
        }
    }
}

/// What [`start_resource_modes`] started.
struct Load {
    /// The allocated memory, which the caller holds.
    memory: Vec<u8>,
    /// The thread that spins, if any.
    burn: Option<std::thread::JoinHandle<()>>,
}

/// Starts what `FAKE_ZEBRAD_BURN_MS`, `FAKE_ZEBRAD_ALLOC_MB`,
/// `FAKE_ZEBRAD_WRITE_MB`, `FAKE_ZEBRAD_CHILD` and `FAKE_ZEBRAD_NOFILE` ask for.
/// The write is done when it returns.
fn start_resource_modes(config: Option<&Path>) -> Load {
    let burn = env_millis("FAKE_ZEBRAD_BURN_MS", 0);
    let burn = (!burn.is_zero()).then(|| std::thread::spawn(move || spin_for(burn)));
    let bytes = usize::try_from(env_u64("FAKE_ZEBRAD_ALLOC_MB", 0)).unwrap_or(0) * 1024 * 1024;
    let mut memory = vec![0u8; bytes];
    // One write per page makes every page resident.
    for page in memory.iter_mut().step_by(4096) {
        *page = 1;
    }
    std::hint::black_box(&mut memory);
    let write = env_u64("FAKE_ZEBRAD_WRITE_MB", 0);
    if write > 0 {
        let dir = config.and_then(Path::parent).unwrap_or(Path::new("."));
        if let Err(err) = write_scratch(&dir.join("fake-zebrad-write.bin"), write) {
            log(
                "WARN",
                None,
                "fake_zebrad",
                &format!("could not write: {err}"),
            );
        }
    }
    if let Ok(child) = std::env::var("FAKE_ZEBRAD_CHILD") {
        spawn_child(&child);
    }
    #[cfg(unix)]
    if let Some(soft) = std::env::var("FAKE_ZEBRAD_NOFILE")
        .ok()
        .and_then(|soft| soft.parse().ok())
    {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            set_open_files_limit(soft);
        });
    }
    Load { memory, burn }
}

/// Sets this process's soft limit of open files to `soft`, or to its hard limit below that.
#[cfg(unix)]
fn set_open_files_limit(soft: nix::libc::rlim_t) {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    let nofile = Resource::RLIMIT_NOFILE;
    let set = getrlimit(nofile).and_then(|(_, hard)| setrlimit(nofile, soft.min(hard), hard));
    if let Err(err) = set {
        let text = format!("could not set the open files' limit: {err}");
        log("WARN", None, "fake_zebrad", &text);
    }
}

/// Keeps one CPU busy until this thread has used `duration` of CPU time, so a loaded computer
/// makes the spin last longer, never use less. Where the thread's CPU time cannot be read it
/// spins for `duration` of wall time. It stops after 10 times `duration` of wall time all the
/// same, so a starved spin still ends.
fn spin_for(duration: Duration) {
    let started = Instant::now();
    let cap = duration.saturating_mul(10);
    let cpu_at_start = thread_cpu_time();
    let mut x = 1u64;
    loop {
        let wall = started.elapsed();
        let used = match (cpu_at_start, thread_cpu_time()) {
            (Some(start), Some(now)) => now.saturating_sub(start),
            _ => wall,
        };
        if used >= duration || wall >= cap {
            return;
        }
        // A few microseconds of work between two reads of the clock.
        for _ in 0..1_000 {
            x = std::hint::black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
        }
    }
}

/// Writes `megabytes` MiB to `path`, syncs them to the disk and removes the file: the bytes
/// stay counted as written, and nothing is left beside the config.
fn write_scratch(path: &Path, megabytes: u64) -> std::io::Result<()> {
    let chunk = vec![0x5a_u8; 1024 * 1024];
    let mut file = std::fs::File::create(path)?;
    for _ in 0..megabytes {
        file.write_all(&chunk)?;
    }
    file.sync_all()?;
    drop(file);
    std::fs::remove_file(path)
}

/// Starts the child of `FAKE_ZEBRAD_CHILD` on a thread of its own and waits for
/// it there, at once or (`late`) 15 s after it exited. The `short` child starts
/// 300 ms late, so a sampler's reading at the spawn does not see it.
fn spawn_child(mode: &str) {
    let ms = Duration::from_millis;
    let (spin_ms, live_ms, session, start_after, reap_after) = match mode {
        "busy" => (500, 10_000, false, Duration::ZERO, Duration::ZERO),
        "session" => (500, 10_000, true, Duration::ZERO, Duration::ZERO),
        "short" => (100, 100, false, ms(300), Duration::ZERO),
        "late" => (500, 500, false, Duration::ZERO, ms(15_000)),
        other => {
            log(
                "WARN",
                None,
                "fake_zebrad",
                &format!("unknown FAKE_ZEBRAD_CHILD {other:?}"),
            );
            return;
        }
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command
        .arg("child")
        .arg(spin_ms.to_string())
        .arg(live_ms.to_string());
    if session {
        command.arg("session");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    std::thread::spawn(move || {
        std::thread::sleep(start_after);
        match command.spawn() {
            Ok(mut child) => {
                std::thread::sleep(reap_after);
                let _ = child.wait();
            }
            Err(err) => log(
                "WARN",
                None,
                "fake_zebrad",
                &format!("could not start the child: {err}"),
            ),
        }
    });
}

/// How the fake exits after a graceful shutdown: 0, or 3 in `crash-on-stop`
/// mode, like a zebrad that fails while shutting down.
fn shutdown_exit_code(mode: &str) -> ExitCode {
    if mode == "crash-on-stop" {
        eprintln!("fake-zebrad: simulated crash during shutdown");
        return ExitCode::from(3);
    }
    ExitCode::SUCCESS
}

type ShutdownFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Shutdown>>>;

/// Sleeps for `duration` unless a shutdown request arrives first. On a request
/// prints zebrad's shutdown lines, waits `FAKE_ZEBRAD_STOP_DELAY_MS` with its listeners
/// still bound, and returns true, except in `hang-on-signal`
/// mode, which ignores requests and keeps sleeping.
async fn sleep_unless_shutdown(
    duration: Duration,
    shutdown: &mut ShutdownFuture,
    mode: &str,
) -> bool {
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            request = &mut *shutdown => {
                if mode == "hang-on-signal" {
                    log("WARN", None, "fake_zebrad", "shutdown requested, ignoring in hang-on-signal mode");
                    *shutdown = pending_forever();
                    continue;
                }
                log_shutdown(request);
                tokio::time::sleep(env_millis("FAKE_ZEBRAD_STOP_DELAY_MS", 0)).await;
                return true;
            }
            _ = &mut sleep => return false,
        }
    }
}

/// Prints the lines zebrad logs while shutting down gracefully.
fn log_shutdown(request: Shutdown) {
    match request {
        Shutdown::Signal { kind, name } => log(
            "INFO",
            Some(&format!("sig{{kind=SignalKind({kind}) name=\"{name}\"}}")),
            "zebrad::signal",
            &format!("received {name}, starting shutdown"),
        ),
    }
    log(
        "INFO",
        None,
        "zebrad::components::tokio",
        "waiting for async tokio tasks to shut down",
    );
    log(
        "INFO",
        None,
        "zebrad::components::tokio",
        "shutting down Zebra",
    );
    log("INFO", None, "zebrad::commands::start", "stopping zebrad");
}

/// The `[rpc]` settings the fake RPC server uses.
struct RpcConfig {
    listen_addr: SocketAddr,
    /// Where to write the cookie; `None` disables authentication.
    cookie_dir: Option<PathBuf>,
}

/// Reads `rpc.listen_addr`, `rpc.cookie_dir` and `rpc.enable_cookie_auth`.
/// Returns `None` when the file is unreadable or sets no listener.
fn rpc_config(path: &Path) -> Option<RpcConfig> {
    let doc: toml_edit::DocumentMut = std::fs::read_to_string(path).ok()?.parse().ok()?;
    let rpc = doc.get("rpc")?.as_table_like()?;
    let listen_addr = rpc.get("listen_addr")?.as_str()?.parse().ok()?;
    let auth = rpc
        .get("enable_cookie_auth")
        .and_then(|item| item.as_bool())
        .unwrap_or(true);
    let cookie_dir = rpc
        .get("cookie_dir")
        .and_then(|item| item.as_str())
        .filter(|_| auth)
        .map(PathBuf::from);
    Some(RpcConfig {
        listen_addr,
        cookie_dir,
    })
}

/// Reads the address `section.key`, such as `rpc.lightwalletd_listen_addr`.
/// Returns `None` when the file is unreadable or sets no address there.
fn addr_config(path: &Path, section: &str, key: &str) -> Option<SocketAddr> {
    let doc: toml_edit::DocumentMut = std::fs::read_to_string(path).ok()?.parse().ok()?;
    doc.get(section)?
        .as_table_like()?
        .get(key)?
        .as_str()?
        .parse()
        .ok()
}

/// Binds the light wallet endpoint and closes every connection it accepts.
/// Returns the bound address.
async fn start_lightwalletd_server(addr: SocketAddr) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    Ok(bound)
}

/// What a page server answers a `GET` of a path with: the status, and the body.
type Page = fn(&str) -> (&'static str, Cow<'static, str>);

/// The metrics endpoint: [`METRICS_PAGE`] at `/metrics`, with the peers file's gauges, counted.
fn metrics_page(path: &str) -> (&'static str, Cow<'static, str>) {
    if path != "/metrics" {
        return ("404 Not Found", "".into());
    }
    METRICS_PAGES.fetch_add(1, Ordering::Relaxed);
    let page = if zakura() {
        ZAKURA_METRICS_PAGE
    } else {
        METRICS_PAGE
    };
    ("200 OK", peers::metrics(page))
}

/// zebrad's health endpoint: `/healthy` always, and `/ready`, counted, once
/// `FAKE_ZEBRAD_READY_AT_MS` have passed since `Starting zebrad` and the tip is at the chain's
/// `ready_at`; 500 while the control file cannot be read.
fn health_page(path: &str) -> (&'static str, Cow<'static, str>) {
    let (status, body) = match path {
        "/healthy" => ("200 OK", "ok"),
        "/ready" => {
            READY_ASKS.fetch_add(1, Ordering::Relaxed);
            let ready_at = env_millis("FAKE_ZEBRAD_READY_AT_MS", 0);
            let timed = STARTED
                .get()
                .is_some_and(|started| started.elapsed() >= ready_at);
            match chain_now() {
                Err(_) => ("500 Internal Server Error", "control file"),
                Ok(now) if timed && now.tip >= now.chain.ready_at => ("200 OK", "ok"),
                Ok(_) => ("503 Service Unavailable", "syncing"),
            }
        }
        _ => ("404 Not Found", ""),
    };
    (status, body.into())
}

/// Binds `addr` and answers every request with `page` in the background.
/// Returns the bound address.
async fn start_page_server(addr: SocketAddr, page: Page) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(async move {
                        let _ =
                            tokio::time::timeout(Duration::from_secs(10), serve_page(stream, page))
                                .await;
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    });
    Ok(addr)
}

/// Serves one HTTP/1.1 request: `page`'s answer to a `GET`, 404 for anything
/// else, then closes the connection.
async fn serve_page(stream: TcpStream, page: Page) -> std::io::Result<()> {
    const MAX_HEADER_LINES: usize = 100;

    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let (status, body) = match line.split_whitespace().take(2).collect::<Vec<_>>()[..] {
        ["GET", path] => page(path),
        _ => ("404 Not Found", "".into()),
    };
    for _ in 0..MAX_HEADER_LINES {
        line.clear();
        if reader.read_line(&mut line).await? == 0 || line.trim_end().is_empty() {
            break;
        }
    }
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    write.write_all(response.as_bytes()).await?;
    write.shutdown().await
}

/// Binds the RPC listener, writes the cookie, and serves requests in the
/// background. Returns the bound address and whether a cookie was written.
/// With `close_on_wrong_cookie` a request without the cookie gets its
/// connection closed instead of a `401`.
async fn start_rpc_server(
    config: RpcConfig,
    close_on_wrong_cookie: bool,
) -> std::io::Result<(String, bool)> {
    let listener = TcpListener::bind(config.listen_addr).await?;
    let addr = listener.local_addr()?;
    let expected_auth = match &config.cookie_dir {
        Some(dir) => {
            let credentials = format!("__cookie__:{}", random_cookie());
            std::fs::create_dir_all(dir)?;
            std::fs::write(dir.join(".cookie"), &credentials)?;
            Some(format!("Basic {}", STANDARD.encode(credentials)))
        }
        None => None,
    };
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let expected_auth = expected_auth.clone();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(10),
                            serve_connection(stream, expected_auth, close_on_wrong_cookie),
                        )
                        .await;
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    });
    Ok((addr.to_string(), config.cookie_dir.is_some()))
}

/// 32 random bytes in base64, like zebrad's cookie, without a `rand` dependency.
fn random_cookie() -> String {
    let state = RandomState::new();
    let mut bytes = Vec::with_capacity(32);
    for i in 0..4u64 {
        let mut hasher = state.build_hasher();
        hasher.write_u64(i);
        hasher.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        bytes.extend_from_slice(&hasher.finish().to_le_bytes());
    }
    STANDARD.encode(bytes)
}

/// Serves one HTTP/1.1 request, then closes the connection.
async fn serve_connection(
    stream: TcpStream,
    expected_auth: Option<String>,
    close_on_wrong_cookie: bool,
) -> std::io::Result<()> {
    const MAX_HEADER_LINES: usize = 100;
    const MAX_BODY: usize = 1024 * 1024;

    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let mut content_length = 0usize;
    let mut authorization = None;
    for _ in 0..MAX_HEADER_LINES {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.parse().unwrap_or(usize::MAX),
                "authorization" => authorization = Some(value.to_string()),
                _ => {}
            }
        }
    }

    let wrong_cookie = expected_auth.is_some() && authorization != expected_auth;
    if wrong_cookie && close_on_wrong_cookie {
        UNAUTHORIZED.fetch_add(1, Ordering::Relaxed);
        // zebrad 7.0.0 drops the connection without an HTTP answer.
        return Ok(());
    }
    let (status, body) = if content_length > MAX_BODY {
        ("413 Payload Too Large", String::new())
    } else if wrong_cookie {
        UNAUTHORIZED.fetch_add(1, Ordering::Relaxed);
        ("401 Unauthorized", String::new())
    } else {
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).await?;
        ("200 OK", handle_rpc(&body).await.to_string())
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    write.write_all(response.as_bytes()).await?;
    write.shutdown().await
}

/// The methods the fake counts, in the order of [`CALL_COUNTS`].
const METHODS: [&str; 9] = [
    "getblockchaininfo",
    "getinfo",
    "getmempoolinfo",
    "getpeerinfo",
    "getdeprecationinfo",
    "getblockhash",
    "getnodeaddresses",
    "getbestblockheightandhash",
    "getblock",
];

/// How often each of [`METHODS`] was called.
static CALL_COUNTS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
/// `GET /metrics` requests on the metrics endpoint.
static METRICS_PAGES: AtomicU64 = AtomicU64::new(0);
/// `GET /ready` requests on the health endpoint.
static READY_ASKS: AtomicU64 = AtomicU64::new(0);
/// Requests refused for a wrong or missing cookie, by a `401` or by closing the connection.
static UNAUTHORIZED: AtomicU64 = AtomicU64::new(0);
/// Calls of a method the fake does not answer.
static UNKNOWN: AtomicU64 = AtomicU64::new(0);

/// Answers one JSON-RPC request body, as late as `FAKE_ZEBRAD_SLOW_METHOD` says.
async fn handle_rpc(body: &[u8]) -> Value {
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } });
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    if method == "fakegetcallcounts" {
        let others = [
            ("metrics", &METRICS_PAGES),
            ("ready", &READY_ASKS),
            ("unauthorized", &UNAUTHORIZED),
            ("unknown", &UNKNOWN),
        ];
        let counts: serde_json::Map<String, Value> = METHODS
            .iter()
            .copied()
            .zip(&CALL_COUNTS)
            .chain(others)
            .map(|(m, c)| (m.to_string(), json!(c.load(Ordering::Relaxed))))
            .collect();
        return json!({ "jsonrpc": "2.0", "id": id, "result": counts });
    }
    match METHODS.iter().position(|m| *m == method) {
        Some(i) => {
            let previous = CALL_COUNTS[i].fetch_add(1, Ordering::Relaxed);
            if let Some(delay) = slow_method_delay(method) {
                tokio::time::sleep(delay).await;
            }
            let getblock = match method {
                "getblock" => env_u64("FAKE_ZEBRAD_GETBLOCK_DELAY_MS", 0),
                _ => 0,
            };
            let delay = env_u64("FAKE_ZEBRAD_RPC_DELAY_MS", 0).saturating_add(getblock);
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if named_in("FAKE_ZEBRAD_FAIL_METHOD", method)
                && previous >= env_u64("FAKE_ZEBRAD_FAIL_AFTER", 0)
            {
                let code = std::env::var("FAKE_ZEBRAD_FAIL_CODE")
                    .ok()
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(-32000);
                return json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code, "message": "simulated failure" },
                });
            }
            if method == "getdeprecationinfo"
                && previous < env_u64("FAKE_ZEBRAD_DEPRECATION_FAILURES", 0)
            {
                let code = std::env::var("FAKE_ZEBRAD_DEPRECATION_ERROR_CODE")
                    .ok()
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(-32000);
                return json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code, "message": "simulated failure" },
                });
            }
            let now = match method {
                "getblockchaininfo"
                | "getinfo"
                | "getblockhash"
                | "getbestblockheightandhash"
                | "getblock" => match chain_now() {
                    Ok(now) => Some(now),
                    Err(err) => {
                        return json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32000, "message": err },
                        });
                    }
                },
                _ => None,
            };
            match (&now, method) {
                (Some(now), "getblockhash") => {
                    return block_hash_answer(id, request.get("params"), now);
                }
                (Some(now), "getbestblockheightandhash") => {
                    let hash = internal_order(&now.chain.hash(now.tip));
                    let best = json!({ "height": now.tip, "hash": hash });
                    return json!({ "jsonrpc": "2.0", "id": id, "result": best });
                }
                // `getblock <hash> 2` is Origins', below.
                (Some(now), "getblock") if !verbosity_2(request.get("params")) => {
                    return block_answer(id, request.get("params"), now);
                }
                _ => {}
            }
            if method == "getblock" {
                let hash = request.get("params").and_then(|params| params.get(0));
                return match chain::block(hash.and_then(Value::as_str).unwrap_or_default()) {
                    Some(block) => json!({ "jsonrpc": "2.0", "id": id, "result": block }),
                    None => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -5, "message": "block height not in best chain" },
                    }),
                };
            }
            let from_file = match method {
                "getpeerinfo" => peers::peer_info(),
                "getnodeaddresses" => Some(peers::node_addresses(request.get("params"), zakura())),
                _ => None,
            };
            match from_file {
                Some(Ok(result)) => return json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Some(Err((code, message))) => {
                    return json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": message },
                    });
                }
                None => {}
            }
            let result = match now {
                Some(now) => on_chain(method, canned(method), &now),
                None => canned(method),
            };
            let result = match result {
                info if method == "getblockchaininfo" && !has_tip() => without_a_tip(info),
                info if method == "getblockchaininfo" && env_u64("FAKE_ZEBRAD_SYNCED", 0) > 0 => {
                    synced(info)
                }
                result => result,
            };
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        None => {
            UNKNOWN.fetch_add(1, Ordering::Relaxed);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" },
            })
        }
    }
}

/// `getblockchaininfo`'s answer `info` of a synced node (`FAKE_ZEBRAD_SYNCED`): its headers and
/// estimated tip at its own blocks, a scripted chain's included.
fn synced(mut info: Value) -> Value {
    let blocks = info["blocks"].clone();
    info["headers"] = blocks.clone();
    info["estimatedheight"] = blocks;
    info["verificationprogress"] = json!(1.0);
    info
}

/// How long a call of `method` waits before its answer: the `<ms>` of a
/// `<method>:<ms>` in `FAKE_ZEBRAD_SLOW_METHOD` that names it.
fn slow_method_delay(method: &str) -> Option<Duration> {
    let slow = std::env::var("FAKE_ZEBRAD_SLOW_METHOD").ok()?;
    slow.split(',').find_map(|entry| {
        let (name, millis) = entry.trim().split_once(':')?;
        (name == method).then(|| Duration::from_millis(millis.parse().unwrap_or(0)))
    })
}

/// Whether the comma-separated list in the variable `name` names `method`.
fn named_in(name: &str, method: &str) -> bool {
    std::env::var(name).is_ok_and(|list| list.split(',').any(|entry| entry.trim() == method))
}

/// The chain the answers follow now ([`chain::scripted`]), and its tip.
struct Now {
    chain: chain::Chain,
    tip: u64,
    /// Whether `FAKE_ZEBRAD_CHAIN` or `FAKE_ZEBRAD_CONTROL` is set: `getblockchaininfo` keeps its
    /// canned heights and best block otherwise.
    scripted: bool,
}

/// The chain now, its tip counted from `Starting zebrad`; the error's text when the control
/// file cannot be read or an entry is wrong.
fn chain_now() -> Result<Now, String> {
    let scripted = chain::scripted()?;
    let is_scripted = scripted.is_some();
    let chain = scripted.unwrap_or_default();
    let elapsed = match chain.epoch_ms {
        Some(epoch) => chain::schedule_clock().saturating_sub(Duration::from_millis(epoch)),
        None => STARTED.get().map_or(Duration::ZERO, Instant::elapsed),
    };
    Ok(Now {
        tip: chain.tip(elapsed),
        chain,
        scripted: is_scripted,
    })
}

/// `result`, the canned answer of `method`, on the chain `now`: `getinfo`'s `blocks` and
/// `connections`, and a scripted chain's heights, progress and best block in
/// `getblockchaininfo`.
fn on_chain(method: &str, mut result: Value, now: &Now) -> Value {
    let pairs = match method {
        "getinfo" => vec![
            ("blocks", json!(now.tip)),
            ("connections", json!(now.chain.connections)),
        ],
        "getblockchaininfo" if now.scripted => {
            let headers = now.tip.saturating_add(now.chain.headers_ahead);
            // A ratio of two heights: `as` loses only digits a progress does not show.
            let progress = now.tip as f64 / headers.max(1) as f64;
            vec![
                ("blocks", json!(now.tip)),
                ("headers", json!(headers)),
                ("estimatedheight", json!(headers)),
                ("verificationprogress", json!(progress)),
                ("bestblockhash", json!(now.chain.hash(now.tip))),
            ]
        }
        _ => Vec::new(),
    };
    for (key, value) in pairs {
        result[key] = value;
    }
    result
}

/// `getblockhash [height]`: the hash of a block up to the tip, and zebrad's
/// error above it or for a height that isn't one.
fn block_hash_answer(id: Value, params: Option<&Value>, now: &Now) -> Value {
    let height = params
        .and_then(|params| params.get(0))
        .and_then(Value::as_i64);
    match height.and_then(|height| u64::try_from(height).ok()) {
        Some(height) if height <= now.tip => {
            json!({ "jsonrpc": "2.0", "id": id, "result": now.chain.hash(height) })
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -8, "message": "Provided index is greater than the current tip" },
        }),
    }
}

/// Whether `getblock`'s `params` ask for verbosity 2.
fn verbosity_2(params: Option<&Value>) -> bool {
    params
        .and_then(|params| params.get(1))
        .and_then(Value::as_u64)
        == Some(2)
}

/// A hash in display order (64 hex digits) as zebrad's and Zakura's `getbestblockheightandhash`
/// sends it: its 32 bytes in internal order, the reverse of the display's, as numbers.
fn internal_order(hex: &str) -> Vec<u8> {
    let byte = |at: usize| u8::from_str_radix(hex.get(at..at + 2).unwrap_or_default(), 16);
    let mut bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|at| byte(at).expect("the fake's own hashes are 64 hex digits"))
        .collect();
    bytes.reverse();
    bytes
}

/// `getblock <hash> 1`: the block of that hash up to 1,000 below the tip, in zebrad's fields
/// that perf reads, and zebrad's error for any other.
fn block_answer(id: Value, params: Option<&Value>, now: &Now) -> Value {
    let hash = params
        .and_then(|params| params.get(0))
        .and_then(Value::as_str);
    let height = (now.tip.saturating_sub(1_000)..=now.tip)
        .rev()
        .find(|&height| hash == Some(now.chain.hash(height).as_str()));
    let Some(height) = height else {
        return json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -8, "message": "block not found" },
        });
    };
    let (size, transactions) = now.chain.size(height);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs());
    let mut block = json!({
        "hash": hash,
        "height": height,
        "confirmations": now.tip - height + 1,
        "size": size,
        "nTx": transactions,
        "time": time,
    });
    if let Some(parent) = height.checked_sub(1) {
        block["previousblockhash"] = json!(now.chain.hash(parent));
    }
    json!({ "jsonrpc": "2.0", "id": id, "result": block })
}

/// `getinfo`'s `errors` and `errorstimestamp` (unix seconds): the warning in
/// `FAKE_ZEBRAD_GETINFO_ERRORS`, logged 3 hours ago, or zebrad's `no errors`.
fn getinfo_errors() -> (String, u64) {
    const AGE: Duration = Duration::from_secs(3 * 60 * 60);
    match std::env::var("FAKE_ZEBRAD_GETINFO_ERRORS") {
        Ok(warning) => {
            let at = SystemTime::now()
                .checked_sub(AGE)
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |at| at.as_secs());
            (warning, at)
        }
        Err(_) => ("no errors".to_string(), 0),
    }
}

/// When the fake was first asked its end of support, in Unix seconds; 0 before then.
static EOS_ASKED_AT: AtomicU64 = AtomicU64::new(0);

/// Whether the fake has its tip: from its `FAKE_ZEBRAD_NO_TIP_ANSWERS + 1`th `getblockchaininfo`
/// on, that call included (it is counted as it arrives); from the start without the variable.
fn has_tip() -> bool {
    let no_tip_answers = env_u64("FAKE_ZEBRAD_NO_TIP_ANSWERS", 0);
    // The count of `getblockchaininfo`, first in `METHODS`.
    no_tip_answers == 0 || CALL_COUNTS[0].load(Ordering::Relaxed) > no_tip_answers
}

/// `getdeprecationinfo`'s `end_of_service`, dated the way zebrad 7.0.0 dates it: from its own
/// tip ([`chain::TIP`]), the time of the first ask plus the target spacing of the blocks after
/// the tip up to the end of support, less a day (zebrad's
/// `END_OF_SERVICE_ESTIMATE_SAFETY_MARGIN`). Later asks give the same date, as zebrad does while
/// its tip keeps pace with the clock, so a test can compare two answers. Before the fake has
/// its tip ([`has_tip`]) the date is counted from its highest checkpoint, 2,900,000, as zebrad
/// counts it before its state has a block.
fn end_of_service() -> Value {
    const HEIGHT: u64 = 3_706_000;
    // 1,043,404 blocks up to 3,543,404 at 75 s, then 162,596 blocks from NU7 at 25 s.
    const TIP_TO_HEIGHT_SECS: u64 = 1_043_404 * 75 + 162_596 * 25;
    // From the highest checkpoint: 643,404 blocks at 75 s, then the same 162,596 at 25 s.
    const CHECKPOINT_TO_HEIGHT_SECS: u64 = 643_404 * 75 + 162_596 * 25;
    const MARGIN_SECS: u64 = 24 * 60 * 60;
    let to_height = match has_tip() {
        true => TIP_TO_HEIGHT_SECS,
        false => CHECKPOINT_TO_HEIGHT_SECS,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs());
    let asked_at = match EOS_ASKED_AT.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed)
    {
        Ok(_) => now,
        Err(first) => first,
    };
    json!({
        "block_height": HEIGHT,
        "estimated_time": asked_at.saturating_add(to_height).saturating_sub(MARGIN_SECS),
    })
}

/// `getblockchaininfo` as zebrad 7.0.0 answers it before its state has a block: height 0 with
/// the Mainnet genesis hash, and an estimated height of 0, which it can estimate only from a
/// tip.
fn without_a_tip(mut info: Value) -> Value {
    const GENESIS: &str = "00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08";
    for (key, value) in [
        ("blocks", json!(0)),
        ("headers", json!(0)),
        ("estimatedheight", json!(0)),
        ("verificationprogress", json!(0.0)),
        ("bestblockhash", json!(GENESIS)),
    ] {
        info[key] = value;
    }
    info
}

/// `getblockchaininfo`'s estimated height: `FAKE_ZEBRAD_ESTIMATED_HEIGHT`, or 10,000 blocks above
/// the tip ([`chain::TIP`]), about 9 days at 75 s: a node catching up, close enough for the
/// monitor to date its end of support by its lag.
fn estimated_height() -> u64 {
    env_u64("FAKE_ZEBRAD_ESTIMATED_HEIGHT", 2_510_000)
}

/// zebrad-shaped responses, trimmed to a plausible subset of fields.
fn canned(method: &str) -> Value {
    match method {
        "getblockchaininfo" => json!({
            "chain": "main",
            "blocks": chain::TIP,
            "headers": 2_500_001,
            "difficulty": 123_456_789.5,
            "verificationprogress": chain::TIP as f64 / estimated_height() as f64,
            "chainwork": 0,
            "pruned": false,
            "size_on_disk": 321_000_000_000_u64,
            "commitments": 0,
            "bestblockhash": "0000000001c2a8f4b4a2a1e3d2c1b0a9f8e7d6c5b4a3f2e1d0c9b8a7f6e5d4c3",
            "estimatedheight": estimated_height(),
            "chainSupply": {
                "chainValue": 15_937_500.0,
                "chainValueZat": 1_593_750_000_000_000_u64,
                "monitored": true,
            },
            "valuePools": [
                { "id": "transparent", "chainValue": 10_000_000.0, "chainValueZat": 1_000_000_000_000_000_u64, "monitored": true },
                { "id": "sprout", "chainValue": 0.0, "chainValueZat": 0, "monitored": false },
                { "id": "sapling", "chainValue": 3_000_000.0, "chainValueZat": 300_000_000_000_000_u64, "monitored": true },
                { "id": "orchard", "chainValue": 2_500_000.0, "chainValueZat": 250_000_000_000_000_u64, "monitored": true },
                { "id": "lockbox", "chainValue": 437_500.0, "chainValueZat": 43_750_000_000_000_u64, "monitored": true },
                { "id": "ironwood", "chainValue": 0.0, "chainValueZat": 0, "monitored": false },
            ],
            "upgrades": {
                "5ba81b19": { "name": "Overwinter", "activationheight": 347_500, "status": "active" },
                "76b809bb": { "name": "Sapling", "activationheight": 419_200, "status": "active" },
                "c2d6d0b4": { "name": "NU5", "activationheight": 1_687_104, "status": "active" },
                "c8e71055": { "name": "NU6", "activationheight": 2_726_400, "status": "active" },
                "4dec4df0": { "name": "NU6.1", "activationheight": 3_146_400, "status": "pending" },
            },
            "consensus": { "chaintip": "c8e71055", "nextblock": "c8e71055" },
        }),
        "getinfo" => {
            let (errors, errors_at) = getinfo_errors();
            json!({
                "version": 7_000_050,
                "build": format!("v{}", reported_version()),
                "subversion": format!("/Zebra:{}/", reported_version()),
                "protocolversion": 170_140,
                "blocks": 2_500_000,
                "connections": 8,
                "difficulty": 1.0,
                "testnet": false,
                "paytxfee": 0.0,
                "relayfee": 0.000001,
                "errors": errors,
                "errorstimestamp": errors_at,
            })
        }
        "getmempoolinfo" => json!({ "size": 42, "bytes": 32_500, "usage": 41_000 }),
        "getpeerinfo" => Value::Array(
            (0..8)
                .map(|i| {
                    let mut peer = json!({
                        "addr": format!("192.0.2.{i}:8233"),
                        "services": "0000000000000001",
                        "lastrecv": 1_800_000_000 - i * 10,
                        "inbound": i % 3 == 0,
                        "banscore": 0,
                        "subver": if i % 2 == 0 { "/Zebra:7.0.0/" } else { "/MagicBean:6.2.0/" },
                        "version": 170_140,
                        "connection_state": "connected",
                    });
                    // zebrad omits the ping fields for a peer it has not pinged.
                    if i < 6 {
                        peer["pingtime"] = json!(0.012 * f64::from(i + 1));
                        peer["pingwait"] = json!(0.0);
                    }
                    peer
                })
                .collect(),
        ),
        "getdeprecationinfo" => json!({ "end_of_service": end_of_service() }),
        _ => Value::Null,
    }
}

/// Resolves on the first shutdown signal.
///
/// The signal handlers are installed before this returns, so a signal sent
/// any time afterwards is caught rather than taking the default action.
fn shutdown_requests() -> ShutdownFuture {
    Box::pin(wait_for_signal())
}

fn pending_forever() -> ShutdownFuture {
    Box::pin(std::future::pending())
}

/// Installs the handlers now and returns a future for the first signal.
#[cfg(unix)]
fn wait_for_signal() -> impl std::future::Future<Output = Shutdown> + 'static {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler can be installed");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler can be installed");
    async move {
        tokio::select! {
            _ = term.recv() => Shutdown::Signal { kind: 15, name: "SIGTERM" },
            _ = int.recv() => Shutdown::Signal { kind: 2, name: "SIGINT" },
        }
    }
}

/// Installs the handlers now and returns a future for the first signal.
#[cfg(windows)]
fn wait_for_signal() -> impl std::future::Future<Output = Shutdown> + 'static {
    use tokio::signal::windows::{ctrl_break, ctrl_c};
    let mut ctrl_c = ctrl_c().expect("Ctrl-C handler can be installed");
    let mut ctrl_break = ctrl_break().expect("Ctrl-Break handler can be installed");
    async move {
        tokio::select! {
            _ = ctrl_c.recv() => Shutdown::Signal { kind: 0, name: "Ctrl-C" },
            _ = ctrl_break.recv() => Shutdown::Signal { kind: 1, name: "Ctrl-Break" },
        }
    }
}

/// Prints a line in zebrad's `tracing` Full format, unless it is an INFO line in `filter-warn`
/// mode.
fn log(level: &str, spans: Option<&str>, target: &str, message: &str) {
    if level == "INFO" && NO_INFO.load(Ordering::Relaxed) {
        return;
    }
    // Zakura's own targets, and its libraries'.
    let target = match (
        zakura(),
        target.strip_prefix("zebrad::"),
        target.strip_prefix("zebra_"),
    ) {
        (true, Some(rest), _) => format!("zakurad::{rest}"),
        (true, _, Some(rest)) => format!("zakura_{rest}"),
        _ => target.to_owned(),
    };
    let spans = spans.map(|s| format!("{s}: ")).unwrap_or_default();
    println!(
        "{} {level:>5} {spans}{target}: {message}",
        rfc3339(SystemTime::now())
    );
}

/// Mimics a release-build panic: Rust's panic header on stderr, the message on
/// the next line, then an abort (release zebrad uses `panic = "abort"`), or
/// as Zakura, whose panics unwind, exit code 101.
/// zebrad's end-of-support panic.
fn eos_halt() -> ! {
    panic_and_abort(
        "zebrad/src/components/sync/end_of_support.rs:91:9",
        &format!(
            "{} refuses to run if the release date is older than 56 days. \nRelease name: {}, Estimated release height: 3526000 \nHint: Download and install the latest Zebra release from: https://github.com/ZcashFoundation/zebra/releases/latest",
            product(),
            reported_version()
        ),
    )
}

fn panic_and_abort(location: &str, message: &str) -> ! {
    eprintln!(
        "\nthread 'main' ({}) panicked at {location}:",
        std::process::id()
    );
    eprintln!("{message}");
    eprintln!("note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace");
    if zakura() {
        std::process::exit(101);
    }
    std::process::abort()
}

/// Ends the run as Zakura ends one with an error, `error` and all: a WARN line, exit code 1.
fn shut_down_on_error(error: &str) -> ExitCode {
    log(
        "WARN",
        None,
        "zebrad::components::tokio",
        &format!("shutting down {} due to an error error={error}", product()),
    );
    ExitCode::from(1)
}

fn env_millis(name: &str, default: u64) -> Duration {
    Duration::from_millis(env_u64(name, default))
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R41 (review wave): with a scripted chain at block 100, a synced node estimated the tip at
    /// 2,500,000, which contradicts its own progress of 1.0. It is at its own blocks now.
    #[test]
    fn a_synced_node_estimates_the_tip_at_its_own_blocks() {
        let info = synced(json!({"blocks": 100, "headers": 112, "estimatedheight": 112}));
        assert_eq!(
            (&info["estimatedheight"], &info["headers"]),
            (&json!(100), &json!(100))
        );
        assert_eq!(info["verificationprogress"], json!(1.0));
    }

    #[test]
    fn file_name_selects_the_channel_pin() {
        for (file_name, channel) in [
            (
                "zeal-zebrad-beta-x86_64-unknown-linux-gnu",
                ZebradChannel::Beta,
            ),
            (
                "zeal-zebrad-nightly-x86_64-pc-windows-msvc.exe",
                ZebradChannel::Nightly,
            ),
            ("zeal-zebrad-aarch64-apple-darwin", ZebradChannel::Stable),
            ("fake-zebrad", ZebradChannel::Stable),
            // R40 (review wave): Tauri runs a sidecar under its name without the target triple.
            ("zeal-zebrad-beta", ZebradChannel::Beta),
            ("zeal-zebrad-nightly.exe", ZebradChannel::Nightly),
            ("zeal-zebrad", ZebradChannel::Stable),
            ("zeal-zebrad-betamax", ZebradChannel::Stable),
        ] {
            assert_eq!(version_for_file_name(file_name), channel.version());
        }
    }
}
