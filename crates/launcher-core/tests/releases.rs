//! The releases task against a local fake release server: a release verified and kept, its
//! list revalidated with its ETag, tampered checksums rejected for good, failed downloads
//! retried later, the size and time bounds, and cleanup; and `window` over random lists.
//! Linux only, as releases are. The server plays Zakura's v1.9.1 from
//! `tests/fixtures/releases/fake-zakura-v1.9.1`, signed with the test minisign key.

#![cfg(target_os = "linux")]

#[path = "support/helpers.rs"]
mod support;

use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    clock,
    impls::ZAKURA,
    paths::Paths,
    releases::{
        self, GhRelease, InUse, ReleaseError, ReleaseSource, ReleasesConfig, ReleasesHandle,
        Verified, Verifier,
    },
};
use launcher_types::{NodeKind, ReleaseInfo, ReleaseState};
use support::within;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/releases/fake-zakura-v1.9.1"
);
/// The test key, `tests/fixtures/releases/test-minisign.pub`.
const TEST_KEY: &str = "RWRxyIKkd4MrNMJ97mZsBOhC8EV356zuGT7pcUT8X01CCloGWgcW6U2/";
const ETAG: &str = "\"list-1\"";
const DAY: u64 = 86_400;
const TAG: &str = "v1.9.1";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(FIXTURE).join(name)).expect("the fixture is committed")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

/// How the server answers for the archive.
#[derive(Clone, Copy)]
enum Archive {
    Good,
    /// No length, and zeros until the client goes.
    Endless,
    /// A length, ten bytes, then nothing.
    Stalls,
}

struct Site {
    list: String,
    sums: Vec<u8>,
    archive: Archive,
}

/// The requests for a release's files, and the list requests answered with 304.
#[derive(Clone, Default)]
struct Counts {
    downloads: Arc<AtomicUsize>,
    not_modified: Arc<AtomicUsize>,
}

async fn serve(site: Site) -> (SocketAddr, Counts) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("bound");
    let (site, counts) = (Arc::new(site), Counts::default());
    let served = counts.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream, site.clone(), served.clone()));
        }
    });
    (addr, counts)
}

async fn answer(mut stream: TcpStream, site: Arc<Site>, counts: Counts) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read_u8().await {
            Ok(byte) => head.push(byte),
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let path = head.split_whitespace().nth(1).unwrap_or_default();
    if path.contains("/releases/download/") {
        counts.downloads.fetch_add(1, Ordering::SeqCst);
    }
    let (status, extra, body) = if path.starts_with("/repos/zakura-core/zakura/releases") {
        if head.contains(&format!("if-none-match: {ETAG}")) {
            counts.not_modified.fetch_add(1, Ordering::SeqCst);
            ("304 Not Modified", String::new(), Vec::new())
        } else {
            let etag = format!("ETag: {ETAG}\r\n");
            ("200 OK", etag, site.list.clone().into_bytes())
        }
    } else if path.ends_with("/sha256sums.txt") {
        ("200 OK", String::new(), site.sums.clone())
    } else if path.ends_with("/sha256sums.txt.minisig") {
        ("200 OK", String::new(), fixture("SHA256SUMS.txt.minisig"))
    } else if path.ends_with(".tar.gz") {
        match site.archive {
            Archive::Good => ("200 OK", String::new(), fixture("zakurad-v1.9.1.tar.gz")),
            Archive::Endless => {
                let _ = (stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")).await;
                while stream.write_all(&[0; 64 * 1024]).await.is_ok() {}
                return;
            }
            Archive::Stalls => {
                let head = "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n0123456789";
                let _ = stream.write_all(head.as_bytes()).await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
                return;
            }
        }
    } else {
        ("404 Not Found", String::new(), Vec::new())
    };
    let len = body.len();
    let head =
        format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n{extra}\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
}

/// GitHub's list of `releases`, each `(tag, days ago)`, with Linux archives for both
/// architectures.
fn list(releases: &[(&str, u64)]) -> String {
    let releases: Vec<_> = (releases.iter())
        .map(|(tag, days)| {
            let published = UNIX_EPOCH + Duration::from_secs(now() - days * DAY);
            let assets = ["x86_64", "aarch64"].map(
                |arch| serde_json::json!({"name": format!("zakurad-{tag}-linux-{arch}.tar.gz")}),
            );
            serde_json::json!({
                "tag_name": tag,
                "draft": false,
                "prerelease": false,
                "published_at": clock::rfc3339(published),
                "body": "Release notes",
                "assets": assets,
            })
        })
        .collect();
    serde_json::to_string(&releases).expect("json")
}

fn site(archive: Archive) -> Site {
    Site {
        list: list(&[(TAG, 2), ("v1.9.0", 30)]),
        sums: fixture("SHA256SUMS.txt"),
        archive,
    }
}

/// Zakura's releases from `addr`, signed with the test key, on any CPU, kept under `root`.
fn config(root: &Path, addr: SocketAddr, in_use: InUse) -> ReleasesConfig {
    let source = ReleaseSource {
        verifier: Verifier::Minisign { key: TEST_KEY },
        needs_bmi2_adx: false,
        ..ZAKURA.release.clone()
    };
    ReleasesConfig {
        api: format!("http://{addr}"),
        downloads: format!("http://{addr}"),
        sources: vec![(NodeKind::Zakura, source)],
        ..ReleasesConfig::new(&Paths::under(root), watch::channel(in_use).1)
    }
}

fn release(handle: &ReleasesHandle, tag: &str) -> Option<ReleaseInfo> {
    let releases = handle.watch().borrow().clone();
    releases.iter().find(|release| release.tag == tag).cloned()
}

/// What `<data>/programs` and `<data>/programs/zakura` hold.
fn kept(root: &Path) -> Vec<String> {
    let programs = Paths::under(root).programs_dir();
    let names = |dir: &Path| -> Vec<String> {
        (std::fs::read_dir(dir).into_iter().flatten().flatten())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    };
    let mut kept = names(&programs);
    kept.extend(names(&programs.join("zakura")));
    kept.sort();
    kept
}

#[tokio::test]
async fn a_release_is_verified_kept_and_its_list_revalidated() {
    let (addr, counts) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr, InUse::new()));

    let program = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    let program = program.expect("the release verifies");
    let folder = Paths::under(root.path())
        .programs_dir()
        .join("zakura")
        .join(TAG);
    assert_eq!(program, folder.join("zakurad"));
    let record = Verified::read(&folder).expect("verified.json");
    let sums = String::from_utf8(fixture("SHA256SUMS.txt")).expect("text");
    assert!(sums.starts_with(&record.archive_sha256), "{record:?}");
    assert_eq!(record.size, 31, "the fake program's script");
    assert_eq!(
        kept(root.path()),
        ["v1.9.1", "zakura"],
        "no temporary folder"
    );
    assert_eq!(handle.cached(NodeKind::Zakura, TAG), Some(program.clone()));

    // Kept, so fetching it again asks nothing of the server.
    let downloads = counts.downloads.load(Ordering::SeqCst);
    let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    assert_eq!(again, Ok(program));
    assert_eq!(counts.downloads.load(Ordering::SeqCst), downloads);

    // The second list request sends the ETag back, and the 304 keeps the list.
    within(handle.refresh()).await;
    within(handle.refresh()).await;
    assert!(counts.not_modified.load(Ordering::SeqCst) >= 1);
    let fetched = release(&handle, TAG).expect("listed");
    assert!(matches!(fetched.state, ReleaseState::Verified { .. }));
    assert!(fetched.in_window);
    assert!(fetched.published_at.abs_diff(now() - 2 * DAY) <= 5);
    let older = release(&handle, "v1.9.0").expect("listed");
    assert_eq!((older.in_window, older.state), (true, ReleaseState::Listed));
}

#[tokio::test]
async fn tampered_checksums_are_rejected_and_never_fetched_again() {
    let mut site = site(Archive::Good);
    site.sums[0] ^= 1;
    let (addr, counts) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr, InUse::new()));

    let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    let Err(ReleaseError::Rejected(why)) = fetched else {
        panic!("tampered checksums: {fetched:?}");
    };
    assert!(why.contains("does not verify"), "{why}");
    let state = release(&handle, TAG).expect("listed").state;
    assert_eq!(state, ReleaseState::Rejected { why: why.clone() });

    let downloads = counts.downloads.load(Ordering::SeqCst);
    let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    assert_eq!(again, Err(ReleaseError::Rejected(why)));
    assert_eq!(counts.downloads.load(Ordering::SeqCst), downloads);
    assert!(kept(root.path()).is_empty(), "{:?}", kept(root.path()));
}

#[tokio::test]
async fn a_failed_download_is_retried_after_5_then_30_minutes() {
    // A port nothing listens on any more.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port");
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr, InUse::new()));

    for wait in [5 * 60, 30 * 60] {
        let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        assert!(
            matches!(fetched, Err(ReleaseError::Failed(_))),
            "{fetched:?}"
        );
        let state = release(&handle, TAG).expect("listed").state;
        let ReleaseState::Failed {
            retry_at: Some(retry_at),
            ..
        } = state
        else {
            panic!("{state:?}");
        };
        let expected = now() + wait;
        assert!(
            retry_at.abs_diff(expected) <= 5,
            "{retry_at} for {expected}"
        );
    }
}

#[tokio::test]
async fn an_oversize_or_slow_download_fails_and_leaves_nothing() {
    for (archive, expected) in [(Archive::Endless, "over 1 MiB"), (Archive::Stalls, "2 s")] {
        let (addr, _) = serve(site(archive)).await;
        let root = tempfile::tempdir().expect("tempdir");
        let config = ReleasesConfig {
            max_download: 1024 * 1024,
            download_timeout: Duration::from_secs(2),
            ..config(root.path(), addr, InUse::new())
        };
        let handle = releases::spawn(config);
        let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        let Err(ReleaseError::Failed(why)) = fetched else {
            panic!("{expected}: {fetched:?}");
        };
        assert!(why.contains(expected), "{why}");
        assert!(kept(root.path()).is_empty(), "{:?}", kept(root.path()));
    }
}

#[tokio::test]
async fn cleanup_keeps_the_window_and_what_a_node_uses() {
    let mut site = site(Archive::Good);
    site.list = list(&[(TAG, 2), ("v1.9.0", 30), ("v1.1.0", 300), ("v1.0.0", 400)]);
    let (addr, _) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let programs = Paths::under(root.path()).programs_dir().join("zakura");
    for tag in ["v1.0.0", "v1.1.0"] {
        let record = Verified {
            sha256: "00".repeat(32),
            size: 1,
            archive_sha256: "00".repeat(32),
            commit: None,
            bundle_digest: "00".repeat(32),
            verified_at: 0,
        };
        std::fs::create_dir_all(programs.join(tag)).expect("mkdir");
        let json = serde_json::to_vec(&record).expect("json");
        std::fs::write(programs.join(tag).join("verified.json"), json).expect("write");
    }
    let in_use = InUse::from([(NodeKind::Zakura, "v1.0.0".to_owned())]);
    let handle = releases::spawn(config(root.path(), addr, in_use));

    within(handle.refresh()).await;
    assert_eq!(kept(root.path()), ["v1.0.0", "zakura"]);
    let used = release(&handle, "v1.0.0").expect("kept");
    assert!(matches!(used.state, ReleaseState::Verified { .. }));
    assert!(!used.in_window);
    assert_eq!(release(&handle, "v1.1.0"), None);
}

/// SplitMix64 (Steele, Lea and Flood 2014): seeded, so a failure replays.
struct SplitMix64(u64);

impl SplitMix64 {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

/// The numbers of a `vX.Y.Z` tag, written independently of the product's.
fn semver(tag: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<u64> = (tag.strip_prefix('v')?.split('.'))
        .map(|part| {
            part.parse()
                .ok()
                .filter(|_| part.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect::<Option<_>>()?;
    match parts[..] {
        [a, b, c] => Some((a, b, c)),
        _ => None,
    }
}

#[test]
fn the_window_holds_only_the_newest_stable_releases() {
    let mut rng = SplitMix64(0x5EED_0011);
    let now = 1_800_000_000;
    for _ in 0..2_000 {
        let count = rng.below(12);
        // Each release with its age in days.
        let rels: Vec<(GhRelease, u64)> = (0..count)
            .map(|_| {
                let (a, b, c) = (rng.below(3), rng.below(4), rng.below(3));
                let tag_name = match rng.below(5) {
                    0 => format!("v{a}.{b}.{c}-beta.{}", rng.below(3)),
                    1 => format!("{a}.{b}.{c}"),
                    _ => format!("v{a}.{b}.{c}"),
                };
                let days = rng.below(200);
                let published = UNIX_EPOCH + Duration::from_secs(now - days * DAY);
                let release = GhRelease {
                    tag_name,
                    draft: rng.below(5) == 0,
                    prerelease: rng.below(5) == 0,
                    published_at: Some(clock::rfc3339(published)),
                    assets: Vec::new(),
                };
                (release, days)
            })
            .collect();
        let retired: BTreeSet<String> = (rels.iter())
            .filter(|_| rng.below(6) == 0)
            .map(|(release, _)| release.tag_name.clone())
            .collect();
        let keep = usize::try_from(rng.below(4)).expect("below 4");
        let list: Vec<GhRelease> = rels.iter().map(|(release, _)| release.clone()).collect();
        let window = releases::window(&list, now, keep, 120, &retired);

        let eligible = |(release, days): &(GhRelease, u64)| {
            !release.draft
                && !release.prerelease
                && !retired.contains(&release.tag_name)
                && *days <= 120
                && semver(&release.tag_name).is_some()
        };
        assert!(window.len() <= keep, "{window:?}");
        for tag in &window {
            assert!(
                rels.iter().any(|r| &r.0.tag_name == tag && eligible(r)),
                "{tag} in {rels:?}, retired {retired:?}"
            );
        }
        let versions: Vec<_> = window.iter().filter_map(|tag| semver(tag)).collect();
        assert!(
            versions.windows(2).all(|pair| pair[0] > pair[1]),
            "{window:?}"
        );
        // The newest eligible ones, as many as `keep` allows.
        let all: BTreeSet<_> = (rels.iter().filter(|r| eligible(r)))
            .filter_map(|(release, _)| semver(&release.tag_name))
            .collect();
        let expected: Vec<_> = all.iter().rev().take(keep).copied().collect();
        assert_eq!(versions, expected, "{rels:?}, retired {retired:?}");
    }
}
