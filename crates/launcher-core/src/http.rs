//! The status server (docs/ALERTS.md, "Status server"): the status document over HTTP/1.1, on
//! hyper. [`serve`] bounds every connection: a cap on those served at once, past which a new one
//! is closed; a head of at most [`MAX_HEAD`] within [`HEAD_TIMEOUT`]; and a [`WriteGuard`] that
//! drops a client which takes nothing of its answer for [`WRITE_STALL`]. A connection has no age
//! limit beyond those. It takes any router, so a later listener (the website's) serves its own
//! routes with the same bounds; [`StatusRoutes`] is the status server's.

use std::{
    convert::Infallible,
    future::{Future, ready},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use http_body_util::Full;
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{ALLOW, CONTENT_TYPE, HOST, HeaderValue},
    http::uri::Authority,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use launcher_types::status::StatusDoc;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    sync::{Semaphore, watch},
    time::Sleep,
};

/// Where the status server listens unless another address is set: this computer only.
pub const DEFAULT_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9900);
/// The status server's connections at once. A new one past them is closed until one ends.
pub const CONNECTIONS: usize = 16;
/// The largest request head, in bytes: hyper answers 431 past it.
pub const MAX_HEAD: usize = 8 * 1024;
/// The time a request head has to arrive in, which also closes an idle kept-alive connection.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest a write to a client may make no progress: a client too slow to take its answer
/// is dropped.
pub const WRITE_STALL: Duration = Duration::from_secs(30);
/// The age, in seconds, at which `/healthz` says the Alerts task stopped ticking.
pub const STALE_SECS: u64 = 90;

/// A whole answer.
pub type Answer = Response<Full<Bytes>>;

const TEXT: &str = "text/plain; charset=utf-8";

/// Serves the connections `listener` accepts with `route`, for as long as Zeal runs: at most
/// `connections` at once, and one accepted past them is closed at once.
pub async fn serve<R, F>(listener: TcpListener, connections: usize, route: R)
where
    R: Fn(Request<Incoming>) -> F + Clone + Send + 'static,
    F: Future<Output = Answer> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(connections));
    loop {
        let socket = match listener.accept().await {
            Ok((socket, _)) => socket,
            Err(err) => {
                // Out of file descriptors, say: wait rather than spin.
                tracing::warn!(%err, "the status server could not accept a connection");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        // Closed rather than kept waiting: a connection served may last as long as it asks.
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            continue;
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
            .serve_connection(TokioIo::new(WriteGuard::new(socket, WRITE_STALL)), service);
        tokio::spawn(async move {
            // A connection's error is its client's (a refused head, a reset, a stalled write):
            // nothing to log.
            let _ = connection.await;
            drop(slot);
        });
    }
}

/// A connection's stream whose writes fail with `TimedOut` once one has made no progress for
/// its `stall`, so that hyper drops a client too slow to take its answer. Reads pass through:
/// the head timeout bounds them.
pub struct WriteGuard<S> {
    io: S,
    stall: Duration,
    /// When the write that waits now fails; `None` while writes make progress.
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<S> WriteGuard<S> {
    /// Guards the writes to `io`.
    pub fn new(io: S, stall: Duration) -> Self {
        Self {
            io,
            stall,
            stalled: None,
        }
    }

    /// `poll`, a write's, flush's or shutdown's: as it is once ready, which ends the stall, and
    /// `TimedOut` once it has waited `stall`.
    fn guard<T>(&mut self, cx: &mut Context<'_>, poll: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if poll.is_ready() {
            self.stalled = None;
            return poll;
        }
        let stall = self.stall;
        let timer = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(stall)));
        std::task::ready!(timer.as_mut().poll(cx));
        Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteGuard<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WriteGuard<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.io).poll_write(cx, buf);
        this.guard(cx, poll)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        this.guard(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.io).poll_flush(cx);
        this.guard(cx, poll)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.io).poll_shutdown(cx);
        this.guard(cx, poll)
    }
}

/// Binds `addr` and serves the status document there for as long as Zeal runs. Returns the
/// address bound. An address beyond this computer is served too, with a warning: anyone who
/// reaches it reads the document. A loopback one answers only a `Host` of this computer.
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
    let routes = StatusRoutes::new(doc, addr.ip().is_loopback());
    tokio::spawn(serve(listener, CONNECTIONS, move |request| {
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
/// [`STALE_SECS`] old, and any other path 404. On a loopback address, a request whose `Host`
/// names another computer gets 421 first.
#[derive(Clone)]
pub struct StatusRoutes {
    served: watch::Receiver<Served>,
    /// Whether the address is loopback, where only a `Host` of this computer is answered.
    loopback: bool,
}

impl StatusRoutes {
    /// Follows `doc` on a task of its own, which turns each new document into JSON once. Must be
    /// called inside a Tokio runtime.
    pub fn new(mut doc: watch::Receiver<Arc<StatusDoc>>, loopback: bool) -> Self {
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
        Self {
            served: routes,
            loopback,
        }
    }

    /// The answer to `request`.
    pub fn route<B>(&self, request: &Request<B>) -> Answer {
        // A web page whose name its DNS turned to 127.0.0.1 (DNS rebinding) sends that name. A
        // browser always sends a `Host`, so a request without one comes from no web page.
        let host = request.headers().get(HOST);
        if self.loopback && host.is_some_and(|host| !names_this_computer(host)) {
            let refused = "Host must be localhost or a loopback IP";
            return answer(StatusCode::MISDIRECTED_REQUEST, TEXT, refused);
        }
        if request.method() != Method::GET {
            let mut refused = answer(StatusCode::METHOD_NOT_ALLOWED, TEXT, "GET only");
            refused
                .headers_mut()
                .insert(ALLOW, HeaderValue::from_static("GET"));
            return refused;
        }
        let served = self.served.borrow().clone();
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

/// Whether `host`, a `Host` header, names this computer: `localhost` or a loopback IP, with or
/// without a port.
fn names_this_computer(host: &HeaderValue) -> bool {
    let Ok(authority) = Authority::try_from(host.as_bytes()) else {
        return false;
    };
    let name = authority.host();
    let ip = name.trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost") || ip.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// An answer of `status` with `body`, whose content type is `kind`.
fn answer(status: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Answer {
    let mut answer = Response::new(Full::new(body.into()));
    *answer.status_mut() = status;
    let kind = HeaderValue::from_static(kind);
    answer.headers_mut().insert(CONTENT_TYPE, kind);
    answer
}
