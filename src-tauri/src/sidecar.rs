//! Finds the bundled zebrad for a channel.
//!
//! The bundler installs the sidecars next to the launcher executable as
//! `zeal-zebrad`, `zeal-zebrad-beta` and `zeal-zebrad-nightly` (`.exe` on
//! Windows); `cargo tauri dev` copies them there too. Inside an AppImage the
//! executable lives on a FUSE mount that disappears when the launcher exits
//! or is replaced by an update, so the selected sidecar is copied into the
//! data directory first and zebrad runs from the copy.

use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use launcher_core::paths::Paths;
use launcher_types::ZebradChannel;

/// The stable sidecar's file name without the platform suffix, as installed.
pub const SIDECAR_NAME: &str = "zeal-zebrad";

/// The zebrad binary to run for `channel`. Never fails: when something is
/// wrong the supervisor reports the spawn failure to the user. Found, and in
/// an AppImage copied out, once per channel while Zeal runs: the bundled files
/// do not change meanwhile and the app has one data directory, so a start
/// does not compare the sidecar with its copy again. Callers that ask before
/// the first answer is kept each find it, and in an AppImage each copy out and
/// prune older copies: safe, as each copy writes a temporary file of its own
/// and renames it over an identical binary ([`copy_out`]), and the pruning
/// keeps this version's folder.
pub fn resolve(paths: &Paths, channel: ZebradChannel) -> PathBuf {
    let resolved = &RESOLVED[index(channel)];
    if let Some(cached) = resolved.get() {
        return cached.clone();
    }
    let (found, cacheable) = find(paths, channel);
    if cacheable {
        let _ = resolved.set(found.clone());
    }
    found
}

/// What [`resolve`] answered for each channel, once it may be kept.
static RESOLVED: [OnceLock<PathBuf>; ZebradChannel::ALL.len()] =
    [const { OnceLock::new() }; ZebradChannel::ALL.len()];

fn index(channel: ZebradChannel) -> usize {
    ZebradChannel::ALL
        .iter()
        .position(|listed| *listed == channel)
        .expect("ZebradChannel::ALL lists every channel")
}

/// The zebrad binary `channel` runs, for a report: what [`resolve`] answered, or before any
/// start on that channel the bundled file's path. Unlike [`resolve`] it copies nothing out of
/// an AppImage and removes no older copy, so copying the diagnostics writes no file.
pub fn located(channel: ZebradChannel) -> PathBuf {
    if let Some(cached) = RESOLVED[index(channel)].get() {
        return cached.clone();
    }
    bundled_path(&channel).unwrap_or_else(|_| PathBuf::from(sidecar_file_name(&channel)))
}

/// What [`resolve`] answers for `channel`, found now, and whether it should be
/// cached for the rest of the session (a transient AppImage copy-out failure is
/// retried on the next start rather than pinning the FUSE mount forever).
fn find(paths: &Paths, channel: ZebradChannel) -> (PathBuf, bool) {
    let bundled = match bundled_path(&channel) {
        Ok(path) => path,
        Err(err) => {
            tracing::error!(%err, channel = channel.as_str(), "could not locate the launcher executable");
            return (PathBuf::from(sidecar_file_name(&channel)), false);
        }
    };
    if !bundled.is_file() {
        tracing::error!(path = %bundled.display(), channel = channel.as_str(), "the bundled zebrad is missing");
        return (bundled, false);
    }
    if cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_some() {
        let dir = appimage_dir(paths, &channel);
        match copy_out(&bundled, &dir) {
            Ok(copy) => {
                paths.remove_old_sidecar_copies(&dir);
                return (copy, true);
            }
            Err(err) => {
                tracing::error!(
                    %err,
                    channel = channel.as_str(),
                    dir = %dir.display(),
                    "could not copy zebrad out of the AppImage; running it from the mount"
                );
                return (bundled, false);
            }
        }
    }
    (bundled, true)
}

fn sidecar_file_name(channel: &ZebradChannel) -> String {
    format!("{}{}", channel.sidecar_name(), std::env::consts::EXE_SUFFIX)
}

/// The selected channel's `zeal-zebrad*[.exe]` next to the running executable.
fn bundled_path(channel: &ZebradChannel) -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("the launcher executable has no parent directory"))?;
    Ok(dir.join(sidecar_file_name(channel)))
}

fn appimage_dir(paths: &Paths, channel: &ZebradChannel) -> PathBuf {
    paths
        .sidecar_dir()
        .join(channel.as_str())
        .join(env!("CARGO_PKG_VERSION"))
}

/// Copies `source` into `dir` unless an identical copy is already there, and
/// returns the copy's path. Each call writes a temporary file of its own and
/// renames it over the copy, so a crash never leaves a truncated binary
/// behind, and two nodes starting at once never write the same file: the last
/// rename wins, with a complete binary either way.
pub fn copy_out(source: &Path, dir: &Path) -> io::Result<PathBuf> {
    static COPIES: AtomicU64 = AtomicU64::new(0);
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::other("the sidecar path has no file name"))?;
    let target = dir.join(name);
    if target.is_file() && same_contents(source, &target)? {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target)?.permissions().mode();
            if mode & 0o111 != 0o111 {
                fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
            }
        }
        return Ok(target);
    }
    fs::create_dir_all(dir)?;
    let n = COPIES.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}.{}.{n}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let copied = fs::copy(source, &tmp).and_then(|_| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        }
        // Opened for writing, without a truncation, since Windows syncs a file only through a
        // handle that may write it (`FlushFileBuffers` refuses a read-only one with
        // `ERROR_ACCESS_DENIED`). Nothing is written.
        fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
        fs::rename(&tmp, &target)
    });
    if let Err(err) = copied {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    tracing::info!(from = %source.display(), to = %target.display(), "copied the zebrad sidecar");
    Ok(target)
}

/// Compares two files byte for byte.
pub fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    if fs::metadata(a)?.len() != fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    let mut buf_a = vec![0; 64 * 1024];
    let mut buf_b = vec![0; 64 * 1024];
    loop {
        let n = read_full(&mut a, &mut buf_a)?;
        let m = read_full(&mut b, &mut buf_b)?;
        if n != m || buf_a[..n] != buf_b[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

/// Reads until `buf` is full or the file ends.
fn read_full(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_once_and_replaces_a_changed_copy() {
        let root = tempfile::tempdir().expect("tempdir");
        let source = root.path().join(SIDECAR_NAME);
        fs::write(&source, b"zebrad v1").expect("write source");
        let dir = root.path().join("copy");

        let copy = copy_out(&source, &dir).expect("first copy");
        assert_eq!(copy, dir.join(SIDECAR_NAME));
        assert_eq!(fs::read(&copy).expect("read copy"), b"zebrad v1");
        assert!(same_contents(&source, &copy).expect("compare"));

        // Same length, different bytes: replaced.
        fs::write(&source, b"zebrad v2").expect("rewrite source");
        assert!(!same_contents(&source, &copy).expect("compare"));
        copy_out(&source, &dir).expect("second copy");
        assert_eq!(fs::read(&copy).expect("read copy"), b"zebrad v2");
        assert_eq!(
            fs::read_dir(&dir).expect("list").count(),
            1,
            "no temporary file is left"
        );
    }

    /// Two nodes on one channel start at once and both copy the sidecar out:
    /// with one temporary name, one copy failed (its file was renamed away
    /// under it) and its node ran from the mount, or a node ran a binary the
    /// other was still writing.
    #[test]
    fn copies_made_at_once_are_each_complete() {
        let root = tempfile::tempdir().expect("tempdir");
        let source = root.path().join(SIDECAR_NAME);
        // Large enough that the two copies overlap.
        let binary = vec![0x7f_u8; 32 << 20];
        fs::write(&source, &binary).expect("write source");
        let dir = root.path().join("copy");

        let copies = std::thread::scope(|s| {
            let copy = || copy_out(&source, &dir);
            [s.spawn(copy), s.spawn(copy)].map(|copy| copy.join().expect("no panic"))
        });
        for copy in copies {
            let copy = copy.expect("each copy succeeds");
            assert!(
                fs::read(&copy).expect("read copy") == binary,
                "a complete copy"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&copy).expect("metadata").permissions().mode();
                assert_eq!(mode & 0o111, 0o111, "executable");
            }
        }
        assert_eq!(
            fs::read_dir(&dir).expect("list").count(),
            1,
            "no temporary file is left"
        );
    }

    /// Copy diagnostics resolved every channel's sidecar to name it, which in an AppImage
    /// copied each one (about 100 MB) out of the mount and removed the older copies.
    #[test]
    fn a_report_locates_a_sidecar_without_resolving_it() {
        let channel = ZebradChannel::Nightly;
        let bundled = bundled_path(&channel).expect("the test binary has a folder");
        assert_eq!(located(channel), bundled);
        assert!(RESOLVED[index(channel)].get().is_none(), "nothing kept");
    }

    #[test]
    fn file_names_come_from_the_channel() {
        for channel in ZebradChannel::ALL {
            assert_eq!(
                sidecar_file_name(&channel),
                format!("{}{}", channel.sidecar_name(), std::env::consts::EXE_SUFFIX)
            );
        }
        assert_eq!(
            sidecar_file_name(&ZebradChannel::Stable),
            format!("{SIDECAR_NAME}{}", std::env::consts::EXE_SUFFIX)
        );
    }

    #[test]
    fn appimage_cleanup_preserves_other_channels() {
        let root = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(root.path());
        let stable = appimage_dir(&paths, &ZebradChannel::Stable);
        let beta = appimage_dir(&paths, &ZebradChannel::Beta);
        let old_stable = stable.parent().expect("version parent").join("0.0.9");
        fs::create_dir_all(&stable).expect("stable copy");
        fs::create_dir_all(&beta).expect("beta copy");
        fs::create_dir_all(&old_stable).expect("old stable copy");

        paths.remove_old_sidecar_copies(&stable);

        assert!(stable.is_dir());
        assert!(beta.is_dir());
        assert!(!old_stable.exists());
        assert_eq!(
            stable,
            paths
                .sidecar_dir()
                .join("stable")
                .join(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            beta.parent().expect("channel parent"),
            paths.sidecar_dir().join("beta")
        );
    }
}
