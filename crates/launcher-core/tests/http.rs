//! The status server (`launcher_core::http`) over raw sockets: `/` and `/status` serve the
//! current document and `/healthz` follows the Alerts tick; another method and another path are
//! refused; a head over 8 KiB gets 431; a slow head is dropped at 5 s; the 17th connection waits
//! for a free one; and an address beyond this computer is served with a warning.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    alerts::{
        RuleState,
        status::{self, Inputs},
    },
    http,
    recorder::Latest,
};
use launcher_types::status::{Mode, StatusDoc};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, watch},
    time::{Instant, timeout},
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
    format!(
        "{method} {path} HTTP/1.1\r\nHost: zeal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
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

    // The Alerts task stops ticking: its last document is 91 s old.
    let stale = doc(now() - 91, "stopped");
    docs.send_replace(stale.clone());
    let expected = serde_json::to_value(&*stale).expect("serializes");
    within(async {
        while ask(addr, &request("GET", "/healthz")).await.0 != 503 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let (code, body) = ask(addr, &request("GET", "/status")).await;
    assert_eq!(code, 200);
    let served: Value = serde_json::from_str(&body).expect("JSON");
    assert_eq!(served, expected, "the newest document");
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
        let start = "GET /healthz HTTP/1.1\r\nHost: zeal\r\nConnection: close\r\nX-Pad: ";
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
        .write_all(b"GET /status HTTP/1.1\r\nHost: zeal\r\n")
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
async fn the_17th_connection_waits_for_a_free_one() {
    let (addr, _docs) = server(doc(now(), "bench")).await;
    // Sixteen connections that send nothing take every slot, until their head times out at 5 s.
    let mut idle = Vec::new();
    for _ in 0..16 {
        idle.push(TcpStream::connect(addr).await.expect("connects"));
    }
    let mut waiting = TcpStream::connect(addr)
        .await
        .expect("queued by the system");
    let ask = request("GET", "/healthz");
    waiting.write_all(ask.as_bytes()).await.expect("sends");
    let mut answer = String::new();
    let early = timeout(Duration::from_secs(1), waiting.read_to_string(&mut answer));
    assert!(
        early.await.is_err(),
        "answered while 16 are open: {answer:?}"
    );
    // One closes: the 17th is accepted and answered.
    drop(idle.pop());
    within(waiting.read_to_string(&mut answer))
        .await
        .expect("reads");
    assert_eq!(parse(&answer), (200, "ok".into()));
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
}
