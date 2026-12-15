//! The Alerts task's files (docs/ALERTS.md, "Files"): `alerts.json`, what the rules remember
//! and the newest alerts, replaced whole through a temporary file; and `events.jsonl`, every
//! alert a JSON line, moved to `events.jsonl.1` before it passes [`ROTATE_AT`].

use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

use launcher_types::alerts::Alert;
use serde::{Deserialize, Serialize};

use super::rules::RuleState;
use crate::fsutil::write_atomic;

/// The size `events.jsonl` is rotated at: 5 MB.
pub const ROTATE_AT: u64 = 5_000_000;
/// The most bytes of `alerts.json` read: its state stays far below, at 8 nodes.
const MAX_SAVED: u64 = 4 << 20;
/// The format of `alerts.json`; a file of another version starts empty.
const VERSION: u32 = 1;

/// `alerts.json`.
#[derive(Debug, Default, Deserialize)]
pub struct Saved {
    version: u32,
    pub rules: RuleState,
    /// The newest alerts, oldest first, with their `detail`.
    pub recent: Vec<Alert>,
}

/// `alerts.json` as it is written.
#[derive(Serialize)]
struct Saving<'a> {
    version: u32,
    rules: &'a RuleState,
    recent: &'a [Alert],
}

/// The bytes of `alerts.json` for `rules` and `recent`.
pub fn encode(rules: &RuleState, recent: &[Alert]) -> Vec<u8> {
    let saving = Saving {
        version: VERSION,
        rules,
        recent,
    };
    serde_json::to_vec(&saving).expect("the state's maps have string keys, so it serializes")
}

/// `alerts.json` at `path`, of at most [`MAX_SAVED`] bytes. A missing file is empty; one that
/// cannot be read, is too large, is not JSON or is of another version is empty too, with a
/// warning.
pub fn load(path: &Path) -> Saved {
    let mut bytes = Vec::new();
    let read = fs::File::open(path).and_then(|f| f.take(MAX_SAVED + 1).read_to_end(&mut bytes));
    let why = match read {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Saved::default(),
        Err(err) => err.to_string(),
        Ok(len) if u64::try_from(len).map_or(true, |len| len > MAX_SAVED) => {
            format!("over {MAX_SAVED} bytes")
        }
        Ok(_) => match serde_json::from_slice::<Saved>(&bytes) {
            Ok(saved) if saved.version == VERSION => return saved,
            Ok(saved) => format!("version {}, not {VERSION}", saved.version),
            Err(err) => err.to_string(),
        },
    };
    tracing::warn!(path = %path.display(), why, "the alerts' state cannot be read; it starts empty");
    Saved::default()
}

/// Replaces `path` with `bytes` through a temporary file, creating its folder: `alerts.json`
/// ([`encode`]), the Notifier's `outbox.json` and follow mode's `follow.json`.
pub fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    folder(path)?;
    write_atomic(path, bytes)
}

/// Appends `alerts` to `events.jsonl` at `path`, a JSON line each, after moving it over
/// `<path>.1` if they would take it past `rotate_at`.
pub fn append(path: &Path, alerts: &[Alert], rotate_at: u64) -> io::Result<()> {
    if alerts.is_empty() {
        return Ok(());
    }
    let mut lines = Vec::new();
    for alert in alerts {
        serde_json::to_writer(&mut lines, alert)?;
        lines.push(b'\n');
    }
    folder(path)?;
    let size = fs::metadata(path).map_or(0, |meta| meta.len());
    let adding = u64::try_from(lines.len()).unwrap_or(u64::MAX);
    if size > 0 && size.saturating_add(adding) > rotate_at {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        fs::rename(path, old)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&lines)
}

/// Creates the folder of `path`, `<data>/zeal`, which the Recorder may not have made yet.
fn folder(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), fs::create_dir_all)
}

#[cfg(test)]
mod tests {
    use launcher_types::{NodeId, alerts::AlertKind};

    use super::*;

    fn alert(text: &str) -> Alert {
        Alert {
            at: 1_765_000_000,
            kind: AlertKind::Stalled,
            network: None,
            node: None,
            text: text.to_owned(),
            detail: Some("what the node said".to_owned()),
        }
    }

    /// The state and the newest alerts, `detail` included, come back as they were saved.
    #[test]
    fn a_saved_state_loads_back() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("zeal").join("alerts.json");
        let mut rules = RuleState::default();
        rules.open.insert("stalled/alpha".to_owned());
        let alpha = NodeId::new("alpha").expect("a valid id");
        rules.sync.entry(alpha).or_default().first_started_at = 7;
        let recent = vec![alert("STALLED alpha")];
        save(&path, &encode(&rules, &recent)).expect("saved");
        let saved = load(&path);
        assert_eq!((saved.rules, saved.recent), (rules, recent));
    }

    /// A missing, corrupt, oversized or unknown file starts empty, and is left for the next
    /// save to replace.
    #[test]
    fn a_file_it_cannot_use_starts_empty() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("alerts.json");
        assert_eq!(load(&path).rules, RuleState::default());
        let big = vec![b' '; usize::try_from(MAX_SAVED + 1).expect("4 MiB fits a usize")];
        let unknown = br#"{"version":2,"rules":{"open":["stalled/alpha"]},"recent":[]}"#;
        for bytes in [&b"{\"version\":1,\"rules\":"[..], &big, unknown] {
            fs::write(&path, bytes).expect("written");
            let saved = load(&path);
            assert_eq!((saved.rules, saved.recent), (RuleState::default(), vec![]));
            assert_eq!(fs::read(&path).expect("kept"), bytes);
        }
    }

    /// `events.jsonl` is moved to `events.jsonl.1` before an append would take it past 5 MB, over
    /// the one there: one old file is kept.
    #[test]
    fn events_rotate_at_5_mb_keeping_one_old_file() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("zeal").join("events.jsonl");
        let old = dir.path().join("zeal").join("events.jsonl.1");
        let line = |text| {
            let mut line = serde_json::to_vec(&alert(text)).expect("serializes");
            line.push(b'\n');
            line
        };
        append(&path, &[alert("first")], ROTATE_AT).expect("appended");
        let mut full = fs::read(&path).expect("there");
        assert_eq!(full, line("first"));
        let five_mb = usize::try_from(ROTATE_AT).expect("5 MB fits a usize");
        full.resize(five_mb - line("second").len(), b'\n');
        fs::write(&path, &full).expect("filled");
        append(&path, &[alert("second")], ROTATE_AT).expect("appended");
        assert_eq!(fs::metadata(&path).expect("there").len(), ROTATE_AT);
        assert!(!old.exists(), "exactly 5 MB is not past it");
        append(&path, &[alert("third")], ROTATE_AT).expect("appended");
        assert_eq!(fs::read(&path).expect("there"), line("third"));
        let rotated = fs::read(&old).expect("rotated");
        assert!(rotated.starts_with(&line("first")) && rotated.ends_with(&line("second")));
        append(&path, &[alert("fourth")], 1).expect("appended");
        assert_eq!(fs::read(&old).expect("replaced"), line("third"));
        assert_eq!(fs::read(&path).expect("there"), line("fourth"));
    }
}
