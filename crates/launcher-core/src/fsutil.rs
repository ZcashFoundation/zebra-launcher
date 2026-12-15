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
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let path = &follow_links(path)?;
    let tmp = temp_path(path)?;
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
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

/// Copies `from` over `to` atomically, see [`write_atomic`].
pub(crate) fn copy_atomic(from: &Path, to: &Path) -> io::Result<()> {
    let contents = fs::read(from)?;
    write_atomic(to, &contents)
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
