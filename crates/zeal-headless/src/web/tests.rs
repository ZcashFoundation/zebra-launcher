//! The website's route through launcher-core's server on 127.0.0.1:0, as a browser or a proxy
//! reaches it.

use std::{
    future::ready,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use launcher_core::http;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use super::{
    assets::{Asset, Assets, EMBEDDED},
    route,
};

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

/// Serves `site` on 127.0.0.1:0 from a thread of its own, for the rest of the test binary's run.
fn serve(site: &'static Assets) -> SocketAddr {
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
            http::serve(listener, 64, move |request| ready(route(site, &request))).await;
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
        ("404", get(own, "/api/v1/session", HOST)),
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
    assert_eq!(header(&answers[4].1, "allow"), Some("GET"));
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
