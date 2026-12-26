//! The status server (`launcher_core::http`) over raw sockets: `/` and `/status` serve the
//! current document and `/healthz` follows the Alerts tick; another method and another path are
//! refused; a head over 8 KiB gets 431; a slow head is dropped at 5 s; the 17th connection is
//! closed; a connection that keeps asking has no age limit, while a write that waits 30 s on a
//! slow reader fails; on loopback, a `Host` of another computer gets 421; and an address beyond
//! this computer is served with a warning.

use std::{
    io::ErrorKind,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use http_body_util::Full;
use hyper::{Response, body::Bytes};
use launcher_core::{
    alerts::{
        RuleState,
        status::{self, Inputs},
    },
    http,
    perf::summary::PerfPages,
    recorder::Latest,
};
use launcher_types::status::{Mode, StatusDoc};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, watch},
    time::Instant,
};
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

#[path = "support/helpers.rs"]
mod support;
use support::{Lines, within};

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.expect("the clock is past 1970").as_secs()
}

/// A document built at `at` by a Zeal named `name`.
fn doc(at: u64, name: &str) -> Arc<StatusDoc> {
    Arc::new(status::build(&Inputs {
        now: at,
        version: "0.1.0",
        mode: Mode::Headless,
        name,
        started_at: at,
        webhook: None,
        nodes: Vec::new(),
        herds: &[],
        volumes: &[],
        rules: &RuleState::default(),
        latest: &Latest::default(),
        alerts: &[],
        perf: &PerfPages::default(),
        p2p: None,
    }))
}

/// The server on a free loopback port, serving the documents the sender publishes.
async fn server(first: Arc<StatusDoc>) -> (SocketAddr, watch::Sender<Arc<StatusDoc>>) {
    let (docs, doc) = watch::channel(first);
    let any = "127.0.0.1:0".parse().expect("an address");
    let addr = http::spawn_status(any, doc).await.expect("binds");
    (addr, docs)
}

/// A request for `path` that closes its connection after the answer.
fn request(method: &str, path: &str) -> String {
    to_host(method, path, "localhost:9900")
}

/// [`request`] with the `Host` header `host`.
fn to_host(method: &str, path: &str, host: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

/// The status and the body of an answer read to its end.
fn parse(answer: &str) -> (u16, String) {
    let code = answer
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok());
    let code = code.unwrap_or_else(|| panic!("an HTTP status line: {answer:?}"));
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    (code, body.to_owned())
}

/// `request` sent on a new connection, and the answer's status and body.
async fn ask(addr: SocketAddr, request: &str) -> (u16, String) {
    within(async {
        let mut stream = TcpStream::connect(addr).await.expect("connects");
        stream.write_all(request.as_bytes()).await.expect("sends");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.expect("reads");
        parse(&answer)
    })
    .await
}

#[tokio::test]
async fn status_serves_the_current_document_and_healthz_follows_the_tick() {
    let first = doc(now(), "bench");
    let (addr, docs) = server(first.clone()).await;
    let expected = serde_json::to_value(&*first).expect("serializes");
    for path in ["/", "/status"] {
        let (code, body) = ask(addr, &request("GET", path)).await;
        assert_eq!(code, 200, "{path}");
        let served: Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(served, expected, "{path}");
    }
    assert_eq!(
        ask(addr, &request("GET", "/healthz")).await,
        (200, "ok".into())
    );

    // The wall clock steps back an hour: a document that comes is a tick all the same.
    let stepped = doc(now() - 3_600, "stepped");
    docs.send_replace(stepped.clone());
    let expected = serde_json::to_value(&*stepped).expect("serializes");
    let served = |expected: Value| async move {
        loop {
            let (code, body) = ask(addr, &request("GET", "/status")).await;
            if code == 200 && serde_json::from_str::<Value>(&body).ok() == Some(expected.clone()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    within(served(expected)).await;
    assert_eq!(ask(addr, &request("GET", "/healthz")).await.0, 200);
    // Then the Alerts task stops ticking: 91 s pass on the monotonic clock with no document,
    // which the wall clock, stepped back, does not show.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(91)).await;
    tokio::time::resume();
    assert_eq!(
        ask(addr, &request("GET", "/healthz")).await,
        (503, "stale".into())
    );
}

#[tokio::test]
async fn another_method_and_another_path_are_refused() {
    let (addr, _docs) = server(doc(now(), "bench")).await;
    for method in ["POST", "PUT", "DELETE", "OPTIONS"] {
        assert_eq!(
            ask(addr, &request(method, "/status")).await.0,
            405,
            "{method}"
        );
    }
    for path in ["/metrics", "/status/", "/statusx", "/healthz/x"] {
        assert_eq!(ask(addr, &request("GET", path)).await.0, 404, "{path}");
    }
}

#[tokio::test]
async fn a_head_over_8_kib_is_refused() {
    let (addr, _docs) = server(doc(now(), "bench")).await;
    let head = |size: usize| {
        let start = "GET /healthz HTTP/1.1\r\nHost: localhost:9900\r\nConnection: close\r\nX-Pad: ";
        let pad = "a".repeat(size - start.len() - 4);
        format!("{start}{pad}\r\n\r\n")
    };
    // 7 KiB is under the cap.
    assert_eq!(ask(addr, &head(7 * 1024)).await, (200, "ok".into()));
    // Of a 9 KiB head, the server refuses at 8 KiB without reading the rest. The test sends only
    // those 8 KiB: bytes it left unread would make its close a reset, which on Windows drops
    // the answer before the client reads it.
    let nine = head(9 * 1024);
    let (code, _) = ask(addr, &nine[..8 * 1024]).await;
    assert_eq!(code, 431);
}

#[tokio::test]
async fn a_slow_head_is_dropped_at_5_s() {
    let (addr, _docs) = server(doc(now(), "bench")).await;
    let mut stream = TcpStream::connect(addr).await.expect("connects");
    let started = Instant::now();
    stream
        .write_all(b"GET /status HTTP/1.1\r\nHost: localhost:9900\r\n")
        .await
        .expect("sends half a head");
    let mut answer = Vec::new();
    within(stream.read_to_end(&mut answer))
        .await
        .expect("closed");
    let waited = started.elapsed();
    assert!(
        (Duration::from_millis(4_500)..Duration::from_secs(8)).contains(&waited),
        "closed after {waited:?}"
    );
    assert!(
        !answer.starts_with(b"HTTP/1.1 200"),
        "no document for half a head"
    );
}

#[tokio::test]
async fn the_17th_connection_is_closed_while_16_are_open() {
    let (addr, _docs) = server(doc(now(), "bench")).await;
    // Sixteen connections that send nothing take every slot, until their head times out at 5 s.
    let mut idle = Vec::new();
    for _ in 0..16 {
        idle.push(TcpStream::connect(addr).await.expect("connects"));
    }
    // The system accepts the 17th, and the server closes it unanswered.
    let mut closed = TcpStream::connect(addr).await.expect("connects");
    let ask = request("GET", "/healthz");
    closed.write_all(ask.as_bytes()).await.expect("sends");
    let mut answer = String::new();
    // A close with the request unread is a reset, which some systems report as an error.
    let read = within(closed.read_to_string(&mut answer)).await;
    assert!(
        answer.is_empty(),
        "answered while 16 are open: {answer:?} ({read:?})"
    );
    // One closes: once the server sees it, a new connection is answered.
    drop(idle.pop());
    within(async {
        loop {
            let mut stream = TcpStream::connect(addr).await.expect("connects");
            stream.write_all(ask.as_bytes()).await.expect("sends");
            let mut answer = String::new();
            if stream.read_to_string(&mut answer).await.is_ok() && !answer.is_empty() {
                assert_eq!(parse(&answer), (200, "ok".into()));
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

/// A connection is not cut at an age: two requests sent at once, whose answers take 20 s each, are
/// both answered, 40 s after the connection opened. The second is read with the first, so no head
/// waits on the paused clock. The connection is an in-memory stream, not a socket: the paused
/// clock jumps ahead whenever the runtime waits, and a socket's bytes can arrive late enough
/// for it to fire the head timeout first.
#[tokio::test(start_paused = true)]
async fn a_connection_that_keeps_asking_is_served_past_30_s() {
    let (mut stream, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(http::serve_connection(server, |_request| async {
        tokio::time::sleep(Duration::from_secs(20)).await;
        Response::new(Full::new(Bytes::from_static(b"ok")))
    }));
    let started = Instant::now();
    let first = "GET /a HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n";
    let both = format!("{first}{}", request("GET", "/b"));
    stream.write_all(both.as_bytes()).await.expect("sends");
    let mut answers = String::new();
    stream.read_to_string(&mut answers).await.expect("reads");
    assert_eq!(answers.matches("HTTP/1.1 200").count(), 2, "{answers:?}");
    assert!(started.elapsed() >= Duration::from_secs(40));
}

/// On a loopback address, a request whose `Host` names another computer, as a DNS-rebinding web
/// page's does, gets 421; `localhost` and loopback IPs, with or without a port, are answered.
#[tokio::test]
async fn a_host_beyond_this_computer_is_refused_on_loopback() {
    let (addr, _docs) = server(doc(now(), "bench")).await;
    for host in [
        "evil.example:9900",
        "evil.example",
        "localhost.evil.example",
        "10.0.0.1:9900",
    ] {
        let (code, body) = ask(addr, &to_host("GET", "/status", host)).await;
        assert_eq!(code, 421, "{host}");
        assert!(!body.contains("updated_at"), "{host}: {body}");
    }
    for host in [
        "localhost",
        "LOCALHOST:9900",
        "127.0.0.1",
        "127.0.0.2:9900",
        "[::1]:9900",
    ] {
        assert_eq!(
            ask(addr, &to_host("GET", "/status", host)).await.0,
            200,
            "{host}"
        );
    }
}

/// A write that makes no progress for 30 s fails with `TimedOut`, and each step of progress
/// starts the 30 s again.
#[tokio::test(start_paused = true)]
async fn a_write_that_waits_30_s_on_a_slow_reader_fails() {
    let (mut client, server) = tokio::io::duplex(1024);
    let mut guarded = http::WriteGuard::new(server, http::WRITE_STALL);
    let started = Instant::now();
    // The client takes 512 bytes at 20 s, then nothing more; it is kept open to the end.
    let reader = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        let mut taken = [0; 512];
        client.read_exact(&mut taken).await.expect("reads");
        client
    });
    let err = guarded.write_all(&[0; 4096]).await.expect_err("stalls");
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    let waited = started.elapsed();
    assert!(
        (Duration::from_secs(50)..Duration::from_secs(51)).contains(&waited),
        "failed {waited:?} in, not 30 s after the progress at 20 s"
    );
    drop(reader.await.expect("the reader ends"));
}

#[tokio::test]
async fn an_address_beyond_this_computer_is_served_with_a_warning() {
    // The runtime has one thread, so this subscriber sees what the server logs as it binds.
    let (tx, mut warnings) = mpsc::unbounded_channel();
    let _default = tracing::subscriber::set_default(tracing_subscriber::registry().with(Lines {
        target: "launcher_core",
        level: Level::WARN,
        tx,
    }));
    let (_docs, doc) = watch::channel(doc(now(), "bench"));
    let loopback = "127.0.0.1:0".parse().expect("an address");
    http::spawn_status(loopback, doc.clone())
        .await
        .expect("binds");
    assert!(warnings.try_recv().is_err(), "no warning for loopback");
    let everywhere: SocketAddr = "0.0.0.0:0".parse().expect("an address");
    let bound = http::spawn_status(everywhere, doc).await.expect("binds");
    let warning = warnings.try_recv().expect("a warning");
    assert!(
        warning.message.contains("beyond this computer"),
        "{warning:?}"
    );
    let local = SocketAddr::from(([127, 0, 0, 1], bound.port()));
    assert_eq!(ask(local, &request("GET", "/healthz")).await.0, 200);
    // An address set beyond this computer answers any `Host`: its clients name it as they reach it.
    let named = to_host("GET", "/healthz", "bench.lan:9900");
    assert_eq!(ask(local, &named).await.0, 200);
}
