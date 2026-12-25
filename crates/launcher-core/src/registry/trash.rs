//! The chain states removals are deleting, kept in `deleting.json` ([`Paths::deleting_file`])
//! from before a removal leaves the list until its deletion ends. A quit, a crash or a locked
//! file can cut a deletion short once the state was moved aside to `state.deleting`; when the
//! node had a data folder of its own choosing, no listed node names that folder any more, and
//! the next launch finds the trash only here ([`super::sweep_trash`]).

use std::{io, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{fsutil, paths::Paths};

/// A chain state a removal is deleting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Trash {
    /// The node's chain state, whose `state.deleting` holds what is left of it
    /// ([`crate::firstrun::trash_dir`]).
    pub state: PathBuf,
    /// The node's data roots, the only folders its trash may be emptied in.
    pub roots: Vec<PathBuf>,
    /// Which entry this is within the launch, so a sweep that ends takes out only the entries
    /// it swept, not one of the same state a later removal added. Not saved.
    #[serde(skip)]
    pub id: u64,
}

/// The entries of `deleting.json`, numbered from 1; none when it is missing, and none, logged,
/// when it does not read.
pub(super) fn load(paths: &Paths) -> Vec<Trash> {
    let file = paths.deleting_file();
    let mut entries: Vec<Trash> = match std::fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            tracing::warn!(%err, file = %file.display(), "could not read the deletions under way");
            Vec::new()
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            tracing::warn!(%err, file = %file.display(), "could not read the deletions under way");
            Vec::new()
        }
    };
    for (id, entry) in (1..).zip(&mut entries) {
        entry.id = id;
    }
    entries
}

/// Saves `entries` to `deleting.json`, off the async runtime.
pub(super) async fn save(paths: &Paths, entries: &[Trash]) -> io::Result<()> {
    let file = paths.deleting_file();
    // A path that is not UTF-8 does not serialize.
    let json = serde_json::to_vec_pretty(entries).map_err(io::Error::other)?;
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        fsutil::write_atomic(&file, &json)
    })
    .await
    .map_err(io::Error::other)?
}
