//! The status server (docs/ALERTS.md, "Status server"): the status document over HTTP/1.1, on
//! hyper. [`serve`] bounds every connection: at most [`CONNECTIONS`] at once, a head of at most
//! [`MAX_HEAD`] within [`HEAD_TIMEOUT`], and at most [`LIFETIME`] in all. It takes any router,
//! so a later listener (the website's) serves its own routes with the same bounds;
//! [`StatusRoutes`] is the status server's.

use std::{
    convert::Infallible,
    future::{Future, ready},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use http_body_util::Full;
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{ALLOW, CONTENT_TYPE, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use launcher_types::status::StatusDoc;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
};

/// Where the status server listens unless another address is set: this computer only.
pub const DEFAULT_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9900);
/// The connections served at once. The next waits in the system's queue until one closes.
pub const CONNECTIONS: usize = 16;
/// The largest request head, in bytes: hyper answers 431 past it.
pub const MAX_HEAD: usize = 8 * 1024;
/// The time a request head has to arrive in, which also closes an idle kept-alive connection.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest a connection is served: a client too slow to take its answer is dropped.
pub const LIFETIME: Duration = Duration::from_secs(30);
/// The age, in seconds, at which `/healthz` says the Alerts task stopped ticking.
pub const STALE_SECS: u64 = 90;

/// A whole answer.
pub type Answer = Response<Full<Bytes>>;

const TEXT: &str = "text/plain; charset=utf-8";

/// Serves the connections `listener` accepts with `route`, for as long as Zeal runs. A
/// connection is accepted only once one of [`CONNECTIONS`] slots is free.
pub async fn serve<R, F>(listener: TcpListener, route: R)
where
    R: Fn(Request<Incoming>) -> F + Clone + Send + 'static,
    F: Future<Output = Answer> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    loop {
        let slot = Arc::clone(&slots).acquire_owned().await;
        let slot = slot.expect("the semaphore is never closed");
        let socket = match listener.accept().await {
            Ok((socket, _)) => socket,
            Err(err) => {
                // Out of file descriptors, say: wait rather than spin.
                tracing::warn!(%err, "the status server could not accept a connection");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let route = route.clone();
        let service = service_fn(move |request| {
            let answer = route(request);
            async move { Ok::<_, Infallible>(answer.await) }
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEAD_TIMEOUT)
            .max_buf_size(MAX_HEAD)
            .serve_connection(TokioIo::new(socket), service);
        tokio::spawn(async move {
            // A connection's error is its client's (a refused head, a reset): nothing to log.
            let _ = tokio::time::timeout(LIFETIME, connection).await;
            drop(slot);
        });
    }
}

/// Binds `addr` and serves the status document there for as long as Zeal runs. Returns the
/// address bound. An address beyond this computer is served too, with a warning: anyone who
/// reaches it reads the document.
pub async fn spawn_status(
    addr: SocketAddr,
    doc: watch::Receiver<Arc<StatusDoc>>,
) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        tracing::warn!(
            %bound,
            "the status server listens beyond this computer: whoever reaches it reads the status document"
        );
    }
    let routes = StatusRoutes::new(doc);
    tokio::spawn(serve(listener, move |request| {
        ready(routes.route(&request))
    }));
    tracing::info!(%bound, "the status server listens");
    Ok(bound)
}

/// The status document as served: its JSON, and when the Alerts task built it.
#[derive(Clone)]
struct Served {
    json: Bytes,
    updated_at: u64,
}

impl Served {
    fn of(doc: &StatusDoc) -> Self {
        let json = serde_json::to_vec(doc).expect("a status document has no map to refuse");
        let updated_at = doc.updated_at;
        Self {
            json: json.into(),
            updated_at,
        }
    }
}

/// The status server's routes, GET only: `/` and `/status` answer the status document,
/// `/healthz` 200 `ok` while the Alerts task ticks and 503 once its document is
/// [`STALE_SECS`] old, and any other path 404.
#[derive(Clone)]
pub struct StatusRoutes(watch::Receiver<Served>);

impl StatusRoutes {
    /// Follows `doc` on a task of its own, which turns each new document into JSON once. Must be
    /// called inside a Tokio runtime.
    pub fn new(mut doc: watch::Receiver<Arc<StatusDoc>>) -> Self {
        // Cloned first, so the document's watch is not held while it turns into JSON.
        let first = doc.borrow_and_update().clone();
        let (served, routes) = watch::channel(Served::of(&first));
        tokio::spawn(async move {
            while doc.changed().await.is_ok() {
                let next = doc.borrow_and_update().clone();
                if served.send(Served::of(&next)).is_err() {
                    return;
                }
            }
        });
        Self(routes)
    }

    /// The answer to `request`.
    pub fn route<B>(&self, request: &Request<B>) -> Answer {
        if request.method() != Method::GET {
            let mut refused = answer(StatusCode::METHOD_NOT_ALLOWED, TEXT, "GET only");
            refused
                .headers_mut()
                .insert(ALLOW, HeaderValue::from_static("GET"));
            return refused;
        }
        let served = self.0.borrow().clone();
        match request.uri().path() {
            "/" | "/status" => answer(StatusCode::OK, "application/json", served.json),
            "/healthz" => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH);
                let now = now.map_or(0, |now| now.as_secs());
                if now.saturating_sub(served.updated_at) < STALE_SECS {
                    answer(StatusCode::OK, TEXT, "ok")
                } else {
                    answer(StatusCode::SERVICE_UNAVAILABLE, TEXT, "stale")
                }
            }
            _ => answer(StatusCode::NOT_FOUND, TEXT, "not found"),
        }
    }
}

/// An answer of `status` with `body`, whose content type is `kind`.
fn answer(status: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Answer {
    let mut answer = Response::new(Full::new(body.into()));
    *answer.status_mut() = status;
    let kind = HeaderValue::from_static(kind);
    answer.headers_mut().insert(CONTENT_TYPE, kind);
    answer
}
