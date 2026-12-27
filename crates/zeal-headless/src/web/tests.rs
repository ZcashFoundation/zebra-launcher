//! The website's route through launcher-core's server on 127.0.0.1:0, as a browser or a proxy
//! reaches it, and its sign-in, sessions and checks in process, on a paused clock.

use std::{
    cell::RefCell,
    convert::Infallible,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    pin::{Pin, pin},
    sync::{
        Arc, OnceLock,
        atomic::Ordering::Relaxed,
        mpsc::{Receiver, Sender, SyncSender, channel, sync_channel},
    },
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use http_body_util::Full;
use hyper::{
    Request, StatusCode,
    body::{Body, Bytes, Frame},
};
use launcher_core::http;
use launcher_types::web::Role;
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
};

use super::{
    Answer, Run, Site,
    assets::{Asset, Assets, EMBEDDED},
    cmd::{Fail, WebCmd, free_space},
};
use crate::config::{self, Config};

const HOST: &str = "Host: localhost:9901\r\n";
const GZIP: &str = "Accept-Encoding: br, gzip;q=0.9\r\n";
const WASM: &str = "/ui-9e22d1a572e2a50_bg.wasm";
const ETAG: &str = "\"0123456789abcdef-gz\"";

/// The embedded UI's CSP, with a gzip file and an index of the test's own, so that the gzip
/// rules are tested on a build without a UI too.
fn site() -> &'static Assets {
    let list = Box::leak(Box::new([
        Asset {
            path: "/index.html",
            mime: "text/html; charset=utf-8",
            body: b"<p>index",
            etag: "\"0123456789abcdef\"",
            gzip: false,
            cache: "no-cache",
        },
        Asset {
            path: WASM,
            mime: "application/wasm",
            body: b"gzip bytes",
            etag: ETAG,
            gzip: true,
            cache: "public, max-age=31536000, immutable",
        },
    ]));
    let csp = EMBEDDED.csp;
    Box::leak(Box::new(Assets {
        build: None,
        csp,
        list,
    }))
}

/// The config with `web`, its `[web]` table, from a file in a folder that is gone once it is
/// read.
fn config(web: &str) -> Arc<Config> {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("headless.toml");
    let data = dir.path().join("data");
    let text = format!("data_dir = {data:?}\nname = \"bench\"\n[web]\n{web}\n");
    std::fs::write(&path, text).expect("the config can be written");
    Arc::new(config::load(&path).expect("the config loads"))
}

/// Serves `site` on 127.0.0.1:0 from a thread of its own, for the rest of the test binary's run.
fn serve(site: &'static Assets) -> SocketAddr {
    serve_with(site, "")
}

/// Serves the test's own UI with `admin` and `viewer`'s tokens and [`fake`]'s commands, as
/// [`serve`] does: for `top`'s client.
pub(crate) fn serve_tokens(admin: &str, viewer: &str) -> SocketAddr {
    serve_with(site(), &tokens(admin, viewer))
}

/// [`serve`] with `web` as the config's `[web]` table.
fn serve_with(site: &'static Assets, web: &str) -> SocketAddr {
    let web = web.to_owned();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime starts");
        runtime.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
            tx.send(listener.local_addr().expect("the port is bound"))
                .expect("the test waits for the address");
            let (_keep, config) = watch::channel(config(&web));
            let started = Arc::clone(&config.borrow());
            let site = Arc::new(Site::new(
                site,
                config,
                started,
                fake(watch::channel(true).1).0,
            ));
            let route = move |request| Arc::clone(&site).route(request);
            http::serve(listener, 64, route).await;
        });
    });
    rx.recv().expect("the server binds")
}

fn connect(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect(addr).expect("the server listens");
    (stream.set_read_timeout(Some(Duration::from_secs(20)))).expect("a timeout can be set");
    stream
}

/// What the server answers to `request` until it closes the connection.
fn ask(addr: SocketAddr, request: &[u8]) -> String {
    let mut stream = connect(addr);
    stream.write_all(request).expect("the request is sent");
    let mut answer = Vec::new();
    // A server that refuses a head before reading it all may then reset the connection.
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).into_owned()
}

/// `GET target` with `headers`, which hold the `Host`.
fn get(addr: SocketAddr, target: &str, headers: &str) -> String {
    let request = format!("GET {target} HTTP/1.1\r\n{headers}Connection: close\r\n\r\n");
    ask(addr, request.as_bytes())
}

fn status(answer: &str) -> &str {
    answer.split(' ').nth(1).unwrap_or_default()
}

fn head(answer: &str) -> &str {
    answer.split("\r\n\r\n").next().unwrap_or_default()
}

fn header<'a>(answer: &'a str, name: &str) -> Option<&'a str> {
    let mut lines = head(answer).lines().skip(1);
    let line = lines.find_map(|line| {
        line.split_once(':')
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
    });
    line.map(|(_, value)| value.trim())
}

#[test]
fn every_answer_the_route_makes_has_the_csp_and_the_same_origin_headers() {
    // The CSP allows the served index's one inline script by its sha256, and the placeholder
    // page, which has none, no script of its own.
    let embedded = serve(&EMBEDDED);
    let index = get(embedded, "/", HOST);
    let page = index.split_once("\r\n\r\n").map_or("", |(_, page)| page);
    let loader = page.split_once("<script type=\"module\">");
    let loader = loader.and_then(|(_, rest)| rest.split_once("</script>"));
    let hash = loader.map(|(loader, _)| STANDARD.encode(Sha256::digest(loader)));
    assert_eq!(hash.is_some(), EMBEDDED.build.is_some(), "{page}");
    let meta = page.contains("<meta name=\"zeal-web\" content=\"1\">");
    assert_eq!(meta, EMBEDDED.build.is_some(), "{page}");
    let script = hash.map_or(String::new(), |hash| format!(" 'sha256-{hash}'"));
    let csp = format!(
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'{script}; style-src 'self' \
         'unsafe-inline'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; \
         form-action 'none'; frame-ancestors 'none'"
    );

    let own = serve(site());
    let options = format!("OPTIONS / HTTP/1.1\r\n{HOST}Connection: close\r\n\r\n");
    let answers = [
        ("200", index),
        ("200", get(own, WASM, &format!("{HOST}{GZIP}"))),
        ("400", get(own, "/", "")),
        ("401", get(own, "/api/v1/session", HOST)),
        ("404", get(own, "/nothing", HOST)),
        ("405", ask(own, options.as_bytes())),
        ("406", get(own, WASM, HOST)),
        ("414", get(own, &format!("/{}", "a".repeat(256)), HOST)),
    ];
    let same = [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
    ];
    for (code, answer) in &answers {
        assert_eq!(status(answer), *code, "{answer}");
        let policy = header(answer, "content-security-policy");
        assert_eq!(policy, Some(csp.as_str()), "{answer}");
        for (name, value) in same {
            assert_eq!(header(answer, name), Some(value), "{name}: {answer}");
        }
        let cors = head(answer)
            .to_ascii_lowercase()
            .contains("access-control-");
        assert!(!cors, "{answer}");
    }
    assert_eq!(header(&answers[5].1, "allow"), Some("GET"));
}

#[test]
fn a_gzip_file_needs_gzip_and_a_matching_etag_gets_304() {
    let addr = serve(site());
    let wasm = get(addr, WASM, &format!("{HOST}{GZIP}"));
    assert_eq!(status(&wasm), "200", "{wasm}");
    assert!(wasm.ends_with("\r\n\r\ngzip bytes"), "{wasm}");
    for (name, value) in [
        ("content-type", "application/wasm"),
        ("content-encoding", "gzip"),
        ("vary", "accept-encoding"),
        ("etag", ETAG),
        ("cache-control", "public, max-age=31536000, immutable"),
    ] {
        assert_eq!(header(&wasm, name), Some(value), "{name}: {wasm}");
    }

    // Without gzip: 406, which no cache keeps.
    for refused in ["", "Accept-Encoding: identity, br\r\n"] {
        let answer = get(addr, WASM, &format!("{HOST}{refused}"));
        assert_eq!(status(&answer), "406", "{refused:?}: {answer}");
        assert!(answer.ends_with("send Accept-Encoding: gzip"), "{answer}");
        assert_eq!(header(&answer, "vary"), Some("accept-encoding"));
        assert_eq!(header(&answer, "cache-control"), None, "{answer}");
    }

    let matching = [ETAG.to_string(), format!("\"other\", W/{ETAG}"), "*".into()];
    for tag in matching {
        let answer = get(addr, WASM, &format!("{HOST}{GZIP}If-None-Match: {tag}\r\n"));
        assert_eq!(status(&answer), "304", "{tag}: {answer}");
        assert_eq!(header(&answer, "etag"), Some(ETAG), "{answer}");
        assert!(answer.ends_with("\r\n\r\n"), "no body: {answer}");
    }
    let other = format!("{HOST}{GZIP}If-None-Match: \"0123456789abcdef\"\r\n");
    assert_eq!(status(&get(addr, WASM, &other)), "200");

    // The index is raw, needs no gzip, and is checked again at each load.
    let index = get(addr, "/", HOST);
    assert_eq!(status(&index), "200", "{index}");
    assert!(index.ends_with("\r\n\r\n<p>index"), "{index}");
    assert_eq!(header(&index, "cache-control"), Some("no-cache"));
    assert_eq!(header(&index, "content-encoding"), None);
    assert_eq!(header(&index, "vary"), None);
    assert!(get(addr, "/index.html", HOST).ends_with("\r\n\r\n<p>index"));
}

#[test]
fn a_missing_doubled_or_unparseable_host_gets_400() {
    let addr = serve(site());
    for host in [
        "",
        "Host: localhost\r\nHost: localhost\r\n",
        "Host: localhost:99x\r\n",
        "Host: localhost:\r\n",
        "Host: user@localhost\r\n",
        "Host: local host\r\n",
    ] {
        let answer = get(addr, "/", host);
        assert_eq!(status(&answer), "400", "{host:?}: {answer}");
    }
    for host in [
        "localhost",
        "[::1]:9901",
        "zeal.example.org",
        "127.0.0.1:9901",
    ] {
        let answer = get(addr, "/", &format!("Host: {host}\r\n"));
        assert_eq!(status(&answer), "200", "{host}: {answer}");
    }
}

#[test]
fn a_long_head_path_or_query_is_refused() {
    let addr = serve(site());
    // 431 is hyper's: past 8 KiB, and past 32 header lines in a short head.
    let long = format!("{HOST}X-Long: {}\r\n", "a".repeat(9 * 1024));
    assert_eq!(status(&get(addr, "/", &long)), "431");
    let lines = |count| {
        format!(
            "{HOST}{}",
            (0..count)
                .map(|n| format!("X-{n}: 1\r\n"))
                .collect::<String>()
        )
    };
    // With `Host` and `Connection`, 30 lines more make 32, which fit, and 31 make 33.
    assert_eq!(status(&get(addr, "/", &lines(30))), "200");
    assert!(lines(31).len() < 1024);
    assert_eq!(status(&get(addr, "/", &lines(31))), "431");

    for (target, code) in [
        (format!("/{}", "a".repeat(255)), "404"),
        (format!("/{}", "a".repeat(256)), "414"),
        (format!("/?{}", "a".repeat(512)), "200"),
        (format!("/?{}", "a".repeat(513)), "414"),
    ] {
        let answer = get(addr, &target, HOST);
        assert_eq!(status(&answer), code, "{} B: {answer}", target.len());
    }
}

#[test]
fn an_idle_connection_is_closed_after_5_s() {
    let addr = serve(site());
    let mut stream = connect(addr);
    let request = format!("GET /nothing HTTP/1.1\r\n{HOST}\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("the request is sent");
    let mut answer = Vec::new();
    let mut buf = [0; 4096];
    while !answer.ends_with(b"not found") {
        let read = stream.read(&mut buf).expect("the answer arrives");
        assert_ne!(read, 0, "kept alive: {}", String::from_utf8_lossy(&answer));
        answer.extend_from_slice(&buf[..read]);
    }
    let idle = Instant::now();
    assert_eq!(stream.read(&mut buf).ok(), Some(0), "closed");
    let idle = idle.elapsed();
    assert!(
        idle > Duration::from_secs(4) && idle < Duration::from_secs(8),
        "{idle:?}"
    );
}

#[test]
fn an_h2c_preface_is_refused() {
    let answer = ask(serve(site()), b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    let refused = answer.is_empty()
        || ["HTTP/1.1 4", "HTTP/1.1 5"]
            .iter()
            .any(|s| answer.starts_with(s));
    assert!(refused, "{answer:?}");
}

#[test]
fn hyper_is_built_without_tracing() {
    // hyper's `tracing` feature logs about requests; Zeal logs no request.
    let lock = include_str!("../../../../Cargo.lock");
    let hyper = lock
        .split("[[package]]\n")
        .find(|p| p.starts_with("name = \"hyper\"\n"));
    let hyper = hyper.expect("Cargo.lock has hyper");
    let dependencies = hyper
        .split_once("dependencies = [")
        .map_or("", |(_, deps)| deps);
    let dependencies = dependencies.split(']').next().unwrap_or_default();
    assert!(dependencies.contains("\"http\""), "{hyper}");
    assert!(!dependencies.contains("\"tracing"), "{hyper}");
}

// Sign-in, sessions and the checks, in process.

/// A token of `prefix` whose 43 characters are all `c`.
pub(crate) fn token(prefix: &str, c: char) -> String {
    format!("{prefix}{}", String::from(c).repeat(43))
}

/// The `[web]` keys that hold `admin` and `viewer`'s hashes.
fn tokens(admin: &str, viewer: &str) -> String {
    let hash = |token: &str| format!("sha256:{:x}", Sha256::digest(token));
    format!(
        "admin_token = \"{}\"\nviewer_token = \"{}\"",
        hash(admin),
        hash(viewer)
    )
}

/// A site on the test's own UI, with its config's sender for reloads, and its commands'.
struct Web {
    site: Arc<Site>,
    config: watch::Sender<Arc<Config>>,
    /// Lets [`HELD`] commands run, while it says so.
    open: watch::Sender<bool>,
    /// The commands run so far.
    ran: Arc<std::sync::atomic::AtomicUsize>,
}

/// The commands [`fake`] holds until the test lets them run.
const HELD: [WebCmd; 3] = [
    WebCmd::CompareNodes,
    WebCmd::GetStatusDoc,
    WebCmd::ApplyConfig,
];

/// Commands that answer their name, as JSON, and `remove_node`'s 422: [`HELD`] ones once `open`
/// says so. Also the count of the commands that started.
fn fake(open: watch::Receiver<bool>) -> (Run, Arc<std::sync::atomic::AtomicUsize>) {
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&ran);
    let run: Run = Arc::new(move |cmd, _, _| {
        counted.fetch_add(1, Relaxed);
        let mut open = open.clone();
        Box::pin(async move {
            if HELD.contains(&cmd) {
                let _ = open.wait_for(|open| *open).await;
            }
            match cmd {
                WebCmd::RemoveNode => Err(Fail::Said(b"\"refused\"".to_vec())),
                _ => Ok(format!("\"{cmd:?}\"").into_bytes()),
            }
        })
    });
    (run, ran)
}

/// The loopback name a tunnel gives, and its page.
const LOCAL: [(&str, &str); 2] = [
    ("host", "localhost:9901"),
    ("origin", "http://localhost:9901"),
];
/// An https name through a proxy, and its page.
const PROXIED: [(&str, &str); 2] = [
    ("host", "zeal.example.org"),
    ("origin", "https://zeal.example.org"),
];
const JSON: (&str, &str) = ("content-type", "application/json");

impl Web {
    fn new(admin: &str, viewer: &str) -> Self {
        lines();
        let (config, loaded) = watch::channel(config(&tokens(admin, viewer)));
        let (open, gate) = watch::channel(true);
        let (run, ran) = fake(gate);
        let started = Arc::clone(&loaded.borrow());
        let site = Arc::new(Site::new(site(), loaded, started, run));
        Self {
            site,
            config,
            open,
            ran,
        }
    }

    /// A SIGHUP that loads `admin` and `viewer`.
    fn reload(&self, admin: &str, viewer: &str) {
        self.config.send_replace(config(&tokens(admin, viewer)));
    }

    async fn ask<B: super::In>(&self, request: Request<B>) -> Answer {
        Arc::clone(&self.site).route(request).await
    }

    /// `method path` with `headers` and `body`.
    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = Full::new(Bytes::from(body.to_owned()));
        self.ask(request.body(body).expect("a valid request")).await
    }

    /// A sign-in with `token` from the page of `at`, `cookie` presented.
    async fn sign_in(&self, at: [(&str, &str); 2], token: &str, cookie: &str) -> Answer {
        let body = format!("{{\"token\":\"{token}\"}}");
        let headers = [at[0], at[1], JSON, ("cookie", cookie)];
        self.send("POST", "/api/v1/login", &headers, &body).await
    }

    /// The `name=id` a sign-in through `at` with `token` sets.
    async fn signed_in(&self, at: [(&str, &str); 2], token: &str) -> String {
        let answer = self.sign_in(at, token, "").await;
        assert_eq!(answer.status(), StatusCode::NO_CONTENT, "{token}");
        cookie(&answer).expect("a cookie")
    }

    /// `GET api/v1/session` through `host` with `cookie`.
    async fn session(&self, host: &str, cookie: &str) -> Answer {
        let headers = [("host", host), ("cookie", cookie)];
        self.send("GET", "/api/v1/session", &headers, "").await
    }

    async fn status(&self, host: &str, cookie: &str) -> StatusCode {
        self.session(host, cookie).await.status()
    }
}

/// The `name=value` of `answer`'s `Set-Cookie`.
fn cookie(answer: &Answer) -> Option<String> {
    let set = answer.headers().get("set-cookie")?.to_str().ok()?;
    set.split(';').next().map(str::to_string)
}

/// `answer`'s body, which it holds whole, as text.
fn text(answer: &Answer) -> String {
    String::from_utf8_lossy(&answer.body().0).into_owned()
}

thread_local! {
    /// Where the lines this thread logs go, while its test reads them.
    static LINES: RefCell<Option<Sender<String>>> = const { RefCell::new(None) };
}

/// The lines this thread logs from now on, through one subscriber for the whole test binary.
/// [`Web::new`] sets it first, before any of the website's events is logged: tracing keeps an
/// event's interest from its first use, so a subscriber of a test's own could miss an event
/// that another test's thread logged first.
fn lines() -> Receiver<String> {
    struct Lines;
    impl Write for Lines {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let line = String::from_utf8_lossy(buf).into_owned();
            LINES.with_borrow(|tx| tx.as_ref().map(|tx| tx.send(line)));
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    static ONE: OnceLock<()> = OnceLock::new();
    ONE.get_or_init(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(|| Lines);
        tracing::subscriber::set_global_default(subscriber.finish()).expect("the only one");
    });
    let (tx, rx) = channel();
    LINES.set(Some(tx));
    rx
}

#[tokio::test(start_paused = true)]
async fn without_a_session_every_api_route_but_the_sign_in_gets_401() {
    let web = Web::new(&token("zeal_a_", 'a'), &token("zeal_v_", 'v'));
    let post = [LOCAL[0], LOCAL[1], JSON];
    for answer in [
        web.session("localhost:9901", "").await,
        web.session("localhost:9901", "zeal-9901=nothing").await,
        web.send("POST", "/api/v1/logout", &post, "{}").await,
        web.send("POST", "/api/v1/invoke/stop_node", &post, "{}")
            .await,
        web.send("GET", "/api/v1/nothing", &[LOCAL[0]], "").await,
    ] {
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
        // No name, version, build or path: the same fixed body each time.
        assert_eq!(text(&answer), "not signed in");
        assert_eq!(answer.headers()["cache-control"], "no-store");
        assert!(answer.headers().get("set-cookie").is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn a_token_signs_in_only_as_the_role_of_the_key_that_holds_it() {
    let (admin, viewer) = (token("zeal_a_", 'a'), token("zeal_v_", 'v'));
    let web = Web::new(&admin, &viewer);
    let wrong = [
        token("zeal_a_", 'b'),
        token("zeal_v_", 'b'),
        format!("{admin}a"),
        admin[..49].to_string(),
        admin.replace("zeal_a_", "zeal_x_"),
        String::new(),
    ];
    for token in &wrong {
        let answer = web.sign_in(LOCAL, token, "").await;
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED, "{token}");
        assert_eq!(text(&answer), "not signed in");
        assert!(cookie(&answer).is_none());
    }
    assert_eq!(web.site.counts.failed.load(Relaxed), 6);

    // A viewer: its session says so, and a write is refused for its role.
    let cookie = web.signed_in(LOCAL, &viewer).await;
    let session = web.session("localhost:9901", &cookie).await;
    assert_eq!(session.status(), StatusCode::OK);
    let about: serde_json::Value = serde_json::from_str(&text(&session)).expect("json");
    assert_eq!(about["role"], "viewer");
    assert_eq!(about["name"], "bench");
    assert!(about.get("bundled_offered").is_none());
    let stop = [LOCAL[0], LOCAL[1], JSON, ("cookie", &cookie)];
    let refused = web
        .send("POST", "/api/v1/invoke/stop_node", &stop, "{}")
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(web.site.counts.role.load(Relaxed), 1);

    // A token whose prefix names the other key's role: 401, and one line in the log.
    let (as_admin, as_viewer) = (token("zeal_v_", 'x'), token("zeal_a_", 'y'));
    let web = Web::new(&as_admin, &as_viewer);
    let lines = lines();
    for token in [&as_viewer, &as_viewer, &as_admin] {
        let answer = web.sign_in(LOCAL, token, "").await;
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED, "{token}");
    }
    let lines: Vec<String> = lines.try_iter().collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("web: a admin token matches viewer_token"),
        "{lines:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reload_ends_the_sessions_whose_key_holds_another_hash() {
    let (admin, viewer, other) = (
        token("zeal_a_", 'a'),
        token("zeal_v_", 'v'),
        token("zeal_a_", 'o'),
    );
    let web = Web::new(&admin, &viewer);
    let host = "localhost:9901";
    let a = web.signed_in(LOCAL, &admin).await;
    let v = web.signed_in(LOCAL, &viewer).await;
    // A new admin hash ends the admin sessions only.
    web.reload(&other, &viewer);
    assert_eq!(web.status(host, &a).await, StatusCode::UNAUTHORIZED);
    assert_eq!(web.status(host, &v).await, StatusCode::OK);
    let a = web.signed_in(LOCAL, &other).await;
    assert_eq!(web.status(host, &a).await, StatusCode::OK);

    // Swapped keys end both roles' sessions: each hash now names the other role.
    let (swapped_admin, swapped_viewer) = (token("zeal_v_", 'v'), token("zeal_a_", 'o'));
    web.reload(&swapped_admin, &swapped_viewer);
    for cookie in [&a, &v] {
        assert_eq!(web.status(host, cookie).await, StatusCode::UNAUTHORIZED);
    }
    for token in [&other, &viewer] {
        assert_eq!(
            web.sign_in(LOCAL, token, "").await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
}

/// A reload ends the sessions of a hash for good: the hash put back, with no request between
/// the two reloads, revives none.
#[tokio::test(start_paused = true)]
async fn a_hash_put_back_revives_no_session_it_ended() {
    let (admin, viewer) = (token("zeal_a_", 'a'), token("zeal_v_", 'v'));
    let web = Web::new(&admin, &viewer);
    let host = "localhost:9901";
    let (a, v) = (
        web.signed_in(LOCAL, &admin).await,
        web.signed_in(LOCAL, &viewer).await,
    );
    for key in [token("zeal_a_", 'o'), admin.clone()] {
        web.reload(&key, &viewer);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(web.status(host, &a).await, StatusCode::UNAUTHORIZED);
    assert_eq!(web.status(host, &v).await, StatusCode::OK);
    let again = web.signed_in(LOCAL, &admin).await;
    assert_eq!(web.status(host, &again).await, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn a_sign_in_never_reuses_a_cookie_or_reads_a_token_from_the_url() {
    let admin = token("zeal_a_", 'a');
    let web = Web::new(&admin, &token("zeal_v_", 'v'));
    let old = web.signed_in(LOCAL, &admin).await;
    let logout = [LOCAL[0], LOCAL[1], JSON, ("cookie", &old)];
    let out = web.send("POST", "/api/v1/logout", &logout, "{}").await;
    assert_eq!(out.status(), StatusCode::NO_CONTENT);
    assert_eq!(out.headers()["cache-control"], "no-store");
    let cleared = "zeal-9901=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0";
    assert_eq!(out.headers()["set-cookie"], cleared);
    assert_eq!(
        web.status("localhost:9901", &old).await,
        StatusCode::UNAUTHORIZED
    );

    for presented in [old.clone(), "zeal-9901=planted".into()] {
        let answer = web.sign_in(LOCAL, &admin, &presented).await;
        let fresh = cookie(&answer).expect("a new cookie");
        assert!(
            fresh.starts_with("zeal-9901=") && fresh != presented,
            "{fresh}"
        );
        assert_eq!(fresh.len(), "zeal-9901=".len() + 43);
        assert_eq!(web.status("localhost:9901", &fresh).await, StatusCode::OK);
        assert_eq!(
            web.status("localhost:9901", &presented).await,
            StatusCode::UNAUTHORIZED
        );
    }

    let url = format!("/api/v1/login?token={admin}");
    for body in [
        format!("{{\"token\":\"{}\"}}", token("zeal_a_", 'b')),
        "{}".into(),
        "".into(),
    ] {
        let answer = web
            .send("POST", &url, &[LOCAL[0], LOCAL[1], JSON], &body)
            .await;
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED, "{body}");
    }
}

#[tokio::test(start_paused = true)]
async fn sessions_expire_at_8_h_for_an_admin_and_24_h_for_a_viewer() {
    let (admin, viewer) = (token("zeal_a_", 'a'), token("zeal_v_", 'v'));
    let web = Web::new(&admin, &viewer);
    let host = "localhost:9901";
    let a = web.signed_in(LOCAL, &admin).await;
    let v = web.signed_in(LOCAL, &viewer).await;
    let about = |answer: Answer| {
        serde_json::from_str::<serde_json::Value>(&text(&answer)).expect("json")["expires_in"]
            .clone()
    };
    assert_eq!(about(web.session(host, &a).await), 8 * 3600);
    assert_eq!(about(web.session(host, &v).await), 24 * 3600);
    let hour = Duration::from_secs(3600);
    tokio::time::advance(8 * hour - Duration::from_secs(1)).await;
    assert_eq!(about(web.session(host, &a).await), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(web.status(host, &a).await, StatusCode::UNAUTHORIZED);
    assert_eq!(web.status(host, &v).await, StatusCode::OK);
    tokio::time::advance(16 * hour).await;
    assert_eq!(web.status(host, &v).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test(start_paused = true)]
async fn a_9th_admin_sign_in_ends_the_oldest_admin_session_never_a_viewers() {
    let (admin, viewer) = (token("zeal_a_", 'a'), token("zeal_v_", 'v'));
    let web = Web::new(&admin, &viewer);
    let host = "localhost:9901";
    let v = web.signed_in(LOCAL, &viewer).await;
    let mut admins = Vec::new();
    for _ in 0..9 {
        admins.push(web.signed_in(LOCAL, &admin).await);
    }
    assert_eq!(web.status(host, &admins[0]).await, StatusCode::UNAUTHORIZED);
    for cookie in admins[1..].iter().chain([&v]) {
        assert_eq!(web.status(host, cookie).await, StatusCode::OK);
    }
    // 32 viewers more: the first viewer's goes, and no admin's.
    for _ in 0..32 {
        web.signed_in(LOCAL, &viewer).await;
    }
    assert_eq!(web.status(host, &v).await, StatusCode::UNAUTHORIZED);
    for cookie in &admins[1..] {
        assert_eq!(web.status(host, cookie).await, StatusCode::OK);
    }
}

#[tokio::test(start_paused = true)]
async fn a_thousand_failed_sign_ins_write_at_most_2_lines_and_the_token_still_works() {
    let (admin, misnamed) = (token("zeal_a_", 'a'), token("zeal_a_", 'm'));
    let web = Web::new(&admin, &misnamed);
    let lines = lines();
    for n in 0..1000 {
        let token = match n % 3 {
            0 => token("zeal_a_", 'b'),
            1 => misnamed.clone(),
            _ => "zeal_a_short".into(),
        };
        assert_eq!(
            web.sign_in(LOCAL, &token, "").await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    web.site.counts.log();
    web.site.counts.log();
    let logged: Vec<String> = lines.try_iter().collect();
    assert!(logged.len() <= 2, "{logged:?}");
    let counted = "web: 1000 failed sign-ins, 0 refused for their role, 0 refused for their origin";
    assert!(
        logged.iter().any(|line| line.contains(counted)),
        "{logged:?}"
    );
    web.signed_in(LOCAL, &admin).await;
}

#[tokio::test(start_paused = true)]
async fn the_cookie_is_host_only_and_secure_through_https_and_per_port_on_loopback() {
    let admin = token("zeal_a_", 'a');
    let web = Web::new(&admin, &token("zeal_v_", 'v'));
    for (at, expected) in [
        (
            PROXIED,
            "__Host-zeal=<id>; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=28800",
        ),
        (
            LOCAL,
            "zeal-9901=<id>; Path=/; HttpOnly; SameSite=Strict; Max-Age=28800",
        ),
        (
            [("host", "127.0.0.1"), ("origin", "http://127.0.0.1")],
            "zeal-80=<id>; Path=/; HttpOnly; SameSite=Strict; Max-Age=28800",
        ),
        (
            [("host", "[::1]:9901"), ("origin", "http://[::1]:9901")],
            "zeal-9901=<id>; Path=/; HttpOnly; SameSite=Strict; Max-Age=28800",
        ),
    ] {
        let answer = web.sign_in(at, &admin, "").await;
        let set = answer.headers()["set-cookie"].to_str().expect("ascii");
        let id = set.split_once('=').and_then(|(_, rest)| rest.get(..43));
        let id = id.expect("the cookie's name, then its id");
        assert_eq!(set, expected.replace("<id>", id));
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_answers_only_through_its_host_and_its_cookies_name() {
    let admin = token("zeal_a_", 'a');
    let web = Web::new(&admin, &token("zeal_v_", 'v'));
    let local = web.signed_in(LOCAL, &admin).await;
    assert_eq!(web.status("localhost:9901", &local).await, StatusCode::OK);
    assert_eq!(web.status("LocalHost:9901", &local).await, StatusCode::OK);
    for host in ["127.0.0.1:9901", "localhost:9902", "zeal.example.org"] {
        let moved = local.replace(
            "9901=",
            &format!("{}=", host.rsplit(':').next().unwrap_or("80")),
        );
        for cookie in [&local, &moved] {
            assert_eq!(
                web.status(host, cookie).await,
                StatusCode::UNAUTHORIZED,
                "{host} {cookie}"
            );
        }
    }

    // Through the proxy's name only `__Host-zeal` is read: not a sibling site's `zeal`.
    let proxied = web.signed_in(PROXIED, &admin).await;
    let id = proxied.trim_start_matches("__Host-zeal=");
    assert_eq!(
        web.status("zeal.example.org", &proxied).await,
        StatusCode::OK
    );
    for name in ["zeal", "zeal-80", "zeal-443", "__host-zeal"] {
        let cookie = format!("{name}={id}");
        assert_eq!(
            web.status("zeal.example.org", &cookie).await,
            StatusCode::UNAUTHORIZED,
            "{name}"
        );
    }
    let among = format!("zeal=x; {proxied}; other=1");
    assert_eq!(web.status("zeal.example.org", &among).await, StatusCode::OK);
    assert_eq!(
        web.status("other.example.org", &proxied).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(start_paused = true)]
async fn a_write_or_sign_in_comes_from_this_sites_page_as_json() {
    let admin = token("zeal_a_", 'a');
    let web = Web::new(&admin, &token("zeal_v_", 'v'));
    let body = format!("{{\"token\":\"{admin}\"}}");
    let login = |headers: Vec<(&'static str, &'static str)>| {
        let body = body.clone();
        let web = &web;
        async move { web.send("POST", "/api/v1/login", &headers, &body).await }
    };
    let refused = [
        (vec![("host", "zeal.example.org"), JSON], 403),
        (
            vec![
                ("host", "zeal.example.org"),
                ("origin", "http://zeal.example.org"),
                JSON,
            ],
            403,
        ),
        (
            vec![
                ("host", "zeal.example.org"),
                ("origin", "https://evil.example"),
                JSON,
            ],
            403,
        ),
        (
            vec![("host", "zeal.example.org"), ("origin", "null"), JSON],
            403,
        ),
        (
            vec![
                ("host", "localhost:9901"),
                ("origin", "http://localhost:3000"),
                JSON,
            ],
            403,
        ),
        (
            vec![
                PROXIED[0],
                PROXIED[1],
                ("sec-fetch-site", "same-site"),
                JSON,
            ],
            403,
        ),
        (
            vec![
                PROXIED[0],
                PROXIED[1],
                ("sec-fetch-site", "cross-site"),
                JSON,
            ],
            403,
        ),
        (
            vec![
                PROXIED[0],
                PROXIED[1],
                ("origin", "https://zeal.example.org"),
                JSON,
            ],
            403,
        ),
        (
            vec![PROXIED[0], PROXIED[1], ("content-type", "text/plain")],
            415,
        ),
        (vec![PROXIED[0], PROXIED[1]], 415),
        (
            vec![
                ("host", "127.0.0.1.nip.io:9901"),
                ("origin", "http://127.0.0.1.nip.io:9901"),
                JSON,
            ],
            403,
        ),
        (
            vec![
                ("host", "localhost.example.org"),
                ("origin", "http://localhost.example.org"),
                JSON,
            ],
            403,
        ),
    ];
    for (count, (headers, status)) in (1..).zip(&refused) {
        let answer = login(headers.clone()).await;
        assert_eq!(answer.status().as_u16(), *status, "{headers:?}");
        assert_eq!(answer.headers()["cache-control"], "no-store");
        assert!(cookie(&answer).is_none());
        assert_eq!(web.site.counts.origin.load(Relaxed), count);
    }
    let passed = [
        vec![PROXIED[0], PROXIED[1], JSON],
        vec![
            PROXIED[0],
            ("origin", "HTTPS://Zeal.Example.ORG"),
            ("content-type", "Application/JSON; charset=utf-8"),
        ],
        vec![
            PROXIED[0],
            PROXIED[1],
            ("sec-fetch-site", "same-origin"),
            JSON,
        ],
        vec![LOCAL[0], LOCAL[1], JSON],
        vec![
            ("host", "[::1]:9901"),
            ("origin", "http://[::1]:9901"),
            JSON,
        ],
        vec![
            ("host", "127.0.0.1:9901"),
            ("origin", "http://127.0.0.1:9901"),
            JSON,
        ],
    ];
    for headers in passed {
        assert_eq!(
            login(headers.clone()).await.status(),
            StatusCode::NO_CONTENT,
            "{headers:?}"
        );
    }

    // A GET that another site's page asked for is refused before its session is looked up.
    let session = web.signed_in(PROXIED, &admin).await;
    for (site, status) in [
        ("cross-site", StatusCode::FORBIDDEN),
        ("same-site", StatusCode::FORBIDDEN),
        ("same-origin", StatusCode::OK),
        ("none", StatusCode::OK),
    ] {
        let headers = [PROXIED[0], ("cookie", &session), ("sec-fetch-site", site)];
        let answer = web.send("GET", "/api/v1/session", &headers, "").await;
        assert_eq!(answer.status(), status, "{site}");
    }
    assert_eq!(web.site.counts.origin.load(Relaxed), 14);
}

#[tokio::test(start_paused = true)]
async fn x_forwarded_headers_change_no_byte_of_an_answer() {
    let admin = token("zeal_a_", 'a');
    let web = Web::new(&admin, &token("zeal_v_", 'v'));
    let session = web.signed_in(LOCAL, &admin).await;
    let forwarded = [
        ("x-forwarded-for", "203.0.113.9"),
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", "zeal.example.org"),
    ];
    let login = format!("{{\"token\":\"{admin}\"}}");
    let asks = [
        (
            "GET",
            "/api/v1/session",
            vec![LOCAL[0], ("cookie", session.as_str())],
            "",
        ),
        (
            "GET",
            "/api/v1/session",
            vec![PROXIED[0], ("cookie", session.as_str())],
            "",
        ),
        (
            "POST",
            "/api/v1/login",
            vec![LOCAL[0], LOCAL[1], JSON],
            login.as_str(),
        ),
        (
            "POST",
            "/api/v1/login",
            vec![LOCAL[0], ("origin", "https://localhost:9901"), JSON],
            &login,
        ),
        (
            "POST",
            "/api/v1/nothing",
            vec![LOCAL[0], LOCAL[1], JSON, ("cookie", &session)],
            "{}",
        ),
        ("GET", "/", vec![LOCAL[0]], ""),
    ];
    // The id a sign-in sets is new each time: the rest of its answer is compared.
    let seen = |answer: Answer| {
        let mut headers = format!("{:?} {:?}", answer.status(), answer.headers());
        if let Some(cookie) = cookie(&answer) {
            let id = cookie.split_once('=').map_or("", |(_, id)| id);
            headers = headers.replace(id, "<id>");
        }
        (headers, text(&answer))
    };
    for (method, path, headers, body) in asks {
        let plain = seen(web.send(method, path, &headers, body).await);
        let more: Vec<_> = headers.iter().chain(&forwarded).copied().collect();
        assert_eq!(
            seen(web.send(method, path, &more, body).await),
            plain,
            "{method} {path}"
        );
    }
}

/// A body that never comes.
struct Stalled;

impl Body for Stalled {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Pending
    }
}

#[tokio::test(start_paused = true)]
async fn the_sign_in_routes_take_only_a_small_quick_post_and_every_api_answer_is_no_store() {
    let admin = token("zeal_a_", 'a');
    let web = Web::new(&admin, &token("zeal_v_", 'v'));
    let host = "localhost:9901";
    let session = web.signed_in(LOCAL, &admin).await;
    let headers = [LOCAL[0], LOCAL[1], JSON, ("cookie", &session)];
    for method in ["GET", "HEAD", "PUT", "OPTIONS"] {
        for path in ["/api/v1/login", "/api/v1/logout"] {
            let answer = web.send(method, path, &headers, "").await;
            assert_eq!(
                answer.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {path}"
            );
            assert_eq!(answer.headers()["allow"], "POST");
            assert!(cookie(&answer).is_none());
        }
        let get = [LOCAL[0], ("cookie", &session)];
        let answer = web.send(method, "/api/v1/session", &get, "").await;
        let expected = if method == "GET" { 200 } else { 405 };
        assert_eq!(answer.status().as_u16(), expected, "{method}");
    }
    assert_eq!(
        web.status(host, &session).await,
        StatusCode::OK,
        "still signed in"
    );

    // 256 bytes are read, 257 are not.
    let body = |len: usize| format!("{{\"token\":\"{admin}\"}}{}", " ".repeat(len - 62));
    assert_eq!(
        web.send("POST", "/api/v1/login", &headers, &body(256))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let large = web
        .send("POST", "/api/v1/login", &headers, &body(257))
        .await;
    assert_eq!(large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let mut slow = Request::post("/api/v1/login");
    for (name, value) in &headers[..3] {
        slow = slow.header(*name, *value);
    }
    let started = tokio::time::Instant::now();
    let slow = web.ask(slow.body(Stalled).expect("a request")).await;
    assert_eq!(slow.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(started.elapsed(), Duration::from_secs(2));

    let forbidden = {
        let viewer = Web::new(&admin, &token("zeal_v_", 'v'));
        let cookie = viewer.signed_in(LOCAL, &token("zeal_v_", 'v')).await;
        let stop = [LOCAL[0], LOCAL[1], JSON, ("cookie", &cookie)];
        viewer
            .send("POST", "/api/v1/invoke/stop_node", &stop, "{}")
            .await
    };
    let unsupported = web
        .send("POST", "/api/v1/login", &[LOCAL[0], LOCAL[1]], "")
        .await;
    let answers = [
        (200, web.session(host, &session).await),
        (204, web.sign_in(LOCAL, &admin, "").await),
        (
            204,
            web.send("POST", "/api/v1/logout", &headers, "{}").await,
        ),
        (401, web.session(host, &session).await),
        (403, forbidden),
        (404, {
            let fresh = web.signed_in(LOCAL, &admin).await;
            web.send(
                "GET",
                "/api/v1/nothing",
                &[LOCAL[0], ("cookie", &fresh)],
                "",
            )
            .await
        }),
        (413, large),
        (415, unsupported),
        (408, slow),
        (400, web.send("GET", "/api/v1/session", &[], "").await),
        (
            400,
            web.send("GET", "/api/v1/session", &[LOCAL[0], LOCAL[0]], "")
                .await,
        ),
    ];
    for (status, answer) in answers {
        assert_eq!(answer.status().as_u16(), status);
        assert_eq!(answer.headers()["cache-control"], "no-store", "{status}");
    }
}

#[tokio::test(start_paused = true)]
async fn no_token_or_cookie_is_ever_logged() {
    let (admin, viewer) = (token("zeal_a_", 'S'), token("zeal_v_", 'S'));
    let web = Web::new(&admin, &viewer);
    let lines = lines();
    let cookie = web.signed_in(LOCAL, &admin).await;
    let wrong = token("zeal_a_", 'W');
    web.sign_in(LOCAL, &wrong, &cookie).await;
    web.sign_in(LOCAL, &viewer.replace("zeal_v_", "zeal_a_"), "")
        .await;
    web.session("localhost:9901", &cookie).await;
    let headers = [LOCAL[0], LOCAL[1], JSON, ("cookie", &cookie)];
    web.send("POST", "/api/v1/invoke/stop_node", &headers, "{}")
        .await;
    web.send("POST", "/api/v1/logout", &headers, "{}").await;
    web.send("POST", "/api/v1/login", &headers[..2], "").await;
    web.site.counts.log();
    let logged: String = lines.try_iter().collect();
    assert!(
        logged.contains("web: s1 admin signed in") && logged.contains("web: s1 admin signed out"),
        "{logged}"
    );
    let id = cookie.trim_start_matches("zeal-9901=");
    let hash = format!("{:x}", Sha256::digest(id));
    for secret in [&admin[7..], &viewer[7..], &wrong[7..], id, &hash] {
        assert!(!logged.contains(secret), "{secret}: {logged}");
    }
}

// The commands: the table, the role, the bounds and the pools, on the fake commands.

/// The desktop's commands the website has no route for, and why.
const NOT_ROUTED: [(&str, &str); 2] = [
    (
        "handled in the browser",
        "subscribe_logs unsubscribe_logs set_ui_visible open_path pick_data_dir pick_program",
    ),
    (
        "desktop only",
        "copy_diagnostics get_node_docs get_first_run_info complete_first_run \
         get_update_state get_update_info check_for_update install_update cancel_update",
    ),
];
/// The commands a viewer runs, the admin's writes, and the admin's reads of the server's files.
const VIEWER: &str = "list_nodes get_status log_history read_config get_settings get_node_peers \
    get_peers get_origins get_series compare_nodes get_peer_history get_herd get_status_doc \
    get_perf_view list_releases node_ids_with_files web_poll";
const WRITES: &str = "add_node update_node remove_node start_node start_node_killing_stale \
    stop_node restart_node apply_config reset_config set_settings choose_data_dir \
    delete_node_data fetch_release refresh_releases geoip";
const FILES: &str = "check_program free_space";

fn unrouted() -> impl Iterator<Item = &'static str> {
    NOT_ROUTED
        .iter()
        .flat_map(|(_, names)| names.split_whitespace())
}

impl Web {
    /// `POST api/v1/invoke/<name>` with `body`, signed in with `cookie`, from the loopback page.
    async fn invoke(&self, cookie: &str, name: &str, body: &str) -> Answer {
        let headers = [LOCAL[0], LOCAL[1], JSON, ("cookie", cookie)];
        let path = format!("/api/v1/invoke/{name}");
        self.send("POST", &path, &headers, body).await
    }

    /// An admin's and a viewer's cookies.
    async fn both(&self) -> (String, String) {
        let admin = self.signed_in(LOCAL, &token("zeal_a_", 'a')).await;
        (admin, self.signed_in(LOCAL, &token("zeal_v_", 'v')).await)
    }
}

fn both_tokens() -> Web {
    Web::new(&token("zeal_a_", 'a'), &token("zeal_v_", 'v'))
}

#[test]
fn every_desktop_command_is_routed_with_its_role_or_listed_with_why_not() {
    let build = concat!(env!("CARGO_MANIFEST_DIR"), "/../../src-tauri/build.rs");
    let build = std::fs::read_to_string(build).expect("src-tauri/build.rs");
    let list = build.split_once("const COMMANDS: &[&str] = &[");
    let list = list
        .and_then(|(_, rest)| rest.split_once("];"))
        .expect("COMMANDS");
    let commands: Vec<&str> = (list.0.split(','))
        .map(|name| name.trim().trim_matches('"'))
        .filter(|name| !name.is_empty())
        .collect();
    assert_eq!(commands.len(), 48, "{commands:?}");
    let unrouted: Vec<&str> = unrouted().collect();
    for name in &commands {
        let routed = WebCmd::from_name(name).is_some();
        assert_ne!(
            routed,
            unrouted.contains(name),
            "{name}: routed or listed, not both"
        );
    }
    assert!(unrouted.iter().all(|name| commands.contains(name)));

    let mut seen = Vec::new();
    for (names, need) in [
        (VIEWER, (Role::Viewer, false)),
        (WRITES, (Role::Admin, true)),
        (FILES, (Role::Admin, false)),
    ] {
        for name in names.split_whitespace() {
            let cmd = WebCmd::from_name(name).expect("routed");
            assert_eq!(cmd.need(), need, "{name}");
            assert!(!seen.contains(&cmd), "{name} twice");
            seen.push(cmd);
        }
    }
    assert_eq!(
        [VIEWER, WRITES, FILES].map(|names| names.split_whitespace().count()),
        [17, 15, 2]
    );
    assert_eq!(seen.len(), WebCmd::ALL.len());
    let max = |name| WebCmd::from_name(name).expect("routed").max_body();
    assert_eq!((max("apply_config"), max("start_node")), (65536, 16384));
}

#[tokio::test(start_paused = true)]
async fn a_viewer_runs_the_reads_gets_403_for_the_rest_and_an_unrouted_name_gets_404() {
    let web = both_tokens();
    let (admin, viewer) = web.both().await;
    for name in WRITES.split_whitespace().chain(FILES.split_whitespace()) {
        // The role comes first: a body that does not parse is not read.
        let answer = web.invoke(&viewer, name, "{not json").await;
        assert_eq!(answer.status(), StatusCode::FORBIDDEN, "{name}");
    }
    assert_eq!(web.site.counts.role.load(Relaxed), 17);
    assert_eq!(web.ran.load(Relaxed), 0);
    for name in VIEWER.split_whitespace() {
        let answer = web.invoke(&viewer, name, "{}").await;
        assert_eq!(answer.status(), StatusCode::OK, "{name}");
        assert_eq!(
            text(&answer),
            format!(
                "{:?}",
                format!("{:?}", WebCmd::from_name(name).expect("routed"))
            )
        );
    }
    for name in unrouted().chain(["nothing", "", "list_nodes/x", "List_Nodes"]) {
        let answer = web.invoke(&admin, name, "{}").await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{name}");
    }
    assert_eq!(web.ran.load(Relaxed), 17);
}

#[tokio::test(start_paused = true)]
async fn get_and_head_to_a_command_get_405_and_run_nothing() {
    let web = both_tokens();
    let (admin, _) = web.both().await;
    let headers = [
        LOCAL[0],
        ("cookie", &admin),
        ("sec-fetch-site", "same-origin"),
    ];
    for method in ["GET", "HEAD"] {
        for name in WRITES.split_whitespace().chain(FILES.split_whitespace()) {
            let path = format!("/api/v1/invoke/{name}");
            let answer = web.send(method, &path, &headers, "").await;
            assert_eq!(
                answer.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {name}"
            );
            assert_eq!(answer.headers()["allow"], "POST");
        }
    }
    assert_eq!(web.ran.load(Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn a_body_is_at_most_16_kib_or_64_for_apply_config_and_arrives_within_10_s() {
    let web = both_tokens();
    let (admin, _) = web.both().await;
    // `{"node":"fake-0"}` and spaces, to `len` bytes.
    let body = |len: usize| format!("{{\"node\":\"fake-0\"}}{}", " ".repeat(len - 17));
    for (name, max) in [("start_node", 16 * 1024), ("apply_config", 64 * 1024)] {
        let fits = web.invoke(&admin, name, &body(max)).await;
        assert_eq!(fits.status(), StatusCode::OK, "{name}");
        let large = web.invoke(&admin, name, &body(max + 1)).await;
        assert_eq!(large.status(), StatusCode::PAYLOAD_TOO_LARGE, "{name}");
    }
    let mut slow = Request::post("/api/v1/invoke/apply_config");
    for (name, value) in [LOCAL[0], LOCAL[1], JSON, ("cookie", &admin)] {
        slow = slow.header(name, value);
    }
    let started = tokio::time::Instant::now();
    let slow = web.ask(slow.body(Stalled).expect("a request")).await;
    assert_eq!(slow.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    assert_eq!(web.site.writes.available_permits(), 16);
    let get = [LOCAL[0], ("cookie", admin.as_str())];
    let with_body = web.send("GET", "/api/v1/session", &get, "{}").await;
    assert_eq!(with_body.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        web.send("GET", "/api/v1/session", &get, "").await.status(),
        StatusCode::OK
    );
}

#[tokio::test(start_paused = true)]
async fn reads_have_4_permits_a_role_and_a_command_keeps_its_own_after_its_client_goes() {
    let web = Arc::new(both_tokens());
    let (admin, viewer) = web.both().await;
    web.open.send_replace(false);
    let ask = |cookie: &str, name: &'static str| {
        let (web, cookie) = (Arc::clone(&web), cookie.to_string());
        tokio::spawn(async move { web.invoke(&cookie, name, "{}").await })
    };
    let asks: Vec<_> = (0..20).map(|_| ask(&viewer, "get_status_doc")).collect();
    // A viewer's reads of the history run one at a time, beside its other reads.
    let history = [ask(&viewer, "compare_nodes"), ask(&viewer, "get_series")];
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(web.ran.load(Relaxed), 5);
    assert_eq!(web.site.reads[0].available_permits(), 0);
    assert_eq!(web.site.reads[2].available_permits(), 0);

    // An admin's history, its poll, and a write, run while every viewer permit is held.
    let compared = ask(&admin, "compare_nodes");
    let poll = async || web.invoke(&admin, "web_poll", "{}").await.status();
    assert_eq!(poll().await, StatusCode::OK);
    let apply = ask(&admin, "apply_config");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(poll().await, StatusCode::OK);
    assert_eq!(web.ran.load(Relaxed), 9);

    // The clients go after their heads: the four that run keep their permits till they end.
    for ask in &asks {
        ask.abort();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(web.site.reads[0].available_permits(), 0);
    let started = tokio::time::Instant::now();
    let busy = web.invoke(&viewer, "get_herd", "{}").await;
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.headers()["retry-after"], "5");
    assert_eq!(busy.headers()["cache-control"], "no-store");

    web.open.send_replace(true);
    let [compared_first, waited] = history.map(|ask| async { ask.await.expect("it answers") });
    assert_eq!(compared_first.await.status(), StatusCode::OK);
    assert_eq!(waited.await.status(), StatusCode::SERVICE_UNAVAILABLE);
    for write_or_read in [apply, compared] {
        assert_eq!(
            write_or_read.await.expect("it answers").status(),
            StatusCode::OK
        );
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let available = web
        .site
        .reads
        .each_ref()
        .map(|pool| pool.available_permits());
    assert_eq!(available, [4, 4, 1]);
    assert_eq!(web.site.writes.available_permits(), 16);
    // The 4 held, the 2 compared, the 2 polls and the write: no other command ran.
    assert_eq!(web.ran.load(Relaxed), 9);
}

#[tokio::test(start_paused = true)]
async fn the_drain_waits_for_the_writes_in_flight_then_every_write_gets_503() {
    let web = Arc::new(both_tokens());
    let (admin, _) = web.both().await;
    web.open.send_replace(false);
    let apply = {
        let (web, admin) = (Arc::clone(&web), admin.clone());
        tokio::spawn(async move {
            let answer = web.invoke(&admin, "apply_config", "{}").await;
            (answer.status(), tokio::time::Instant::now())
        })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    let writes = Arc::clone(&web.site.writes);
    let drained = tokio::spawn(async move {
        super::drain(&writes).await;
        tokio::time::Instant::now()
    });
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!drained.is_finished());
    web.open.send_replace(true);
    let (status, applied) = apply.await.expect("it answers");
    assert_eq!(status, StatusCode::OK);
    assert!(applied <= drained.await.expect("the drain returns"));

    // On a kept-alive connection, after the drain: 503 at once.
    let started = tokio::time::Instant::now();
    let late = web
        .invoke(&admin, "start_node", "{\"node\":\"fake-0\"}")
        .await;
    assert_eq!(late.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        web.invoke(&admin, "list_nodes", "{}").await.status(),
        StatusCode::OK
    );
}

/// Polls `future` on a thread of its own, at once and then each time it is woken, before its
/// waker returns: as an idle worker of the multi-thread runtime may poll a task as soon as it is
/// woken, before the thread that woke it goes on. Each poll's outcome comes out in order.
fn polled_when_woken<F>(future: F) -> Receiver<Poll<F::Output>>
where
    F: Future + Send + 'static,
    F::Output: Send,
{
    /// Hands the polling thread an end that it drops once the poll is over, and waits for that.
    struct Woken(SyncSender<SyncSender<()>>);
    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            let (polled, over) = sync_channel(0);
            // The thread has ended once the future is ready: nothing is left to poll.
            if self.0.send(polled).is_ok() {
                // A disconnect: the poll is over.
                let _ = over.recv();
            }
        }
    }
    let (wake, woken) = sync_channel(0);
    let (polls, outcomes) = channel();
    std::thread::spawn(move || {
        let waker = Waker::from(Arc::new(Woken(wake)));
        let mut future = pin!(future);
        // The end of the wake that this poll answers, dropped once it is over.
        let mut _woke = None;
        loop {
            let poll = future.as_mut().poll(&mut Context::from_waker(&waker));
            let ready = poll.is_ready();
            if polls.send(poll).is_err() || ready {
                return;
            }
            _woke = Some(woken.recv().expect("the thread's own waker keeps it open"));
        }
    });
    outcomes
}

#[tokio::test(start_paused = true)]
async fn a_write_that_queued_behind_the_drain_never_takes_its_permits() {
    // The write in flight ends, or outlives the drain's 10 s.
    for ends in [true, false] {
        let writes = Arc::new(Semaphore::new(super::WRITES));
        let in_flight = Arc::clone(&writes)
            .try_acquire_owned()
            .expect("the pool is unused");
        let drained = {
            let writes = Arc::clone(&writes);
            tokio::spawn(async move { super::drain(&writes).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(writes.available_permits(), 0, "the drain holds the rest");
        let late = polled_when_woken(Arc::clone(&writes).acquire_owned());
        assert!(late.recv().expect("it is polled at once").is_pending());

        if ends {
            drop(in_flight);
        }
        drained.await.expect("the drain returns");
        // Woken by the close, not by the permits the drain gives back.
        assert!(
            matches!(late.try_recv(), Ok(Poll::Ready(Err(_)))),
            "ends: {ends}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn every_admin_write_is_logged_once_with_its_node_and_never_an_argument() {
    let web = Arc::new(both_tokens());
    let (admin, viewer) = web.both().await;
    let lines = lines();
    let starts: Vec<_> = (0..8)
        .map(|n| {
            let (web, admin) = (Arc::clone(&web), admin.clone());
            let body = format!("{{\"node\":\"fake-{n}\",\"path\":\"/SECRET-PATH\"}}");
            tokio::spawn(async move { web.invoke(&admin, "start_node", &body).await.status() })
        })
        .collect();
    for start in starts {
        assert_eq!(start.await.expect("it answers"), StatusCode::OK);
    }
    let check = "{\"kind\":\"zebrad\",\"path\":\"/SECRET-PATH\"}";
    for (cookie, name) in [
        (&admin, "check_program"),
        (&admin, "free_space"),
        (&viewer, "list_nodes"),
    ] {
        assert_eq!(
            web.invoke(cookie, name, check).await.status(),
            StatusCode::OK
        );
    }
    let logged: Vec<String> = lines.try_iter().collect();
    let audit: Vec<&String> = logged
        .iter()
        .filter(|line| line.contains("web: s"))
        .collect();
    assert_eq!(audit.len(), 9, "{logged:?}");
    for n in 0..8 {
        let line = format!("web: s1 admin start_node node=fake-{n}\n");
        assert_eq!(
            audit.iter().filter(|l| l.ends_with(&line)).count(),
            1,
            "{logged:?}"
        );
    }
    assert!(
        audit
            .iter()
            .any(|l| l.ends_with("web: s1 admin check_program\n"))
    );
    assert!(!logged.concat().contains("SECRET"), "{logged:?}");
}

#[tokio::test(start_paused = true)]
async fn a_refusal_has_a_fixed_body_and_every_command_answer_is_no_store_json() {
    const SENTINEL: &str = "SENTINEL-c0ffee";
    let web = Arc::new(both_tokens());
    let (admin, viewer) = web.both().await;
    let json = [
        ("content-type", "application/json"),
        ("x-content-type-options", "nosniff"),
    ];
    for (status, answer) in [
        (200, web.invoke(&admin, "list_nodes", "{}").await),
        (422, web.invoke(&admin, "remove_node", "{}").await),
    ] {
        assert_eq!(answer.status().as_u16(), status);
        for (name, value) in json.iter().chain([&("cache-control", "no-store")]) {
            assert_eq!(answer.headers()[*name], *value, "{status} {name}");
        }
    }
    assert_eq!(
        text(&web.invoke(&admin, "remove_node", "{}").await),
        "\"refused\""
    );

    let path = format!("/api/v1/invoke/{SENTINEL}?q={SENTINEL}");
    let mut slow = Request::post(format!("/api/v1/invoke/apply_config?q={SENTINEL}"));
    for (name, value) in [LOCAL[0], LOCAL[1], JSON, ("cookie", &admin)] {
        slow = slow.header(name, value);
    }
    let large = format!("{{\"node\":\"{SENTINEL}\"}}{}", SENTINEL.repeat(2000));
    let admin_post = [LOCAL[0], LOCAL[1], JSON, ("cookie", admin.as_str())];
    let text_post = [LOCAL[0], LOCAL[1], ("cookie", admin.as_str())];
    let answers = [
        (
            400,
            web.invoke(
                &admin,
                "start_node",
                &format!("{{\"node\":\"{SENTINEL} x\"}}"),
            )
            .await,
        ),
        (
            400,
            web.invoke(&admin, "start_node", &format!("{{{SENTINEL}"))
                .await,
        ),
        (
            401,
            web.send("POST", &path, &[LOCAL[0], LOCAL[1], JSON], SENTINEL)
                .await,
        ),
        (403, web.invoke(&viewer, "stop_node", SENTINEL).await),
        (
            403,
            web.send(
                "POST",
                &path,
                &[LOCAL[0], JSON, ("cookie", &admin)],
                SENTINEL,
            )
            .await,
        ),
        (404, web.send("POST", &path, &admin_post, SENTINEL).await),
        (
            405,
            web.send("GET", &path, &[LOCAL[0], ("cookie", &admin)], "")
                .await,
        ),
        (408, web.ask(slow.body(Stalled).expect("a request")).await),
        (413, web.invoke(&admin, "start_node", &large).await),
        (415, web.send("POST", &path, &text_post, SENTINEL).await),
    ];
    for (status, answer) in &answers {
        assert_eq!(answer.status().as_u16(), *status);
        assert_eq!(answer.headers()["cache-control"], "no-store", "{status}");
        let said = format!("{:?}{}", answer.headers(), text(answer));
        assert!(!said.contains(SENTINEL), "{status}: {said}");
    }
}

/// R4 review: `free_space` on a hung mount blocked in `statvfs` with its read permit, so after 4
/// calls every admin read answered 503 until a restart. A read that takes longer than its limit
/// now answers null, and the permit goes back.
#[tokio::test]
async fn free_space_on_a_hung_volume_answers_null_within_its_limit() {
    let hung = |_: &std::path::Path| {
        std::thread::sleep(Duration::from_secs(2));
        Ok(1)
    };
    let started = Instant::now();
    let answer = free_space("/hung".into(), Duration::from_millis(100), hung).await;
    assert_eq!(answer, None);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    let quick = |_: &std::path::Path| Ok(7);
    assert_eq!(
        free_space("/".into(), Duration::from_secs(5), quick).await,
        Some(7)
    );
    assert_eq!(
        free_space("relative".into(), Duration::from_secs(5), quick).await,
        None
    );
}
