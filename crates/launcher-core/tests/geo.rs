//! The GeoIP actor against a local fake DB-IP, with the clock in December 2026: a month's file
//! becomes the table in use and the older one goes; a 404 for this month falls back to the month
//! before, or is "not yet published" while that one is installed; a second Fetch during the build
//! is the first; a month the clock turns to while Zeal runs is offered; both missing; the
//! download's caps, a stall of its answer or its body, and Cancel; a slow download that keeps
//! arriving finishes, however long it takes; a file that does not decompress or passes the
//! uncompressed cap; cleanup at start, until which the view is `Building`, not `Absent`; and
//! the client, which puts no time limit on a download, and in production sends no `http:`
//! request.

#[path = "support/helpers.rs"]
mod support;

use std::{
    collections::BTreeMap,
    convert::Infallible,
    io::Write,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use flate2::{Compression, write::GzEncoder};
use launcher_core::{
    geo::{self, GeoCmd, GeoConfig, GeoHandle, GeoView, Limits, table},
    net,
    paths::Paths,
};
use launcher_types::map::{Country, GeoFail, GeoState, Place, cell};
use support::{LIMIT, within};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Public addresses in both families, in 3 countries.
const CSV: &str = "\
1.0.0.0,1.0.0.255,OC,AU,Queensland,\"South Brisbane\",-27.47,153.02
8.8.8.0,8.8.8.255,NA,US,California,\"Mountain View, CA\",37.42,-122.08
2a00::,2a00::ffff,EU,FR,Île-de-France,Paris,48.86,2.35
";

const LIMITS: Limits = Limits {
    rows: 100,
    bytes: 1 << 20,
    countries: 3,
};

/// The largest download in these tests.
const MAX: u64 = 64 * 1024;

/// 2026-12-15 00:00 UTC: this month is 2026-12, the one before 2026-11.
fn december() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_797_292_800)
}

/// How the server answers for a month's file.
#[derive(Clone)]
enum Answer {
    File(Vec<u8>),
    /// A length of this many bytes, and nothing.
    Declares(u64),
    /// No length, and zeros until the client goes.
    Endless,
    /// A length under the cap, ten bytes, then nothing, on a connection kept open.
    Stalls,
    /// No answer at all.
    Silent,
}

/// The answer for each month's file; any other month is a 404, and `/moved` redirects to
/// December's file.
type Site = BTreeMap<&'static str, Answer>;

/// The fake DB-IP, and how many requests it answered.
async fn serve(site: Site) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("bound");
    let (site, requests) = (Arc::new(site), Arc::new(AtomicUsize::new(0)));
    let counted = requests.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream, site.clone(), addr, counted.clone()));
        }
    });
    (addr, requests)
}

async fn answer(mut stream: TcpStream, site: Arc<Site>, addr: SocketAddr, n: Arc<AtomicUsize>) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read_u8().await {
            Ok(byte) => head.push(byte),
            Err(_) => return,
        }
    }
    n.fetch_add(1, Ordering::SeqCst);
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split_whitespace().nth(1).unwrap_or_default();
    let month =
        (path.strip_prefix("/dbip-city-lite-")).and_then(|path| path.strip_suffix(".csv.gz"));
    let (status, extra, body) = match month.and_then(|month| site.get(month)) {
        _ if path == "/moved" => {
            let to = format!("Location: http://{addr}/dbip-city-lite-2026-12.csv.gz\r\n");
            ("302 Found", to, Vec::new())
        }
        None => ("404 Not Found", String::new(), Vec::new()),
        Some(Answer::File(file)) => ("200 OK", String::new(), file.clone()),
        Some(Answer::Declares(len)) => {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n");
            let _ = stream.write_all(head.as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            return;
        }
        Some(Answer::Endless) => {
            let _ = (stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")).await;
            while stream.write_all(&[0; 16 * 1024]).await.is_ok() {}
            return;
        }
        Some(Answer::Stalls) => {
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n0123456789";
            let _ = stream.write_all(head.as_bytes()).await;
            // Past any wait, a paused clock's day included: closing would end the body.
            std::future::pending::<()>().await;
            return;
        }
        Some(Answer::Silent) => {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            return;
        }
    };
    let len = body.len();
    let head =
        format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n{extra}\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
}

fn gz(csv: &str) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(csv.as_bytes()).expect("in memory");
    encoder.finish().expect("in memory")
}

/// December's file in [`slow`]'s answer.
static SLOW: LazyLock<Vec<u8>> = LazyLock::new(|| gz(CSV));

/// December's file a byte every 30 s, answered within the runtime, not by [`serve`]: a paused
/// clock moves on to the next timer whenever the runtime waits, and a byte the server wrote may
/// still be on its way through the socket then (macOS's loopback delivers it later), so the
/// stall limit could pass with it unread.
///
/// The answer skips reqwest's `send`, where a time limit of the request or of the client would
/// apply, to the body too: the request has none, and
/// [`the_client_puts_no_time_limit_on_a_download`] checks the client.
fn slow(get: reqwest_tls::RequestBuilder) -> geo::Sending {
    let request = get.build().expect("a request");
    let url = request.url().as_str();
    assert!(url.ends_with("/dbip-city-lite-2026-12.csv.gz"), "{url}");
    assert_eq!(request.timeout(), None, "a time limit on the download");
    let first = tokio::time::Instant::now() + Duration::from_secs(30);
    let body = Slow {
        file: &SLOW,
        wait: Box::pin(tokio::time::sleep_until(first)),
    };
    let response = reqwest_tls::Response::from(http::Response::new(reqwest_tls::Body::wrap(body)));
    Box::pin(async { Ok(response) })
}

/// The rest of a file: its next byte once `wait` ends, and each after it 30 s later.
struct Slow {
    file: &'static [u8],
    wait: Pin<Box<tokio::time::Sleep>>,
}

impl http_body::Body for Slow {
    type Data = &'static [u8];
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Infallible>>> {
        if self.file.is_empty() {
            return Poll::Ready(None);
        }
        ready!(self.wait.as_mut().poll(cx));
        let (byte, rest) = self.file.split_at(1);
        self.file = rest;
        let next = self.wait.deadline() + Duration::from_secs(30);
        self.wait.as_mut().reset(next);
        Poll::Ready(Some(Ok(http_body::Frame::data(byte))))
    }
}

/// The GeoIP folder under `root`, from DB-IP at `addr`, with the test caps, a 1 s stall limit
/// and the clock in December.
fn config(root: &Path, addr: SocketAddr) -> GeoConfig {
    GeoConfig {
        base: format!("http://{addr}"),
        max_download: MAX,
        stall: Duration::from_secs(1),
        limits: LIMITS,
        now: december,
        ..GeoConfig::new(&Paths::under(root))
    }
}

fn dir(root: &Path) -> std::path::PathBuf {
    Paths::under(root).geoip_dir()
}

/// Writes `month`'s table of [`CSV`] in the GeoIP folder, as an earlier run did.
fn install(root: &Path, month: &str) {
    std::fs::create_dir_all(dir(root)).expect("mkdir");
    let path = dir(root).join(format!("dbip-city-lite-{month}.zgeo"));
    let mut file = std::fs::File::create(path).expect("create");
    table::build(CSV.as_bytes(), &mut file, month, &LIMITS, net::public).expect("it builds");
}

/// What the GeoIP folder holds, sorted.
fn files(root: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir(root)).into_iter().flatten().flatten();
    let mut names: Vec<_> =
        (entries.map(|entry| entry.file_name().to_string_lossy().into_owned())).collect();
    names.sort();
    names
}

/// The view once its state is `state`.
async fn until(handle: &mut GeoHandle, state: GeoState) -> GeoView {
    let found = tokio::time::timeout(LIMIT, handle.view.wait_for(|view| view.state == state));
    let found = found.await.map(|view| view.expect("the task runs").clone());
    found.unwrap_or_else(|_| panic!("never {state:?}: {:?}", handle.view.borrow().state))
}

fn month(view: &GeoView) -> Option<&str> {
    view.table.as_deref().map(|table| table.month())
}

async fn fetch(handle: &GeoHandle) {
    handle
        .cmds
        .send(GeoCmd::Fetch)
        .await
        .expect("the task runs");
}

#[tokio::test]
async fn a_month_downloaded_becomes_the_table_in_use_and_the_older_one_goes() {
    let (addr, requests) = serve(Site::from([("2026-12", Answer::File(gz(CSV)))])).await;
    let root = tempfile::tempdir().expect("tempdir");
    install(root.path(), "2026-11");
    let mut handle = geo::spawn(config(root.path(), addr));
    // Before the task has opened the table, the map is not offered for download.
    assert_eq!(handle.view.borrow().state, GeoState::Building);
    let view = until(&mut handle, GeoState::Ready { newer: true }).await;
    assert_eq!(month(&view), Some("2026-11"));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "no request until a Fetch"
    );

    fetch(&handle).await;
    let view = until(&mut handle, GeoState::Ready { newer: false }).await;
    let table = view.table.expect("a table");
    assert_eq!(table.month(), "2026-12");
    let us = Place {
        cell: cell(37.42, -122.08),
        country: Country(*b"US"),
    };
    assert_eq!(table.lookup("8.8.8.8".parse().expect("an IP")), Some(us));
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // Nothing is newer, so a Fetch asks nothing, and comes after the cleanup of the last one.
    handle.view.mark_unchanged();
    fetch(&handle).await;
    within(handle.view.changed()).await.expect("the task runs");
    assert_eq!(handle.view.borrow().state, GeoState::Ready { newer: false });
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(files(root.path()), ["dbip-city-lite-2026-12.zgeo"]);
}

#[tokio::test]
async fn a_404_for_this_month_falls_back_to_the_month_before() {
    let (addr, requests) = serve(Site::from([("2026-11", Answer::File(gz(CSV)))])).await;
    let root = tempfile::tempdir().expect("tempdir");
    let mut handle = geo::spawn(config(root.path(), addr));
    fetch(&handle).await;
    let view = until(&mut handle, GeoState::Ready { newer: true }).await;
    assert_eq!(month(&view), Some("2026-11"));
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

/// A second click while the download is built (the build runs a blocking thread, so this task
/// sees `Building` first) is the same Fetch: it must not ask for December again after the build
/// and turn the new table's `Ready` into "not yet published".
#[tokio::test]
async fn a_fetch_sent_during_the_build_is_the_one_that_runs() {
    let (addr, requests) = serve(Site::from([("2026-11", Answer::File(gz(CSV)))])).await;
    let root = tempfile::tempdir().expect("tempdir");
    let mut handle = geo::spawn(config(root.path(), addr));
    until(&mut handle, GeoState::Absent).await;
    fetch(&handle).await;
    until(&mut handle, GeoState::Building).await;
    fetch(&handle).await;
    let view = until(&mut handle, GeoState::Ready { newer: true }).await;
    assert_eq!(month(&view), Some("2026-11"));
    let after = tokio::time::timeout(Duration::from_millis(500), handle.view.changed()).await;
    let state = handle.view.borrow().state.clone();
    assert!(after.is_err(), "the view changed to {state:?}");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn this_month_missing_with_the_one_before_installed_is_not_yet_published() {
    let (addr, requests) = serve(Site::from([("2026-11", Answer::File(gz(CSV)))])).await;
    let root = tempfile::tempdir().expect("tempdir");
    install(root.path(), "2026-11");
    let mut handle = geo::spawn(config(root.path(), addr));
    until(&mut handle, GeoState::Ready { newer: true }).await;
    fetch(&handle).await;
    let kind = GeoFail::NotYetPublished;
    let view = until(&mut handle, GeoState::Failed { kind }).await;
    assert_eq!(month(&view), Some("2026-11"), "the table stays in use");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "only this month is asked"
    );
    assert_eq!(files(root.path()), ["dbip-city-lite-2026-11.zgeo"]);
}

/// The clock of the test whose month turns, in seconds since 1970: 2026-12-15 00:00 UTC at first.
static TURNING: AtomicU64 = AtomicU64::new(1_797_292_800);

fn turning() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(TURNING.load(Ordering::SeqCst))
}

/// Zeal left running through the month's turn (in the tray, say) offers the new month within an
/// hour, and asks DB-IP nothing on its own.
#[tokio::test(start_paused = true)]
async fn ready_offers_the_month_the_clock_turns_to_within_an_hour() {
    let (addr, requests) = serve(Site::new()).await;
    let root = tempfile::tempdir().expect("tempdir");
    install(root.path(), "2026-12");
    let config = GeoConfig {
        now: turning,
        ..config(root.path(), addr)
    };
    let mut handle = geo::spawn(config);
    until(&mut handle, GeoState::Ready { newer: false }).await;

    // 2027-01-15 00:00 UTC.
    TURNING.store(1_799_971_200, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(3600)).await;
    let view = until(&mut handle, GeoState::Ready { newer: true }).await;
    assert_eq!(month(&view), Some("2026-12"));
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn both_months_missing_with_nothing_installed_fail_not_found() {
    let (addr, requests) = serve(Site::new()).await;
    let root = tempfile::tempdir().expect("tempdir");
    let mut handle = geo::spawn(config(root.path(), addr));
    fetch(&handle).await;
    let kind = GeoFail::NotFound;
    let view = until(&mut handle, GeoState::Failed { kind }).await;
    assert!(view.table.is_none());
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_download_over_the_cap_or_stalled_fails_and_leaves_nothing() {
    for (answer, kind) in [
        (Answer::Declares(MAX + 1), GeoFail::TooLarge),
        (Answer::Endless, GeoFail::TooLarge),
        (Answer::Stalls, GeoFail::Network),
        (Answer::Silent, GeoFail::Network),
    ] {
        let (addr, _) = serve(Site::from([("2026-12", answer)])).await;
        let root = tempfile::tempdir().expect("tempdir");
        install(root.path(), "2026-10");
        let mut handle = geo::spawn(config(root.path(), addr));
        until(&mut handle, GeoState::Ready { newer: true }).await;
        fetch(&handle).await;
        let view = until(&mut handle, GeoState::Failed { kind }).await;
        assert_eq!(month(&view), Some("2026-10"), "{kind:?}");
        assert_eq!(
            files(root.path()),
            ["dbip-city-lite-2026-10.zgeo"],
            "{kind:?}"
        );
    }
}

/// Merge review: the download had 30 minutes in all, as a release's had before sweep 2 T13, so
/// below about 47 KB/s DB-IP's 84.5 MB never finished, and each Retry began again from byte 0
/// under the same limit. Only a download that stops fails now, however long one that goes on
/// takes: this test checks the actor, whose answer comes from [`slow`], and
/// [`the_client_puts_no_time_limit_on_a_download`] checks reqwest's `send` and body.
#[tokio::test(start_paused = true)]
async fn a_slow_download_that_keeps_arriving_becomes_the_table_in_use() {
    // A byte every 30 s: over an hour in all, within the production stall limit.
    assert!(SLOW.len() > 2 * 60, "{} bytes", SLOW.len());
    // The server is asked nothing: `slow` answers.
    let (addr, requests) = serve(Site::new()).await;
    let root = tempfile::tempdir().expect("tempdir");
    let config = GeoConfig {
        stall: Duration::from_secs(60),
        send: slow,
        ..config(root.path(), addr)
    };
    let mut handle = geo::spawn(config);
    let began = tokio::time::Instant::now();
    fetch(&handle).await;
    // The clock is paused: the hours the download takes pass at once.
    let ended =
        |view: &GeoView| matches!(view.state, GeoState::Ready { .. } | GeoState::Failed { .. });
    let ended = handle.view.wait_for(ended);
    let view = tokio::time::timeout(Duration::from_secs(4 * 3600), ended).await;
    let view = view
        .expect("ended within 4 hours")
        .expect("the task runs")
        .clone();
    assert_eq!(view.state, GeoState::Ready { newer: false });
    assert_eq!(month(&view), Some("2026-12"));
    let took = began.elapsed();
    assert!(took > Duration::from_secs(60 * 60), "{took:?}");
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

/// What [`slow`]'s answer skips: reqwest applies the client's time limit on the whole and its
/// read timeout in `send` and to the body. The actor's client (shared with releases) and its
/// production `send` set neither, so an answer that has begun goes on for a day with no byte.
///
/// The answer begins on the real clock, which is paused only then. The server sends nothing
/// past its ten bytes and keeps the connection open, so what may still be on its way through
/// the socket is more of the body, never its end: the clock passing it changes nothing, and
/// within the day only a deadline of reqwest's can end the body.
#[tokio::test]
async fn the_client_puts_no_time_limit_on_a_download() {
    let (addr, requests) = serve(Site::from([("2026-12", Answer::Stalls)])).await;
    let root = tempfile::tempdir().expect("tempdir");
    let config = config(root.path(), addr);
    let client = config.client().expect("a client");
    let get = client.get(format!("http://{addr}/dbip-city-lite-2026-12.csv.gz"));
    let mut response = within((config.send)(get)).await.expect("an answer");
    let first = within(response.chunk()).await.expect("a body");
    assert!(first.is_some_and(|bytes| !bytes.is_empty()));

    tokio::time::pause();
    let rest = async {
        while response.chunk().await?.is_some() {}
        Ok::<_, reqwest_tls::Error>(())
    };
    let day = Duration::from_secs(24 * 3600);
    let rest = tokio::time::timeout(day, rest).await;
    assert!(rest.is_err(), "the body ended within a day: {rest:?}");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_file_that_does_not_decompress_is_invalid_and_one_past_a_cap_too_large() {
    let good = gz(CSV);
    let truncated = good[..good.len() - 4].to_vec();
    let mut crc = good.clone();
    let at = crc.len() - 8;
    crc[at] ^= 1;
    let bytes = Limits {
        bytes: 100,
        ..LIMITS
    };
    let rows = Limits { rows: 2, ..LIMITS };
    for (case, file, limits, kind) in [
        ("truncated", truncated, LIMITS, GeoFail::Invalid),
        ("a wrong CRC", crc, LIMITS, GeoFail::Invalid),
        ("over the uncompressed cap", good.clone(), bytes, GeoFail::TooLarge),
        ("over the row cap", good, rows, GeoFail::TooLarge),
    ] {
        let (addr, _) = serve(Site::from([("2026-12", Answer::File(file))])).await;
        let root = tempfile::tempdir().expect("tempdir");
        let config = GeoConfig {
            limits,
            ..config(root.path(), addr)
        };
        let mut handle = geo::spawn(config);
        fetch(&handle).await;
        let view = until(&mut handle, GeoState::Failed { kind }).await;
        assert!(view.table.is_none(), "{case}");
        assert!(
            files(root.path()).is_empty(),
            "{case}: {:?}",
            files(root.path())
        );
    }
}

#[tokio::test]
async fn cancel_goes_back_to_the_state_before_and_removes_the_download() {
    let (addr, requests) = serve(Site::from([("2026-12", Answer::Stalls)])).await;
    let root = tempfile::tempdir().expect("tempdir");
    install(root.path(), "2026-11");
    let config = GeoConfig {
        stall: Duration::from_secs(600),
        ..config(root.path(), addr)
    };
    let mut handle = geo::spawn(config);
    until(&mut handle, GeoState::Ready { newer: true }).await;
    fetch(&handle).await;
    let download = dir(root.path()).join(".download-2026-12.csv.gz");
    within(async {
        while !download.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(matches!(
        handle.view.borrow().state,
        GeoState::Fetching { .. }
    ));

    handle
        .cmds
        .send(GeoCmd::Cancel)
        .await
        .expect("the task runs");
    let view = until(&mut handle, GeoState::Ready { newer: true }).await;
    assert_eq!(month(&view), Some("2026-11"));
    assert_eq!(files(root.path()), ["dbip-city-lite-2026-11.zgeo"]);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn leftovers_of_a_killed_build_go_at_start_and_the_table_in_use_stays() {
    let root = tempfile::tempdir().expect("tempdir");
    install(root.path(), "2026-11");
    for leftover in [".download-2026-12.csv.gz", ".build-2026-12.zgeo"] {
        std::fs::write(dir(root.path()).join(leftover), b"half").expect("write");
    }
    let (addr, requests) = serve(Site::new()).await;
    let mut handle = geo::spawn(config(root.path(), addr));
    let view = until(&mut handle, GeoState::Ready { newer: true }).await;
    assert_eq!(month(&view), Some("2026-11"));
    assert_eq!(files(root.path()), ["dbip-city-lite-2026-11.zgeo"]);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn older_months_and_a_table_that_does_not_open_go_at_start() {
    let root = tempfile::tempdir().expect("tempdir");
    for month in ["2026-09", "2026-10", "2026-11"] {
        install(root.path(), month);
    }
    let damaged = dir(root.path()).join("dbip-city-lite-2026-12.zgeo");
    std::fs::write(damaged, b"ZEALGEO1").expect("write");
    let (addr, _) = serve(Site::new()).await;
    let mut handle = geo::spawn(config(root.path(), addr));
    let view = until(&mut handle, GeoState::Ready { newer: true }).await;
    assert_eq!(month(&view), Some("2026-11"));
    assert_eq!(files(root.path()), ["dbip-city-lite-2026-11.zgeo"]);
}

/// The client the actor builds for DB-IP's base refuses `http:`, and reqwest checks each
/// redirect's scheme as it checks the first URL's (its `redirect.rs`), so it follows no `http:`
/// redirect either. A redirect from `https:` needs a TLS server this test does not have: the
/// server redirects from `http:`, which the client for a test's `http:` base follows.
#[tokio::test]
async fn the_production_client_sends_no_http_request() {
    let root = tempfile::tempdir().expect("tempdir");
    let production = GeoConfig::new(&Paths::under(root.path()));
    assert_eq!(production.base, "https://download.db-ip.com/free");

    let (addr, requests) = serve(Site::from([("2026-12", Answer::File(gz(CSV)))])).await;
    let url = format!("http://{addr}/moved");
    let plain = config(root.path(), addr).client().expect("a client");
    let followed = within(plain.get(&url).send()).await.expect("it follows");
    assert_eq!(followed.url().path(), "/dbip-city-lite-2026-12.csv.gz");
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    let https = production.client().expect("a client");
    let refused = within(https.get(&url).send()).await;
    assert!(refused.is_err());
    assert_eq!(requests.load(Ordering::SeqCst), 2, "no request");
}
