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

/// The variables removed from every node's environment, by prefix, ignoring ASCII case:
/// zebrad reads `ZEBRA_`, Zakura both `ZEBRA_` and `ZAKURA_`, and a key either does not know
/// fails its configuration.
pub(crate) const SCRUB_ENV: &[&str] = &["ZEBRA_", "ZAKURA_", "ZEAL_"];

pub static ZEBRAD: Impl = Impl {
    kind: NodeKind::Zebrad,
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
    set_env: &[
        ("ZAKURA_TRACING__USE_COLOR", "false"),
        ("ZAKURA_TRACING__FORCE_USE_COLOR", "false"),
    ],
    dialect: LogDialect::ZAKURA,
    metric_renames: &[
        ("zakura_state_rocksdb_", "zebra_state_rocksdb_"),
        // From 1.9.1 its finalized transactions, most of the chain, are in static files
        // outside RocksDB, with their own size.
        (
            "zakura_state_static_files_total_disk_size_bytes",
            names::DISK_BYTES,
        ),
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
    /// one; its QUIC listener on every address at the node's `quic` port; and its storage
    /// mode: pruned for a pruned node, which keeps Zakura's minimum of 10,000 blocks of
    /// transactions, archive otherwise.
    pub fn own_keys(&self, keys: &mut ManagedKeys, folder: &Path, quic: Option<u16>, prune: bool) {
        if self.kind == NodeKind::Zakura {
            keys.identity_dir = Some(folder.join("identity"));
            keys.quic_addr = quic.map(|port| SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)));
            keys.storage_mode = Some(if prune && self.prunable {
                "pruned"
            } else {
                "archive"
            });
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
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0
        || nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_err()
    {
        return Err("this file is not executable".into());
    }
    let mut head = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(8).read_to_end(&mut head))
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
        | [0xca, 0xfe, 0xba, 0xbf, ..]
        | [0xbe | 0xbf, 0xba, 0xfe, 0xca, ..] => "a macOS binary",
        // `0xcafebabe` is shared by 32-bit Mach-O universal binaries (`nfat_arch` 1..=20) and Java
        // `.class` files (major class version >= 45 in bytes 6..8).
        [0xca, 0xfe, 0xba, 0xbe, a, b, c, d, ..]
            if (1..=20).contains(&u32::from_be_bytes([*a, *b, *c, *d])) =>
        {
            "a macOS binary"
        }
        [0xca, 0xfe, 0xba, 0xbe] => "a macOS binary",
        [b'M', b'Z', _, _, ..] => "a Windows program",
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
    /// The system could not run it for the moment: the file was still open for writing
    /// (ETXTBSY), or the system was out of processes or memory (EAGAIN, ENOMEM). Running
    /// it again later may work.
    #[error("{0}")]
    Busy(String),
    /// It answered, as another program or without a version.
    #[error("{0}")]
    Answered(String),
}

/// Runs `path --version` as `imp`'s program and reads its answer ([`check_program`]).
pub(crate) async fn ask_version(imp: &Impl, path: &Path) -> Result<String, NoVersion> {
    let did_not_run = |err: std::io::Error| {
        let why = format!("it could not be run: {err}");
        match err.kind() {
            std::io::ErrorKind::ExecutableFileBusy
            | std::io::ErrorKind::ResourceBusy
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::OutOfMemory => NoVersion::Busy(why),
            _ => NoVersion::DidNotRun(why),
        }
    };
    let mut child = process::spawn_version(imp, path).map_err(did_not_run)?;
    let stdout = child
        .child
        .stdout
        .take()
        .expect("spawn_version pipes stdout");
    let stderr = child
        .child
        .stderr
        .take()
        .expect("spawn_version pipes stderr");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    // Read at most `ANSWER_MAX` into memory and drain any further output to `sink()` so a verbose
    // `--version` neither blocks in `write()` nor dies with `SIGPIPE`.
    let read_out = async move {
        let mut stdout = stdout;
        let _ = (&mut stdout).take(ANSWER_MAX).read_to_end(&mut out).await;
        let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
        out
    };
    let read_err = async move {
        let mut stderr = stderr;
        let _ = (&mut stderr).take(ANSWER_MAX).read_to_end(&mut err).await;
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        err
    };
    let (status, out, err) = tokio::join!(child.child.wait(), read_out, read_err);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_headers_distinguish_fat_macho_java_class_and_short_mz() {
        assert_eq!(what_it_is(b"\x7fELF\x02\x01\x01\x00"), "a Linux binary");
        assert_eq!(
            what_it_is(&[0xcf, 0xfa, 0xed, 0xfe, 0x07, 0, 0, 1]),
            "a macOS binary"
        );
        // 64-bit fat Mach-O (`FAT_MAGIC_64`) and 32-bit fat Mach-O with 2 slices.
        assert_eq!(
            what_it_is(&[0xca, 0xfe, 0xba, 0xbf, 0, 0, 0, 2]),
            "a macOS binary"
        );
        assert_eq!(
            what_it_is(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2]),
            "a macOS binary"
        );
        // Java 17 `.class` file (`0xcafebabe`, minor 0, major 61 = 0x003d).
        assert_eq!(
            what_it_is(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 61]),
            "not a program"
        );
        // 2-byte "MZ" text is not a PE header; 4+ bytes is.
        assert_eq!(what_it_is(b"MZ"), "not a program");
        assert_eq!(what_it_is(b"MZ\x90\x00"), "a Windows program");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ask_version_does_not_deadlock_on_large_output() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let noisy = dir.path().join("noisy.sh");
        // Writes > 256 KiB after printing a version line; would block in pipe write() if Take
        // kept stdout open after ANSWER_MAX (64 KiB).
        std::fs::write(
            &noisy,
            "#!/bin/sh\necho 'zebrad 7.3.0'\nyes 'padding-line-0123456789abcdef' | head -n 12000\n",
        )
        .expect("write");
        std::fs::set_permissions(&noisy, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let version = tokio::time::timeout(
            Duration::from_secs(3),
            ask_version(of(NodeKind::Zebrad), &noisy),
        )
        .await
        .expect("finishes promptly without hitting 5s timeout")
        .expect("version parsed from first 64 KiB");
        assert_eq!(version, "7.3.0");
    }
}
