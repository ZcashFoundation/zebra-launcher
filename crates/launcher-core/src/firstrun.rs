//! First-run data handling: where the chain state goes, how much room there
//! is, leftovers from the v0.0.0-alpha.4 prototype, and deleting the state.
//!
//! Everything here is plain blocking filesystem code; the Tauri commands run
//! it off the async runtime and check that zebrad is stopped first. Nothing
//! here ever copies the chain state: Mainnet state is hundreds of GB, so a
//! move is a same-volume rename or a message asking the user to move it.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use launcher_types::{FirstRunInfo, ImportOutcome, LegacyInstall, Settings};

use crate::paths::Paths;

/// How many directory entries [`dir_size`] looks at before it gives up and
/// reports a lower bound. A synced Mainnet state has tens of thousands of
/// files, so a large state may be reported as "at least" its counted size;
/// the first-run flow only needs the order of magnitude.
pub const SIZE_WALK_LIMIT: usize = 50_000;

/// The name of the chain state directory, both in zebrad's cache directory
/// and in the launcher's data directories.
const STATE_DIR_NAME: &str = "state";

/// What the first-run flow shows. `legacy` comes from [`detect_legacy`].
pub fn first_run_info(
    paths: &Paths,
    settings: &Settings,
    legacy: Option<LegacyInstall>,
) -> FirstRunInfo {
    let free_bytes_at_default = match free_space(paths.data_dir()) {
        Ok(bytes) => Some(bytes),
        Err(err) => {
            tracing::warn!(%err, dir = %paths.data_dir().display(), "could not read the free space");
            None
        }
    };
    FirstRunInfo {
        is_first_run: !settings.first_run_done,
        default_data_dir: paths.data_dir().display().to_string(),
        free_bytes_at_default,
        legacy,
    }
}

/// Whether zebrad may be started: not before the first-run flow is done,
/// because until then the user has not chosen where the chain state goes.
///
/// The one rule for every start: at launch, from the tray, and the start
/// commands.
pub fn start_allowed(settings: &Settings) -> Result<(), String> {
    if settings.first_run_done {
        Ok(())
    } else {
        Err("finish the first-run setup before starting zebrad".to_string())
    }
}

/// A volume that holds a folder, as [`volume`] reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// Tells volumes apart: the device number on Unix, the volume path on Windows.
    pub key: String,
    /// For display: the volume's mount point (`/`, `/mnt/zcash`), or its path on Windows
    /// (`D:\`).
    pub label: String,
    /// Bytes available to this user.
    pub available: u64,
    /// The volume's size.
    pub total: u64,
}

/// The volume holding `path`: its space and its name.
///
/// `path` does not need to exist yet: the nearest existing ancestor is
/// measured, which is the volume a new directory there would land on (unless
/// a mount point is created in between). On a dead network mount the call can
/// hang, so a caller that must not wait runs it on a task of its own.
pub fn volume(path: &Path) -> io::Result<Volume> {
    let existing = nearest_existing(path)?;
    platform_volume(&existing)
}

/// The volume holding `path`, a folder in `within` that may not exist yet:
/// like [`volume`], but the nearest existing folder is looked for no higher
/// than `within`, which must exist. A part that is there but cannot be read
/// is an error too, not a folder that does not exist yet: `within` or a link
/// in it on a disk that was unplugged, or a network mount that dropped.
/// Measuring the folder above it would give another disk's space.
pub fn volume_within(path: &Path, within: &Path) -> io::Result<Volume> {
    for ancestor in path.ancestors().take_while(|dir| dir.starts_with(within)) {
        match fs::metadata(ancestor) {
            Ok(meta) if meta.is_dir() => return platform_volume(ancestor),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a folder", ancestor.display()),
                ));
            }
            // Not created yet, unless it is a link whose target is gone.
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && ancestor != within
                    && fs::symlink_metadata(ancestor).is_err() => {}
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("cannot read {}: {err}", ancestor.display()),
                ));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not in {}", path.display(), within.display()),
    ))
}

/// The bytes available to this user on the volume holding `path`, as
/// [`volume`] reads it.
pub fn free_space(path: &Path) -> io::Result<u64> {
    Ok(volume(path)?.available)
}

/// `path` or its closest ancestor that exists, as a directory.
fn nearest_existing(path: &Path) -> io::Result<PathBuf> {
    for ancestor in path.ancestors() {
        let ancestor = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        if let Ok(meta) = fs::metadata(ancestor) {
            if meta.is_dir() {
                return Ok(ancestor.to_path_buf());
            }
            if let Some(parent) = ancestor.parent().filter(|p| !p.as_os_str().is_empty()) {
                return Ok(parent.to_path_buf());
            }
            return Ok(PathBuf::from("."));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no part of {} exists", path.display()),
    ))
}

#[cfg(unix)]
fn platform_volume(dir: &Path) -> io::Result<Volume> {
    use std::os::unix::fs::MetadataExt;

    let stat = nix::sys::statvfs::statvfs(dir).map_err(io::Error::from)?;
    // The field types differ between Linux and macOS.
    #[allow(clippy::unnecessary_cast)]
    let (available, blocks, size) = (
        stat.blocks_available() as u64,
        stat.blocks() as u64,
        stat.fragment_size() as u64,
    );
    let dev = fs::metadata(dir)?.dev();
    Ok(Volume {
        key: dev.to_string(),
        label: mount_point(dir, dev).display().to_string(),
        available: available.saturating_mul(size),
        total: blocks.saturating_mul(size),
    })
}

/// The topmost of `dir` and its ancestors on the device `dev`: the mount point
/// of the volume holding `dir`.
#[cfg(unix)]
fn mount_point(dir: &Path, dev: u64) -> PathBuf {
    use std::os::unix::fs::MetadataExt;

    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut top = dir.clone();
    for ancestor in dir.ancestors().skip(1) {
        match fs::metadata(ancestor) {
            Ok(meta) if meta.dev() == dev => top = ancestor.to_path_buf(),
            _ => break,
        }
    }
    top
}

/// GetDiskFreeSpaceExW follows a symbolic link or a junction in the path to the
/// volume the folder is on, but GetVolumePathNameW names the volume from the
/// path as written: with `state` in a data folder on `C:` linked to `E:\zcash`,
/// `E:`'s space would be read under `C:`'s name and key. Both calls are given
/// the path with its links resolved (in its `C:\` form where it has one), so
/// they name the same volume. The path as written is measured when it cannot be
/// resolved, or the resolved path cannot be read.
#[cfg(windows)]
fn platform_volume(dir: &Path) -> io::Result<Volume> {
    match dunce::canonicalize(dir) {
        Ok(resolved) if resolved != dir => {
            volume_as_written(&resolved).or_else(|_| volume_as_written(dir))
        }
        _ => volume_as_written(dir),
    }
}

/// The volume GetDiskFreeSpaceExW and GetVolumePathNameW read for `dir`, links in
/// it unresolved ([`platform_volume`]).
#[cfg(windows)]
fn volume_as_written(dir: &Path) -> io::Result<Volume> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumePathNameW};

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut available, mut total) = (0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated and outlives the call, `available` and
    // `total` are writable, and the last out pointer may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // A volume path is at most a long path's length; the call fails if it does
    // not fit.
    let mut root = vec![0u16; 32_768];
    let len = u32::try_from(root.len()).unwrap_or(u32::MAX);
    // SAFETY: `wide` is NUL-terminated, and `root` is writable for `len` wide
    // characters.
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), len) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = root.iter().position(|&c| c == 0).unwrap_or(root.len());
    let label = plain_volume_path(&String::from_utf16_lossy(&root[..end]));
    Ok(Volume {
        key: label.to_lowercase(),
        label,
        available,
        total,
    })
}

/// A volume path in the form Windows shows people: `\\?\C:\` as `C:\` and
/// `\\?\UNC\server\share\` as `\\server\share\`, the forms GetVolumePathNameW
/// gives for a resolved path that keeps its `\\?\` prefix (a long path, or one
/// on a network share). Other paths are kept as they are.
#[cfg(any(windows, test))]
fn plain_volume_path(root: &str) -> String {
    let after = |prefix: &str| {
        root.get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .map(|_| &root[prefix.len()..])
    };
    if let Some(share) = after(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else if let Some(drive) = after(r"\\?\").filter(
        |rest| matches!(rest.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic()),
    ) {
        drive.to_string()
    } else {
        root.to_string()
    }
}

/// Creates `dir` if needed and checks that the launcher can write there, by
/// creating and removing a probe file.
pub fn check_writable_dir(dir: &Path) -> io::Result<()> {
    if !dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not an absolute path", dir.display()),
        ));
    }
    fs::create_dir_all(dir)?;
    let probe = dir.join(format!(".zeal-probe-{}", std::process::id()));
    fs::write(&probe, b"probe")?;
    fs::remove_file(&probe)
}

/// What zebrad and Zakura keep in their `state.cache_dir`, the node's `state`
/// folder, besides the `lost+found` of a disk of its own mounted there.
const STATE_ENTRIES: [&str; 3] = [STATE_DIR_NAME, "non_finalized_state", LOST_FOUND];

/// Checks a data directory the user chose: it is created if needed and must
/// be writable ([`check_writable_dir`]), and a `state` in it must be a
/// folder holding only what a node keeps there ([`STATE_ENTRIES`]), as
/// deleting the node's data deletes that folder whole: in `~/.local`, it is
/// other programs' `XDG_STATE_HOME`. Returns the free space there, if it
/// could be read, and whether it is `default`.
pub fn check_chosen_dir(dir: &Path, default: &Path) -> Result<(Option<u64>, bool), String> {
    let refuse = |why: String| format!("cannot use {} as the data folder: {why}", dir.display());
    check_writable_dir(dir).map_err(|err| refuse(err.to_string()))?;
    let state = dir.join(STATE_DIR_NAME);
    match fs::read_dir(&state) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(refuse(format!("cannot read {}: {err}", state.display()))),
        Ok(entries) => {
            for entry in entries {
                let name = entry.map_err(|err| refuse(err.to_string()))?.file_name();
                if !STATE_ENTRIES.iter().any(|known| name == *known) {
                    return Err(refuse(format!(
                        "{} holds {}, which is not a node's chain state, and deleting the node's \
                         data would delete it; choose another folder",
                        state.display(),
                        name.to_string_lossy()
                    )));
                }
            }
        }
    }
    let free = free_space(dir).ok();
    Ok((free, same_dir(dir, default)))
}

/// Whether two directories are the same after resolving links.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// What [`dir_size`] adds up for each file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    /// Its length: what it holds.
    Length,
    /// The space allocated to it: `st_blocks × 512` on Unix, which leaves out the holes of a
    /// sparse file and counts its last block whole. Its length elsewhere.
    Allocated,
}

impl Measure {
    fn of(self, meta: &fs::Metadata) -> u64 {
        match self {
            Self::Length => meta.len(),
            Self::Allocated => allocated(meta),
        }
    }
}

#[cfg(unix)]
fn allocated(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    // `st_blocks` counts 512-byte units on every Unix, whatever the file system's block size.
    meta.blocks().saturating_mul(512)
}

#[cfg(not(unix))]
fn allocated(meta: &fs::Metadata) -> u64 {
    meta.len()
}

/// The total size of the files under `dir` by `measure`, without following
/// symbolic links, and whether the walk stopped at `limit` entries, which
/// makes the total partial: a lower bound. Unreadable entries below `dir` are
/// skipped. A missing `dir` is empty; a `dir` that cannot be read otherwise
/// (no permission, a network mount that dropped) has no size: its error.
pub fn dir_size(dir: &Path, limit: usize, measure: Measure) -> io::Result<(u64, bool)> {
    let mut total = 0u64;
    let mut seen = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    let mut top = true;
    while let Some(next) = stack.pop() {
        let entries = match fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(err) if top && err.kind() != io::ErrorKind::NotFound => return Err(err),
            // A missing `dir`, or a folder below it that cannot be read.
            Err(_) => continue,
        };
        top = false;
        for entry in entries.flatten() {
            seen += 1;
            if seen > limit {
                return Ok((total, true));
            }
            // `DirEntry::metadata` does not follow symbolic links.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(measure.of(&meta));
            }
        }
    }
    Ok((total, false))
}

/// Remembers the size of one directory for a launcher session, so the
/// first-run flow does not walk the alpha.4 state on every call.
///
/// The first directory measured through [`SizeCache::size`] is kept; other
/// directories are measured every time. Without locks: a
/// [`tokio::sync::OnceCell`] is set once, and two concurrent first calls at
/// worst both walk the directory.
#[derive(Debug, Default)]
pub struct SizeCache {
    cell: tokio::sync::OnceCell<(PathBuf, (u64, bool))>,
}

impl SizeCache {
    /// The length of the files in `dir` as [`dir_size`] with [`SIZE_WALK_LIMIT`] reports it,
    /// from the cache when `dir` was measured before. A `dir` that cannot be read is a lower
    /// bound of 0: its size is unknown.
    pub fn size(&self, dir: &Path) -> (u64, bool) {
        if let Some(size) = self.cached(dir) {
            return size;
        }
        let size = dir_size(dir, SIZE_WALK_LIMIT, Measure::Length).unwrap_or((0, true));
        // Already holding another directory: this one is not kept.
        let _ = self.cell.set((dir.to_path_buf(), size));
        size
    }

    /// The remembered size of `dir`, if it was measured.
    pub fn cached(&self, dir: &Path) -> Option<(u64, bool)> {
        self.cell
            .get()
            .filter(|(cached, _)| cached == dir)
            .map(|(_, size)| *size)
    }
}

/// Where the v0.0.0-alpha.4 prototype left its files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyLocations {
    /// The directory of the running executable: alpha.4 kept `zebrad.toml`
    /// next to it.
    pub exe_dir: Option<PathBuf>,
    /// zebrad's default `state.cache_dir`, `dirs::cache_dir()/zebra`, which
    /// alpha.4's zebrad used for the chain state.
    pub zebra_cache_dir: Option<PathBuf>,
}

impl LegacyLocations {
    /// The locations for this machine and user.
    pub fn current() -> Self {
        Self {
            exe_dir: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf)),
            zebra_cache_dir: dirs::cache_dir().map(|dir| dir.join("zebra")),
        }
    }
}

/// `path` with symbolic links resolved, as far as it exists: the nearest
/// existing ancestor is canonicalized and the rest appended unchanged. Falls
/// back to `path` itself when nothing can be resolved.
pub fn resolve(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(resolved) = fs::canonicalize(ancestor) {
            return match path.strip_prefix(ancestor) {
                Ok(rest) if rest.as_os_str().is_empty() => resolved,
                Ok(rest) => resolved.join(rest),
                Err(_) => path.to_path_buf(),
            };
        }
    }
    path.to_path_buf()
}

/// Looks for alpha.4 leftovers: a `zebrad.toml` in `exe_dir`, or a
/// `zebra_cache_dir` holding a `state` directory. The state size is counted
/// up to [`SIZE_WALK_LIMIT`] entries, once per `sizes` cache.
///
/// `current_state_dir` is the launcher's own `state.cache_dir`: when it lies
/// inside the zebra cache directory (the user chose that location, possibly
/// through a symbolic link), the state there is the launcher's and is not
/// reported. Both paths are compared with links resolved.
pub fn detect_legacy(
    locations: &LegacyLocations,
    current_state_dir: &Path,
    sizes: &SizeCache,
) -> Option<LegacyInstall> {
    let config_file = locations
        .exe_dir
        .as_deref()
        .map(|dir| dir.join("zebrad.toml"))
        .filter(|file| file.is_file());
    let current_state_dir = resolve(current_state_dir);
    let state_dir = locations
        .zebra_cache_dir
        .as_deref()
        .filter(|dir| dir.join(STATE_DIR_NAME).is_dir())
        .filter(|dir| !current_state_dir.starts_with(resolve(dir)))
        .map(Path::to_path_buf);
    if config_file.is_none() && state_dir.is_none() {
        return None;
    }
    let (state_bytes, state_bytes_is_lower_bound) = match &state_dir {
        Some(dir) => sizes.size(&dir.join(STATE_DIR_NAME)),
        None => (0, false),
    };
    Some(LegacyInstall {
        config_file: config_file.map(|file| file.display().to_string()),
        state_dir: state_dir.map(|dir| dir.display().to_string()),
        state_bytes,
        state_bytes_is_lower_bound,
    })
}

/// Moves `<from>/state` (alpha.4's chain state in zebrad's cache directory)
/// to `<to>/state`, where `to` is the launcher's `state.cache_dir`.
///
/// The caller must make sure no zebrad uses either directory; the app only
/// allows this while its zebrad is stopped. The move is a rename, so it only
/// works within one volume. Across volumes it fails with
/// [`io::ErrorKind::CrossesDevices`] and a message asking the user to move
/// the folder by hand: the state is never copied behind the user's back.
/// It also refuses when `<to>/state` already holds something.
pub fn import_legacy_state(from: &Path, to: &Path) -> io::Result<ImportOutcome> {
    import_with(from, to, |source, target| fs::rename(source, target))
}

fn import_with(
    from: &Path,
    to: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<ImportOutcome> {
    let source = from.join(STATE_DIR_NAME);
    if !source.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("there is no chain state at {}", source.display()),
        ));
    }
    let target = to.join(STATE_DIR_NAME);
    // Compared with links resolved, so a directory is never moved into itself
    // through a symbolic link.
    let (resolved_source, resolved_target) = (resolve(&source), resolve(&target));
    if resolved_target.starts_with(&resolved_source)
        || resolved_source.starts_with(&resolved_target)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} and {} overlap; choose another data directory",
                source.display(),
                target.display()
            ),
        ));
    }
    // An empty target (left by an earlier run) is replaced, but only removed
    // right before the rename, and put back if the rename fails.
    let empty_target = match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() && fs::read_dir(&target)?.next().is_none() => true,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} already holds chain state; delete the node data first or leave the old state where it is",
                    target.display()
                ),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    fs::create_dir_all(to)?;
    // Renaming onto an empty directory fails on some platforms.
    if empty_target {
        fs::remove_dir(&target)?;
    }
    let renamed = rename(&source, &target);
    if renamed.is_err()
        && empty_target
        && let Err(err) = fs::create_dir(&target)
    {
        tracing::warn!(%err, dir = %target.display(), "could not restore the empty state directory");
    }
    match renamed {
        Ok(()) => {
            tracing::info!(from = %source.display(), to = %target.display(), "moved the alpha.4 chain state");
            Ok(ImportOutcome {
                from: source.display().to_string(),
                to: target.display().to_string(),
            })
        }
        Err(err) if is_cross_device(&err) => Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            format!(
                "{} is on another drive than {}, so it cannot be moved instantly, and the launcher does not copy hundreds of GB on its own. \
                 With the node stopped, move the folder by hand to {}, or choose a data directory on the same drive.",
                source.display(),
                to.display(),
                target.display()
            ),
        )),
        Err(err) => Err(err),
    }
}

/// True for the "rename across volumes" error of every platform.
fn is_cross_device(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    let code = nix::errno::Errno::EXDEV as i32;
    #[cfg(windows)]
    let code = windows_sys::Win32::Foundation::ERROR_NOT_SAME_DEVICE as i32;
    err.raw_os_error() == Some(code)
}

/// Deletes the chain state directory `state_dir` and returns how many bytes
/// it held as far as `sizes` knows them. Only the state goes: config, logs
/// and the RPC cookie stay.
///
/// The directory is not walked just to report its size (a synced state is
/// hundreds of GB in tens of thousands of files): when `sizes` has not
/// measured `state_dir`, the result is 0, meaning "unknown".
///
/// Refuses unless `state_dir` is named `state` and lies strictly inside one
/// of `allowed_roots` (the launcher's data directory and the data directory
/// chosen in the settings), after resolving symbolic links. A `state` that is
/// a link goes with the folder it leads to, or alone, freeing 0 bytes, when
/// that folder is gone. A chain on a disk of its own, mounted at the state
/// or at the `state` folder in it, is emptied but for the disk's own
/// `lost+found`, and stays mounted. A missing directory frees 0 bytes: zebrad
/// has not made its state yet. A missing data folder, the one `state_dir` is
/// in (or a link to it that leads nowhere), is an error instead, and nothing
/// is deleted: its disk is unplugged, or the mount or share it is in not
/// mounted, and the chain on it stays. A data folder that is itself a mount
/// point is an empty folder while unmounted, so it is not caught. The caller
/// makes sure zebrad is stopped.
pub fn delete_node_data(
    state_dir: &Path,
    allowed_roots: &[&Path],
    sizes: &SizeCache,
) -> io::Result<u64> {
    if let Some(data_dir) = state_dir.parent().filter(|dir| !dir.as_os_str().is_empty())
        && matches!(fs::metadata(data_dir), Err(err) if err.kind() == io::ErrorKind::NotFound)
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "the data folder {} is missing (is its disk connected?)",
                data_dir.display()
            ),
        ));
    }
    delete_state_dir(
        state_dir,
        allowed_roots,
        sizes,
        "the launcher's data directories",
    )
}

/// Deletes the alpha.4 chain state, `<zebra_cache_dir>/state`, and returns
/// how many bytes it held as far as `sizes` knows them (0 for unknown), like
/// [`delete_node_data`]. The rest of the zebra cache directory (the peer
/// cache) stays.
///
/// The same safety rules as [`delete_node_data`] apply, with
/// `zebra_cache_dir` (zebrad's default cache directory) as the only allowed
/// root: the directory must be named `state` and lie strictly inside it after
/// resolving symbolic links. It also refuses when one of `current_state_dirs`,
/// the nodes' own `state.cache_dir`, lies inside the zebra cache directory or
/// contains the state to delete: that state is the launcher's, which
/// [`detect_legacy`] does not report as a leftover either. A missing directory
/// frees 0 bytes. The caller makes sure zebrad is stopped.
pub fn delete_legacy_state(
    zebra_cache_dir: &Path,
    current_state_dirs: &[&Path],
    sizes: &SizeCache,
) -> io::Result<u64> {
    let state_dir = zebra_cache_dir.join(STATE_DIR_NAME);
    for current_state_dir in current_state_dirs {
        let current = resolve(current_state_dir);
        if current.starts_with(resolve(zebra_cache_dir))
            || resolve(&state_dir).starts_with(&current)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to delete {}: the launcher keeps its own chain state there",
                    state_dir.display()
                ),
            ));
        }
    }
    delete_state_dir(
        &state_dir,
        &[zebra_cache_dir],
        sizes,
        "zebrad's default cache directory",
    )
}

/// The name a chain state is renamed to before it is deleted, next to it.
const TRASH_DIR_NAME: &str = "state.deleting";

/// Where [`delete_node_data`] moves `state_dir` before deleting it: a quit,
/// a crash or a file that cannot be removed leaves the rest there, never a
/// partly deleted state where zebrad looks for one. The next launch
/// ([`empty_state_trash`]) or the next deletion of the same state removes it.
/// A state that is a mount point (or a link to one), or whose `state` folder
/// is one, is emptied where it is and never moved there.
pub fn trash_dir(state_dir: &Path) -> PathBuf {
    state_dir.with_file_name(TRASH_DIR_NAME)
}

/// Deletes what a cut-short deletion of the chain state `state_dir` left in
/// its [`trash_dir`], with the rules a deletion empties it by: only inside
/// `allowed_roots`, and of a link that leads out of them only the link.
/// Nothing there is not an error. The registry runs it for every node at
/// launch, so a quit during a deletion leaks no disk space.
pub fn empty_state_trash(state_dir: &Path, allowed_roots: &[&Path]) -> io::Result<()> {
    empty_trash(&trash_dir(state_dir), allowed_roots)
}

/// Deletes `state_dir` if it is a `state` directory strictly inside one of
/// `allowed_roots` (described as `roots_text` in the refusal). A `state` that
/// is a link goes with the folder it leads to: a link to nothing would keep
/// zebrad from making its state again.
///
/// The state is first renamed to its [`trash_dir`], one step on the same
/// volume, and only then deleted, which can take minutes: from the rename
/// on, the next start of zebrad makes a fresh state. What an earlier
/// deletion left in the trash goes first.
///
/// A chain on a disk of its own, mounted at the state (or at the folder a
/// `state` link leads to) or at the `state` folder in it (zebrad's
/// database), is emptied where it is instead, and the mount points and the
/// link stay: a mount point cannot be renamed, and a mount below the state
/// would move into the trash with it, leaving zebrad's next start to make
/// its chain on another disk. The `lost+found` at the top of such a disk
/// stays: it belongs to the filesystem, and only root can delete it.
fn delete_state_dir(
    state_dir: &Path,
    allowed_roots: &[&Path],
    sizes: &SizeCache,
    roots_text: &str,
) -> io::Result<u64> {
    let refuse = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to delete {}: it is not a state directory inside {roots_text}",
                state_dir.display()
            ),
        )
    };
    if state_dir.file_name() != Some(STATE_DIR_NAME.as_ref()) {
        return Err(refuse());
    }
    let trash = trash_dir(state_dir);
    empty_trash(&trash, allowed_roots).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "could not delete {}, which an earlier deletion left: {err}",
                trash.display()
            ),
        )
    })?;
    let is_link = match fs::symlink_metadata(state_dir) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let resolved = match state_dir.canonicalize() {
        Ok(resolved) => resolved,
        // A link to a folder already gone (deleted by hand, or by an earlier
        // build that kept the link) goes itself, as zebrad cannot make its
        // state through it, but only where the link itself lies inside.
        Err(err) if is_link && err.kind() == io::ErrorKind::NotFound => {
            let parent = state_dir.parent().ok_or_else(refuse)?.canonicalize()?;
            if !strictly_inside(&parent.join(STATE_DIR_NAME), allowed_roots) {
                return Err(refuse());
            }
            remove_link(state_dir)?;
            tracing::info!(link = %state_dir.display(), "deleted a chain state link that led nowhere");
            return Ok(0);
        }
        Err(err) => return Err(err),
    };
    if !strictly_inside(&resolved, allowed_roots) {
        return Err(refuse());
    }
    let bytes = sizes
        .cached(state_dir)
        .or_else(|| sizes.cached(&resolved))
        .map_or(0, |(bytes, _)| bytes);
    let parent = resolved.parent().ok_or_else(refuse)?;
    let state_is_mount = is_mount_point(&resolved, parent)?;
    if state_is_mount || is_mount_point(&resolved.join(STATE_DIR_NAME), &resolved)? {
        empty_keeping_mounts(&resolved, state_is_mount)?;
        tracing::info!(dir = %resolved.display(), bytes, "emptied a chain state directory on a disk of its own");
        return Ok(bytes);
    }
    // A link moves as itself, still leading to the folder.
    fs::rename(state_dir, &trash)?;
    if is_link {
        fs::remove_dir_all(&resolved)?;
        remove_link(&trash)?;
    } else {
        fs::remove_dir_all(&trash)?;
    }
    tracing::info!(dir = %resolved.display(), bytes, "deleted a chain state directory");
    Ok(bytes)
}

/// Like [`delete_node_data`], also refusing any resolved target inside `forbidden_roots` (such as
/// `<launcher_data>/nodes`, `<launcher_data>/programs` or `<launcher_data>/zeal` when deleting the
/// launcher-layout first node's state) or overlapping `other_states` (another node's chain state
/// or node folder).
pub fn delete_node_data_excluding(
    state_dir: &Path,
    allowed_roots: &[&Path],
    forbidden_roots: &[&Path],
    other_states: &[&Path],
    sizes: &SizeCache,
) -> io::Result<u64> {
    if let Ok(resolved) = state_dir.canonicalize() {
        for other in other_states {
            if let Ok(other) = other.canonicalize()
                && (resolved.starts_with(&other) || other.starts_with(&resolved))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to delete {}: it belongs to another node",
                        resolved.display()
                    ),
                ));
            }
        }
        for forbidden in forbidden_roots {
            if let Ok(forbidden) = forbidden.canonicalize()
                && resolved.starts_with(&forbidden)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to delete {}: it lies inside {}",
                        resolved.display(),
                        forbidden.display()
                    ),
                ));
            }
        }
    }
    delete_node_data(state_dir, allowed_roots, sizes)
}

/// Deletes what a deletion cut short left in `trash`: the rest of a state,
/// or a link to the rest of one, whose folder goes only inside
/// `allowed_roots`. What is gone before this gets to it (the launch's sweep
/// and a deletion side by side) counts as deleted.
fn empty_trash(trash: &Path, allowed_roots: &[&Path]) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    let is_link = match fs::symlink_metadata(trash) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    match trash.canonicalize() {
        Ok(resolved) if strictly_inside(&resolved, allowed_roots) => {
            gone(fs::remove_dir_all(&resolved))?;
        }
        // A link that leads out of the roots: only the link goes.
        Ok(_) if is_link => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to delete {}: it is not inside the allowed directories",
                    trash.display()
                ),
            ));
        }
        // A link to what was already deleted.
        Err(err) if is_link && err.kind() == io::ErrorKind::NotFound => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    }
    if is_link {
        gone(remove_link(trash))?;
    }
    tracing::info!(dir = %trash.display(), "deleted what an earlier deletion left");
    Ok(())
}

/// Whether `dir` is a folder on another device than `parent`, the folder it
/// is in: a mount point. Missing is not one. On Windows a mounted folder is a
/// reparse point, which is handled as a link.
#[cfg(unix)]
fn is_mount_point(dir: &Path, parent: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(meta.dev() != fs::metadata(parent)?.dev()),
        Ok(_) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn is_mount_point(_dir: &Path, _parent: &Path) -> io::Result<bool> {
    Ok(false)
}

/// The folder mkfs.ext4 makes at the top of a disk, owned by root with mode
/// 0700: the user cannot delete it, fsck needs it, and zebrad ignores it.
const LOST_FOUND: &str = "lost+found";

/// Deletes what the folder `dir` holds, but not `dir`; of a folder in it
/// that is a mount point, only what that holds. At the top of a mount
/// (`mount_root`, as every mount point in it is), its [`LOST_FOUND`] stays.
fn empty_keeping_mounts(dir: &Path, mount_root: bool) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if mount_root && entry.file_name() == LOST_FOUND {
            continue;
        }
        let path = entry.path();
        if is_mount_point(&path, dir)? {
            empty_keeping_mounts(&path, true)?;
        } else if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// `resolved` (a canonical path) lies strictly inside one of `roots`.
fn strictly_inside(resolved: &Path, roots: &[&Path]) -> bool {
    roots.iter().any(|root| {
        root.canonicalize()
            .is_ok_and(|root| resolved.starts_with(&root) && resolved != root)
    })
}

/// Removes the link `path` itself, never what it leads to: a link to a folder
/// is a file on Unix, and a folder (a directory symbolic link or a junction)
/// on Windows.
fn remove_link(path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn write_file(path: &Path, len: usize) {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, vec![b'x'; len]).expect("write");
    }

    #[test]
    fn free_space_of_a_missing_path_uses_its_ancestor() {
        let dir = tempdir();
        let existing = free_space(dir.path()).expect("free space");
        assert!(existing > 0);
        let missing = free_space(&dir.path().join("a/b/c")).expect("free space of a new dir");
        assert!(missing > 0);
        // A file is measured through its directory.
        write_file(&dir.path().join("file"), 1);
        assert!(free_space(&dir.path().join("file")).expect("file") > 0);
        assert_eq!(
            nearest_existing(&dir.path().join("a/b")).expect("ancestor"),
            dir.path()
        );
    }

    #[test]
    fn a_folder_and_its_volume() {
        let dir = tempdir();
        let volume = volume(dir.path()).expect("the temp dir's volume");
        assert!(volume.total >= volume.available, "{volume:?}");
        assert!(volume.total > 0, "{volume:?}");
        // A folder that does not exist yet is on its nearest ancestor's volume.
        let missing = super::volume(&dir.path().join("a/b")).expect("a new folder's volume");
        assert_eq!(
            (missing.key.as_str(), missing.label.as_str()),
            (volume.key.as_str(), volume.label.as_str())
        );
        // The label is an ancestor of the folder: its mount point, or its volume path.
        let resolved = dir.path().canonicalize().expect("resolved");
        let under = |path: &Path| {
            path.starts_with(&volume.label)
                || path
                    .to_string_lossy()
                    .to_lowercase()
                    .starts_with(&volume.label.to_lowercase())
        };
        assert!(
            under(&resolved) || under(dir.path()),
            "{} under {}",
            resolved.display(),
            volume.label
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let dev = fs::metadata(dir.path()).expect("metadata").dev();
            assert_eq!(volume.key, dev.to_string());
            // Above the label is another volume, or nothing.
            let label = Path::new(&volume.label);
            assert!(
                label
                    .parent()
                    .is_none_or(|parent| fs::metadata(parent).expect("metadata").dev() != dev),
                "{}",
                volume.label
            );
        }
    }

    /// A resolved path keeps its `\\?\` prefix when it is long or on a network share, and
    /// GetVolumePathNameW keeps it in the volume path: the label and the key drop it, so a
    /// volume has one name whichever path it was read through.
    #[test]
    fn a_volume_path_is_named_without_its_verbatim_prefix() {
        let guid = r"\\?\Volume{0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0}\";
        for (root, plain) in [
            (r"C:\", r"C:\"),
            (r"\\?\D:\", r"D:\"),
            (r"\\?\d:\", r"d:\"),
            (r"\\?\UNC\nas\zcash\", r"\\nas\zcash\"),
            (r"\\?\unc\nas\zcash\", r"\\nas\zcash\"),
            (r"\\nas\zcash\", r"\\nas\zcash\"),
            (r"C:\mnt\e\", r"C:\mnt\e\"),
            // A volume with no drive letter keeps its only name.
            (guid, guid),
            (r"\\?\", r"\\?\"),
        ] {
            assert_eq!(plain_volume_path(root), plain, "{root}");
        }
    }

    #[test]
    fn first_run_follows_the_settings_marker() {
        let dir = tempdir();
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let info = first_run_info(&paths, &Settings::default(), None);
        assert!(info.is_first_run);
        assert_eq!(
            info.default_data_dir,
            paths.data_dir().display().to_string()
        );
        assert!(info.free_bytes_at_default.is_some_and(|b| b > 0));
        let done = Settings {
            first_run_done: true,
            ..Settings::default()
        };
        assert!(!first_run_info(&paths, &done, None).is_first_run);
    }

    #[test]
    fn starts_wait_for_the_first_run() {
        assert!(start_allowed(&Settings::default()).is_err());
        let done = Settings {
            first_run_done: true,
            ..Settings::default()
        };
        assert_eq!(start_allowed(&done), Ok(()));
    }

    #[test]
    fn writable_dir_check() {
        let dir = tempdir();
        let new = dir.path().join("new/data");
        check_writable_dir(&new).expect("writable");
        assert!(new.is_dir());
        assert_eq!(fs::read_dir(&new).expect("list").count(), 0);
        let err = check_writable_dir(Path::new("relative/dir")).expect_err("relative");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn dir_size_counts_files_and_stops_at_the_limit() {
        let dir = tempdir();
        write_file(&dir.path().join("a"), 10);
        write_file(&dir.path().join("sub/b"), 20);
        write_file(&dir.path().join("sub/deeper/c"), 30);
        assert_eq!(
            dir_size(dir.path(), usize::MAX, Measure::Length).expect("readable"),
            (60, false)
        );
        let (partial, capped) = dir_size(dir.path(), 2, Measure::Length).expect("readable");
        assert!(capped);
        assert!(partial < 60);
        assert_eq!(
            dir_size(&dir.path().join("missing"), 10, Measure::Length).expect("missing"),
            (0, false)
        );
    }

    /// A folder that cannot be read has no size, not 0: the history leaves the chain's size
    /// unknown, and the first run shows a lower bound. A folder below it that cannot be read
    /// is skipped.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_folder_has_no_size() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir();
        let state = dir.path().join("state");
        write_file(&state.join("a"), 10);
        write_file(&state.join("locked/b"), 20);
        let locked = state.join("locked");
        let lock = |dir: &Path, mode| {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).expect("chmod");
        };
        lock(&locked, 0o000);
        if fs::read_dir(&locked).is_ok() {
            // Permissions do not bind this user (root): nothing to test.
            lock(&locked, 0o700);
            return;
        }
        assert_eq!(
            dir_size(&state, usize::MAX, Measure::Length).expect("readable"),
            (10, false),
            "the locked folder below is skipped"
        );
        lock(&state, 0o000);
        let unreadable = dir_size(&state, usize::MAX, Measure::Allocated);
        let cached = SizeCache::default().size(&state);
        lock(&state, 0o700);
        lock(&locked, 0o700);
        assert_eq!(
            unreadable.map_err(|err| err.kind()),
            Err(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(cached, (0, true), "a lower bound of 0");
    }

    /// A sparse file's length counts its holes; the space allocated to it does not. The
    /// state's size in the history is the space it takes.
    #[cfg(unix)]
    #[test]
    fn allocated_size_counts_blocks_not_lengths() {
        use std::io::{Seek, SeekFrom, Write};

        const MIB: u64 = 1 << 20;
        let dir = tempdir();
        let mut sparse = fs::File::create(dir.path().join("sparse")).expect("a file");
        sparse.set_len(64 * MIB).expect("64 MiB of holes");
        // 64 KiB that do not compress, in the middle of the holes.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let data: Vec<u8> = (0..64 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed.to_le_bytes()[0]
            })
            .collect();
        sparse.seek(SeekFrom::Start(MIB)).expect("seek");
        sparse.write_all(&data).expect("write");
        sparse.sync_all().expect("sync");

        assert_eq!(
            dir_size(dir.path(), usize::MAX, Measure::Length).expect("readable"),
            (64 * MIB, false)
        );
        let (allocated, partial) =
            dir_size(dir.path(), usize::MAX, Measure::Allocated).expect("readable");
        assert!(!partial);
        assert!(
            (64 * 1024..2 * MIB).contains(&allocated),
            "{allocated} bytes allocated to a 64 MiB file holding 64 KiB"
        );
    }

    /// Both measures stop at the entry limit and say the size is partial: a lower bound.
    #[test]
    fn the_entry_limit_marks_a_partial_size() {
        let dir = tempdir();
        for (i, len) in [4096, 8192, 16384].into_iter().enumerate() {
            write_file(&dir.path().join(format!("{i}.sst")), len);
        }
        for measure in [Measure::Length, Measure::Allocated] {
            let (whole, partial) = dir_size(dir.path(), 3, measure).expect("readable");
            assert!(!partial, "{measure:?}: 3 entries fit a limit of 3");
            if measure == Measure::Length {
                assert_eq!(whole, 4096 + 8192 + 16384);
            }
            let (part, partial) = dir_size(dir.path(), 2, measure).expect("readable");
            assert!(partial, "{measure:?}: the third entry is past the limit");
            assert!(part < whole, "{measure:?}: {part} of {whole}");
        }
    }

    #[test]
    fn detects_alpha4_leftovers() {
        let dir = tempdir();
        let exe_dir = dir.path().join("app");
        let cache = dir.path().join("cache/zebra");
        fs::create_dir_all(&exe_dir).expect("mkdir");
        let locations = LegacyLocations {
            exe_dir: Some(exe_dir.clone()),
            zebra_cache_dir: Some(cache.clone()),
        };
        let ours = dir.path().join("launcher/data/state");
        let sizes = SizeCache::default();
        assert_eq!(detect_legacy(&locations, &ours, &sizes), None);

        // A cache dir without `state` (only a peer cache) is not reported.
        write_file(&cache.join("network/mainnet.peers"), 5);
        assert_eq!(detect_legacy(&locations, &ours, &sizes), None);

        write_file(&cache.join("state/v27/mainnet/000001.sst"), 100);
        write_file(&exe_dir.join("zebrad.toml"), 3);
        let found = detect_legacy(&locations, &ours, &sizes).expect("found");
        assert_eq!(
            found,
            LegacyInstall {
                config_file: Some(exe_dir.join("zebrad.toml").display().to_string()),
                state_dir: Some(cache.display().to_string()),
                state_bytes: 100,
                state_bytes_is_lower_bound: false,
            }
        );

        // The size is counted once per cache.
        write_file(&cache.join("state/v27/mainnet/000002.sst"), 50);
        let again = detect_legacy(&locations, &ours, &sizes).expect("found");
        assert_eq!(again.state_bytes, 100);
        let fresh = detect_legacy(&locations, &ours, &SizeCache::default()).expect("found");
        assert_eq!(fresh.state_bytes, 150);

        // The launcher's own state inside the zebra cache dir is not a leftover.
        let inside = detect_legacy(&locations, &cache.join("state"), &sizes).expect("config only");
        assert_eq!(inside.state_dir, None);
        assert!(inside.config_file.is_some());
    }

    #[test]
    fn import_moves_the_state_directory() {
        let dir = tempdir();
        let from = dir.path().join("cache/zebra");
        let to = dir.path().join("launcher/data/state");
        write_file(&from.join("state/v27/mainnet/000001.sst"), 7);
        write_file(&from.join("network/mainnet.peers"), 1);
        // An empty target left by an earlier run is replaced.
        fs::create_dir_all(to.join("state")).expect("mkdir");

        let outcome = import_legacy_state(&from, &to).expect("import");
        assert_eq!(
            outcome,
            ImportOutcome {
                from: from.join("state").display().to_string(),
                to: to.join("state").display().to_string(),
            }
        );
        assert!(!from.join("state").exists());
        assert!(from.join("network/mainnet.peers").exists());
        assert_eq!(
            fs::read(to.join("state/v27/mainnet/000001.sst")).expect("moved"),
            vec![b'x'; 7]
        );

        // Nothing left to import.
        let err = import_legacy_state(&from, &to).expect_err("no state");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn import_refuses_a_non_empty_target() {
        let dir = tempdir();
        let from = dir.path().join("cache/zebra");
        let to = dir.path().join("data/state");
        write_file(&from.join("state/a"), 1);
        write_file(&to.join("state/b"), 1);
        let err = import_legacy_state(&from, &to).expect_err("occupied");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(from.join("state/a").exists());
        assert!(to.join("state/b").exists());
    }

    #[test]
    fn import_refuses_overlapping_directories() {
        let dir = tempdir();
        let from = dir.path().join("zebra");
        write_file(&from.join("state/a"), 1);
        let err = import_legacy_state(&from, &from.join("state")).expect_err("overlap");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_data_dirs_are_compared_resolved() {
        let dir = tempdir();
        let cache = dir.path().join("cache/zebra");
        write_file(&cache.join("state/v27/mainnet/000001.sst"), 3);
        let locations = LegacyLocations {
            exe_dir: None,
            zebra_cache_dir: Some(cache.clone()),
        };

        // The chosen data dir is a link to the zebra cache dir: its state is
        // the launcher's own, not a leftover, and cannot be imported.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&cache, &link).expect("symlink");
        let sizes = SizeCache::default();
        assert_eq!(detect_legacy(&locations, &link.join("state"), &sizes), None);
        let err = import_legacy_state(&cache, &link).expect_err("same directory");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // A data dir reached through a link into the state itself would move
        // the state into itself.
        let into_state = dir.path().join("into-state");
        std::os::unix::fs::symlink(cache.join("state"), &into_state).expect("symlink");
        let to = into_state.join("sub");
        assert_eq!(detect_legacy(&locations, &to.join("state"), &sizes), None);
        let err = import_legacy_state(&cache, &to).expect_err("into itself");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(cache.join("state/v27/mainnet/000001.sst").is_file());
        assert!(!cache.join("state/sub").exists());

        // A real directory elsewhere still sees the leftover.
        let found =
            detect_legacy(&locations, &dir.path().join("data/state"), &sizes).expect("found");
        assert_eq!(found.state_dir, Some(cache.display().to_string()));
    }

    #[test]
    fn import_across_volumes_asks_for_a_manual_move() {
        let dir = tempdir();
        let from = dir.path().join("cache/zebra");
        let to = dir.path().join("data/state");
        write_file(&from.join("state/a"), 1);
        let err = import_with(&from, &to, |_, _| {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        })
        .expect_err("cross-device");
        assert_eq!(err.kind(), io::ErrorKind::CrossesDevices);
        let message = err.to_string();
        assert!(message.contains("move the folder by hand"), "{message}");
        assert!(message.contains(&to.join("state").display().to_string()));
        assert!(
            from.join("state/a").exists(),
            "nothing was copied or removed"
        );

        // An empty target directory is still there after a failed rename.
        fs::create_dir_all(to.join("state")).expect("mkdir");
        let err = import_with(&from, &to, |_, target| {
            assert!(
                !target.exists(),
                "the empty target is removed for the rename"
            );
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        })
        .expect_err("cross-device");
        assert_eq!(err.kind(), io::ErrorKind::CrossesDevices);
        assert!(to.join("state").is_dir(), "the empty target was restored");
        assert_eq!(fs::read_dir(to.join("state")).expect("list").count(), 0);
        assert!(from.join("state/a").exists());

        #[cfg(unix)]
        let raw = io::Error::from_raw_os_error(nix::errno::Errno::EXDEV as i32);
        #[cfg(windows)]
        let raw = io::Error::from_raw_os_error(
            windows_sys::Win32::Foundation::ERROR_NOT_SAME_DEVICE as i32,
        );
        assert!(is_cross_device(&raw));
        assert!(!is_cross_device(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn chosen_dir_refuses_a_state_folder_that_holds_other_files() {
        let dir = tempdir();
        let default = dir.path().join("default");
        // ~/.local, whose `state` is XDG_STATE_HOME: other programs' files.
        let local = dir.path().join("local");
        write_file(&local.join("state/bash/history"), 3);
        let err = check_chosen_dir(&local, &default).expect_err("another program's state");
        assert!(err.contains("bash"), "{err}");
        assert!(local.join("state/bash/history").is_file());

        // A chain of zebrad or Zakura, on a disk of its own or not, is fine.
        let chain = dir.path().join("chain");
        write_file(&chain.join("state/state/v27/mainnet/a.sst"), 1);
        write_file(&chain.join("state/non_finalized_state/mainnet/b"), 1);
        fs::create_dir_all(chain.join("state/lost+found")).expect("dir");
        check_chosen_dir(&chain, &default).expect("a chain state");
        let empty = dir.path().join("empty");
        fs::create_dir_all(empty.join("state")).expect("dir");
        check_chosen_dir(&empty, &default).expect("an empty state");
        check_chosen_dir(&dir.path().join("new"), &default).expect("no state yet");

        // A file named `state` is not a state either.
        let file = dir.path().join("file");
        write_file(&file.join("state"), 1);
        check_chosen_dir(&file, &default).expect_err("a file named state");
    }

    #[test]
    fn delete_removes_only_the_state() {
        let dir = tempdir();
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let node = paths.launcher_node();
        let state = node.default_state_dir();
        write_file(&state.join("state/v27/mainnet/a.sst"), 40);
        write_file(&state.join("b"), 2);
        write_file(&node.zebrad_config(), 1);
        write_file(&node.rpc_cookie_file(), 1);
        write_file(&node.zebrad_log(), 1);

        // Without a measured size the bytes freed are unknown (0)...
        let freed =
            delete_node_data(&state, &[paths.data_dir()], &SizeCache::default()).expect("delete");
        assert_eq!(freed, 0);
        assert!(!state.exists());
        // ...and with one, they are reported without another walk.
        write_file(&state.join("c"), 5);
        let sizes = SizeCache::default();
        assert_eq!(sizes.size(&state), (5, false));
        write_file(&state.join("d"), 5);
        assert_eq!(
            delete_node_data(&state, &[paths.data_dir()], &sizes).expect("delete"),
            5
        );
        assert!(!state.exists());
        assert!(node.zebrad_config().exists());
        assert!(node.rpc_cookie_file().exists());
        assert!(node.zebrad_log().exists());
        assert!(paths.data_dir().is_dir());
        // Already gone.
        assert_eq!(
            delete_node_data(&state, &[paths.data_dir()], &sizes).expect("again"),
            0
        );
    }

    #[test]
    fn delete_refuses_a_state_whose_data_folder_is_missing() {
        let dir = tempdir();
        let usb = dir.path().join("usb");
        let data = usb.join("zcash");
        let state = data.join("state");
        let block = state.join("v27/mainnet/000001.sst");
        write_file(&block, 3);
        let away = dir.path().join("usb-away");
        fs::rename(&usb, &away).expect("the disk is unplugged");

        // Nothing is there to delete, but the chain is not gone either.
        let err = delete_node_data(&state, &[data.as_path()], &SizeCache::default())
            .expect_err("the data folder is missing");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(
            err.to_string().contains(&data.display().to_string()),
            "{err}"
        );
        fs::rename(&away, &usb).expect("the disk is back");
        assert!(block.exists(), "the chain stays");

        // A state zebrad has not made yet frees 0 bytes.
        fs::remove_dir_all(&state).expect("no state yet");
        assert_eq!(
            delete_node_data(&state, &[data.as_path()], &SizeCache::default())
                .expect("not made yet"),
            0
        );
    }

    #[test]
    fn delete_legacy_removes_only_the_old_state() {
        let dir = tempdir();
        let cache = dir.path().join("cache/zebra");
        let ours = dir.path().join("launcher/data/state");
        write_file(&cache.join("state/v27/mainnet/000001.sst"), 100);
        write_file(&cache.join("network/mainnet.peers"), 5);
        write_file(&ours.join("v27/mainnet/a.sst"), 1);
        let locations = LegacyLocations {
            exe_dir: None,
            zebra_cache_dir: Some(cache.clone()),
        };

        // The size measured by the detection is what is reported.
        let sizes = SizeCache::default();
        let found = detect_legacy(&locations, &ours, &sizes).expect("found");
        assert_eq!(found.state_bytes, 100);
        assert_eq!(
            delete_legacy_state(&cache, &[&ours], &sizes).expect("delete"),
            100
        );
        assert!(!cache.join("state").exists());
        assert!(cache.join("network/mainnet.peers").exists());
        assert!(ours.join("v27/mainnet/a.sst").exists());
        assert_eq!(detect_legacy(&locations, &ours, &sizes), None);

        // Already gone; without a measured size the bytes are unknown (0).
        assert_eq!(
            delete_legacy_state(&cache, &[&ours], &sizes).expect("again"),
            0
        );
        write_file(&cache.join("state/x"), 3);
        assert_eq!(
            delete_legacy_state(&cache, &[&ours], &SizeCache::default()).expect("unmeasured"),
            0
        );
        assert!(!cache.join("state").exists());
    }

    #[test]
    fn delete_legacy_refuses_the_launchers_own_state() {
        let dir = tempdir();
        let sizes = SizeCache::default();
        let cache = dir.path().join("cache/zebra");
        write_file(&cache.join("state/a"), 1);

        // The launcher's data directory is the zebra cache dir, or inside it.
        for ours in [cache.join("state"), cache.join("mine/state")] {
            let err = delete_legacy_state(&cache, &[&ours], &sizes).expect_err("ours");
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert!(cache.join("state/a").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn delete_legacy_resolves_links() {
        let dir = tempdir();
        let sizes = SizeCache::default();
        let cache = dir.path().join("cache/zebra");
        let ours = dir.path().join("data/state");
        fs::create_dir_all(&cache).expect("mkdir");

        // `state` is a link out of the cache dir: refused, nothing deleted.
        let elsewhere = dir.path().join("elsewhere/state");
        write_file(&elsewhere.join("a"), 1);
        std::os::unix::fs::symlink(&elsewhere, cache.join("state")).expect("symlink");
        let err = delete_legacy_state(&cache, &[&ours], &sizes).expect_err("link out");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(elsewhere.join("a").exists());
        fs::remove_file(cache.join("state")).expect("unlink");

        // The launcher's data dir is a link to the zebra cache dir.
        write_file(&cache.join("state/b"), 1);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&cache, &link).expect("symlink");
        let err =
            delete_legacy_state(&cache, &[&link.join("state")], &sizes).expect_err("ours via link");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(cache.join("state/b").exists());
    }

    #[cfg(unix)]
    #[test]
    fn delete_removes_a_state_link_with_what_it_leads_to() {
        let dir = tempdir();
        let root = dir.path().join("data");
        let chain = root.join("chains/testnet");
        write_file(&chain.join("v27/testnet/a.sst"), 1);
        let state = root.join("state");
        std::os::unix::fs::symlink(&chain, &state).expect("symlink");

        delete_node_data(&state, &[root.as_path()], &SizeCache::default()).expect("delete");
        assert!(!chain.exists(), "the chain is freed");
        assert_eq!(
            fs::symlink_metadata(&state).map_err(|err| err.kind()).err(),
            Some(io::ErrorKind::NotFound),
            "no link to nothing is left"
        );
        // So zebrad can make its state again where the node keeps it.
        fs::create_dir_all(state.join("v27/testnet")).expect("zebrad makes its state again");
    }

    #[cfg(unix)]
    #[test]
    fn delete_removes_a_state_link_that_leads_nowhere() {
        let dir = tempdir();
        let root = dir.path().join("data");
        // The folder the link led to was deleted by hand.
        fs::create_dir_all(&root).expect("mkdir");
        let state = root.join("state");
        std::os::unix::fs::symlink(root.join("chains/testnet"), &state).expect("symlink");
        let not_found = |path: &Path| fs::symlink_metadata(path).map_err(|err| err.kind()).err();

        assert_eq!(
            delete_node_data(&state, &[root.as_path()], &SizeCache::default()).expect("delete"),
            0
        );
        assert_eq!(
            not_found(&state),
            Some(io::ErrorKind::NotFound),
            "no link to nothing is left"
        );
        // So zebrad can make its state again where the node keeps it.
        fs::create_dir_all(state.join("v27/testnet")).expect("zebrad makes its state again");

        // Such a link outside the allowed roots stays.
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("mkdir");
        let outside = elsewhere.join("state");
        std::os::unix::fs::symlink(elsewhere.join("gone"), &outside).expect("symlink");
        let err = delete_node_data(&outside, &[root.as_path()], &SizeCache::default())
            .expect_err("outside");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(not_found(&outside), None, "the link outside stays");
    }

    #[cfg(unix)]
    #[test]
    fn a_deletion_cut_short_leaves_no_partly_deleted_state() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir();
        let root = dir.path().join("data");
        let state = root.join("state");
        let chain = state.join("v27/mainnet");
        write_file(&chain.join("CURRENT"), 1);
        write_file(&chain.join("MANIFEST-000001"), 1);
        // Files that cannot be removed stand in for a quit partway through.
        let locked = chain.join("locked");
        write_file(&locked.join("000001.sst"), 1);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("lock it");
        let unlock = || {
            for dir in [&locked, &root.join("state.deleting/v27/mainnet/locked")] {
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            }
        };
        if fs::write(locked.join("probe"), b"").is_ok() {
            // Permissions do not bind this user (root): nothing to test.
            unlock();
            return;
        }

        let deleted = delete_node_data(&state, &[root.as_path()], &SizeCache::default());
        let gone = fs::symlink_metadata(&state).map_err(|err| err.kind()).err();
        // zebrad makes a new state.
        write_file(&state.join("v27/mainnet/a.sst"), 1);
        let again = delete_node_data(&state, &[root.as_path()], &SizeCache::default());
        unlock();
        deleted.expect_err("the locked files stay");
        // zebrad found no state, so its start synced from scratch instead of
        // failing on a chain with files missing.
        assert_eq!(
            gone,
            Some(io::ErrorKind::NotFound),
            "no partly deleted state is left where zebrad looks"
        );
        // While the rest cannot be deleted, neither is the new state, and
        // the error says where the rest is.
        let err = again.expect_err("the locked files are still there");
        assert!(err.to_string().contains("state.deleting"), "{err}");
        assert!(state.join("v27/mainnet/a.sst").exists());

        // Once it can be, the next deletion takes it with the new state.
        delete_node_data(&state, &[root.as_path()], &SizeCache::default()).expect("delete");
        assert!(!state.exists());
        assert!(!root.join("state.deleting").exists());
        assert!(root.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn the_next_deletion_removes_what_a_cut_short_linked_one_left() {
        let dir = tempdir();
        let root = dir.path().join("data");
        // A linked state's deletion was cut short: the link was moved aside
        // and part of the folder it leads to is left.
        let chain = root.join("chains/testnet");
        write_file(&chain.join("v27/testnet/b.sst"), 1);
        let trash = root.join("state.deleting");
        std::os::unix::fs::symlink(&chain, &trash).expect("symlink");
        let state = root.join("state");

        // With no state since, the leftover still goes.
        delete_node_data(&state, &[root.as_path()], &SizeCache::default()).expect("delete");
        assert!(!chain.exists(), "the rest of the chain is freed");
        assert_eq!(
            fs::symlink_metadata(&trash).map_err(|err| err.kind()).err(),
            Some(io::ErrorKind::NotFound),
            "and the link to it"
        );

        // A leftover link that leads out of the allowed roots loses only
        // itself.
        let elsewhere = dir.path().join("elsewhere/state");
        write_file(&elsewhere.join("a"), 1);
        std::os::unix::fs::symlink(&elsewhere, &trash).expect("symlink");
        write_file(&state.join("v27/testnet/a.sst"), 1);
        delete_node_data(&state, &[root.as_path()], &SizeCache::default()).expect("delete");
        assert!(!state.exists());
        assert!(elsewhere.join("a").exists(), "never outside the roots");
        assert_eq!(
            fs::symlink_metadata(&trash).map_err(|err| err.kind()).err(),
            Some(io::ErrorKind::NotFound)
        );
    }

    /// The variable that makes this test binary the child that mounts and
    /// deletes, in a user and mount namespace of its own.
    #[cfg(target_os = "linux")]
    const MOUNT_CHILD: &str = "ZEAL_MOUNT_CHILD";

    /// A chain kept on a disk of its own, mounted at `state` or at
    /// `state/state` (zebrad's database folder), or at the folder a `state`
    /// link leads to, is emptied where it is: rename(2) of a mount point
    /// fails, and a mount below the state would move into `state.deleting`
    /// with it, so zebrad's next start would make its chain on another disk.
    /// The disk's own `lost+found` stays.
    /// Real mounts need a mount namespace: the test runs itself again under
    /// `unshare -rm`, and checks nothing where the system allows none.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_mounted_state_is_emptied_where_it_is() {
        const NAME: &str = "firstrun::tests::a_mounted_state_is_emptied_where_it_is";
        if let Some(root) = std::env::var_os(MOUNT_CHILD) {
            mounted_state_child(Path::new(&root));
            return;
        }
        let namespaces = std::process::Command::new("unshare")
            .args(["-rm", "true"])
            .output();
        if !namespaces.is_ok_and(|output| output.status.success()) {
            eprintln!("no user and mount namespaces here: nothing to test");
            return;
        }
        let dir = tempdir();
        let child = std::process::Command::new("unshare")
            .arg("-rm")
            .arg(std::env::current_exe().expect("this test binary"))
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(MOUNT_CHILD, dir.path())
            .output()
            .expect("unshare ran just before");
        assert!(
            child.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    }

    /// The child of [`a_mounted_state_is_emptied_where_it_is`]: its mounts
    /// go when it ends, with its mount namespace.
    #[cfg(target_os = "linux")]
    fn mounted_state_child(root: &Path) {
        use std::os::unix::fs::MetadataExt;

        // Each disk has the `lost+found` mkfs.ext4 makes at its top, owned
        // by root with mode 0700. The mapped root here can delete it, so the
        // test checks that it stays.
        let mount = |dir: &Path| {
            use std::os::unix::fs::DirBuilderExt;

            fs::create_dir_all(dir).expect("mkdir");
            let mounted = std::process::Command::new("mount")
                .args(["-t", "tmpfs", "tmpfs"])
                .arg(dir)
                .status()
                .is_ok_and(|status| status.success());
            if mounted {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(dir.join(LOST_FOUND))
                    .expect("a fresh tmpfs is empty");
            }
            mounted
        };
        let dev = |dir: &Path| fs::metadata(dir).expect("metadata").dev();
        let mounted = |dir: &Path| dev(dir) != dev(dir.parent().expect("parent"));
        let emptied = |dir: &Path| {
            let names: Vec<_> = fs::read_dir(dir)
                .expect("read")
                .map(|entry| entry.expect("entry").file_name())
                .collect();
            mounted(dir) && names == [LOST_FOUND]
        };
        let sizes = SizeCache::default();

        // The disk at `state`.
        let data = root.join("at-state");
        let state = data.join("state");
        if !mount(&state) {
            eprintln!("tmpfs cannot be mounted here: nothing to test");
            return;
        }
        write_file(&state.join("state/v27/mainnet/a.sst"), 1);
        write_file(&state.join("b"), 1);
        delete_node_data(&state, &[data.as_path()], &sizes).expect("delete at state");
        assert!(emptied(&state), "the disk stays mounted at state, empty");
        assert!(!trash_dir(&state).exists());

        // The disk at `state/state`.
        let data = root.join("at-database");
        let state = data.join("state");
        assert!(mount(&state.join("state")), "mounted once already");
        write_file(&state.join("state/v27/mainnet/a.sst"), 1);
        write_file(&state.join("b"), 1);
        write_file(&state.join("lost+found/c"), 1);
        delete_node_data(&state, &[data.as_path()], &sizes).expect("delete at state/state");
        assert!(
            emptied(&state.join("state")),
            "the disk stays mounted at state/state, empty"
        );
        assert!(!state.join("b").exists());
        assert!(
            !state.join(LOST_FOUND).exists(),
            "only the top of a disk keeps its lost+found"
        );
        assert!(!trash_dir(&state).exists());

        // The disk a `state` link leads to.
        let data = root.join("linked");
        let disk = data.join("disk");
        assert!(mount(&disk), "mounted once already");
        write_file(&disk.join("state/v27/mainnet/a.sst"), 1);
        let state = data.join("state");
        std::os::unix::fs::symlink(&disk, &state).expect("symlink");
        delete_node_data(&state, &[data.as_path()], &sizes).expect("delete through a link");
        assert!(emptied(&disk), "the disk stays mounted, empty");
        assert_eq!(
            fs::read_link(&state).expect("the link stays"),
            disk,
            "so zebrad makes its chain on that disk again"
        );
        assert!(fs::symlink_metadata(trash_dir(&state)).is_err());
    }

    #[test]
    fn delete_refuses_outside_the_allowed_roots() {
        let dir = tempdir();
        let sizes = SizeCache::default();
        let root = dir.path().join("data");
        let chosen = dir.path().join("big-disk");
        let elsewhere = dir.path().join("elsewhere/state");
        for state in [root.join("state"), chosen.join("state"), elsewhere.clone()] {
            write_file(&state.join("x"), 1);
        }
        let roots = [root.as_path(), chosen.as_path()];

        let err = delete_node_data(&elsewhere, &roots, &sizes).expect_err("outside");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(elsewhere.exists());

        // A root itself, or a directory not named `state`, is refused too.
        let err = delete_node_data(&root, &[dir.path()], &sizes).expect_err("not a state dir");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        write_file(&chosen.join("logs/x"), 1);
        let err = delete_node_data(&chosen.join("logs"), &roots, &sizes).expect_err("not state");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        // `..` does not escape the check.
        let sneaky = root.join("..").join("elsewhere").join("state");
        let err = delete_node_data(&sneaky, &roots, &sizes).expect_err("escapes");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(elsewhere.exists());

        assert_eq!(
            delete_node_data(&chosen.join("state"), &roots, &sizes).expect("chosen"),
            0
        );
        assert!(!chosen.join("state").exists());
        assert!(root.join("state").exists());
    }
}
