//! The implementations Zeal runs, as data: what differs between zebrad and Zakura when a node is
//! started, configured, read and measured (docs/MULTI-NODE.md, The kinds). A node's kind picks
//! its [`Impl`] with [`of`]. Its program and its ports' roles are the kind's own
//! ([`NodeKind::program`], [`NodeKind::default_ports`]). [`check_program`] checks a program
//! the user picks for a kind.

use std::{
    io::Read,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use launcher_types::{LogDialect, NodeKind, metrics::names};
use tokio::io::AsyncReadExt;

#[cfg(target_os = "linux")]
use crate::releases::{ReleaseSource, Verifier};
use crate::{config::ManagedKeys, process};

/// What Zeal needs to know to run one implementation.
#[derive(Debug, PartialEq, Eq)]
pub struct Impl {
    pub kind: NodeKind,
    /// The file it is started with (`-c`), in the node's folder, whose keys Zeal manages.
    pub config_file: &'static str,
    /// The variables removed from its environment, by prefix, ignoring ASCII case: zebrad reads
    /// `ZEBRA_`, Zakura both `ZEBRA_` and `ZAKURA_`, and a key either does not know fails its
    /// configuration.
    pub scrub_env: &'static [&'static str],
    /// The variables set in its environment: no colour in the lines Zeal reads.
    pub set_env: &'static [(&'static str, &'static str)],
    /// How it names itself in its logs.
    pub dialect: LogDialect,
    /// Its metric families as zebrad names them, `(from, to)`: a `from` ending in `_` renames
    /// every family it starts, any other the one family it names. A family renamed onto one the
    /// page has adds its value to it.
    pub metric_renames: &'static [(&'static str, &'static str)],
    /// Whether a node of it can keep only the recent blocks' transactions.
    pub prunable: bool,
    /// Where its releases come from and how they are checked.
    #[cfg(target_os = "linux")]
    pub release: ReleaseSource,
}

/// Removed from every node's environment.
const SCRUB_ENV: &[&str] = &["ZEBRA_", "ZAKURA_", "ZEAL_"];

pub static ZEBRAD: Impl = Impl {
    kind: NodeKind::Zebrad,
    config_file: NodeKind::Zebrad.config_file(),
    scrub_env: SCRUB_ENV,
    set_env: &[
        ("ZEBRA_TRACING__USE_COLOR", "false"),
        ("ZEBRA_TRACING__FORCE_USE_COLOR", "false"),
    ],
    dialect: LogDialect::ZEBRAD,
    metric_renames: &[],
    prunable: false,
    #[cfg(target_os = "linux")]
    release: ReleaseSource {
        repo: "ZcashFoundation/zebra",
        asset: "zebrad-{ver}-{arch}-unknown-linux-gnu.tar.gz",
        member: "zebrad",
        sums: "SHA256SUMS",
        signature: "SHA256SUMS.sigstore.json",
        verifier: Verifier::Sigstore,
        needs_bmi2_adx: false,
    },
};

pub static ZAKURA: Impl = Impl {
    kind: NodeKind::Zakura,
    config_file: NodeKind::Zakura.config_file(),
    scrub_env: SCRUB_ENV,
    set_env: &[
        ("ZAKURA_TRACING__USE_COLOR", "false"),
        ("ZAKURA_TRACING__FORCE_USE_COLOR", "false"),
    ],
    dialect: LogDialect::ZAKURA,
    metric_renames: &[
        ("zakura_state_rocksdb_", "zebra_state_rocksdb_"),
        ("zakura_quic_bytes_received", names::NET_IN_BYTES),
        ("zakura_quic_bytes_received_total", names::NET_IN_BYTES),
        ("zakura_quic_bytes_sent", names::NET_OUT_BYTES),
        ("zakura_quic_bytes_sent_total", names::NET_OUT_BYTES),
    ],
    prunable: true,
    #[cfg(target_os = "linux")]
    release: ReleaseSource {
        repo: "zakura-core/zakura",
        asset: "zakurad-{tag}-linux-{arch}.tar.gz",
        member: "bin/zakurad",
        sums: "SHA256SUMS.txt",
        signature: "SHA256SUMS.txt.minisig",
        verifier: Verifier::Minisign {
            key: crate::releases::verify::ZAKURA_KEY,
        },
        needs_bmi2_adx: true,
    },
};

/// The implementation a node of `kind` runs.
pub fn of(kind: NodeKind) -> &'static Impl {
    match kind {
        NodeKind::Zebrad => &ZEBRAD,
        NodeKind::Zakura => &ZAKURA,
    }
}

impl Impl {
    /// Sets the managed keys only this implementation has on `keys`, for a node whose own
    /// folder is `folder`: Zakura's iroh identity in `<folder>/identity`, so nodes do not share
    /// one; its QUIC listener on every address at the node's `quic` port; and pruned storage
    /// for a pruned node, which keeps Zakura's minimum of 10,000 blocks of transactions.
    pub fn own_keys(&self, keys: &mut ManagedKeys, folder: &Path, quic: Option<u16>, prune: bool) {
        if self.kind == NodeKind::Zakura {
            keys.identity_dir = Some(folder.join("identity"));
            keys.quic_addr = quic.map(|port| SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)));
            keys.pruned = prune && self.prunable;
        }
    }
}

/// How long a picked program may take to answer `--version` ([`check_program`]).
pub const VERSION_LIMIT: Duration = Duration::from_secs(5);

/// The most of a picked program's `--version` output, and of its errors, that is read.
const ANSWER_MAX: u64 = 64 * 1024;

/// The most characters of a picked program's own words that a refusal quotes.
const QUOTED_MAX: usize = 300;

/// What a program for this computer is, as [`what_it_is`] says.
const HOST_BINARY: &str = if cfg!(target_os = "macos") {
    "a macOS binary"
} else if cfg!(windows) {
    "a Windows program"
} else {
    "a Linux binary"
};

/// Checks a file the user picked as the program of a node of `kind`, before a node takes it
/// (docs/MULTI-NODE.md, Picked programs). The file must be at a full path, a regular file Zeal
/// may run, and a program for this computer by its first bytes (ELF, Mach-O or PE). It must
/// answer `--version`, with the environment a node of `kind` gets, within `limit`, and the
/// answer's first word must be the kind's program. The version it gives ("1.9.1"), or why it
/// is refused, as a sentence: "this is zebrad, not zakurad", "this is a Linux binary", or what
/// it wrote to stderr when `--version` failed, as a Zakura x86-64 build does on a CPU without
/// BMI2 or ADX. The file's checks run on a blocking task; its answer is read up to 64 KiB, and
/// it is killed when the limit passes.
pub async fn check_program(
    kind: NodeKind,
    path: PathBuf,
    limit: Duration,
) -> Result<String, String> {
    let checked = async {
        let file = path.clone();
        tokio::task::spawn_blocking(move || check_file(&file))
            .await
            .map_err(|err| err.to_string())??;
        ask_version(of(kind), &path)
            .await
            .map_err(|err| err.to_string())
    };
    tokio::time::timeout(limit, checked)
        .await
        .map_err(|_| format!("it did not answer --version within {limit:?}"))?
}

/// The file checks of [`check_program`]: what it says is wrong with `path`.
fn check_file(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("pick the program by its full path".into());
    }
    let meta = std::fs::metadata(path).map_err(|err| format!("it cannot be read: {err}"))?;
    if meta.is_dir() {
        return Err("this is a folder, not a program".into());
    }
    if !meta.is_file() {
        return Err("this is not a regular file".into());
    }
    #[cfg(unix)]
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 {
        return Err("this file is not executable".into());
    }
    let mut head = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(4).read_to_end(&mut head))
        .map_err(|err| format!("it cannot be read: {err}"))?;
    match what_it_is(&head) {
        HOST_BINARY => Ok(()),
        other => Err(format!("this is {other}")),
    }
}

/// What a file whose first bytes are `head` is, for people.
fn what_it_is(head: &[u8]) -> &'static str {
    match head {
        [0x7f, b'E', b'L', b'F', ..] => "a Linux binary",
        [0xfe, 0xed, 0xfa, 0xce | 0xcf, ..]
        | [0xce | 0xcf, 0xfa, 0xed, 0xfe, ..]
        | [0xca, 0xfe, 0xba, 0xbe, ..] => "a macOS binary",
        [b'M', b'Z', ..] => "a Windows program",
        [b'#', b'!', ..] => "a script, not a binary",
        _ => "not a program",
    }
}

/// Why a program gave no version ([`ask_version`]).
#[derive(Debug, thiserror::Error)]
pub(crate) enum NoVersion {
    /// It could not be run, or `--version` failed: the system's error, what the program wrote
    /// to stderr, or how it exited.
    #[error("{0}")]
    DidNotRun(String),
    /// It answered, as another program or without a version.
    #[error("{0}")]
    Answered(String),
}

/// Runs `path --version` as `imp`'s program and reads its answer ([`check_program`]).
pub(crate) async fn ask_version(imp: &Impl, path: &Path) -> Result<String, NoVersion> {
    let did_not_run =
        |err: std::io::Error| NoVersion::DidNotRun(format!("it could not be run: {err}"));
    let mut child = process::version_command(imp, path)
        .spawn()
        .map_err(did_not_run)?;
    let stdout = child.stdout.take().expect("version_command pipes stdout");
    let stderr = child.stderr.take().expect("version_command pipes stderr");
    let (mut stdout, mut stderr) = (stdout.take(ANSWER_MAX), stderr.take(ANSWER_MAX));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    // A read that fails keeps what it read: the answer is judged on that.
    let (status, _, _) = tokio::join!(
        child.wait(),
        stdout.read_to_end(&mut out),
        stderr.read_to_end(&mut err),
    );
    let status = status.map_err(did_not_run)?;
    if !status.success() {
        let said = String::from_utf8_lossy(&err);
        return Err(NoVersion::DidNotRun(match said.trim() {
            "" => format!("--version failed: {status}"),
            said => quoted(said),
        }));
    }
    let program = imp.kind.program();
    let out = String::from_utf8_lossy(&out);
    let mut words = out.split_whitespace();
    match (words.next(), words.next()) {
        (Some(name), Some(version)) if name == program => Ok(quoted(version)),
        (Some(name), _) if name != program => Err(NoVersion::Answered(format!(
            "this is {}, not {program}",
            quoted(name)
        ))),
        _ => Err(NoVersion::Answered(format!(
            "it gave no version: {:?}",
            quoted(out.trim())
        ))),
    }
}

/// `text` a picked program wrote, cut to [`QUOTED_MAX`] characters.
fn quoted(text: &str) -> String {
    match text.char_indices().nth(QUOTED_MAX) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}
