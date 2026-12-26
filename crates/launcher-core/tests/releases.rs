//! The releases task against a local fake release server: a release verified and kept, its
//! list revalidated with its ETag, downloaded again once it went or changed, tampered checksums
//! rejected for good, Zebra's real Sigstore-signed checksums verified through the task with an
//! oversize bundle refused and a clock-skew error left to retry, a program that does not run
//! here unsupported, as a release not published
//! or not signed is, failed downloads a node uses retried later, a refresh whose list is not
//! fetched saying why and fetched again 5 minutes later, a list refresh or a retry that
//! came due while the computer slept run soon after it wakes, the size bound, a stalled
//! download failing and a slow one finishing, and cleanup; `window` over random lists; and the
//! registry's
//! nodes on a release: fetched when Zeal opens, started after its download, that start ended by
//! a stop, not spawned again when the program changed since but downloaded again by a start,
//! kept running when a restart's release cannot be had, given the release saved while it ran
//! before a config apply's restart, its status naming that release while it downloads, and no
//! longer once the node stops meanwhile, removed with its release, and retiring
//! it at their end of support. Linux only, as releases are. The server plays Zakura's v1.9.1
//! from `tests/fixtures/releases/fake-zakura-v1.9.1`, signed with the test minisign key, whose
//! program runs fake-zebrad, or from a folder beside it whose program does not.

#![cfg(target_os = "linux")]

#[path = "support/helpers.rs"]
mod support;

use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    clock,
    geo::Sending,
    impls::{self, ZAKURA},
    monitor::Cadence,
    nodes::NodeSpec,
    paths::Paths,
    policy::RevivePolicy,
    registry::{self, NodeHandle, RegistryConfig, RegistryHandle},
    releases::{
        self, GhRelease, InUse, ReleaseError, ReleaseSource, ReleasesConfig, ReleasesHandle,
        Verified, Verifier,
    },
    settings::SettingsStore,
    supervisor::StartOptions,
};
use launcher_types::{
    ExitClass, Network, NodeDraft, NodeKind, NodePort, NodeProgram, NodeUpdate, Phase, ReleaseInfo,
    ReleaseState, Settings, Status,
};
use reqwest_tls::{
    Body, RequestBuilder, StatusCode,
    header::{ETAG as ETAG_HEADER, IF_NONE_MATCH},
};
use support::{LIMIT, contains, fake_zebrad, free_ports, wait_status, within};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/releases");
/// The release whose program runs fake-zebrad.
const RUNS: &str = "fake-zakura-v1.9.1";
/// The test key, `tests/fixtures/releases/test-minisign.pub`.
const TEST_KEY: &str = "RWRxyIKkd4MrNMJ97mZsBOhC8EV356zuGT7pcUT8X01CCloGWgcW6U2/";
const ETAG: &str = "\"list-1\"";
const DAY: u64 = 86_400;
const TAG: &str = "v1.9.1";

/// The file `name` of the release in fixture folder `dir`.
fn fixture(dir: &str, name: &str) -> Vec<u8> {
    std::fs::read(Path::new(FIXTURES).join(dir).join(name)).expect("the fixture is committed")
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
    /// The good one with a byte changed, beside the checksums signed for the good one.
    Altered,
    /// No length, and zeros until the client goes.
    Endless,
    /// A length, ten bytes, then nothing.
    Stalls,
    /// The good one, a byte every 15 ms: over 3 s, while bytes keep arriving.
    Slow,
}

struct Site {
    /// The fixture folder whose signature and tarball are served.
    dir: &'static str,
    list: String,
    sums: Vec<u8>,
    archive: Archive,
    /// While set, a release's files answer 503, as GitHub's in an outage.
    offline: Arc<AtomicBool>,
    /// How many list requests, the first ones, GitHub refuses with 403, as its rate limit does.
    refuse_lists: AtomicUsize,
}

/// The requests for a release's files, the list requests, and those answered with 304.
#[derive(Clone, Default)]
struct Counts {
    downloads: Arc<AtomicUsize>,
    lists: Arc<AtomicUsize>,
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
    let revalidated = head.contains(&format!("if-none-match: {ETAG}"));
    let Some((status, etag, body)) = reply(&site, &counts, path, revalidated) else {
        return stream_archive(stream, &site).await;
    };
    let reason = (StatusCode::from_u16(status).ok())
        .and_then(|status| status.canonical_reason())
        .unwrap_or_default();
    let extra = etag
        .map(|etag| format!("ETag: {etag}\r\n"))
        .unwrap_or_default();
    let len = body.len();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {len}\r\nConnection: close\r\n{extra}\r\n"
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
}

/// The site's answer to a request for `path` (lowercase), which sent the list's ETag back if
/// `revalidated`: its status, ETag and body, or `None` for an archive that [`stream_archive`]
/// answers.
fn reply(
    site: &Site,
    counts: &Counts,
    path: &str,
    revalidated: bool,
) -> Option<(u16, Option<&'static str>, Vec<u8>)> {
    if path.contains("/releases/download/") {
        counts.downloads.fetch_add(1, Ordering::SeqCst);
    }
    let offline = site.offline.load(Ordering::SeqCst) && path.contains("/releases/download/");
    Some(if offline {
        (503, None, Vec::new())
    } else if path.starts_with("/repos/zakura-core/zakura/releases") {
        counts.lists.fetch_add(1, Ordering::SeqCst);
        let refused = (site.refuse_lists)
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if refused {
            (403, None, Vec::new())
        } else if revalidated {
            counts.not_modified.fetch_add(1, Ordering::SeqCst);
            (304, None, Vec::new())
        } else {
            (200, Some(ETAG), site.list.clone().into_bytes())
        }
    } else if !path.contains("/v1.9.1/") {
        // Only v1.9.1 was published.
        (404, None, Vec::new())
    } else if path.ends_with("/sha256sums.txt") {
        (200, None, site.sums.clone())
    } else if path.ends_with("/sha256sums.txt.minisig") {
        (200, None, fixture(site.dir, "SHA256SUMS.txt.minisig"))
    } else if path.ends_with(".tar.gz") {
        match site.archive {
            Archive::Good | Archive::Altered => {
                let mut archive = fixture(site.dir, "zakurad-v1.9.1.tar.gz");
                if matches!(site.archive, Archive::Altered) {
                    archive[100] ^= 1;
                }
                (200, None, archive)
            }
            Archive::Endless | Archive::Stalls | Archive::Slow => return None,
        }
    } else {
        (404, None, Vec::new())
    })
}

/// The archive of a site whose archive is [`Archive::Endless`], [`Archive::Stalls`] or
/// [`Archive::Slow`].
async fn stream_archive(mut stream: TcpStream, site: &Site) {
    match site.archive {
        Archive::Good | Archive::Altered => unreachable!("answered whole by `reply`"),
        Archive::Endless => {
            let _ = (stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")).await;
            while stream.write_all(&[0; 64 * 1024]).await.is_ok() {}
        }
        Archive::Stalls => {
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n0123456789";
            let _ = stream.write_all(head.as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        Archive::Slow => {
            let archive = fixture(site.dir, "zakurad-v1.9.1.tar.gz");
            let len = archive.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n");
            let _ = stream.set_nodelay(true);
            let _ = stream.write_all(head.as_bytes()).await;
            for byte in archive {
                tokio::time::sleep(Duration::from_millis(15)).await;
                if stream.write_all(&[byte]).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The sites that paused-clock test `N` answers within the runtime, as [`within_runtime`] does.
static IN_RUNTIME: [OnceLock<(Site, Counts)>; 2] = [const { OnceLock::new() }; 2];

/// Serves `site` to test `N`'s releases task within the runtime, not over a socket: a paused
/// clock moves on whenever the runtime waits, and a byte on its way through a socket may arrive
/// after the clock passed a time limit, or the test's deadline. Only whole answers: no archive
/// that [`stream_archive`] sends.
fn serve_in_runtime<const N: usize>(root: &Path, site: Site) -> (ReleasesConfig, Counts) {
    let (_, counts) = IN_RUNTIME[N].get_or_init(|| (site, Counts::default()));
    let config = ReleasesConfig {
        send: within_runtime::<N>,
        ..config(root, ([192, 0, 2, 1], 80).into())
    };
    (config, counts.clone())
}

/// Test `N`'s site's answer to `get`, at once.
fn within_runtime<const N: usize>(get: RequestBuilder) -> Sending {
    let (site, counts) = IN_RUNTIME[N].get().expect("the test serves its site");
    let request = get.build().expect("a request");
    let path = request.url().path().to_ascii_lowercase();
    let revalidated = (request.headers().get(IF_NONE_MATCH)).is_some_and(|etag| etag == ETAG);
    let (status, etag, body) = reply(site, counts, &path, revalidated).expect("a whole answer");
    let mut response = http::Response::builder().status(status);
    if let Some(etag) = etag {
        response = response.header(ETAG_HEADER, etag);
    }
    let response = response.body(Body::from(body)).expect("a response");
    let response = reqwest_tls::Response::from(response);
    Box::pin(async { Ok(response) })
}

/// GitHub's list of `releases`, each `(tag, days ago)`, with Linux archives for both
/// architectures and the signed checksums.
fn list(releases: &[(&str, u64)]) -> String {
    let releases: Vec<_> = (releases.iter())
        .map(|(tag, days)| {
            let published = UNIX_EPOCH + Duration::from_secs(now() - days * DAY);
            let assets: Vec<_> = ["x86_64", "aarch64"]
                .map(|arch| format!("zakurad-{tag}-linux-{arch}.tar.gz"))
                .into_iter()
                .chain(["SHA256SUMS.txt".into(), "SHA256SUMS.txt.minisig".into()])
                .map(|name| serde_json::json!({ "name": name }))
                .collect();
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
        archive,
        ..site_of(RUNS)
    }
}

/// The release in fixture folder `dir`, as its project published it.
fn site_of(dir: &'static str) -> Site {
    Site {
        dir,
        list: list(&[(TAG, 2), ("v1.9.0", 30)]),
        sums: fixture(dir, "SHA256SUMS.txt"),
        archive: Archive::Good,
        offline: Arc::default(),
        refuse_lists: AtomicUsize::new(0),
    }
}

/// Zakura's releases from `addr`, signed with the test key, on any CPU, kept under `root`.
fn config(root: &Path, addr: SocketAddr) -> ReleasesConfig {
    let source = ReleaseSource {
        verifier: Verifier::Minisign { key: TEST_KEY },
        needs_bmi2_adx: false,
        ..ZAKURA.release.clone()
    };
    ReleasesConfig {
        api: format!("http://{addr}"),
        downloads: format!("http://{addr}"),
        sources: vec![(NodeKind::Zakura, source)],
        ..ReleasesConfig::new(&Paths::under(root))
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
    let handle = releases::spawn(config(root.path(), addr));

    let program = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    let program = program.expect("the release verifies");
    let folder = Paths::under(root.path())
        .programs_dir()
        .join("zakura")
        .join(TAG);
    assert_eq!(program, folder.join("zakurad"));
    let record = Verified::read(&folder).expect("verified.json");
    let sums = String::from_utf8(fixture(RUNS, "SHA256SUMS.txt")).expect("text");
    assert!(sums.starts_with(&record.archive_sha256), "{record:?}");
    assert_eq!(record.size, 147, "the fake program's script");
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
    within(handle.refresh()).await.expect("listed");
    within(handle.refresh()).await.expect("listed");
    assert!(counts.not_modified.load(Ordering::SeqCst) >= 1);
    let fetched = release(&handle, TAG).expect("listed");
    assert!(matches!(fetched.state, ReleaseState::Verified { .. }));
    assert!(fetched.in_window);
    assert!(fetched.published_at.abs_diff(now() - 2 * DAY) <= 5);
    let older = release(&handle, "v1.9.0").expect("listed");
    assert_eq!((older.in_window, older.state), (true, ReleaseState::Listed));
}

#[tokio::test]
async fn tampered_checksums_or_archive_are_rejected_and_never_fetched_again_by_this_zeal() {
    let mut checksums = site(Archive::Good);
    checksums.sums[0] ^= 1;
    for (site, expected) in [
        (checksums, "does not verify"),
        (site(Archive::Altered), "does not match its signed checksum"),
    ] {
        let (addr, counts) = serve(site).await;
        let root = tempfile::tempdir().expect("tempdir");
        let handle = releases::spawn(config(root.path(), addr));

        let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        let Err(ReleaseError::Rejected(why)) = fetched else {
            panic!("{expected}: {fetched:?}");
        };
        assert!(why.contains(expected), "{why}");
        let state = release(&handle, TAG).expect("listed").state;
        assert_eq!(state, ReleaseState::Rejected { why: why.clone() });

        let downloads = counts.downloads.load(Ordering::SeqCst);
        let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        assert_eq!(again, Err(ReleaseError::Rejected(why.clone())));
        assert_eq!(counts.downloads.load(Ordering::SeqCst), downloads);
        // Neither a temporary folder nor `zakura/v1.9.1`.
        assert!(kept(root.path()).is_empty(), "{:?}", kept(root.path()));

        // Nor after Zeal restarts: `releases.json` keeps the rejection.
        drop(handle);
        let handle = releases::spawn(config(root.path(), addr));
        let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        assert_eq!(again, Err(ReleaseError::Rejected(why.clone())));
        assert_eq!(counts.downloads.load(Ordering::SeqCst), downloads);

        // Another Zeal, which may know a newer Sigstore root, tries once more.
        drop(handle);
        let file = Paths::under(root.path()).releases_file();
        let stored = std::fs::read_to_string(&file).expect("stored");
        let zeal = format!("\"zeal\": \"{}\"", env!("CARGO_PKG_VERSION"));
        assert!(stored.contains(&zeal), "{stored}");
        let older = stored.replace(&zeal, "\"zeal\": \"0.0.1\"");
        std::fs::write(&file, older).expect("written");
        let handle = releases::spawn(config(root.path(), addr));
        let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        assert_eq!(again, Err(ReleaseError::Rejected(why)));
        assert!(counts.downloads.load(Ordering::SeqCst) > downloads);
    }
}

/// Zebra's v7.3.0, really signed with Sigstore (`tests/fixtures/releases/zebra-v7.3.0`).
const ZEBRA_TAG: &str = "v7.3.0";

/// This computer's archive name in Zebra's v7.3.0.
fn zebra_asset() -> String {
    let arch = std::env::consts::ARCH;
    format!("zebrad-7.3.0-{arch}-unknown-linux-gnu.tar.gz")
}

/// Serves Zebra's v7.3.0, published 2 days ago, from its real `SHA256SUMS` with `bundle` as its
/// Sigstore bundle, and a small archive that is not the one those checksums name. Counts the
/// archive's requests.
async fn serve_zebra(bundle: Vec<u8>) -> (SocketAddr, Arc<AtomicUsize>) {
    let published = UNIX_EPOCH + Duration::from_secs(now() - 2 * DAY);
    let assets: Vec<_> = [
        zebra_asset(),
        "SHA256SUMS".into(),
        "SHA256SUMS.sigstore.json".into(),
    ]
    .into_iter()
    .map(|name| serde_json::json!({ "name": name }))
    .collect();
    let list = serde_json::json!([{
        "tag_name": ZEBRA_TAG,
        "draft": false,
        "prerelease": false,
        "published_at": clock::rfc3339(published),
        "body": "Release notes",
        "assets": assets,
    }])
    .to_string();
    let files = Arc::new([
        (
            "/repos/ZcashFoundation/zebra/releases".to_owned(),
            list.into_bytes(),
        ),
        (
            format!("/ZcashFoundation/zebra/releases/download/{ZEBRA_TAG}/SHA256SUMS"),
            fixture("zebra-v7.3.0", "SHA256SUMS"),
        ),
        (
            format!(
                "/ZcashFoundation/zebra/releases/download/{ZEBRA_TAG}/SHA256SUMS.sigstore.json"
            ),
            bundle,
        ),
        (
            format!(
                "/ZcashFoundation/zebra/releases/download/{ZEBRA_TAG}/{}",
                zebra_asset()
            ),
            b"not the zebrad these checksums name".to_vec(),
        ),
    ]);
    let archives = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("bound");
    let counted = archives.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (files, counted) = (files.clone(), counted.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read_u8().await {
                        Ok(byte) => head.push(byte),
                        Err(_) => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let target = head.split_whitespace().nth(1).unwrap_or_default();
                let path = target.split('?').next().unwrap_or_default();
                if path.ends_with(".tar.gz") {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                let found = files.iter().find(|(served, _)| served == path);
                let (status, body) = found.map_or(("404 Not Found", &[][..]), |(_, body)| {
                    ("200 OK", body.as_slice())
                });
                let len = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
            });
        }
    });
    (addr, archives)
}

/// Zebra's releases, checked with Sigstore as the product checks them, from `addr`.
fn zebra_config(root: &Path, addr: SocketAddr) -> ReleasesConfig {
    ReleasesConfig {
        api: format!("http://{addr}"),
        downloads: format!("http://{addr}"),
        sources: vec![(NodeKind::Zebrad, impls::ZEBRAD.release.clone())],
        ..ReleasesConfig::new(&Paths::under(root))
    }
}

/// v7.3.0's listed state, as the releases task publishes it.
fn zebra_state(handle: &ReleasesHandle) -> ReleaseState {
    let releases = handle.watch().borrow().clone();
    (releases.iter())
        .find(|release| (release.kind, release.tag.as_str()) == (NodeKind::Zebrad, ZEBRA_TAG))
        .map(|release| release.state.clone())
        .expect("v7.3.0 is listed")
}

/// Zebra's real signed checksums pass Sigstore through the releases task; an archive that is not
/// the one they name is then rejected for good, and `releases.json` keeps why.
#[tokio::test]
async fn zebras_sigstore_signed_checksums_verify_and_a_wrong_archive_is_rejected() {
    assert_eq!(impls::ZEBRAD.release.verifier, Verifier::Sigstore);
    let bundle = fixture("zebra-v7.3.0", "SHA256SUMS.sigstore.json");
    let (addr, archives) = serve_zebra(bundle).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(zebra_config(root.path(), addr));
    within(handle.refresh()).await.expect("listed");

    let fetched = within(handle.fetch(NodeKind::Zebrad, ZEBRA_TAG)).await;
    let Err(ReleaseError::Rejected(why)) = fetched else {
        panic!("{fetched:?}");
    };
    let expected = format!("{} does not match its signed checksum", zebra_asset());
    assert_eq!(why, expected);
    assert_eq!(archives.load(Ordering::SeqCst), 1, "the signature verified");
    assert_eq!(
        zebra_state(&handle),
        ReleaseState::Rejected { why: why.clone() }
    );
    let stored =
        std::fs::read_to_string(Paths::under(root.path()).releases_file()).expect("releases.json");
    assert!(stored.contains(&expected), "{stored}");
    assert!(kept(root.path()).is_empty(), "{:?}", kept(root.path()));
}

/// A Sigstore bundle over the 64 KiB bound is not read whole, and the archive is never asked for.
/// The bound fires while the answer is read, as a failed download tried again later: a release
/// is only rejected for good on what was read and checked.
#[tokio::test]
async fn a_sigstore_bundle_over_the_bound_is_refused_before_the_archive() {
    let mut bundle = fixture("zebra-v7.3.0", "SHA256SUMS.sigstore.json");
    bundle.resize(releases::verify::MAX_SIGNED + 1, b' ');
    let (addr, archives) = serve_zebra(bundle).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(zebra_config(root.path(), addr));
    within(handle.refresh()).await.expect("listed");

    let fetched = within(handle.fetch(NodeKind::Zebrad, ZEBRA_TAG)).await;
    let Err(ReleaseError::Failed(why)) = fetched else {
        panic!("{fetched:?}");
    };
    assert!(why.contains("over 64 KiB"), "{why}");
    assert_eq!(archives.load(Ordering::SeqCst), 0);
    assert!(matches!(zebra_state(&handle), ReleaseState::Failed { .. }));
    assert!(kept(root.path()).is_empty(), "{:?}", kept(root.path()));
}

/// A Sigstore error that a clock behind the transparency log gives is not a rejection: the
/// release in the window is tried again later, and nothing about it is stored as rejected. The
/// bundle's log entry time is moved before any trusted Rekor key, which Sigstore reports as it
/// reports a clock behind a log key that just started (`LogKeyNotValidAt`): Sigstore reads the
/// system clock itself, so a lagging clock cannot be played here directly.
#[tokio::test]
async fn a_clock_skew_verify_error_leaves_the_release_to_retry_not_rejected() {
    let bundle = String::from_utf8(fixture("zebra-v7.3.0", "SHA256SUMS.sigstore.json"))
        .expect("the bundle is text");
    let from = "\"integratedTime\":\"1796683112\"";
    assert!(bundle.contains(from), "the fixture's log entry time");
    let bundle = bundle.replace(from, "\"integratedTime\":\"1\"");
    let (addr, archives) = serve_zebra(bundle.into_bytes()).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(zebra_config(root.path(), addr));
    within(handle.refresh()).await.expect("listed");

    let fetched = within(handle.fetch(NodeKind::Zebrad, ZEBRA_TAG)).await;
    let Err(ReleaseError::Failed(why)) = fetched else {
        panic!("{fetched:?}");
    };
    assert!(why.contains("sync the system clock"), "{why}");
    assert_eq!(archives.load(Ordering::SeqCst), 0);
    let ReleaseState::Failed {
        why: shown,
        retry_at: Some(retry_at),
    } = zebra_state(&handle)
    else {
        panic!("not retried: {:?}", zebra_state(&handle));
    };
    assert_eq!(shown, why);
    // The first retry comes after 5 minutes.
    assert!(retry_at.abs_diff(now() + 5 * 60) <= 5, "{retry_at}");
    let stored =
        std::fs::read_to_string(Paths::under(root.path()).releases_file()).unwrap_or_default();
    assert!(!stored.contains("sync the system clock"), "{stored}");
}

/// S12 review: a kept release whose folder went, or whose program changed, was still answered
/// as verified, and never downloaded again, not even after Zeal opened again, which read its
/// `verified.json` as verified. A fetch now checks it and downloads it again.
#[tokio::test]
async fn a_kept_release_gone_or_changed_is_downloaded_again() {
    let (addr, counts) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr));
    let program = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    let program = program.expect("verified");
    let downloads = || counts.downloads.load(Ordering::SeqCst);

    // The folder deleted while Zeal runs.
    std::fs::remove_dir_all(program.parent().expect("its folder")).expect("removed");
    let before = downloads();
    let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    assert_eq!(again, Ok(program.clone()));
    assert!(downloads() > before, "downloaded again");

    // The program changed, then Zeal opens again.
    std::fs::write(&program, "changed").expect("changed");
    drop(handle);
    let handle = releases::spawn(config(root.path(), addr));
    let before = downloads();
    let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    assert_eq!(again, Ok(program.clone()));
    assert!(downloads() > before, "downloaded again");
    assert!(releases::verified(&program).expect("read").is_some());
}

#[tokio::test]
async fn a_program_that_cannot_run_here_is_unsupported_and_one_of_another_version_rejected() {
    // Both archives match their signed checksums: they are what the release published.
    for (dir, rejected, expected) in [
        (
            "fake-zakura-v1.9.1-cannot-run",
            false,
            "`GLIBC_2.39' not found",
        ),
        (
            "fake-zakura-v1.9.1-other-version",
            true,
            "version 1.9.0, not 1.9.1",
        ),
    ] {
        let (addr, _) = serve(site_of(dir)).await;
        let root = tempfile::tempdir().expect("tempdir");
        let handle = releases::spawn(config(root.path(), addr));

        let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        let why = match (fetched, rejected) {
            (Err(ReleaseError::Unsupported(why)), false)
            | (Err(ReleaseError::Rejected(why)), true) => why,
            (fetched, _) => panic!("{dir}: {fetched:?}"),
        };
        assert!(why.contains(expected), "{dir}: {why}");
        assert!(kept(root.path()).is_empty(), "{:?}", kept(root.path()));
    }
}

/// M4 review: a release is fetched again by itself only while a node uses it or it is in the
/// window. Every failed fetch was tried again for the whole session before, a tag mistyped in
/// the program picker included.
#[tokio::test(start_paused = true)]
async fn a_failed_download_a_node_uses_is_tried_again_after_5_then_30_minutes_and_no_other() {
    // A scheme the client refuses, so each try fails at once with no connection. A try that
    // waited on a real one, even a refused one, let the paused clock jump ahead meanwhile; and a
    // port bound and freed again could go to another test's site server, which answered a retry.
    let nowhere = "zeal-test://nowhere".to_owned();
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(ReleasesConfig {
        api: nowhere.clone(),
        downloads: nowhere,
        ..config(root.path(), ([127, 0, 0, 1], 0).into())
    });
    // The clock is paused: waiting an hour takes no time.
    let hour = Duration::from_secs(60 * 60);
    let retry_at = |state: &ReleaseState| match state {
        ReleaseState::Failed { retry_at, .. } => *retry_at,
        _ => None,
    };

    let fetch = || tokio::time::timeout(hour, handle.fetch(NodeKind::Zakura, TAG));
    // No node uses it, and no list was fetched: it is not tried again, even hours later.
    let fetched = fetch().await.expect("answered");
    assert!(
        matches!(fetched, Err(ReleaseError::Failed(_))),
        "{fetched:?}"
    );
    tokio::time::sleep(3 * hour).await;
    let state = release(&handle, TAG).expect("failed").state;
    assert!(
        matches!(state, ReleaseState::Failed { retry_at: None, .. }),
        "{state:?}"
    );

    let in_use = InUse::from([(NodeKind::Zakura, TAG.to_owned())]);
    handle.set_in_use(in_use);
    let fetched = fetch().await.expect("answered");
    assert!(
        matches!(fetched, Err(ReleaseError::Failed(_))),
        "{fetched:?}"
    );
    let failed = tokio::time::Instant::now();
    let first = retry_at(&release(&handle, TAG).expect("listed").state);
    let first = first.expect("failed with a retry");
    assert!(first.abs_diff(now() + 5 * 60) <= 5, "{first}");

    // Nothing asks again: the task tries by itself once 5 minutes have passed, fails again,
    // and is due 30 minutes later.
    let mut watch = handle.watch();
    let retried = watch.wait_for(|all| {
        let state = all
            .iter()
            .find(|release| release.tag == TAG)
            .map(|r| &r.state);
        state
            .and_then(retry_at)
            .is_some_and(|at| at.abs_diff(now() + 30 * 60) <= 5)
    });
    let retried = tokio::time::timeout(hour, retried).await;
    retried.expect("tried again").expect("the task runs");
    let waited = failed.elapsed();
    let window = Duration::from_secs(5 * 60)..Duration::from_secs(6 * 60);
    assert!(window.contains(&waited), "tried again after {waited:?}");

    // Once no node uses it, it is forgotten.
    handle.set_in_use(InUse::new());
    let forgotten = watch.wait_for(|all| all.iter().all(|release| release.tag != TAG));
    let forgotten = tokio::time::timeout(hour, forgotten).await;
    forgotten.expect("forgotten").expect("the task runs");
}

/// How many seconds each sleep test's computer slept: its wall clock is that far ahead of the
/// monotonic one, which stops while a Linux computer sleeps. One per test, as `cargo test` runs
/// them side by side in one process.
static SLEPT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The wall clock of sleep test `N`'s computer.
fn wall<const N: usize>() -> SystemTime {
    SystemTime::now() + Duration::from_secs(SLEPT[N].load(Ordering::SeqCst))
}

/// [`wall`] in seconds since the Unix epoch.
fn wall_secs<const N: usize>() -> u64 {
    wall::<N>()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

/// Sweep 1 S7: the lists were fetched again 6 hours awake after the last, as the monotonic
/// clock counts, so a laptop asleep overnight fetched them hours after it woke. They come due
/// by the wall clock too, and are fetched within a minute of waking.
#[tokio::test]
async fn the_lists_due_while_the_computer_slept_are_fetched_soon_after_it_wakes() {
    let root = tempfile::tempdir().expect("tempdir");
    let (config, counts) = serve_in_runtime::<0>(root.path(), site(Archive::Good));
    let handle = releases::spawn(ReleasesConfig {
        wall_clock: wall::<0>,
        ..config
    });
    // The lists fetched when Zeal opens.
    let mut watch = handle.watch();
    let fetched = within(watch.wait_for(|all| !all.is_empty())).await;
    fetched.expect("the task runs");
    assert_eq!(counts.not_modified.load(Ordering::SeqCst), 0);

    // Waiting takes no time from here.
    tokio::time::pause();
    // Asleep for 7 hours: the wall clock moves on, the monotonic one does not.
    SLEPT[0].fetch_add(7 * 60 * 60, Ordering::SeqCst);
    let refreshed = async {
        while counts.not_modified.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let refreshed = tokio::time::timeout(Duration::from_secs(2 * 60), refreshed).await;
    refreshed.expect("the lists are fetched again within minutes of waking");
}

/// Sweep 3 U6: a refresh whose list was not fetched said nothing, so the program picker's
/// "Look now" did nothing visible while GitHub refused the list. It fails, naming the kind and
/// why, and keeps the last good list; one fetched again succeeds.
#[tokio::test]
async fn a_refresh_whose_list_is_not_fetched_says_why() {
    let site = Site {
        refuse_lists: AtomicUsize::new(2),
        ..site(Archive::Good)
    };
    let (addr, counts) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr));
    // The lists fetched when Zeal opens, refused, then the refresh asked for.
    within(async {
        while counts.lists.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let refreshed = within(handle.refresh()).await;
    let Err(ReleaseError::Failed(why)) = refreshed else {
        panic!("{refreshed:?}");
    };
    assert!(why.starts_with("Zakura: ") && why.contains("403"), "{why}");
    assert!(handle.watch().borrow().is_empty());

    assert_eq!(within(handle.refresh()).await, Ok(()));
    assert!(release(&handle, TAG).is_some_and(|release| release.in_window));
    assert_eq!(counts.lists.load(Ordering::SeqCst), 3);
}

/// Sweep 3 U6: a list fetch that failed (GitHub's rate limit, say, or no network yet when Zeal
/// opened) was only logged, and the lists were fetched again 6 hours later, so the add-node
/// dialog listed no releases for hours. A list not fetched is fetched again after 5 minutes.
#[tokio::test]
async fn a_list_not_fetched_is_fetched_again_after_5_minutes() {
    let site = Site {
        refuse_lists: AtomicUsize::new(1),
        ..site(Archive::Good)
    };
    let root = tempfile::tempdir().expect("tempdir");
    let (config, counts) = serve_in_runtime::<1>(root.path(), site);
    let handle = releases::spawn(config);
    // The lists fetched when Zeal opens: refused.
    within(async {
        while counts.lists.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    // Waiting takes no time from here.
    tokio::time::pause();
    let refused = tokio::time::Instant::now();
    let watch = handle.watch();
    let listed = async {
        while watch.borrow().is_empty() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let listed = tokio::time::timeout(Duration::from_secs(60 * 60), listed).await;
    listed.expect("the lists are fetched again within the hour");
    let waited = refused.elapsed();
    let window = Duration::from_secs(4 * 60)..Duration::from_secs(6 * 60);
    assert!(window.contains(&waited), "fetched again after {waited:?}");
    assert_eq!(counts.lists.load(Ordering::SeqCst), 2);
}

/// Sweep 1 S7: a failed download was tried again 5 minutes awake after it failed, as the
/// monotonic clock counts, so after a night asleep the picker said "tried again in 0 s" well
/// before it was. Its retry comes due by the wall clock too, and runs within a minute of waking.
#[tokio::test(start_paused = true)]
async fn a_failed_download_due_while_the_computer_slept_is_tried_again_soon_after_it_wakes() {
    // A scheme the client refuses, so each try fails at once with no connection. A try that
    // waited on a real connection, even for a millisecond, let the paused clock jump past the
    // try's 60 s limits and on to this test's deadline.
    let nowhere = "zeal-test://nowhere".to_owned();
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(ReleasesConfig {
        wall_clock: wall::<1>,
        api: nowhere.clone(),
        downloads: nowhere,
        ..config(root.path(), ([127, 0, 0, 1], 0).into())
    });
    let retry_at = |state: &ReleaseState| match state {
        ReleaseState::Failed { retry_at, .. } => *retry_at,
        _ => None,
    };
    handle.set_in_use(InUse::from([(NodeKind::Zakura, TAG.to_owned())]));
    let hour = Duration::from_secs(60 * 60);
    let fetched = tokio::time::timeout(hour, handle.fetch(NodeKind::Zakura, TAG)).await;
    let fetched = fetched.expect("answered");
    assert!(
        matches!(fetched, Err(ReleaseError::Failed(_))),
        "{fetched:?}"
    );
    let first = retry_at(&release(&handle, TAG).expect("listed").state);
    let first = first.expect("failed with a retry");
    assert!(first.abs_diff(wall_secs::<1>() + 5 * 60) <= 5, "{first}");

    // Asleep for 7 hours: the picker says the retry is past, and it runs within a minute,
    // failing again and due 30 minutes later.
    SLEPT[1].fetch_add(7 * 60 * 60, Ordering::SeqCst);
    let mut watch = handle.watch();
    let retried = watch.wait_for(|all| {
        let state = all.iter().find(|release| release.tag == TAG);
        (state.and_then(|release| retry_at(&release.state)))
            .is_some_and(|at| at.abs_diff(wall_secs::<1>() + 30 * 60) <= 5)
    });
    let retried = tokio::time::timeout(Duration::from_secs(2 * 60), retried).await;
    retried
        .expect("tried again within minutes of waking")
        .expect("the task runs");
}

/// M4 review: a tag with no such release, or a listed release without its signed checksums,
/// was a download that failed for now, tried again every 2 hours. It is unsupported, and not
/// asked of the server again.
#[tokio::test]
async fn a_release_not_published_or_not_signed_is_unsupported() {
    let mut site = site(Archive::Good);
    let mut releases: serde_json::Value = serde_json::from_str(&site.list).expect("json");
    let unsigned = &mut releases[1];
    assert_eq!(unsigned["tag_name"], "v1.9.0");
    let assets = unsigned["assets"].as_array_mut().expect("assets");
    assets.retain(|asset| asset["name"] != "SHA256SUMS.txt.minisig");
    site.list = releases.to_string();
    let (addr, counts) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr));
    within(handle.refresh()).await.expect("listed");

    for (tag, expected) in [
        ("v1.9.0", "v1.9.0 is not signed"),
        (
            "v1.9.3",
            "there is no such release, or it has no SHA256SUMS.txt",
        ),
    ] {
        let fetched = within(handle.fetch(NodeKind::Zakura, tag)).await;
        assert_eq!(fetched, Err(ReleaseError::Unsupported(expected.into())));
        let downloads = counts.downloads.load(Ordering::SeqCst);
        let again = within(handle.fetch(NodeKind::Zakura, tag)).await;
        assert_eq!(again, Err(ReleaseError::Unsupported(expected.into())));
        assert_eq!(counts.downloads.load(Ordering::SeqCst), downloads, "{tag}");
    }
}

#[tokio::test]
async fn an_oversize_or_stalled_download_fails_and_leaves_nothing() {
    // A stalled archive reads as a stalled request or checksum file does.
    for (archive, expected) in [
        (Archive::Endless, "the archive is over 1 MiB"),
        (Archive::Stalls, "nothing arrived for 2 s"),
    ] {
        let (addr, _) = serve(site(archive)).await;
        let root = tempfile::tempdir().expect("tempdir");
        let config = ReleasesConfig {
            max_download: 1024 * 1024,
            download_stall: Duration::from_secs(2),
            ..config(root.path(), addr)
        };
        let handle = releases::spawn(config);
        let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
        let Err(ReleaseError::Failed(why)) = fetched else {
            panic!("{expected}: {fetched:?}");
        };
        assert_eq!(why, expected);
        assert!(kept(root.path()).is_empty(), "{:?}", kept(root.path()));
    }
}

/// Sweep 2 T13: a release's files had 10 minutes in all, so on a slow link every try ran out of
/// time and dropped what it had, and the node never got its program. Only a download that stops
/// fails now, however long one that goes on takes.
#[tokio::test]
async fn a_slow_download_that_keeps_arriving_is_verified() {
    let (addr, _) = serve(site(Archive::Slow)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let config = ReleasesConfig {
        download_stall: Duration::from_secs(2),
        ..config(root.path(), addr)
    };
    let handle = releases::spawn(config);
    let began = std::time::Instant::now();
    let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    assert!(fetched.is_ok(), "{fetched:?}");
    let took = began.elapsed();
    assert!(took > Duration::from_secs(2), "{took:?}");
    let verified = |r: &ReleaseInfo| matches!(r.state, ReleaseState::Verified { .. });
    assert!(release(&handle, TAG).is_some_and(|r| verified(&r)));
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
    let handle = releases::spawn(config(root.path(), addr));
    handle.set_in_use(InUse::from([(NodeKind::Zakura, "v1.0.0".to_owned())]));

    within(handle.refresh()).await.expect("listed");
    assert_eq!(kept(root.path()), ["v1.0.0", "zakura"]);
    let used = release(&handle, "v1.0.0").expect("kept");
    assert!(matches!(used.state, ReleaseState::Verified { .. }));
    assert!(!used.in_window);
    assert_eq!(release(&handle, "v1.1.0"), None);
}

#[tokio::test]
async fn cleanup_keeps_a_held_or_freshly_fetched_release_outside_the_window() {
    let mut site = site(Archive::Good);
    site.list = list(&[(TAG, 300)]);
    let (addr, _) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr));
    handle.set_in_use(InUse::new());
    within(handle.refresh()).await.expect("listed");

    // A standalone fetch (like "Download now" before saving a node) survives refresh cleanup
    // until a node claims and then releases it.
    let program = within(handle.fetch(NodeKind::Zakura, TAG))
        .await
        .expect("verified");
    let folder = program.parent().expect("folder").to_owned();
    within(handle.refresh()).await.expect("listed");
    assert!(folder.is_dir(), "unclaimed download kept across refresh");

    // Once a lease claims it and drops with no node in_use, cleanup removes it.
    let lease = handle.hold(NodeKind::Zakura, TAG);
    within(handle.refresh()).await.expect("listed");
    assert!(folder.is_dir(), "kept while lease is held");
    drop(lease);
    within(handle.refresh()).await.expect("listed");
    assert!(!folder.exists(), "removed once lease is dropped");

    // Clock-skew verification errors map to retriable Failed, never permanent Rejected.
    let err = ReleaseError::from(releases::verify::VerifyError::ClockSkew(
        "clock behind".into(),
    ));
    assert!(matches!(err, ReleaseError::Failed(_)), "{err:?}");
}

/// Review wave R21: a kept release whose program changed was downloaded again and rejected,
/// but its old folder stayed. Cleanup then removed that folder with the Rejected state, so the
/// next fetch downloaded the release again and `releases.json` gained a second rejection.
#[tokio::test]
async fn cleanup_keeps_a_rejection_and_a_rejection_is_stored_once() {
    let mut site = site(Archive::Altered);
    site.list = list(&[(TAG, 300)]);
    let (addr, counts) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let folder = Paths::under(root.path())
        .programs_dir()
        .join("zakura")
        .join(TAG);
    let record = Verified {
        sha256: "00".repeat(32),
        size: 1,
        archive_sha256: "00".repeat(32),
        commit: None,
        bundle_digest: "00".repeat(32),
        verified_at: 0,
    };
    std::fs::create_dir_all(&folder).expect("mkdir");
    let json = serde_json::to_vec(&record).expect("json");
    std::fs::write(folder.join("verified.json"), json).expect("write");
    std::fs::write(folder.join("zakurad"), "changed").expect("write");
    let handle = releases::spawn(config(root.path(), addr));
    handle.set_in_use(InUse::from([(NodeKind::Zakura, TAG.to_owned())]));

    let fetched = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    let Err(ReleaseError::Rejected(why)) = fetched else {
        panic!("{fetched:?}");
    };
    handle.set_in_use(InUse::new());
    within(handle.refresh()).await.expect("listed");
    assert!(!folder.exists(), "the old folder is removed");
    let state = release(&handle, TAG).map(|release| release.state);
    assert_eq!(state, Some(ReleaseState::Rejected { why: why.clone() }));

    let downloads = counts.downloads.load(Ordering::SeqCst);
    let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    assert_eq!(again, Err(ReleaseError::Rejected(why)));
    assert_eq!(counts.downloads.load(Ordering::SeqCst), downloads);
    drop(handle);
    let file = Paths::under(root.path()).releases_file();
    let stored = std::fs::read_to_string(&file).expect("stored");
    assert_eq!(stored.matches("\"why\"").count(), 1, "{stored}");
}

#[tokio::test]
async fn cleanup_keeps_a_data_folder_chosen_inside_programs() {
    let mut site = site(Archive::Good);
    site.list = list(&[(TAG, 2), ("v1.0.0", 400)]);
    let (addr, _) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let programs = Paths::under(root.path()).programs_dir().join("zakura");
    // A node whose data folder is `programs/zakura` keeps its chain in `state`, and one whose
    // data folder is below it is a folder there too. Neither is a release.
    let chains = [
        programs.join("state/v27/marker"),
        programs.join("mychain/state/marker"),
    ];
    for marker in &chains {
        std::fs::create_dir_all(marker.parent().expect("a file has a folder")).expect("mkdir");
        std::fs::write(marker, b"chain").expect("write");
    }
    let record = Verified {
        sha256: "00".repeat(32),
        size: 1,
        archive_sha256: "00".repeat(32),
        commit: None,
        bundle_digest: "00".repeat(32),
        verified_at: 0,
    };
    let old = programs.join("v1.0.0");
    std::fs::create_dir_all(&old).expect("mkdir");
    let json = serde_json::to_vec(&record).expect("json");
    std::fs::write(old.join("verified.json"), json).expect("write");
    let handle = releases::spawn(config(root.path(), addr));
    handle.set_in_use(InUse::new());

    within(handle.refresh()).await.expect("listed");
    for marker in &chains {
        assert!(marker.is_file(), "{} was deleted", marker.display());
    }
    assert!(!old.exists(), "an unused old release still goes");
}

/// Sweep 5 W32: a node's data folder chosen as a kept release's folder, or inside it, holds the
/// node's chain beside the release. Once that release is unused and out of the window, its
/// cleanup deletes the release's own files and leaves the chain.
#[tokio::test]
async fn cleanup_keeps_a_chain_in_a_release_folder() {
    let mut site = site(Archive::Good);
    site.list = list(&[(TAG, 2), ("v1.0.0", 400)]);
    let (addr, _) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let old = Paths::under(root.path())
        .programs_dir()
        .join("zakura/v1.0.0");
    let marker = old.join("state/v27/marker");
    std::fs::create_dir_all(marker.parent().expect("a file has a folder")).expect("mkdir");
    std::fs::write(&marker, b"chain").expect("write");
    let record = Verified {
        sha256: "00".repeat(32),
        size: 1,
        archive_sha256: "00".repeat(32),
        commit: None,
        bundle_digest: "00".repeat(32),
        verified_at: 0,
    };
    let json = serde_json::to_vec(&record).expect("json");
    std::fs::write(old.join("verified.json"), json).expect("write");
    std::fs::write(old.join(NodeKind::Zakura.program()), b"program").expect("write");
    let handle = releases::spawn(config(root.path(), addr));
    handle.set_in_use(InUse::new());

    within(handle.refresh()).await.expect("listed");
    assert!(
        marker.is_file(),
        "the chain in the release's folder was deleted"
    );
    assert!(
        !old.join("verified.json").exists() && !old.join(NodeKind::Zakura.program()).exists(),
        "the release's own files still go"
    );
}

/// Sweep 5 W32: a kept release whose program changed is downloaded again; a node's chain in
/// its folder stays, and the release is whole again beside it.
#[tokio::test]
async fn a_release_downloaded_again_keeps_a_chain_in_its_folder() {
    let (addr, _) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let handle = releases::spawn(config(root.path(), addr));
    let program = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    let program = program.expect("verified");
    let marker = program
        .parent()
        .expect("its folder")
        .join("state/v27/marker");
    std::fs::create_dir_all(marker.parent().expect("a file has a folder")).expect("mkdir");
    std::fs::write(&marker, b"chain").expect("write");

    std::fs::write(&program, "changed").expect("changed");
    let again = within(handle.fetch(NodeKind::Zakura, TAG)).await;
    assert_eq!(again, Ok(program.clone()));
    assert!(releases::verified(&program).expect("read").is_some());
    assert!(
        marker.is_file(),
        "the chain in the release's folder was deleted"
    );
}

/// A registry in `root` whose first node, a zebrad, runs fake-zebrad and whose releases come
/// from `releases`, with a Zakura node added on v1.9.1. The release's program runs fake-zebrad
/// too, as Zakura in `mode`.
async fn registry_with_release(
    root: &Path,
    releases: &ReleasesHandle,
    mode: &'static str,
) -> (RegistryHandle, NodeHandle) {
    registry_reviving_with_release(root, releases, mode, None).await
}

/// [`registry_with_release`], whose nodes are revived after a give-up as `revive` says.
async fn registry_reviving_with_release(
    root: &Path,
    releases: &ReleasesHandle,
    mode: &'static str,
    revive: Option<RevivePolicy>,
) -> (RegistryHandle, NodeHandle) {
    let paths = Paths::under(root);
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open(&paths).expect("settings");
    // Ports free a moment ago, so the tests run beside each other.
    let free = |kind: NodeKind| -> Vec<NodePort> {
        let ports = kind.default_ports(Network::Testnet);
        (ports.iter().zip(free_ports(ports.len())))
            .map(|(default, port)| NodePort { port, ..*default })
            .collect()
    };
    let first = NodeSpec {
        ports: free(NodeKind::Zebrad),
        ..NodeSpec::first(Network::Mainnet)
    };
    within(settings.save_nodes(vec![first]))
        .await
        .expect("saved");
    let mut config = registry_config(paths, releases, mode);
    config.revive = revive;
    let registry = registry::spawn(config, settings).expect("registry");
    let draft = NodeDraft {
        kind: NodeKind::Zakura,
        network: Network::Testnet,
        name: "Zakura".into(),
        id: None,
        ports: Some(free(NodeKind::Zakura)),
        data_dir: None,
        program: on_release(),
        autostart: false,
        prune: false,
    };
    let added = within(registry.add(draft))
        .await
        .expect("a release tag is taken");
    let node = registry.node(&added.id).expect("added");
    (registry, node)
}

/// How [`registry_with_release`]'s registry runs its nodes.
fn registry_config(paths: Paths, releases: &ReleasesHandle, mode: &'static str) -> RegistryConfig {
    let mut config = RegistryConfig::new(paths, fake_zebrad());
    config.releases = Some(releases.clone());
    config.customize = Some(Arc::new(move |spec, supervisor| {
        supervisor.command.env = vec![
            ("FAKE_ZEBRAD_MODE".into(), mode.into()),
            ("FAKE_ZEBRAD_IMPL".into(), spec.kind.slug().into()),
            ("FAKE_ZAKURAD".into(), fake_zebrad().into()),
        ];
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    config.monitor_cadence = Cadence::uniform(Duration::from_millis(200));
    config
}

fn on_release() -> NodeProgram {
    NodeProgram::Release { tag: TAG.into() }
}

fn first_run_done() -> Settings {
    Settings {
        first_run_done: true,
        ..Settings::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_on_a_release_starts_after_its_download_and_runs_it() {
    let (addr, counts) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    assert_eq!(counts.downloads.load(Ordering::SeqCst), 0, "nothing at add");

    within(node.start(&first_run_done(), StartOptions::default()))
        .await
        .expect("it starts once downloaded");
    let program = releases.cached(NodeKind::Zakura, TAG).expect("kept");
    let status = node.supervisor.status();
    assert_eq!(
        (status.phase, status.program, status.commit),
        (Phase::Running, Some(on_release()), None),
        "a Zakura release's signature names no commit"
    );
    let log = within(node.supervisor.history_since(0)).await.expect("log");
    assert!(
        contains(&log, "fake zakurad v1.9.1 runs"),
        "the verified program ran"
    );

    // Each spawn names the commit the record it was checked against holds, as Zebra's do.
    let folder = program.parent().expect("its folder");
    let mut record = Verified::read(folder).expect("verified.json");
    record.commit = Some("9dbdddd6".into());
    let json = serde_json::to_vec(&record).expect("json");
    std::fs::write(folder.join("verified.json"), json).expect("written");
    within(node.supervisor.restart(Default::default()))
        .await
        .expect("restarted");
    let commit = node.supervisor.status().commit;
    assert_eq!(commit.as_deref(), Some("9dbdddd6"));
    within(registry.shutdown()).await;
}

/// When Zeal opens, every release a node uses is fetched in the background, so a start does
/// not wait for it (S12 review: nothing tested it).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_releases_the_nodes_use_are_fetched_when_zeal_opens() {
    let (addr, counts) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, _) = registry_with_release(root.path(), &releases, "ok").await;
    within(registry.shutdown()).await;
    drop(releases);
    assert_eq!(counts.downloads.load(Ordering::SeqCst), 0, "nothing at add");

    // Zeal opens again, with the node on v1.9.1 in its list, and starts nothing.
    let releases = releases::spawn(config(root.path(), addr));
    let paths = Paths::under(root.path());
    let settings = SettingsStore::open(&paths).expect("settings");
    let config = registry_config(paths, &releases, "ok");
    let registry = registry::spawn(config, settings).expect("registry");
    let verified = |r: &ReleaseInfo| matches!(r.state, ReleaseState::Verified { .. });
    let mut watch = releases.watch();
    within(watch.wait_for(|all| all.iter().any(|r| r.tag == TAG && verified(r))))
        .await
        .expect("the task runs");
    let phases: Vec<_> = (registry.nodes().iter())
        .map(|node| node.supervisor.status().phase)
        .collect();
    assert_eq!(phases, [Phase::Stopped, Phase::Stopped]);
    within(registry.shutdown()).await;
}

/// S12 review: a stop while a start's release downloads found nothing to stop, and the start
/// held its permit (no removal) until the download ended, then ran the node. Now the stop ends
/// the start at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_ends_a_start_whose_release_is_downloading() {
    let (addr, _) = serve(site(Archive::Stalls)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    let start = tokio::spawn({
        let node = node.clone();
        async move { node.start(&first_run_done(), StartOptions::default()).await }
    });
    let mut watch = releases.watch();
    let downloading = |r: &ReleaseInfo| matches!(r.state, ReleaseState::Downloading { .. });
    within(watch.wait_for(|all| all.iter().any(|r| r.tag == TAG && downloading(r))))
        .await
        .expect("the task runs");
    // M4 review: the status said Stopped, nothing more, so the UI offered no Stop.
    let shows = |s: &Status| s.phase == Phase::Stopped && s.downloading.as_deref() == Some(TAG);
    wait_status(&node.supervisor, LIMIT, "downloading", shows).await;
    // Sweep 2 T14: the list the tray reads had only the phase, so it offered Start and not
    // the Stop that ends the start.
    let mut summaries = registry.watch_summaries();
    let id = node.id.clone();
    let summary_downloads = |downloads: bool| {
        let id = id.clone();
        move |all: &Vec<registry::NodeSummary>| {
            (all.iter()).any(|s| s.info.id == id && s.downloading == downloads)
        }
    };
    within(summaries.wait_for(summary_downloads(true)))
        .await
        .expect("the registry runs");

    within(node.supervisor.stop()).await.expect("stopped");
    let started = within(start).await.expect("the start's task");
    assert!(started.is_ok(), "a stop is not a failure: {started:?}");
    let ended = |s: &Status| s.phase == Phase::Stopped && s.downloading.is_none();
    wait_status(&node.supervisor, LIMIT, "no download", ended).await;
    within(summaries.wait_for(summary_downloads(false)))
        .await
        .expect("the registry runs");
    within(registry.remove(&node.id, false))
        .await
        .expect("no start holds the node");
    within(registry.shutdown()).await;
}

/// A program changed on disk since its verification is not spawned again by a spawn that no
/// start prepares, as a crash restart's or the config editor's restart (S12 review: only a
/// start checked it). A start downloads it again first, and runs what it verified.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_changed_since_its_verification_never_runs() {
    let (addr, counts) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    within(node.start(&first_run_done(), StartOptions::default()))
        .await
        .expect("it runs");
    let program = releases.cached(NodeKind::Zakura, TAG).expect("kept");
    std::fs::write(&program, "#!/bin/sh\nexec sleep 60\n").expect("changed");

    // The config editor's restart: a stop, then the supervisor's start with the program it has.
    let restarted = within(node.supervisor.restart(Default::default())).await;
    assert!(restarted.is_err(), "{restarted:?}");
    let exit = node.supervisor.status().last_exit.expect("the refusal");
    assert_eq!((exit.class, exit.spawned), (ExitClass::SpawnFailed, false));
    let why = exit.detail.expect("why");
    assert_eq!(why, "v1.9.1 does not match its verification");

    let downloads = counts.downloads.load(Ordering::SeqCst);
    within(node.start(&first_run_done(), StartOptions::default()))
        .await
        .expect("downloaded again");
    assert_eq!(node.supervisor.status().phase, Phase::Running);
    assert!(counts.downloads.load(Ordering::SeqCst) > downloads);
    within(registry.shutdown()).await;
}

/// S12 review: a restart into a release that could not be had stopped the running node, then
/// failed to spawn, and left the release's reason as the supervisor's program, so not even the
/// old one could run again. The restart now fails before it stops anything. Sweep 3 U8: that
/// failure, and a config apply's (`program_for_restart`), read "could not start zebrad", on this
/// Zakura node too, so the node looked down while it ran on. They now say nothing was stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_into_a_release_that_cannot_be_had_leaves_the_node_running() {
    let (addr, _) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    within(node.start(&first_run_done(), StartOptions::default()))
        .await
        .expect("it runs");
    let pid = node.supervisor.status().pid;
    // The server publishes only v1.9.1, so v1.9.2 does not download.
    let update = NodeUpdate {
        program: Some(NodeProgram::Release {
            tag: "v1.9.2".into(),
        }),
        ..NodeUpdate::default()
    };
    within(registry.update(&node.id, update))
        .await
        .expect("updated");

    let not_ready = "the node's program is not ready, so nothing was stopped: \
        release not downloaded: ";
    let restarted = within(node.restart(&first_run_done())).await;
    let why = restarted.expect_err("v1.9.2 is not published").to_string();
    assert!(why.starts_with(not_ready), "{why}");
    let status = node.supervisor.status();
    assert_eq!((status.phase, status.pid), (Phase::Running, pid));
    let applied = within(node.program_for_restart()).await;
    let why = applied.expect_err("v1.9.2 is not published").to_string();
    assert!(why.starts_with(not_ready), "{why}");
    let status = node.supervisor.status();
    assert_eq!((status.phase, status.pid), (Phase::Running, pid));
    // The supervisor kept the program it runs.
    within(node.supervisor.restart(Default::default()))
        .await
        .expect("restarted on v1.9.1");
    assert_eq!(node.supervisor.status().program, Some(on_release()));
    within(registry.shutdown()).await;
}

/// S10 review: in headless, a node whose release could not be downloaded at its start (GitHub
/// down, the network not up yet) gave up, and each revive spawned the reason the supervisor
/// kept, with no download tried, so it never ran. A revive now downloads the release first, as a
/// start does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_that_could_not_be_downloaded_runs_from_the_revive() {
    let site = site(Archive::Good);
    let offline = site.offline.clone();
    offline.store(true, Ordering::SeqCst);
    let (addr, _) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let second = Duration::from_secs(1);
    let revive = Some(RevivePolicy {
        first: second,
        max: second,
    });
    let (registry, node) =
        registry_reviving_with_release(root.path(), &releases, "ok", revive).await;
    let started = within(node.start(&first_run_done(), StartOptions::default())).await;
    let why = started.expect_err("GitHub is down").to_string();
    assert!(why.contains("release not downloaded"), "{why}");
    let failed = node.supervisor.status();
    let class = ExitClass::SpawnFailed;
    assert_eq!(failed.phase, Phase::Failed { class });
    assert!(failed.revive_at.is_some(), "{failed:?}");

    offline.store(false, Ordering::SeqCst);
    let running = |s: &Status| s.phase == Phase::Running;
    let revived = wait_status(&node.supervisor, LIMIT, "the revive", running).await;
    assert_eq!(revived.program, Some(on_release()));
    assert!(revived.restarts >= 1, "{revived:?}");
    within(registry.shutdown()).await;
}

/// U8 review: a restart, or a config apply, into a release that downloaded but failed its
/// verification said "release not downloaded", as one that never downloaded does. It now says
/// the release failed verification, and the node runs on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_into_a_release_that_fails_verification_says_so() {
    let (addr, _) = serve(site(Archive::Altered)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    let picked = root.path().join("zakurad");
    std::os::unix::fs::symlink(fake_zebrad(), &picked).expect("linked");
    let to = |program| NodeUpdate {
        program: Some(program),
        ..NodeUpdate::default()
    };
    let file = NodeProgram::File {
        path: picked.display().to_string(),
    };
    within(registry.update(&node.id, to(file)))
        .await
        .expect("a Zakura program");
    within(node.start(&first_run_done(), StartOptions::default()))
        .await
        .expect("it runs");
    let pid = node.supervisor.status().pid;
    within(registry.update(&node.id, to(on_release())))
        .await
        .expect("taken at the next start");

    let rejected = "the node's program is not ready, so nothing was stopped: \
        release failed verification: ";
    let restarted = within(node.restart(&first_run_done())).await;
    let why = restarted.expect_err("the archive was altered").to_string();
    assert!(why.starts_with(rejected), "{why}");
    assert!(why.ends_with("does not match its signed checksum"), "{why}");
    let status = node.supervisor.status();
    assert_eq!((status.phase, status.pid), (Phase::Running, pid));
    let applied = within(node.program_for_restart()).await;
    let why = applied.expect_err("the release stays rejected").to_string();
    assert!(why.starts_with(rejected), "{why}");
    let status = node.supervisor.status();
    assert_eq!((status.phase, status.pid), (Phase::Running, pid));
    within(registry.shutdown()).await;
}

/// M4 review: a config apply restarts the node through its supervisor, which ran the program it
/// had, so a release saved while the node ran was not taken, and between the apply's stop and
/// start the old release was no node's, for cleanup to delete. The apply now gives the
/// supervisor the saved program first, as the app's `apply_config` does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_config_apply_restarts_into_the_release_saved_while_the_node_ran() {
    let (addr, _) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    // A picked Zakura program first: fake-zebrad, named so it answers as zakurad.
    let picked = root.path().join("zakurad");
    std::os::unix::fs::symlink(fake_zebrad(), &picked).expect("linked");
    let file = NodeProgram::File {
        path: picked.display().to_string(),
    };
    let to = |program| NodeUpdate {
        program: Some(program),
        ..NodeUpdate::default()
    };
    within(registry.update(&node.id, to(file.clone())))
        .await
        .expect("a Zakura program");
    within(node.start(&first_run_done(), StartOptions::default()))
        .await
        .expect("it runs");
    assert_eq!(node.supervisor.status().program, Some(file));
    within(registry.update(&node.id, to(on_release())))
        .await
        .expect("taken at the next start");

    within(node.program_for_restart())
        .await
        .expect("downloaded");
    within(node.supervisor.restart(Default::default()))
        .await
        .expect("restarted");
    assert_eq!(node.supervisor.status().program, Some(on_release()));
    let log = within(node.supervisor.history_since(0)).await.expect("log");
    assert!(
        contains(&log, "fake zakurad v1.9.1 runs"),
        "the release ran"
    );
    within(registry.shutdown()).await;
}

/// Sweep 4 V16: a config apply on a running node downloaded the release saved since it started
/// with nothing in its status, so the strip said just "Running" while Configure read "Saving…"
/// for the whole download. Its status now names the release while it downloads, as a start's
/// and a restart's do, and no longer once the download ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_config_apply_names_the_release_it_downloads_while_the_node_runs() {
    let (addr, _) = serve(site(Archive::Stalls)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let config = ReleasesConfig {
        download_stall: Duration::from_secs(2),
        ..config(root.path(), addr)
    };
    let releases = releases::spawn(config);
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    let picked = root.path().join("zakurad");
    std::os::unix::fs::symlink(fake_zebrad(), &picked).expect("linked");
    let to = |program| NodeUpdate {
        program: Some(program),
        ..NodeUpdate::default()
    };
    let file = NodeProgram::File {
        path: picked.display().to_string(),
    };
    within(registry.update(&node.id, to(file)))
        .await
        .expect("a Zakura program");
    within(node.start(&first_run_done(), StartOptions::default()))
        .await
        .expect("it runs");
    let pid = node.supervisor.status().pid;
    within(registry.update(&node.id, to(on_release())))
        .await
        .expect("taken at the next start");

    let apply = tokio::spawn({
        let node = node.clone();
        async move { node.program_for_restart().await }
    });
    let shows = |s: &Status| s.phase == Phase::Running && s.downloading.as_deref() == Some(TAG);
    wait_status(&node.supervisor, LIMIT, "downloading while it runs", shows).await;

    let prepared = within(apply).await.expect("the apply's task");
    let why = prepared.expect_err("the download stalls").to_string();
    assert!(why.contains("release not downloaded"), "{why}");
    // The apply's last command to the supervisor clears the tag, which the status shows once the
    // supervisor takes it: that can be after the apply returns.
    let ended = |s: &Status| s.downloading.is_none();
    let status = wait_status(&node.supervisor, LIMIT, "no download", ended).await;
    assert_eq!((status.phase, status.pid), (Phase::Running, pid));
    within(registry.shutdown()).await;
}

/// V16 review: the status named the release a config apply downloads until the download ended,
/// also once the node stopped meanwhile, so a stopped node read "Downloading v1.9.1" and
/// "Starting" for the rest of the download, and the apply then started nothing. A node that
/// leaves its active phase, by a stop or on its own (zebrad exits 0 on a SIGTERM from outside
/// Zeal, with no stop sent), now ends the apply's wait and the status line at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_stopped_while_a_config_apply_downloads_its_release_reads_stopped() {
    for on_its_own in [false, true] {
        let (addr, _) = serve(site(Archive::Stalls)).await;
        let root = tempfile::tempdir().expect("tempdir");
        // The default stall (60 s) outlasts every wait below.
        let releases = releases::spawn(config(root.path(), addr));
        let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
        let picked = root.path().join("zakurad");
        std::os::unix::fs::symlink(fake_zebrad(), &picked).expect("linked");
        let to = |program| NodeUpdate {
            program: Some(program),
            ..NodeUpdate::default()
        };
        let file = NodeProgram::File {
            path: picked.display().to_string(),
        };
        within(registry.update(&node.id, to(file)))
            .await
            .expect("a Zakura program");
        within(node.start(&first_run_done(), StartOptions::default()))
            .await
            .expect("it runs");
        within(registry.update(&node.id, to(on_release())))
            .await
            .expect("taken at the next start");
        let apply = tokio::spawn({
            let node = node.clone();
            async move { node.program_for_restart().await }
        });
        let shows = |s: &Status| s.phase == Phase::Running && s.downloading.as_deref() == Some(TAG);
        wait_status(&node.supervisor, LIMIT, "downloading while it runs", shows).await;

        if on_its_own {
            let pid = node.supervisor.status().pid.expect("it runs");
            let pid =
                nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a Unix pid fits in pid_t"));
            nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signalled");
        } else {
            within(node.supervisor.stop()).await.expect("stopped");
        }
        let ended = |s: &Status| s.phase == Phase::Stopped && s.downloading.is_none();
        wait_status(&node.supervisor, LIMIT, "stopped, with no download", ended).await;
        let prepared = within(apply).await.expect("the apply's task");
        assert!(
            prepared.is_ok(),
            "the apply saves without a restart: {prepared:?}"
        );
        within(registry.shutdown()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_the_last_node_on_a_release_outside_the_window_deletes_it() {
    let mut site = site(Archive::Good);
    site.list = list(&[(TAG, 300)]);
    let (addr, _) = serve(site).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "ok").await;
    let program = within(releases.fetch(NodeKind::Zakura, TAG)).await;
    let folder = program
        .expect("verified")
        .parent()
        .expect("its folder")
        .to_owned();
    within(releases.refresh()).await.expect("listed");
    assert!(folder.is_dir(), "kept while a node runs it");

    within(registry.remove(&node.id, false))
        .await
        .expect("removed");
    let mut watch = releases.watch();
    within(watch.wait_for(|all| all.iter().all(|release| release.tag != TAG)))
        .await
        .expect("the task runs");
    assert!(!folder.exists());
    within(registry.shutdown()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_halted_at_its_end_of_support_is_retired() {
    let (addr, _) = serve(site(Archive::Good)).await;
    let root = tempfile::tempdir().expect("tempdir");
    let releases = releases::spawn(config(root.path(), addr));
    let (registry, node) = registry_with_release(root.path(), &releases, "eos-halt").await;
    within(releases.refresh()).await.expect("listed");
    assert!(release(&releases, TAG).expect("listed").in_window);

    let _ = within(node.start(&first_run_done(), StartOptions::default())).await;
    let halted = Phase::Failed {
        class: ExitClass::EosHalt,
    };
    wait_status(&node.supervisor, LIMIT, "halted", |s| s.phase == halted).await;
    let mut watch = releases.watch();
    // R1 review: it stays in the window, for the test networks, and is marked retired.
    within(watch.wait_for(|all| all.iter().any(|r| r.tag == TAG && r.in_window && r.retired)))
        .await
        .expect("the task runs");
    let stored = std::fs::read(Paths::under(root.path()).releases_file()).expect("stored");
    let stored: serde_json::Value = serde_json::from_slice(&stored).expect("json");
    assert_eq!(stored["retired"], serde_json::json!([["zakura", TAG]]));
    within(registry.shutdown()).await;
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
        let keep = usize::try_from(rng.below(4)).expect("below 4");
        let list: Vec<GhRelease> = rels.iter().map(|(release, _)| release.clone()).collect();
        let window = releases::window(&list, now, keep, 120);

        let eligible = |(release, days): &(GhRelease, u64)| {
            !release.draft
                && !release.prerelease
                && *days <= 120
                && semver(&release.tag_name).is_some()
        };
        assert!(window.len() <= keep, "{window:?}");
        for tag in &window {
            assert!(
                rels.iter().any(|r| &r.0.tag_name == tag && eligible(r)),
                "{tag} in {rels:?}"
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
        assert_eq!(versions, expected, "{rels:?}");
    }
}
