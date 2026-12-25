//! Where the launcher keeps its files.
//!
//! The base directories come from the caller (the Tauri app resolves its
//! per-user config, data and log directories; tests use a temporary directory),
//! so this module never touches platform directory APIs itself.

use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

use launcher_types::{NodeId, NodeKind, ZebradChannel};

/// A directory of the launcher's layout could not be created.
#[derive(Debug, thiserror::Error)]
#[error("could not create {}: {source}", dir.display())]
pub struct CreateDirError {
    /// The directory.
    pub dir: PathBuf,
    /// The filesystem error, which does not name it.
    #[source]
    pub source: io::Error,
}

/// The launcher's file layout under its per-user directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    config_dir: PathBuf,
    data_dir: PathBuf,
    log_dir: PathBuf,
}

impl Paths {
    /// Builds the layout from the three base directories.
    pub fn new(
        config_dir: impl Into<PathBuf>,
        data_dir: impl Into<PathBuf>,
        log_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            config_dir: config_dir.into(),
            data_dir: data_dir.into(),
            log_dir: log_dir.into(),
        }
    }

    /// Puts config, data and logs under one root. Used by tests and `cargo run` setups.
    pub fn under(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self::new(root.join("config"), root.join("data"), root.join("logs"))
    }

    /// The per-user configuration directory.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// The per-user data directory. The default chain state lives under it.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The per-user log directory.
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// The files of the node kept in the launcher's own directories, where
    /// the single zebrad has always kept them: `zebrad.toml` in the config
    /// directory, the pid file, RPC cookie and chain state in the data
    /// directory, and `zebrad.log` in the log directory.
    pub fn launcher_node(&self) -> NodePaths {
        NodePaths {
            config_dir: self.config_dir.clone(),
            data_dir: self.data_dir.clone(),
            log_dir: self.log_dir.clone(),
            config_file: NodeKind::Zebrad.config_file(),
        }
    }

    /// The folder that holds the nodes kept in a folder of their own.
    pub fn nodes_dir(&self) -> PathBuf {
        self.data_dir.join("nodes")
    }

    /// The files of a node kept in a folder of its own, `<data>/nodes/<id>`:
    /// its `zebrad.toml`, pid file, RPC cookie, default chain state and log
    /// all go there.
    pub fn node_folder(&self, id: &NodeId) -> NodePaths {
        let dir = self.nodes_dir().join(id.as_str());
        NodePaths {
            config_dir: dir.clone(),
            data_dir: dir.clone(),
            log_dir: dir,
            config_file: NodeKind::Zebrad.config_file(),
        }
    }

    /// The launcher's own settings.
    pub fn settings_file(&self) -> PathBuf {
        self.config_dir.join("launcher.json")
    }

    /// Zeal's own history: its process's rows, `node.json` and `runs.jsonl`
    /// (see [`crate::recorder::store`]).
    pub fn zeal_history_dir(&self) -> PathBuf {
        self.data_dir.join("zeal").join("history")
    }

    /// The computer's history, kept like Zeal's.
    pub fn machine_history_dir(&self) -> PathBuf {
        self.data_dir.join("zeal").join("machine")
    }

    /// The perf records, a file per network and UTC day ([`crate::recorder::store::perf_file`]).
    pub fn perf_dir(&self) -> PathBuf {
        self.data_dir.join("zeal").join("perf")
    }

    /// What the alert rules remember, and the newest alerts ([`crate::alerts`]).
    pub fn alerts_file(&self) -> PathBuf {
        self.data_dir.join("zeal").join("alerts.json")
    }

    /// Every alert raised, a JSON line each; the 5 MB before are in `events.jsonl.1`.
    pub fn events_file(&self) -> PathBuf {
        self.data_dir.join("zeal").join("events.jsonl")
    }

    /// The alerts the webhook has not taken yet ([`crate::alerts::notifier`]).
    pub fn outbox_file(&self) -> PathBuf {
        self.data_dir.join("zeal").join("outbox.json")
    }

    /// The releases Zeal downloaded and verified, in `<kind>/<tag>/` (Linux only; see
    /// `crate::releases`).
    pub fn programs_dir(&self) -> PathBuf {
        self.data_dir.join("programs")
    }

    /// The chain states removals are deleting, until each deletion ends (see
    /// `crate::registry`'s `sweep_trash`).
    pub fn deleting_file(&self) -> PathBuf {
        self.data_dir.join("zeal").join("deleting.json")
    }

    /// The release lists Zeal fetched last (Linux only; see `crate::releases`).
    pub fn releases_file(&self) -> PathBuf {
        self.data_dir.join("zeal").join("releases.json")
    }

    /// The GeoIP table, and a download of it while one runs (see [`crate::geo`]).
    pub fn geoip_dir(&self) -> PathBuf {
        self.data_dir.join("zeal").join("geoip")
    }

    /// The lock a running Zeal holds, so a second one on the same
    /// directories refuses to start; see [`crate::instance`].
    pub fn instance_lock(&self) -> PathBuf {
        self.config_dir.join("zeal.lock")
    }

    /// Where the zebrad sidecar is copied when the launcher runs from a read-only
    /// or transient location such as an AppImage mount.
    pub fn sidecar_dir(&self) -> PathBuf {
        self.data_dir.join("sidecar")
    }

    /// Removes the copies of zebrad that other launcher versions left under
    /// [`Paths::sidecar_dir`] (`<channel>/<version>/`), in every channel's
    /// folder: a channel no node uses any more is never resolved again, so
    /// its old copy would stay for good. `keep`, the copy being resolved,
    /// and every channel's copy for the same launcher version stay. Only the
    /// copies' own files go, and a folder only once that leaves it empty, so
    /// a node's data folder chosen in there keeps its chain state. Best
    /// effort: a failure is logged.
    pub fn remove_old_sidecar_copies(&self, keep: &Path) {
        let Some(version) = keep.file_name() else {
            return;
        };
        let Ok(channels) = std::fs::read_dir(self.sidecar_dir()) else {
            return;
        };
        for channel in channels.flatten() {
            let Ok(copies) = std::fs::read_dir(channel.path()) else {
                continue;
            };
            for copy in copies.flatten() {
                if copy.file_name() == version || !copy.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                remove_sidecar_copy(&copy.path());
            }
        }
    }

    /// The folder "Open logs folder" opens: the one with `node`'s
    /// `zebrad.log`, or the launcher's log directory without a node.
    pub fn log_folder<'a>(&'a self, node: Option<&'a NodePaths>) -> &'a Path {
        node.map_or(self.log_dir(), NodePaths::log_dir)
    }

    /// The launcher's own log.
    pub fn launcher_log(&self) -> PathBuf {
        self.log_dir.join("launcher.log")
    }

    /// Creates every directory the layout needs. The error names the
    /// directory that could not be created: the config, data and log
    /// directories need not share a parent.
    pub fn ensure_dirs(&self) -> Result<(), CreateDirError> {
        for dir in [
            self.config_dir.as_path(),
            self.data_dir.as_path(),
            self.log_dir.as_path(),
            &self.launcher_node().rpc_cookie_dir(),
            &self.sidecar_dir(),
        ] {
            std::fs::create_dir_all(dir).map_err(|source| CreateDirError {
                dir: dir.to_path_buf(),
                source,
            })?;
        }
        Ok(())
    }
}

/// Removes the zebrad copy in `dir`: its binary and the temporary file a
/// crashed copy left, then `dir` if nothing else is in it.
fn remove_sidecar_copy(dir: &Path) {
    let Ok(files) = std::fs::read_dir(dir) else {
        return;
    };
    for file in files.flatten() {
        if !is_sidecar_file(&file.file_name()) || !file.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        match std::fs::remove_file(file.path()) {
            // Another resolve removed it first.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(
                %err,
                path = %file.path().display(),
                "could not remove an old sidecar copy"
            ),
            Ok(()) => {}
        }
    }
    match std::fs::remove_dir(dir) {
        // Another resolve removed it first, or it holds something that is
        // not a zebrad copy, such as a node's chain state.
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(err) => tracing::warn!(
            %err,
            path = %dir.display(),
            "could not remove an old sidecar copy"
        ),
        Ok(()) => {}
    }
}

/// Whether `name` is a bundled zebrad as the AppImage copies it out
/// (`zeal-zebrad*`), or the temporary `.<name>[.<pid>.<n>].tmp` it is written to first.
fn is_sidecar_file(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let tmp_inner = name
        .strip_prefix('.')
        .and_then(|tmp| tmp.strip_suffix(".tmp"));
    ZebradChannel::ALL.into_iter().any(|channel| {
        let sidecar = format!("{}{}", channel.sidecar_name(), std::env::consts::EXE_SUFFIX);
        match tmp_inner {
            None => name == sidecar,
            Some(inner) => {
                inner == sidecar
                    || inner
                        .strip_prefix(&sidecar)
                        .and_then(|rest| rest.strip_prefix('.'))
                        .is_some_and(|rest| {
                            !rest.is_empty()
                                && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                        })
            }
        }
    })
}

/// Where one node keeps its files: its `zebrad.toml` with the backup and the
/// pending-apply marker beside it, its pid file, RPC cookie and default chain
/// state, its stored history, and its log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePaths {
    config_dir: PathBuf,
    data_dir: PathBuf,
    log_dir: PathBuf,
    /// The name of the node's config file: `zebrad.toml`, or `zakura.toml` for Zakura.
    config_file: &'static str,
}

impl NodePaths {
    /// The same files with the config file `name` ([`NodeKind::config_file`]).
    pub fn with_config_file(self, name: &'static str) -> Self {
        Self {
            config_file: name,
            ..self
        }
    }

    /// The directory of the node's `zebrad.toml`.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// The directory of the node's pid file and RPC cookie, where its chain
    /// state goes unless the user chooses another data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The `zebrad.toml` (`zakura.toml` for Zakura) the launcher manages and passes with `-c`.
    pub fn zebrad_config(&self) -> PathBuf {
        self.config_dir.join(self.config_file)
    }

    /// The config file with `suffix` after its name, beside it.
    fn config_with(&self, suffix: &str) -> PathBuf {
        self.config_dir
            .join(format!("{}{suffix}", self.config_file))
    }

    /// The previous `zebrad.toml`, kept so a failed apply can be rolled back.
    pub fn zebrad_config_backup(&self) -> PathBuf {
        self.config_with(".bak")
    }

    /// The `zebrad.toml` a reset to the managed defaults replaced, kept so
    /// the user can take settings back from it; saves leave it alone.
    pub fn zebrad_config_before_reset(&self) -> PathBuf {
        self.config_with(".before-reset")
    }

    /// The `zebrad.toml` a config change was writing when the launcher
    /// stopped, kept when the next launch restores the previous one so the
    /// edit is not lost.
    pub fn zebrad_config_abandoned(&self) -> PathBuf {
        self.config_with(".abandoned")
    }

    /// A marker written while a config change is being applied, so a crash
    /// mid-apply is rolled back on the next launch.
    pub fn pending_apply_marker(&self) -> PathBuf {
        self.config_with(".pending")
    }

    /// The pid of the zebrad the launcher started, for stale-process detection.
    pub fn pidfile(&self) -> PathBuf {
        self.data_dir.join("zebrad.pid")
    }

    /// Where zebrad writes its RPC auth cookie (`rpc.cookie_dir`).
    pub fn rpc_cookie_dir(&self) -> PathBuf {
        self.data_dir.join("rpc")
    }

    /// The RPC auth cookie file zebrad writes on every start.
    pub fn rpc_cookie_file(&self) -> PathBuf {
        self.rpc_cookie_dir().join(".cookie")
    }

    /// The default `state.cache_dir`; the user may choose another location at first run.
    pub fn default_state_dir(&self) -> PathBuf {
        self.data_dir.join("state")
    }

    /// The node's stored history: a row every 10 s, every minute and every
    /// 10 minutes (see [`crate::recorder::store`]). It sits in the node's data
    /// folder. A deletion of the node's chain state, or a removal with its
    /// data, deletes it with its [`node_json`](Self::node_json) and
    /// [`runs_jsonl`](Self::runs_jsonl), through the Recorder
    /// ([`crate::recorder::forget`]), even for the first node, whose data
    /// folder is the launcher's and stays.
    pub fn history_dir(&self) -> PathBuf {
        self.data_dir.join("history")
    }

    /// The node's lifetime counters before its current run, and that run's
    /// start while it is live, so its history survives a crash of Zeal.
    pub fn node_json(&self) -> PathBuf {
        self.data_dir.join("node.json")
    }

    /// One line for each of the node's runs.
    pub fn runs_jsonl(&self) -> PathBuf {
        self.data_dir.join("runs.jsonl")
    }

    /// The directory of the node's `zebrad.log` and its rotated files.
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// zebrad's output, rotated by the supervisor.
    pub fn zebrad_log(&self) -> PathBuf {
        self.log_dir.join("zebrad.log")
    }

    /// Creates the node's directories: config, data, log and the RPC
    /// cookie's.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        for dir in [
            self.config_dir.as_path(),
            self.data_dir.as_path(),
            self.log_dir.as_path(),
            &self.rpc_cookie_dir(),
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn every_path_is_distinct_and_under_a_base_dir() {
        let paths = Paths::under("/root");
        let node = paths.launcher_node();
        let all = [
            node.zebrad_config(),
            node.zebrad_config_backup(),
            node.zebrad_config_before_reset(),
            node.zebrad_config_abandoned(),
            node.pending_apply_marker(),
            paths.settings_file(),
            node.pidfile(),
            node.rpc_cookie_dir(),
            node.rpc_cookie_file(),
            node.default_state_dir(),
            node.history_dir(),
            node.node_json(),
            node.runs_jsonl(),
            paths.sidecar_dir(),
            paths.zeal_history_dir(),
            paths.machine_history_dir(),
            paths.geoip_dir(),
            node.zebrad_log(),
            paths.launcher_log(),
        ];
        let distinct: BTreeSet<_> = all.iter().collect();
        assert_eq!(distinct.len(), all.len(), "paths collide: {all:?}");
        for path in &all {
            assert!(
                path.starts_with(paths.config_dir())
                    || path.starts_with(paths.data_dir())
                    || path.starts_with(paths.log_dir()),
                "{path:?} is outside the base directories"
            );
        }
    }

    #[test]
    fn a_node_folder_holds_all_of_its_files_and_nothing_of_the_launcher() {
        let paths = Paths::under("/root");
        let id = NodeId::new("zebrad-testnet").expect("valid id");
        let node = paths.node_folder(&id);
        let folder = paths.data_dir().join("nodes").join("zebrad-testnet");
        for path in [
            node.zebrad_config(),
            node.zebrad_config_backup(),
            node.zebrad_config_before_reset(),
            node.zebrad_config_abandoned(),
            node.pending_apply_marker(),
            node.pidfile(),
            node.rpc_cookie_file(),
            node.default_state_dir(),
            node.history_dir(),
            node.node_json(),
            node.runs_jsonl(),
            node.zebrad_log(),
        ] {
            assert!(path.starts_with(&folder), "{path:?}");
        }
        let first = paths.launcher_node();
        // Zeal's and the computer's histories and the GeoIP folder are in no node's folder.
        for path in [
            paths.zeal_history_dir(),
            paths.machine_history_dir(),
            paths.geoip_dir(),
        ] {
            assert!(!path.starts_with(paths.nodes_dir()), "{path:?}");
            assert!(!path.starts_with(first.history_dir()), "{path:?}");
        }
        assert_ne!(node.history_dir(), first.history_dir());
        assert_ne!(node.rpc_cookie_dir(), first.rpc_cookie_dir());
        assert_ne!(node.default_state_dir(), first.default_state_dir());
        assert!(
            !node
                .default_state_dir()
                .starts_with(first.default_state_dir())
        );
    }

    #[test]
    fn the_log_folder_of_a_node_holds_its_zebrad_log() {
        let paths = Paths::under("/root");
        let id = NodeId::new("zebrad-testnet").expect("valid id");
        let later = paths.node_folder(&id);
        let folder = paths.log_folder(Some(&later));
        assert_eq!(folder, paths.nodes_dir().join("zebrad-testnet"));
        assert_eq!(later.zebrad_log().parent(), Some(folder));
        assert_ne!(folder, paths.log_dir());

        // The first node's log is beside the launcher's, and without a node
        // the launcher's log folder opens.
        let first = paths.launcher_node();
        assert_eq!(paths.log_folder(Some(&first)), paths.log_dir());
        assert_eq!(paths.log_folder(None), paths.log_dir());
        assert_eq!(paths.launcher_log().parent(), Some(paths.log_dir()));
    }

    /// A sidecar file name as the OS names the copy: `.exe` on Windows.
    fn bin(name: &str) -> String {
        format!("{name}{}", std::env::consts::EXE_SUFFIX)
    }

    #[test]
    fn old_sidecar_copies_go_in_every_channel() {
        let root = tempfile::tempdir().expect("tempdir is writable");
        let paths = Paths::under(root.path());
        let copy = |channel: &str, version: &str| {
            let dir = paths.sidecar_dir().join(channel).join(version);
            std::fs::create_dir_all(&dir).expect("a copy");
            std::fs::write(dir.join(bin("zeal-zebrad")), b"zebrad").expect("its binary");
            dir
        };
        let current = "0.2.0";
        let stable = copy("stable", current);
        let beta = copy("beta", current);
        // Left by the launcher before an update; no node uses beta or
        // nightly any more, so they are never resolved again.
        let old = [
            copy("stable", "0.1.0"),
            copy("beta", "0.1.0"),
            copy("nightly", "0.1.0"),
        ];

        paths.remove_old_sidecar_copies(&stable);

        assert!(stable.join(bin("zeal-zebrad")).is_file());
        assert!(
            beta.join(bin("zeal-zebrad")).is_file(),
            "another channel's copy stays"
        );
        for dir in old {
            assert!(!dir.exists(), "{dir:?} is left behind");
        }
        // Nothing to do, and no sidecar folder at all, are fine.
        paths.remove_old_sidecar_copies(&stable);
        let empty = Paths::under(root.path().join("none"));
        empty.remove_old_sidecar_copies(&empty.sidecar_dir().join("stable").join(current));
    }

    #[test]
    fn a_data_folder_inside_the_sidecar_folder_keeps_its_chain_state() {
        let root = tempfile::tempdir().expect("tempdir is writable");
        let paths = Paths::under(root.path());
        let current = paths.sidecar_dir().join("stable").join("0.2.0");
        std::fs::create_dir_all(&current).expect("a copy");
        std::fs::write(current.join(bin("zeal-zebrad")), b"zebrad").expect("its binary");
        let old = paths.sidecar_dir().join("beta").join("0.1.0");
        std::fs::create_dir_all(&old).expect("an old copy");
        std::fs::write(old.join(bin("zeal-zebrad-beta")), b"zebrad").expect("its binary");
        let crashed = format!(".{}.tmp", bin("zeal-zebrad-beta"));
        std::fs::write(old.join(crashed), b"zeb").expect("a crashed copy");
        // Data folders chosen as `sidecar/stable`, `sidecar/beta/mine`
        // and `sidecar` itself: zebrad's state goes in `<data>/state`.
        let states = [
            paths.sidecar_dir().join("stable").join("state"),
            paths.sidecar_dir().join("beta").join("mine").join("state"),
            paths.sidecar_dir().join("state"),
        ];
        for state in &states {
            let db = state.join("v27").join("mainnet");
            std::fs::create_dir_all(&db).expect("a chain state");
            std::fs::write(db.join("CURRENT"), b"MANIFEST").expect("its database");
        }

        paths.remove_old_sidecar_copies(&current);

        assert!(current.join(bin("zeal-zebrad")).is_file());
        assert!(!old.exists(), "the old copy is left behind");
        for state in &states {
            assert!(
                state.join("v27").join("mainnet").join("CURRENT").is_file(),
                "{state:?} lost its chain state"
            );
        }
    }

    #[test]
    fn ensure_dirs_names_the_directory_it_could_not_create() {
        let root = tempfile::tempdir().expect("tempdir is writable");
        let blocker = root.path().join("blocker");
        std::fs::write(&blocker, b"").expect("a file in the way");

        // A roaming config folder that cannot be made, beside a fine data
        // folder.
        let paths = Paths::new(
            blocker.join("config"),
            root.path().join("data"),
            root.path().join("logs"),
        );
        let err = paths.ensure_dirs().expect_err("the file is in the way");
        assert_eq!(err.dir, blocker.join("config"));
        assert!(err.to_string().contains("blocker"), "{err}");

        // A log folder elsewhere (macOS: ~/Library/Logs).
        let paths = Paths::new(
            root.path().join("config"),
            root.path().join("data"),
            blocker.join("logs"),
        );
        let err = paths.ensure_dirs().expect_err("the file is in the way");
        assert_eq!(err.dir, blocker.join("logs"));
        assert!(paths.config_dir().is_dir());
        assert!(paths.data_dir().is_dir());
    }

    #[test]
    fn ensure_dirs_creates_the_layout() {
        let root = tempfile::tempdir().expect("tempdir is writable");
        let paths = Paths::under(root.path());
        paths.ensure_dirs().expect("directories are created");
        for dir in [
            paths.config_dir().to_path_buf(),
            paths.data_dir().to_path_buf(),
            paths.log_dir().to_path_buf(),
            paths.launcher_node().rpc_cookie_dir(),
            paths.sidecar_dir(),
        ] {
            assert!(dir.is_dir(), "{dir:?} was not created");
        }
        // Creating the layout twice is fine.
        paths
            .ensure_dirs()
            .expect("existing directories are accepted");
    }

    #[test]
    fn sidecar_cleanup_recognizes_pid_suffixed_temp_files() {
        let exe = std::env::consts::EXE_SUFFIX;
        assert!(is_sidecar_file(OsStr::new(&format!("zeal-zebrad{exe}"))));
        assert!(is_sidecar_file(OsStr::new(&format!(
            ".zeal-zebrad{exe}.tmp"
        ))));
        assert!(is_sidecar_file(OsStr::new(&format!(
            ".zeal-zebrad{exe}.4242.0.tmp"
        ))));
        assert!(is_sidecar_file(OsStr::new(&format!(
            ".zeal-zebrad-nightly{exe}.99.12.tmp"
        ))));
        assert!(!is_sidecar_file(OsStr::new("zebrad.toml")));
        assert!(!is_sidecar_file(OsStr::new(&format!(
            ".zeal-zebrad{exe}.evil.tmp"
        ))));
    }
}
