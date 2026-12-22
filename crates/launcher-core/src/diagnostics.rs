//! The "Copy diagnostics" text: versions, OS, the zebrad binary, settings,
//! the updater's records and the launcher log, then for every node its spec,
//! stop grace, status, statistics, process tree, managed `zebrad.toml` and the
//! tail of its log, and last the computer's resources, ready to paste into an
//! issue.
//!
//! The RPC cookie is a credential and is never read here. URLs in the
//! settings lose any user info before they are printed. In the config files
//! and the log tails, the value of a key named as a credential
//! (`SECRET_KEY_SUFFIXES`), such as Zakura's `zakura_node_secret_key` or
//! zebrad's `rpc_password`, becomes `"[redacted]"`.

use std::{
    fmt::Write as _,
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    MachineResources, NodeInfo, NodeResources, NodeStats, RpcProblem, Settings, Status,
    ZebradChannel, alerts::AlertSettings,
};
use toml_edit::{DocumentMut, Item, TableLike, Value};

use crate::{
    alerts::status::url_hash,
    clock,
    logfile::{self, RotatingLogConfig},
    paths::{NodePaths, Paths},
    updates,
};

/// The launcher version.
pub const LAUNCHER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many lines of each log the bundle includes.
pub const TAIL_LINES: usize = 200;

/// At most this many bytes are read from the end of a log for its tail.
const TAIL_MAX_BYTES: u64 = 1024 * 1024;

/// The stable zebrad version the launcher bundles.
pub fn bundled_zebrad_version() -> &'static str {
    ZebradChannel::Stable.version()
}

/// The last `n` lines of `path`, reading at most the last 1 MiB. Invalid
/// UTF-8 is replaced.
pub fn tail_lines(path: &Path, n: usize) -> io::Result<String> {
    let (lines, _) = tail_within(path, n, TAIL_MAX_BYTES)?;
    Ok(join_lines(lines))
}

/// The last `n` lines of `path`, reading at most its last `max_bytes`, and
/// how many bytes were read. Invalid UTF-8 is replaced.
fn tail_within(path: &Path, n: usize, max_bytes: u64) -> io::Result<(Vec<String>, u64)> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    // One byte before the window tells whether it starts at a line start.
    let before = start.min(1);
    file.seek(SeekFrom::Start(start - before))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mid_line = before == 1 && bytes.first().is_some_and(|&b| b != b'\n');
    // `before` is 0 or 1, so it fits in a usize.
    let window = bytes.get(before as usize..).unwrap_or_default();
    let text = String::from_utf8_lossy(window);
    let mut lines: Vec<&str> = text.lines().collect();
    // A read that started mid-line drops that partial line.
    if mid_line && !lines.is_empty() {
        lines.remove(0);
    }
    let skip = lines.len().saturating_sub(n);
    // The vector holds the bytes read, so its length fits in a u64.
    let read = bytes.len() as u64;
    Ok((
        lines[skip..].iter().map(|&line| line.to_owned()).collect(),
        read,
    ))
}

/// `lines`, each ended by a newline.
fn join_lines(lines: Vec<String>) -> String {
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// The last `n` lines across `files`, newest file first: when the newest has
/// fewer, the ones before it fill in (a log just rotated, or a daily log just
/// started). At most 1 MiB is read in all. An older file that cannot be read
/// ends the walk with a note in place of its lines.
pub fn tail_files(files: &[PathBuf], n: usize) -> io::Result<String> {
    let Some((newest, older)) = files.split_first() else {
        return Ok(String::new());
    };
    let (mut lines, mut read) = tail_within(newest, n, TAIL_MAX_BYTES)?;
    for path in older {
        let missing = n.saturating_sub(lines.len());
        let budget = TAIL_MAX_BYTES.saturating_sub(read);
        if missing == 0 || budget == 0 {
            break;
        }
        match tail_within(path, missing, budget) {
            Ok((mut earlier, bytes)) => {
                earlier.append(&mut lines);
                lines = earlier;
                read = read.saturating_add(bytes);
            }
            Err(err) => {
                lines.insert(0, format!("(could not read {}: {err})", path.display()));
                break;
            }
        }
    }
    Ok(join_lines(lines))
}

/// When a daily log, such as the launcher's, last wrote a line. Its appender
/// rolls only forward, to the date of the newest write, so that date names
/// the file it is writing even after the clock was set back. Each write
/// records into it without a lock.
#[derive(Debug, Default)]
pub struct NewestWrite(AtomicU64);

impl NewestWrite {
    /// Nothing written yet.
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Records a write at `at`. A time before one already recorded, or before
    /// the Unix epoch, changes nothing.
    pub fn record(&self, at: SystemTime) {
        if let Ok(since) = at.duration_since(UNIX_EPOCH) {
            self.0.fetch_max(since.as_secs(), Ordering::Relaxed);
        }
    }

    /// The newest write, to the second, or `None` before the first.
    pub fn get(&self) -> Option<SystemTime> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            secs => UNIX_EPOCH.checked_add(Duration::from_secs(secs)),
        }
    }
}

/// The daily launcher logs that `tracing-appender` writes for `log_file`
/// (`launcher.log` becomes `launcher.<date>.log`), newest first, or
/// `log_file` itself if it exists and there are no dated files.
///
/// `newest_write` is when this run's launcher log last wrote a line (see
/// [`NewestWrite`]). A file dated after it was left by an earlier run whose
/// clock was ahead, and is left out: this run writes to an older date.
pub fn launcher_logs(log_file: &Path, newest_write: Option<SystemTime>) -> Vec<PathBuf> {
    let (Some(dir), Some(stem), Some(ext)) = (
        log_file.parent(),
        log_file.file_stem().and_then(|stem| stem.to_str()),
        log_file.extension().and_then(|ext| ext.to_str()),
    ) else {
        return Vec::new();
    };
    let prefix = format!("{stem}.");
    let suffix = format!(".{ext}");
    // `YYYY-MM-DD`, as the appender names its daily files (in UTC).
    let newest_date = newest_write.map(|at| {
        let mut stamp = clock::rfc3339(at);
        stamp.truncate(stamp.find('T').unwrap_or(stamp.len()));
        stamp
    });
    let mut dated: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.len() > prefix.len() + suffix.len())
        .filter(|name| {
            name.strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(&suffix))
                .is_some_and(|date| newest_date.as_deref().is_none_or(|newest| date <= newest))
        })
        .collect();
    if dated.is_empty() {
        return if log_file.is_file() {
            vec![log_file.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    // ISO dates sort lexicographically.
    dated.sort_unstable_by(|a, b| b.cmp(a));
    dated.into_iter().map(|name| dir.join(name)).collect()
}

/// The tail of the log in `files` (newest first) for the bundle: its last
/// [`TAIL_LINES`] lines (see [`tail_files`]), or a note when there is no log
/// file yet or the newest cannot be read.
pub fn log_tail(files: &[PathBuf]) -> String {
    let Some(newest) = files.first() else {
        return "(no log file yet)\n".to_string();
    };
    match tail_files(files, TAIL_LINES) {
        Ok(tail) => tail,
        Err(err) => format!("(could not read {}: {err})\n", newest.display()),
    }
}

/// A node's zebrad log files, newest first: the current file, which may not
/// exist yet, then the rotated ones that do.
fn zebrad_logs(node: &NodePaths) -> Vec<PathBuf> {
    let config = RotatingLogConfig::new(node.zebrad_log());
    let mut files = vec![config.path.clone()];
    files.extend(
        logfile::existing_files(&config)
            .into_iter()
            .filter(|path| *path != config.path),
    );
    files
}

/// `url` with any `user:password@` removed from its authority.
pub fn redact_url(url: &str) -> String {
    let (scheme, rest) = match url.find("://") {
        Some(i) => url.split_at(i + 3),
        None => ("", url),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}[redacted]@{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// The endings, in any case, of the config keys whose values are credentials: the ones
/// zebrad will not take from environment variables (such as `rpc_password`), plus
/// `secret_key` for Zakura's `zakura_node_secret_key`, its long-term P2P identity key.
const SECRET_KEY_SUFFIXES: [&str; 6] = [
    "password",
    "secret",
    "token",
    "cookie",
    "private_key",
    "secret_key",
];

/// What a credential's value becomes in the bundle.
const REDACTED: &str = "[redacted]";

/// Whether the key named `key` holds a credential ([`SECRET_KEY_SUFFIXES`]).
fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SECRET_KEY_SUFFIXES
        .iter()
        .any(|suffix| key.ends_with(suffix))
}

/// A node's config file `text` with the value of every credential key ([`is_secret_key`])
/// replaced by `"[redacted]"`. A file that parses has those values replaced at any depth,
/// whatever lines they span; then [`redact_lines`] covers keys in comments, and a file that
/// does not parse.
pub fn redact_config(text: &str) -> String {
    if let Ok(mut doc) = text.parse::<DocumentMut>()
        && redact_table(doc.as_table_mut())
    {
        return redact_lines(&doc.to_string());
    }
    redact_lines(text)
}

/// Replaces the value of each credential key in `table` and the tables in it, returning
/// whether there was one.
fn redact_table(table: &mut dyn TableLike) -> bool {
    let mut redacted = false;
    for (key, item) in table.iter_mut() {
        if is_secret_key(key.get()) {
            *item = Item::Value(Value::from(REDACTED));
            redacted = true;
        } else if let Some(table) = item.as_table_like_mut() {
            redacted |= redact_table(table);
        } else if let Some(tables) = item.as_array_of_tables_mut() {
            for table in tables.iter_mut() {
                redacted |= redact_table(table);
            }
        }
    }
    redacted
}

/// `text` with the rest of each line after a credential key and its `=` (`key = value` in
/// TOML, `key=value` in a log's fields) replaced by `"[redacted]"`. It covers what a TOML
/// parser does not see: keys in comments, a file that does not parse, and the line a TOML
/// parse error quotes in a log.
pub fn redact_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let secret = body.match_indices('=').map(|(at, _)| at).find(|&at| {
            let before = body[..at].trim_end().trim_end_matches(['"', '\'']);
            let rest = before
                .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            is_secret_key(&before[rest.len()..])
        });
        match secret {
            Some(at) => {
                let _ = write!(
                    out,
                    "{} \"{REDACTED}\"{}",
                    &body[..=at],
                    &line[body.len()..]
                );
            }
            None => out.push_str(line),
        }
    }
    out
}

/// One node's part of the bundle.
pub struct NodeReport<'a> {
    /// The node as the UI sees it.
    pub info: &'a NodeInfo,
    /// Its files: its `zebrad.toml` and log are read from them.
    pub paths: &'a NodePaths,
    /// The resolved zebrad binary for this node's channel, if known.
    pub sidecar: Option<PathBuf>,
    /// Its supervisor's status.
    pub status: &'a Status,
    /// Its last statistics, if zebrad has answered.
    pub stats: Option<&'a NodeStats>,
    /// Why Zeal's calls to it are failing, if they are.
    pub rpc_error: Option<&'a RpcProblem>,
    /// The newest sample of its process tree, if it has a run that is
    /// measured.
    pub resources: Option<&'a NodeResources>,
    /// The grace period its supervisor applies, which the node's settings
    /// may have changed since launch.
    pub stop_grace: Duration,
}

/// Builds the diagnostics text, reading what it includes from `paths` (the
/// updater record and the pending-update marker, see [`updates`], and the
/// tail of the launcher's daily logs) and from each node's files (its managed
/// `zebrad.toml` and the tail of its log, see [`log_tail`]). The computer's
/// part is [`machine_section`]. Credentials in the config files and the log
/// tails are redacted (`redact_config`, `redact_lines`).
///
/// `sidecar` is the stable zebrad binary the launcher resolved, if known. Each
/// node report also carries the binary resolved for its own channel.
/// `launcher_log_written` is when the launcher log last wrote a line, which
/// dates the file it is writing (see [`launcher_logs`]).
pub fn bundle(
    paths: &Paths,
    settings: &Settings,
    nodes: &[NodeReport<'_>],
    sidecar: Option<&Path>,
    launcher_log_written: Option<SystemTime>,
) -> String {
    let mut out = String::new();
    let section = |out: &mut String, title: &str| {
        let _ = write!(out, "\n== {title} ==\n");
    };

    let _ = writeln!(out, "Zeal diagnostics");
    let _ = writeln!(
        out,
        "Zeal {LAUNCHER_VERSION} (stable zebrad {})",
        bundled_zebrad_version()
    );
    for channel in ZebradChannel::ALL {
        let _ = writeln!(
            out,
            "Bundled zebrad {}: {}",
            channel.as_str(),
            channel.version()
        );
    }
    let _ = writeln!(
        out,
        "OS: {} {} ({})",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::consts::FAMILY
    );
    let _ = writeln!(out, "Config dir: {}", paths.config_dir().display());
    let _ = writeln!(out, "Data dir: {}", paths.data_dir().display());
    let _ = writeln!(out, "Log dir: {}", paths.log_dir().display());
    let _ = writeln!(
        out,
        "zebrad binary: {}",
        match sidecar {
            Some(path) if path.is_file() => path.display().to_string(),
            Some(path) => format!("{} (missing)", path.display()),
            None => "(unknown)".to_string(),
        }
    );
    let _ = writeln!(out, "Nodes: {}", nodes.len());

    section(&mut out, "Settings");
    // The webhook's and the heartbeat's URLs are secrets: only their hashes.
    let hashed = |url: &Option<String>| {
        url.as_deref()
            .map(|url| format!("sha256:{}", url_hash(url)))
    };
    let alerts = &settings.alerts;
    let redacted = Settings {
        grafana_url: settings.grafana_url.as_deref().map(redact_url),
        alerts: AlertSettings {
            webhook_url: hashed(&alerts.webhook_url),
            heartbeat_url: hashed(&alerts.heartbeat_url),
            ..alerts.clone()
        },
        ..settings.clone()
    };
    out.push_str(&to_json(&redacted));

    section(&mut out, "Updater record");
    let record = updates::record_path(paths);
    let _ = writeln!(out, "# {}", record.display());
    out.push_str(&to_json(&updates::load_record(&record)));

    section(&mut out, "Pending update marker");
    let marker = updates::marker_path(paths);
    let _ = writeln!(out, "# {}", marker.display());
    match updates::read_marker(&marker) {
        Ok(Some(pending)) => out.push_str(&to_json(&pending)),
        Ok(None) => out.push_str("(none)\n"),
        Err(err) => {
            let _ = writeln!(out, "(could not read it: {err})");
        }
    }

    section(&mut out, &format!("launcher log, last {TAIL_LINES} lines"));
    push_block(
        &mut out,
        &redact_lines(&log_tail(&launcher_logs(
            &paths.launcher_log(),
            launcher_log_written,
        ))),
    );

    for node in nodes {
        let name = format!("{} ({})", node.info.name, node.info.id);
        section(&mut out, &name);
        out.push_str(&to_json(node.info));
        let _ = writeln!(out, "Program: {}", node.info.program.label(node.info.kind));
        let _ = writeln!(
            out,
            "Resolved zebrad binary: {}",
            match node.sidecar.as_deref() {
                Some(path) if path.is_file() => path.display().to_string(),
                Some(path) => format!("{} (missing)", path.display()),
                None => "(unknown)".to_string(),
            }
        );
        // The supervisor's grace is fixed at launch; a changed setting applies
        // to the next one.
        let _ = writeln!(
            out,
            "Stop grace: {} s in effect, {} s in the node's settings",
            node.stop_grace.as_secs(),
            node.info.stop_grace_secs
        );

        section(&mut out, &format!("{name}: status"));
        out.push_str(&to_json(node.status));

        section(
            &mut out,
            &format!("{name}: stale zebrad from an earlier launcher run"),
        );
        match &node.status.stale {
            Some(stale) => {
                let _ = writeln!(out, "pid {} ({})", stale.pid, stale.binary);
            }
            None => out.push_str("(none)\n"),
        }

        section(&mut out, &format!("{name}: node stats"));
        match node.stats {
            Some(stats) => out.push_str(&to_json(stats)),
            None => out.push_str("(none: zebrad is not running or has not answered yet)\n"),
        }

        section(&mut out, &format!("{name}: RPC problem"));
        match node.rpc_error {
            Some(problem) => out.push_str(&to_json(problem)),
            None => out.push_str("(none: Zeal's calls to zebrad answer, or it is not running)\n"),
        }

        section(&mut out, &format!("{name}: resources"));
        push_tree(&mut out, node.resources);

        section(&mut out, &format!("{name}: zebrad.toml"));
        let config = node.paths.zebrad_config();
        let _ = writeln!(out, "# {}", config.display());
        match fs::read_to_string(&config) {
            Ok(text) => push_block(&mut out, &redact_config(&text)),
            Err(err) => {
                let _ = writeln!(out, "(could not read it: {err})");
            }
        }

        section(
            &mut out,
            &format!("{name}: zebrad log, last {TAIL_LINES} lines"),
        );
        push_block(&mut out, &redact_lines(&log_tail(&zebrad_logs(node.paths))));
    }
    out
}

/// `bytes` as GiB with two decimals, beside the exact count.
fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / f64::from(1u32 << 30))
}

/// A byte count that may be missing.
fn byte_count(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "unknown".to_owned(), |bytes| format!("{bytes} bytes"))
}

/// The newest sample of a node's process tree, one line per process; `None` while there is
/// none.
fn push_tree(out: &mut String, node: Option<&NodeResources>) {
    match node {
        Some(node) => {
            let _ = writeln!(
                out,
                "Process tree ({:?}): run {}, read {}, {:.1} s after the spawn",
                node.platform,
                node.run,
                clock::rfc3339(node.at),
                node.run_secs
            );
            let rate = node
                .cpu_cores
                .map_or_else(|| "unknown".to_owned(), |cores| format!("{cores:.2}"));
            let _ = writeln!(
                out,
                "CPU: {:.2} s in total, {rate} cores over the last interval",
                node.cpu_secs
            );
            let _ = writeln!(
                out,
                "Memory: {} bytes ({}), peak {} bytes ({}){}",
                node.memory_bytes,
                gib(node.memory_bytes),
                node.peak_memory_bytes,
                gib(node.peak_memory_bytes),
                node.committed_bytes
                    .map(|committed| format!(", committed {committed} bytes"))
                    .unwrap_or_default()
            );
            let _ = writeln!(
                out,
                "{}: {} read, {} written",
                node.platform.io_label(),
                byte_count(node.read_bytes),
                byte_count(node.written_bytes)
            );
            let count =
                |value: Option<u32>| value.map_or_else(|| "unknown".to_owned(), |v| v.to_string());
            let _ = writeln!(
                out,
                "Processes: {}, threads {}, {} {}",
                node.processes,
                count(node.threads),
                node.platform.descriptors_label(),
                count(node.descriptors)
            );
            for member in &node.members {
                let parent = member
                    .parent
                    .map(|parent| format!(" (parent {parent})"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "  pid {}{parent} {}: started {}, CPU {:.2} s, memory {}, read {}, written {}, threads {}",
                    member.pid,
                    member.name,
                    clock::rfc3339(member.started_at),
                    member.cpu_secs,
                    byte_count(member.memory_bytes),
                    byte_count(member.read_bytes),
                    byte_count(member.written_bytes),
                    count(member.threads)
                );
            }
            let listed = u32::try_from(node.members.len()).unwrap_or(u32::MAX);
            if node.processes > listed {
                let _ = writeln!(out, "  and {} more", node.processes - listed);
            }
        }
        None => {
            out.push_str("(none: zebrad is not running, or this platform is not measured yet)\n")
        }
    }
}

/// The "Computer" section that `copy_diagnostics` appends after the nodes' parts: the
/// computer's newest sample, `None` while there is none, with a line per volume that holds a
/// node's data folder.
pub fn machine_section(machine: Option<&MachineResources>) -> String {
    let mut out = String::from("\n== Computer ==\n");
    match machine {
        Some(machine) => {
            let busy = machine
                .cpu_busy_cores
                .map_or_else(|| "unknown".to_owned(), |busy| format!("{busy:.2}"));
            let available = machine
                .memory_available_bytes
                .map_or_else(|| "unknown".to_owned(), gib);
            let _ = write!(
                out,
                "{} logical CPUs, {busy} busy over the last interval; memory {}, {available} available",
                machine.logical_cpus,
                gib(machine.memory_total_bytes)
            );
            if let (Some(used), Some(total)) = (machine.swap_used_bytes, machine.swap_total_bytes) {
                let _ = write!(out, "; swap {} of {}", gib(used), gib(total));
            }
            if let (Some(commit), Some(limit)) = (machine.commit_bytes, machine.commit_limit_bytes)
            {
                let _ = write!(out, "; committed {} of {}", gib(commit), gib(limit));
            }
            if let Some(pressure) = machine.pressure {
                let _ = write!(out, "; memory pressure {}", pressure.as_str());
            }
            out.push('\n');
            for volume in &machine.volumes {
                let nodes: Vec<String> = volume.nodes.iter().map(ToString::to_string).collect();
                let _ = writeln!(
                    out,
                    "volume {}: {} bytes free of {} bytes, read {}; data folders of {}",
                    volume.label,
                    volume.free_bytes,
                    volume.total_bytes,
                    clock::rfc3339(volume.measured_at),
                    nodes.join(", ")
                );
            }
        }
        None => out.push_str("(none: this platform is not measured yet)\n"),
    }
    out
}

fn to_json(value: &impl serde::Serialize) -> String {
    match serde_json::to_string_pretty(value) {
        Ok(mut json) => {
            json.push('\n');
            json
        }
        Err(err) => format!("(could not encode: {err})\n"),
    }
}

fn push_block(out: &mut String, text: &str) {
    if text.is_empty() {
        out.push_str("(empty)\n");
    } else {
        out.push_str(text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::{
        EosInfo, Network, NodeId, NodeKind, NodeProgram, Platform, ProcessUsage, RpcProblemKind,
        StaleProcessInfo,
    };

    use super::*;
    use crate::nodes::{NodeLayout, NodeSpec};

    #[test]
    fn versions_are_filled_in() {
        let zebrad = bundled_zebrad_version();
        assert!(!zebrad.is_empty());
        assert!(!zebrad.contains(char::is_whitespace), "{zebrad:?}");
        assert!(zebrad.split('.').count() >= 3, "{zebrad:?}");
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("zebrad.log");
        let text: String = (0..500).map(|i| format!("line {i}\n")).collect();
        fs::write(&path, text).expect("write");
        let tail = tail_lines(&path, 200).expect("tail");
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), 200);
        assert_eq!(lines[0], "line 300");
        assert_eq!(lines[199], "line 499");

        fs::write(&path, "only\n").expect("write");
        assert_eq!(tail_lines(&path, 200).expect("tail"), "only\n");
        fs::write(&path, "").expect("write");
        assert_eq!(tail_lines(&path, 200).expect("tail"), "");
    }

    #[test]
    fn tail_of_a_large_file_drops_the_partial_first_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.log");
        let line = format!("{}\n", "y".repeat(999));
        let text = line.repeat(2000);
        fs::write(&path, text).expect("write");
        let tail = tail_lines(&path, 5000).expect("tail");
        assert!(tail.lines().all(|l| l.len() == 999));
        assert!(tail.lines().count() < 2000);
    }

    #[test]
    fn tail_keeps_a_first_line_that_starts_the_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("boundary.log");
        // 1024 lines of 1024 bytes fill the window exactly; the line before
        // it ends right where the window starts.
        let window: String = (0..1024).map(|i| format!("{i:01023}\n")).collect();
        assert_eq!(window.len() as u64, TAIL_MAX_BYTES);
        fs::write(&path, format!("before\n{window}")).expect("write");
        let tail = tail_lines(&path, 5000).expect("tail");
        assert_eq!(tail.lines().count(), 1024);
        assert_eq!(tail.lines().next(), Some(format!("{:01023}", 0).as_str()));

        // One byte more and the window starts inside the first line.
        fs::write(&path, format!("before!{window}")).expect("write");
        let tail = tail_lines(&path, 5000).expect("tail");
        assert_eq!(tail.lines().count(), 1023);
        assert_eq!(tail.lines().next(), Some(format!("{:01023}", 1).as_str()));
    }

    #[test]
    fn lists_the_dated_launcher_logs_newest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("launcher.log");
        assert_eq!(launcher_logs(&log, None), Vec::<PathBuf>::new());
        fs::write(&log, "plain").expect("write");
        assert_eq!(launcher_logs(&log, None), vec![log.clone()]);
        for name in [
            "launcher.2026-10-21.log",
            "launcher.2026-10-23.log",
            "launcher.2026-10-22.log",
            "zebrad.log",
        ] {
            fs::write(dir.path().join(name), "x").expect("write");
        }
        assert_eq!(
            launcher_logs(&log, None),
            ["2026-10-23", "2026-10-22", "2026-10-21"]
                .map(|date| dir.path().join(format!("launcher.{date}.log")))
        );
    }

    /// `2026-12-08T<hh>:00:00Z`.
    fn on_dec_8(hour: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_688_000 + hour * 3600)
    }

    #[test]
    fn leaves_out_a_launcher_log_dated_after_the_newest_write() {
        // An earlier run wrote to the 9th while the clock was ahead. After the
        // clock was set right, Zeal started again and writes to the 8th.
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("launcher.log");
        for (date, text) in [
            ("2026-12-09", "stale skewed session\n"),
            ("2026-12-08", "current session\n"),
            ("2026-12-07", "yesterday\n"),
        ] {
            fs::write(dir.path().join(format!("launcher.{date}.log")), text).expect("write");
        }
        let files = launcher_logs(&log, Some(on_dec_8(21)));
        assert_eq!(
            files,
            ["2026-12-08", "2026-12-07"]
                .map(|date| dir.path().join(format!("launcher.{date}.log")))
        );
        assert_eq!(log_tail(&files), "yesterday\ncurrent session\n");

        // This run's clock went ahead to the 9th and back: the appender only
        // rolls forward, so it still writes to the 9th, which stays newest.
        assert_eq!(
            launcher_logs(&log, Some(on_dec_8(24)))[0],
            dir.path().join("launcher.2026-12-09.log")
        );
    }

    #[test]
    fn the_newest_write_only_moves_forward() {
        let newest = NewestWrite::new();
        assert_eq!(newest.get(), None);
        newest.record(on_dec_8(25));
        newest.record(on_dec_8(21));
        assert_eq!(newest.get(), Some(on_dec_8(25)));
        newest.record(on_dec_8(26));
        assert_eq!(newest.get(), Some(on_dec_8(26)));
    }

    #[test]
    fn log_tail_notes_a_missing_or_unreadable_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(log_tail(&[]), "(no log file yet)\n");
        let missing = dir.path().join("missing.log");
        let note = log_tail(std::slice::from_ref(&missing));
        assert!(
            note.starts_with(&format!("(could not read {}: ", missing.display())),
            "{note:?}"
        );
        let log = dir.path().join("zebrad.log");
        fs::write(&log, "a\nb\n").expect("write");
        assert_eq!(log_tail(std::slice::from_ref(&log)), "a\nb\n");
        // An older file that cannot be read is noted where its lines would be.
        let err = fs::File::open(&missing).expect_err("the file is missing");
        assert_eq!(
            log_tail(&[log.clone(), missing.clone()]),
            format!("(could not read {}: {err})\na\nb\n", missing.display())
        );
    }

    #[test]
    fn the_tail_reads_older_files_only_while_lines_are_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (newest, older, oldest) = (
            dir.path().join("zebrad.log"),
            dir.path().join("zebrad.log.1"),
            dir.path().join("zebrad.log.2"),
        );
        fs::write(&newest, "c\n").expect("write");
        fs::write(&older, "a\nb\n").expect("write");
        fs::write(&oldest, "never\n").expect("write");
        let files = [newest, older, oldest];
        assert_eq!(tail_files(&files, 3).expect("tail"), "a\nb\nc\n");
        assert_eq!(tail_files(&files, 1).expect("tail"), "c\n");
        assert_eq!(tail_files(&files, 4).expect("tail"), "never\na\nb\nc\n");
    }

    #[test]
    fn urls_lose_their_credentials() {
        assert_eq!(
            redact_url("http://admin:secret@127.0.0.1:3000/d/x?kiosk"),
            "http://[redacted]@127.0.0.1:3000/d/x?kiosk"
        );
        assert_eq!(
            redact_url("http://127.0.0.1:3000/d/x?a=b@c"),
            "http://127.0.0.1:3000/d/x?a=b@c"
        );
        assert_eq!(redact_url("localhost:3000"), "localhost:3000");
    }

    #[test]
    fn config_files_lose_credential_values_wherever_they_are() {
        let text = "network.zakura_node_secret_key = 'a1' # pinned\n\
                    \"RPC_Password\" = \"b2\"\n\
                    admin = { listen_addr = \"127.0.0.1:8232\", rpc_password = \"c3\" }\n\
                    [rpc]\n\
                    rpc_password_file = \"/run/pw\"\n\
                    cookie_dir = \"/data\"\n\
                    [[peers]]\n\
                    token = \"\"\"\nd4\n\"\"\"\n\
                    [state.keys]\n\
                    private_key = [\n  \"e5\",\n]\n";
        // It parses, so the values over several lines are replaced whole.
        text.parse::<DocumentMut>().expect("valid TOML");
        let redacted = redact_config(text);
        for secret in ["a1", "b2", "c3", "d4", "e5", "pinned"] {
            assert!(!redacted.contains(secret), "{secret:?} in:\n{redacted}");
        }
        for needle in [
            "network.zakura_node_secret_key = \"[redacted]\"\n",
            "\"RPC_Password\" = \"[redacted]\"\n",
            "admin = { listen_addr = \"127.0.0.1:8232\", rpc_password = \"[redacted]\"",
            "rpc_password_file = \"/run/pw\"\n",
            "cookie_dir = \"/data\"\n",
            "[[peers]]\ntoken = \"[redacted]\"\n",
            "private_key = \"[redacted]\"\n",
        ] {
            assert!(
                redacted.contains(needle),
                "missing {needle:?} in:\n{redacted}"
            );
        }

        // A file with no credential comes back as it was, line endings included.
        let plain = "[network]\r\nnetwork = \"Mainnet\" # main\r\n";
        assert_eq!(redact_config(plain), plain);
        assert_eq!(redact_lines("a = 1\nb\n"), "a = 1\nb\n");
        assert_eq!(
            redact_lines("x secret=s3 y\r\nno newline token = t"),
            "x secret= \"[redacted]\"\r\nno newline token = \"[redacted]\""
        );
    }

    fn stats() -> NodeStats {
        NodeStats {
            best: None,
            height: 2_500_000,
            estimated_height: 3_000_000,
            verification_progress: 0.8333,
            peers: 8,
            mempool_transactions: 42,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            warning: None,
            ready: None,
            eos: Some(EosInfo {
                block_height: 3_706_000,
                estimated_time: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            }),
            updated_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000),
        }
    }

    /// A sample of a tree of three processes, two of them listed.
    fn sample() -> NodeResources {
        let member = |pid, parent, name: &str| ProcessUsage {
            pid,
            parent,
            name: name.into(),
            started_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_799_996_400),
            cpu_secs: 12.5,
            memory_bytes: Some(1 << 30),
            read_bytes: Some(1000),
            written_bytes: None,
            threads: Some(68),
        };
        NodeResources {
            run: 2,
            at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            spawned_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_799_996_400),
            run_secs: 3600.0,
            platform: Platform::Linux,
            cpu_secs: 7200.0,
            cpu_cores: Some(2.0),
            memory_bytes: 3 << 30,
            peak_memory_bytes: 4 << 30,
            committed_bytes: None,
            read_bytes: Some(5000),
            written_bytes: Some(6000),
            processes: 3,
            threads: Some(70),
            descriptors: Some(412),
            fd_limit: None,
            members: vec![member(4242, None, "zebrad"), member(4300, Some(4242), "sh")],
        }
    }

    #[test]
    fn bundle_has_every_section_and_no_cookie() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let first = NodeSpec {
            stop_grace_secs: 90,
            ..NodeSpec::first(Network::Mainnet)
        };
        let second = NodeSpec {
            id: NodeId::new("zebrad-testnet").unwrap(),
            layout: NodeLayout::Folder,
            program: NodeProgram::BundledBeta,
            ..NodeSpec::first(Network::Testnet)
        };
        let (main, test) = (first.paths(&paths), second.paths(&paths));
        test.ensure_dirs().expect("node dirs");
        fs::write(main.zebrad_config(), "[network]\nnetwork = \"Mainnet\"\n").expect("config");
        fs::write(test.zebrad_config(), "[network]\nnetwork = \"Testnet\"\n").expect("config");
        fs::write(main.rpc_cookie_file(), "__cookie__:supersecretcookie").expect("cookie");
        // The newest dated launcher log is the one included, not the plain file.
        fs::write(paths.launcher_log(), "plain launcher line\n").expect("launcher log");
        fs::write(
            paths.log_dir().join("launcher.2026-10-23.log"),
            "dated launcher line\n",
        )
        .expect("dated launcher log");
        fs::write(main.zebrad_log(), "zebrad line").expect("zebrad log");
        fs::write(test.zebrad_log(), "testnet line").expect("zebrad log");
        updates::save_record(
            &updates::record_path(&paths),
            &updates::UpdaterRecord {
                last_successful_check: Some(
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
                ),
            },
        )
        .expect("record");
        updates::write_marker(
            &updates::marker_path(&paths),
            &updates::PendingUpdate {
                from_version: "0.1.0".into(),
                to_version: "0.2.0".into(),
                zebrad_was_running: true,
                running_nodes: Vec::new(),
                written_at: SystemTime::UNIX_EPOCH,
            },
        )
        .expect("marker");
        let sidecar = dir.path().join("zeal-zebrad");
        let beta_sidecar = dir.path().join("zeal-zebrad-beta");
        fs::write(&sidecar, b"zebrad").expect("sidecar");
        fs::write(&beta_sidecar, b"zebrad beta").expect("beta sidecar");

        let settings = Settings {
            grafana_url: Some("http://user:pw@127.0.0.1:3000/d/zebra".into()),
            alerts: AlertSettings {
                webhook_url: Some("https://hooks.example/T0/hooksecret".into()),
                heartbeat_url: Some("https://beat.example/hooksecret".into()),
                ..AlertSettings::default()
            },
            ..Settings::default()
        };
        let status = Status {
            stale: Some(StaleProcessInfo {
                pid: 4242,
                binary: "/old/zebrad".into(),
            }),
            ..Status::default()
        };
        let (info_a, info_b) = (first.info(&paths), second.info(&paths));
        let stats = stats();
        let resources = sample();
        let idle = Status::default();
        let text = bundle(
            &paths,
            &settings,
            &[
                NodeReport {
                    info: &info_a,
                    paths: &main,
                    sidecar: Some(sidecar.clone()),
                    status: &status,
                    stats: Some(&stats),
                    rpc_error: None,
                    resources: Some(&resources),
                    stop_grace: Duration::from_secs(60),
                },
                NodeReport {
                    info: &info_b,
                    paths: &test,
                    sidecar: Some(beta_sidecar.clone()),
                    status: &idle,
                    stats: None,
                    rpc_error: None,
                    resources: None,
                    stop_grace: Duration::from_secs(60),
                },
            ],
            Some(&sidecar),
            None,
        );
        for needle in [
            &format!(
                "Zeal {LAUNCHER_VERSION} (stable zebrad {})",
                bundled_zebrad_version()
            ),
            std::env::consts::OS,
            &format!("zebrad binary: {}", sidecar.display()),
            &format!("Resolved zebrad binary: {}", sidecar.display()),
            &format!("Resolved zebrad binary: {}", beta_sidecar.display()),
            "Nodes: 2",
            "== Zebra · Mainnet (zebrad-mainnet) ==",
            "Stop grace: 60 s in effect, 90 s in the node's settings",
            "\"phase\": \"stopped\"",
            "pid 4242 (/old/zebrad)",
            "\"height\": 2500000",
            "http://[redacted]@127.0.0.1:3000/d/zebra",
            "\"last_successful_check\": {",
            "\"to_version\": \"0.2.0\"",
            "network = \"Mainnet\"",
            "dated launcher line",
            "zebrad line",
            "== Zebra · Testnet (zebrad-testnet): zebrad.toml ==",
            "network = \"Testnet\"",
            "testnet line",
            "== Zebra · Testnet (zebrad-testnet): node stats ==\n(none: zebrad is not running",
            "== Zebra · Mainnet (zebrad-mainnet): resources ==\nProcess tree (Linux): run 2,",
            "  pid 4300 (parent 4242) sh: started",
            "== Zebra · Testnet (zebrad-testnet): resources ==\n(none: zebrad is not running",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        for channel in ZebradChannel::ALL {
            let bundled = format!("Bundled zebrad {}: {}", channel.as_str(), channel.version());
            assert!(text.contains(&bundled), "missing {bundled:?} in:\n{text}");
        }
        for program in [NodeProgram::Bundled, NodeProgram::BundledBeta] {
            let expected = format!("Program: {}", program.label(NodeKind::Zebrad));
            assert!(text.contains(&expected), "missing {expected:?} in:\n{text}");
        }
        assert!(!text.contains("plain launcher line"), "{text}");
        assert!(!text.contains("supersecretcookie"));
        assert!(!text.contains("user:pw"));
        // The webhook's and the heartbeat's URLs, secrets, show only as their hashes.
        assert!(!text.contains("hooksecret"), "{text}");
        let hashed = url_hash("https://hooks.example/T0/hooksecret");
        assert!(
            text.contains(&format!("\"webhook_url\": \"sha256:{hashed}\"")),
            "{text}"
        );
        assert!(!text.contains(".cookie"), "{text}");
    }

    #[test]
    fn bundle_redacts_secrets_in_config_files_and_logs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let zakura = NodeSpec {
            id: NodeId::new("zakura-mainnet").unwrap(),
            kind: NodeKind::Zakura,
            layout: NodeLayout::Folder,
            ..NodeSpec::first(Network::Mainnet)
        };
        let zebrad = NodeSpec {
            id: NodeId::new("zebrad-testnet").unwrap(),
            layout: NodeLayout::Folder,
            ..NodeSpec::first(Network::Testnet)
        };
        let (zakura_files, zebrad_files) = (zakura.paths(&paths), zebrad.paths(&paths));
        zakura_files.ensure_dirs().expect("node dirs");
        zebrad_files.ensure_dirs().expect("node dirs");
        let key = "01".repeat(32);
        let old_key = "02".repeat(32);
        let quoted_key = "03".repeat(32);
        fs::write(
            zakura_files.zebrad_config(),
            format!(
                "# zakura_node_secret_key = \"{old_key}\"\n\
                 [network]\n\
                 zakura_node_secret_key = \"{key}\"\n\
                 \n\
                 [rpc]\n\
                 listen_addr = \"127.0.0.1:8232\"\n\
                 rpc_password = \"hunter2\"\n"
            ),
        )
        .expect("config");
        // A node's own error about a file that does not parse quotes the line.
        fs::write(
            zakura_files.zebrad_log(),
            format!(
                "Error: TOML parse error at line 3, column 26\n  |\n\
                 3 | zakura_node_secret_key = {quoted_key}\n  |                          ^\n"
            ),
        )
        .expect("zakura log");
        // A hand-edited file that does not parse, and Zeal's log line about it.
        fs::write(
            zebrad_files.zebrad_config(),
            "[rpc]\nrpc_password = hunter3\nlisten_addr = \"127.0.0.1:18232\"\n",
        )
        .expect("config");
        fs::write(
            paths.launcher_log(),
            "ERROR could not update the managed keys in zebrad.toml \
             err=zebrad.toml is not valid TOML: TOML parse error at line 2, column 16\n  |\n\
             2 | rpc_password = hunter3\n  |                ^\n",
        )
        .expect("launcher log");

        let (zakura_info, zebrad_info) = (zakura.info(&paths), zebrad.info(&paths));
        let status = Status::default();
        let report = |info, paths| NodeReport {
            info,
            paths,
            sidecar: None,
            status: &status,
            stats: None,
            rpc_error: None,
            resources: None,
            stop_grace: Duration::from_secs(60),
        };
        let text = bundle(
            &paths,
            &Settings::default(),
            &[
                report(&zakura_info, &zakura_files),
                report(&zebrad_info, &zebrad_files),
            ],
            None,
            None,
        );
        for secret in [key.as_str(), &old_key, &quoted_key, "hunter2", "hunter3"] {
            assert!(!text.contains(secret), "{secret:?} in:\n{text}");
        }
        for needle in [
            "# zakura_node_secret_key = \"[redacted]\"\n",
            "\nzakura_node_secret_key = \"[redacted]\"\n",
            "\nrpc_password = \"[redacted]\"\n",
            "3 | zakura_node_secret_key = \"[redacted]\"\n",
            "2 | rpc_password = \"[redacted]\"\n",
            "listen_addr = \"127.0.0.1:8232\"",
            "listen_addr = \"127.0.0.1:18232\"",
            "err=zebrad.toml is not valid TOML: TOML parse error at line 2, column 16",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
    }

    #[test]
    fn the_process_tree_lists_each_process_and_the_computer_has_a_section() {
        let mut text = String::new();
        push_tree(&mut text, Some(&sample()));
        assert_eq!(
            text,
            "Process tree (Linux): run 2, read 2027-01-15T08:00:00.000000Z, 3600.0 s after the spawn\n\
             CPU: 7200.00 s in total, 2.00 cores over the last interval\n\
             Memory: 3221225472 bytes (3.00 GiB), peak 4294967296 bytes (4.00 GiB)\n\
             Disk: 5000 bytes read, 6000 bytes written\n\
             Processes: 3, threads 70, open files 412\n  \
             pid 4242 zebrad: started 2027-01-15T07:00:00.000000Z, CPU 12.50 s, memory 1073741824 bytes, read 1000 bytes, written unknown, threads 68\n  \
             pid 4300 (parent 4242) sh: started 2027-01-15T07:00:00.000000Z, CPU 12.50 s, memory 1073741824 bytes, read 1000 bytes, written unknown, threads 68\n  \
             and 1 more\n"
        );
        let mut empty = String::new();
        push_tree(&mut empty, None);
        assert!(empty.starts_with("(none: "), "{empty}");

        let machine = MachineResources {
            at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            logical_cpus: 8,
            cpu_busy_cores: Some(2.5),
            memory_total_bytes: 16 << 30,
            memory_available_bytes: Some(4 << 30),
            swap_total_bytes: Some(2 << 30),
            swap_used_bytes: Some(0),
            commit_bytes: None,
            commit_limit_bytes: None,
            pressure: None,
            volumes: Vec::new(),
        };
        assert_eq!(
            machine_section(Some(&machine)),
            "\n== Computer ==\n\
             8 logical CPUs, 2.50 busy over the last interval; memory 16.00 GiB, 4.00 GiB available; swap 0.00 GiB of 2.00 GiB\n"
        );
        assert_eq!(
            machine_section(None),
            "\n== Computer ==\n(none: this platform is not measured yet)\n"
        );
        let with_volume = MachineResources {
            volumes: vec![launcher_types::VolumeUsage {
                label: "/mnt/zcash".into(),
                total_bytes: 4_000_800_000_000,
                free_bytes: 1_834_500_000_000,
                nodes: vec![
                    NodeId::new("zebrad-mainnet").unwrap(),
                    NodeId::new("zebrad-testnet").unwrap(),
                ],
                measured_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            }],
            ..machine
        };
        assert!(
            machine_section(Some(&with_volume)).ends_with(
                "\nvolume /mnt/zcash: 1834500000000 bytes free of 4000800000000 bytes, read 2027-01-15T08:00:00.000000Z; data folders of zebrad-mainnet, zebrad-testnet\n"
            ),
            "{}",
            machine_section(Some(&with_volume))
        );
    }

    /// Zeal's failing calls to a node are named apart from zebrad's own warning, which stays
    /// in the stats; a node whose calls answer says so.
    #[test]
    fn the_report_names_the_rpc_problem() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let spec = NodeSpec::first(Network::Mainnet);
        let (info, node) = (spec.info(&paths), spec.paths(&paths));
        let status = Status::default();
        let stats = NodeStats {
            warning: Some("some old warning".into()),
            ..stats()
        };
        let problem = RpcProblem {
            message: "could not read the RPC cookie /data/.cookie: permission denied".into(),
            since: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            failures: 3,
            kind: RpcProblemKind::Cookie,
        };
        let text = |rpc_error| {
            let report = NodeReport {
                info: &info,
                paths: &node,
                sidecar: None,
                status: &status,
                stats: Some(&stats),
                rpc_error,
                resources: None,
                stop_grace: Duration::from_secs(60),
            };
            bundle(&paths, &Settings::default(), &[report], None, None)
        };
        let title = "Zebra · Mainnet (zebrad-mainnet): RPC problem";

        let failing = text(Some(&problem));
        let section = section_lines(&failing, title).join("\n");
        for needle in [
            "\"kind\": \"cookie\"",
            "\"failures\": 3",
            "could not read the RPC cookie /data/.cookie: permission denied",
        ] {
            assert!(
                section.contains(needle),
                "missing {needle:?} in:\n{section}"
            );
        }
        assert!(!section.contains("some old warning"), "{section}");
        let stats_section = section_lines(&failing, "Zebra · Mainnet (zebrad-mainnet): node stats");
        assert!(stats_section.contains(&"  \"warning\": \"some old warning\","));

        assert_eq!(
            section_lines(&text(None), title),
            ["(none: Zeal's calls to zebrad answer, or it is not running)"]
        );
    }

    /// The lines of the bundle section titled `title`.
    fn section_lines<'a>(text: &'a str, title: &str) -> Vec<&'a str> {
        let start = text
            .find(&format!("== {title} ==\n"))
            .unwrap_or_else(|| panic!("no section {title:?} in:\n{text}"))
            + title.len()
            + 7;
        let body = &text[start..];
        // Sections are separated by an empty line.
        let end = body.find("\n== ").unwrap_or(body.len());
        body[..end].lines().collect()
    }

    /// Just after a rotation, or just after midnight UTC for the launcher's
    /// daily log, the newest file has only a few lines: the older file fills
    /// the tail up to its promised length.
    #[test]
    fn the_tails_continue_into_the_previous_log_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let spec = NodeSpec::first(Network::Mainnet);
        let (info, node) = (spec.info(&paths), spec.paths(&paths));
        node.ensure_dirs().expect("node dirs");
        let numbered = |name: &str, count: usize| -> String {
            (0..count).map(|i| format!("{name} {i}\n")).collect()
        };
        let mut rotated = node.zebrad_log().into_os_string();
        rotated.push(".1");
        fs::write(&rotated, numbered("old", 300)).expect("rotated zebrad log");
        fs::write(node.zebrad_log(), numbered("new", 5)).expect("zebrad log");
        fs::write(
            paths.log_dir().join("launcher.2026-12-07.log"),
            numbered("yesterday", 300),
        )
        .expect("older launcher log");
        fs::write(
            paths.log_dir().join("launcher.2026-12-08.log"),
            numbered("today", 3),
        )
        .expect("newer launcher log");
        // Left by an earlier run whose clock was ahead; this one writes to the 8th.
        fs::write(
            paths.log_dir().join("launcher.2026-12-09.log"),
            numbered("stale", 3),
        )
        .expect("stale launcher log");
        let status = Status::default();
        let text = bundle(
            &paths,
            &Settings::default(),
            &[NodeReport {
                info: &info,
                paths: &node,
                sidecar: None,
                status: &status,
                stats: None,
                rpc_error: None,
                resources: None,
                stop_grace: Duration::from_secs(60),
            }],
            None,
            Some(on_dec_8(12)),
        );

        let zebrad = section_lines(
            &text,
            &format!(
                "{} ({}): zebrad log, last {TAIL_LINES} lines",
                info.name, info.id
            ),
        );
        assert_eq!(zebrad.len(), TAIL_LINES, "{zebrad:?}");
        assert_eq!(zebrad.first(), Some(&"old 105"));
        assert_eq!(zebrad.last(), Some(&"new 4"));

        let launcher = section_lines(&text, &format!("launcher log, last {TAIL_LINES} lines"));
        assert_eq!(launcher.len(), TAIL_LINES, "{launcher:?}");
        assert_eq!(launcher.first(), Some(&"yesterday 103"));
        assert_eq!(launcher[196], "yesterday 299");
        assert_eq!(launcher.last(), Some(&"today 2"));
    }

    #[test]
    fn bundle_says_what_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let missing_sidecar = dir.path().join("zeal-zebrad");
        let first = NodeSpec::first(Network::Mainnet);
        let info = first.info(&paths);
        let node = first.paths(&paths);
        let status = Status::default();
        let report = |sidecar: Option<PathBuf>| NodeReport {
            info: &info,
            paths: &node,
            sidecar,
            status: &status,
            stats: None,
            rpc_error: None,
            resources: None,
            stop_grace: Duration::from_secs(60),
        };
        let text = bundle(
            &paths,
            &Settings::default(),
            &[report(Some(missing_sidecar.clone()))],
            Some(&missing_sidecar),
            None,
        );
        for needle in [
            &format!("\nzebrad binary: {} (missing)", missing_sidecar.display()),
            &format!(
                "Resolved zebrad binary: {} (missing)",
                missing_sidecar.display()
            ),
            "== Zebra · Mainnet (zebrad-mainnet): stale zebrad from an earlier launcher run ==\n(none)",
            "== Zebra · Mainnet (zebrad-mainnet): node stats ==\n(none: zebrad is not running or has not answered yet)",
            "== Zebra · Mainnet (zebrad-mainnet): resources ==\n(none: zebrad is not running, or this platform is not measured yet)",
            "\"last_successful_check\": null",
            "== Pending update marker ==",
            "(no log file yet)",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        // No launcher log was ever written; the zebrad log has a fixed path.
        assert_eq!(text.matches("(no log file yet)").count(), 1, "{text}");
        assert!(
            text.contains(&format!(
                "(could not read {}: ",
                paths.launcher_node().zebrad_log().display()
            )),
            "{text}"
        );
        assert_eq!(
            text.matches("(none)\n").count(),
            2,
            "stale and marker: {text}"
        );
        assert!(
            text.contains("== Zebra · Mainnet (zebrad-mainnet): zebrad.toml ==\n#"),
            "{text}"
        );
        assert!(text.contains("(could not read it: "), "{text}");

        let text = bundle(&paths, &Settings::default(), &[report(None)], None, None);
        assert!(text.contains("\nzebrad binary: (unknown)"), "{text}");
        assert!(text.contains("Resolved zebrad binary: (unknown)"), "{text}");
    }
}
