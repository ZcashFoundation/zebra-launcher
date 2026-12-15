//! Small filesystem helpers shared by the config and settings modules.

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Suffix of the temporary files [`write_atomic`] creates next to its target.
pub(crate) const TEMP_SUFFIX: &str = ".tmp";

/// Replaces `path` with `contents` so readers see either the old or the new
/// file, never a partial one: the bytes go to a temporary file in the same
/// directory, are flushed to disk, and the temporary file is renamed over the
/// target. The temporary file is removed if anything fails.
///
/// A `path` that is a symbolic link (a `zebrad.toml` kept in a dotfiles folder) is written
/// through: the file the link leads to is replaced and the link stays, as a rename over the
/// link would replace the link itself.
///
/// On Unix the new file keeps the mode of the one it replaces, as editors do, so a
/// `zakura.toml` the user made owner-only (`chmod 600`) for the identity key it holds stays
/// so. A new file gets the default mode (0666 less the umask).
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let path = &follow_links(path)?;
    let permissions = match fs::metadata(path) {
        Ok(meta) => Some(meta.permissions()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    replace(path, contents, permissions)
}

/// The mode of a file that holds a secret on Unix: owner-only.
#[cfg(unix)]
const PRIVATE_MODE: u32 = 0o600;

/// [`write_atomic`] for a file that holds a secret, `launcher.json` and its copies with the
/// webhook and heartbeat URLs. On Unix a new file is owner-only (0600) whatever the umask, and
/// so is the temporary file from its creation; a file that gives its group or others any access
/// (0644, as Zeal created `launcher.json` before) becomes 0600, logged once with its path and
/// mode; a mode that gives them nothing, such as the user's read-only 0400, is kept. On a file
/// system that does not keep modes the file stays as it was, said once per process
/// ([`said_private`]). Outside Unix it is [`write_atomic`]: the file takes its folder's access
/// rules (the user's profile).
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let path = &follow_links(path)?;
    let (permissions, loose) = private_permissions(path)?;
    replace(path, contents, permissions)?;
    if let Some(mode) = loose {
        said_private(path, mode);
    }
    Ok(())
}

/// Makes the file at `path` owner-only (0600) on Unix when it gives its group or others any
/// access, logged as [`write_private`] logs it: for a copy of a secret Zeal makes some other
/// way, as by a rename. Outside Unix it does nothing.
pub(crate) fn make_private(path: &Path) -> io::Result<()> {
    let (permissions, loose) = private_permissions(path)?;
    if let (Some(permissions), Some(mode)) = (permissions, loose) {
        fs::set_permissions(path, permissions)?;
        said_private(path, mode);
    }
    Ok(())
}

/// The permissions [`write_private`] gives the file at `path`, with the file's mode when that
/// gave its group or others access.
#[cfg(unix)]
fn private_permissions(path: &Path) -> io::Result<(Option<fs::Permissions>, Option<u32>)> {
    use std::os::unix::fs::PermissionsExt;
    let mode = match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o7777,
        Err(err) if err.kind() == io::ErrorKind::NotFound => PRIVATE_MODE,
        Err(err) => return Err(err),
    };
    let loose = (mode & 0o077 != 0).then_some(mode);
    let mode = if loose.is_some() { PRIVATE_MODE } else { mode };
    Ok((Some(fs::Permissions::from_mode(mode)), loose))
}

/// Outside Unix a file's access is its folder's (Windows ACLs), which [`write_private`] keeps.
#[cfg(not(unix))]
fn private_permissions(_path: &Path) -> io::Result<(Option<fs::Permissions>, Option<u32>)> {
    Ok((None, None))
}

/// Logs what came of making the file at `path`, of mode `was`, owner-only, with its path and
/// modes, never what it holds: that it is owner-only now, or, once per process, that its file
/// system kept the old mode. FAT, exFAT, NTFS through ntfs-3g and SMB mounts without Unix
/// extensions accept the change without an error and keep reporting the old mode, so every
/// save finds the file loose again.
#[cfg(unix)]
fn said_private(path: &Path, was: u32) {
    use std::os::unix::fs::PermissionsExt;
    static SAID_MODES_NOT_KEPT: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let now = match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o7777,
        // The file is written; its mode is unknown, so neither claim is made.
        Err(_) => return,
    };
    match what_to_say(now, &SAID_MODES_NOT_KEPT) {
        Some(Said::OwnerOnly) => tracing::warn!(
            path = %path.display(),
            was = format!("{was:o}"),
            "this file, which may hold a secret (a webhook or heartbeat URL), gave other users \
             of this computer access; it is now owner-only (600)"
        ),
        Some(Said::ModesNotKept) => tracing::warn!(
            path = %path.display(),
            mode = format!("{now:o}"),
            "this file, which may hold a secret (a webhook or heartbeat URL), gives other users \
             of this computer access, and its file system does not keep file modes (as FAT, \
             exFAT and some NTFS and SMB mounts do not), so it cannot be made owner-only"
        ),
        None => {}
    }
}

/// Outside Unix [`private_permissions`] never finds a file other users can read.
#[cfg(not(unix))]
fn said_private(_path: &Path, _was: u32) {}

/// What [`said_private`] logs.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Said {
    /// The file is owner-only now.
    OwnerOnly,
    /// The file system kept the old mode.
    ModesNotKept,
}

/// What to log about a file Zeal made owner-only that has mode `now` after it: that it is, when
/// its group and others have no access left, or else that its file system does not keep modes,
/// unless `said` shows that was logged already (and sets it).
#[cfg(unix)]
fn what_to_say(now: u32, said: &std::sync::atomic::AtomicBool) -> Option<Said> {
    if now & 0o077 == 0 {
        Some(Said::OwnerOnly)
    } else if said.swap(true, Ordering::Relaxed) {
        None
    } else {
        Some(Said::ModesNotKept)
    }
}

/// [`write_atomic`] for `contents` read from the file at `source`: on Unix the copy gets
/// `source`'s mode, whatever an earlier copy at `path` had, so the backup of an owner-only
/// file is owner-only too.
pub(crate) fn write_copy_atomic(path: &Path, contents: &[u8], source: &Path) -> io::Result<()> {
    let permissions = fs::metadata(source)?.permissions();
    replace(&follow_links(path)?, contents, Some(permissions))
}

/// Copies `from` over `to` atomically, see [`write_copy_atomic`].
pub(crate) fn copy_atomic(from: &Path, to: &Path) -> io::Result<()> {
    let contents = fs::read(from)?;
    write_copy_atomic(to, &contents, from)
}

/// The body of [`write_atomic`], for `path` with its links already followed.
fn replace(path: &Path, contents: &[u8], permissions: Option<fs::Permissions>) -> io::Result<()> {
    let tmp = temp_path(path)?;
    let result = (|| {
        let mut file = create_temp(&tmp, permissions)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Creates the temporary file `tmp` with `permissions`, or the default mode when there are
/// none. It is owner-only until they are set, so no other user can open it before the
/// contents are written.
#[cfg(unix)]
fn create_temp(tmp: &Path, permissions: Option<fs::Permissions>) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let Some(permissions) = permissions else {
        return fs::File::create(tmp);
    };
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(tmp)?;
    file.set_permissions(permissions)?;
    Ok(file)
}

/// Creates the temporary file `tmp`. Outside Unix a new file takes its folder's access rules
/// (Windows ACLs), and copying the read-only flag would keep a failed write from removing it.
#[cfg(not(unix))]
fn create_temp(tmp: &Path, _permissions: Option<fs::Permissions>) -> io::Result<fs::File> {
    fs::File::create(tmp)
}

/// Removes `path`; a missing file is not an error.
pub(crate) fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The file the chain of symbolic links at `path` ends at (it may not exist yet), or `path`
/// when it is not a link. A relative link leads from the folder it is in. Fails after 40
/// links, as Linux does, so links that lead back to themselves do not loop.
fn follow_links(path: &Path) -> io::Result<PathBuf> {
    let mut resolved = path.to_path_buf();
    for _ in 0..40 {
        if !fs::symlink_metadata(&resolved).is_ok_and(|meta| meta.is_symlink()) {
            return Ok(resolved);
        }
        let target = fs::read_link(&resolved)?;
        resolved = match resolved.parent() {
            Some(dir) => dir.join(target),
            None => target,
        };
    }
    Err(io::Error::other(format!(
        "{}: too many levels of symbolic links",
        path.display()
    )))
}

/// A temporary path next to `path` that no other writer in this process uses.
fn temp_path(path: &Path) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other(format!("{} has no file name", path.display())))?;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}.{n}{TEMP_SUFFIX}", std::process::id()));
    Ok(path.with_file_name(tmp_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file.txt");
        write_atomic(&path, b"one").expect("first write");
        // A second name for the file as it is now: rewriting the file in place would change
        // what it holds too, while a rename leaves it alone.
        let before = dir.path().join("before.txt");
        fs::hard_link(&path, &before).expect("a hard link");
        write_atomic(&path, b"two").expect("second write");
        assert_eq!(fs::read(&path).expect("read"), b"two");
        assert_eq!(fs::read(&before).expect("read"), b"one");
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .expect("list")
            .map(|e| e.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["before.txt", "file.txt"]);
    }

    #[test]
    fn failed_write_removes_the_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Renaming a file over a non-empty directory fails on every platform.
        let target = dir.path().join("occupied");
        fs::create_dir(&target).expect("mkdir");
        fs::write(target.join("inner"), b"x").expect("write inner");
        assert!(write_atomic(&target, b"data").is_err());
        let names: Vec<_> = fs::read_dir(dir.path())
            .expect("list")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("occupied")]);
    }

    /// A file kept elsewhere and linked into place, through a relative link (as GNU stow
    /// makes) and then an absolute one: the write replaces the file the links lead to, and
    /// the links stay.
    #[cfg(unix)]
    #[test]
    fn write_atomic_writes_through_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (dotfiles, node) = (dir.path().join("dotfiles"), dir.path().join("node"));
        fs::create_dir(&dotfiles).expect("mkdir");
        fs::create_dir(&node).expect("mkdir");
        let target = dotfiles.join("zebrad.toml");
        fs::write(&target, b"old").expect("write the target");
        let middle = dotfiles.join("linked.toml");
        std::os::unix::fs::symlink(&target, &middle).expect("symlink");
        let link = node.join("zebrad.toml");
        std::os::unix::fs::symlink("../dotfiles/linked.toml", &link).expect("symlink");

        write_atomic(&link, b"new").expect("write");
        let is_link = |path: &Path| fs::symlink_metadata(path).expect("lstat").is_symlink();
        assert!(is_link(&link) && is_link(&middle));
        assert_eq!(fs::read(&target).expect("read"), b"new");
        let names = |dir: &Path| {
            let mut names: Vec<_> = fs::read_dir(dir)
                .expect("list")
                .map(|e| e.expect("entry").file_name())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&node), ["zebrad.toml"]);
        assert_eq!(names(&dotfiles), ["linked.toml", "zebrad.toml"]);
    }

    /// The mode bits of the file at `path`.
    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).expect("stat").permissions().mode() & 0o7777
    }

    /// A file the user made owner-only stays so when it is rewritten, whatever the umask.
    #[cfg(unix)]
    #[test]
    fn write_atomic_keeps_the_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("zakura.toml");
        write_atomic(&path, b"one").expect("first write");
        for kept in [0o600, 0o640] {
            fs::set_permissions(&path, fs::Permissions::from_mode(kept)).expect("chmod");
            write_atomic(&path, b"two").expect("rewrite");
            assert_eq!(mode(&path), kept, "{kept:o}");
        }
    }

    /// A copy gets the mode of the file it copies, over a copy left by an earlier write too.
    #[cfg(unix)]
    #[test]
    fn copy_atomic_gives_the_copy_the_sources_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let (from, to) = (dir.path().join("zakura.toml"), dir.path().join("copy"));
        fs::write(&from, b"secret").expect("write");
        fs::set_permissions(&from, fs::Permissions::from_mode(0o600)).expect("chmod");
        copy_atomic(&from, &to).expect("a new copy");
        assert_eq!(mode(&to), 0o600);
        fs::set_permissions(&to, fs::Permissions::from_mode(0o644)).expect("chmod");
        copy_atomic(&from, &to).expect("a copy over an older one");
        assert_eq!(mode(&to), 0o600);
        assert_eq!(fs::read(&to).expect("read"), b"secret");
    }

    /// A file that holds a secret is created owner-only, whatever the umask; one that gives its
    /// group or others any access becomes so; a stricter mode is kept. The same holds for a
    /// file made some other way, through [`make_private`].
    #[cfg(unix)]
    #[test]
    fn write_private_makes_the_file_owner_only_and_keeps_a_stricter_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("launcher.json");
        write_private(&path, b"one").expect("a new file");
        assert_eq!(mode(&path), 0o600);
        let made = dir.path().join("launcher.json.corrupt");
        fs::write(&made, b"x").expect("write");
        let cases = [
            (0o644, 0o600),
            (0o620, 0o600),
            (0o400, 0o400),
            (0o700, 0o700),
        ];
        for (was, now) in cases {
            fs::set_permissions(&path, fs::Permissions::from_mode(was)).expect("chmod");
            write_private(&path, b"two").expect("rewrite");
            assert_eq!(mode(&path), now, "{was:o}");
            fs::set_permissions(&made, fs::Permissions::from_mode(was)).expect("chmod");
            make_private(&made).expect("make private");
            assert_eq!(mode(&made), now, "{was:o}");
        }
        assert_eq!(fs::read(&path).expect("read"), b"two");
    }

    /// The log says a file is owner-only only when its mode shows it, and that its file system
    /// does not keep modes (which FAT and the like report as 0644 or 0777 after the change)
    /// once.
    #[cfg(unix)]
    #[test]
    fn says_owner_only_only_when_the_mode_shows_it() {
        let said = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(what_to_say(0o600, &said), Some(Said::OwnerOnly));
        assert_eq!(what_to_say(0o644, &said), Some(Said::ModesNotKept));
        assert_eq!(what_to_say(0o777, &said), None);
        assert_eq!(what_to_say(0o644, &said), None);
        assert_eq!(what_to_say(0o400, &said), Some(Said::OwnerOnly));
    }

    /// Links that lead back to themselves fail the write, rather than looping, and leave
    /// nothing behind.
    #[cfg(unix)]
    #[test]
    fn write_atomic_refuses_a_symlink_loop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::os::unix::fs::symlink("b", &a).expect("symlink");
        std::os::unix::fs::symlink("a", &b).expect("symlink");
        assert!(write_atomic(&a, b"data").is_err());
        assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 2);
        assert!(fs::symlink_metadata(&a).expect("lstat").is_symlink());
    }
}
