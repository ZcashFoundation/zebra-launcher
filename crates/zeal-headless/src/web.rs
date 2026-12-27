//! The website (docs/WEB.md): the desktop's interface, served to a browser signed in with a
//! token.

pub mod assets;
pub mod auth;
mod cmd;
mod guard;

use std::{
    convert::Infallible,
    pin::{Pin, pin},
    sync::{Arc, atomic::Ordering::Relaxed},
    task::{Context, Poll},
    time::Duration,
};

use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Bytes, Frame, SizeHint},
    header::{self, HeaderValue},
    http::uri::Authority,
};
use launcher_core::{
    http::{self, names_this_computer},
    paths::Paths,
    zeal::Zeal,
};
use launcher_types::web::{Role, WebSession};
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tracing::Instrument;

use crate::config::Config;
use assets::{Assets, EMBEDDED};
use auth::{Session, Sessions};
use cmd::{Args, Done, Fail, WebCmd};
use guard::{Counts, Refusal};

/// The website's connections at once: a new one past them is closed until one ends.
const CONNECTIONS: usize = 64;
/// The longest path and query a request may have, in bytes: 414 past them.
const MAX_PATH: usize = 256;
const MAX_QUERY: usize = 512;
/// A sign-in's largest body, and the time it has to arrive in: 413 and 408 past them.
const SIGN_IN: (usize, Duration) = (256, Duration::from_secs(2));
/// The body of every 401, which names no server, version or path.
const NOT_SIGNED_IN: &[u8] = b"not signed in";
/// The commands run at once: reads, a pool per role, so that a viewer never starves an admin,
/// and writes, enough for "Start all" beside a long `apply_config`.
const READS: usize = 4;
const WRITES: usize = 16;
/// How long a command waits for its pool's permit (503 past it), and for its body (408), and
/// how long the stop waits for the writes in flight ([`drain`]).
pub(crate) const WAIT: Duration = Duration::from_secs(10);
const BAD_ARGS: Refusal = (
    StatusCode::BAD_REQUEST,
    b"the arguments do not fit the command",
);

/// An answer of the website, whose body may hold its command's permit.
pub type Answer = Response<Held>;

/// What runs a command for a session of a role: [`cmd::run`] on Zeal's handles, or a test's.
type Run =
    Arc<dyn Fn(WebCmd, Args, Role) -> Pin<Box<dyn Future<Output = Done> + Send>> + Send + Sync>;

/// A request's body: hyper's, or a test's.
trait In: Body<Error: Into<Box<dyn std::error::Error + Send + Sync>>> {}
impl<B: Body<Error: Into<Box<dyn std::error::Error + Send + Sync>>>> In for B {}

/// Serves the website at the config's [`Web::serves`](crate::config::Web::serves), with the
/// tokens of the newest config `config` gives, and the commands on `zeal`, whose directories are
/// `paths`, with the config `running` applied, until the task returned is aborted; with the write
/// pool, which [`drain`] closes. An address that cannot be bound is logged, and Zeal runs
/// without the website.
pub async fn spawn(
    config: watch::Receiver<Arc<Config>>,
    running: watch::Receiver<Arc<Config>>,
    zeal: Zeal,
    paths: Paths,
) -> Option<(JoinHandle<()>, Arc<Semaphore>)> {
    let addr = config.borrow().web.serves()?;
    let listener = match TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(%addr, %err, "the website could not listen: Zeal runs without it");
            return None;
        }
    };
    tracing::info!(%addr, "the website listens");
    // Follow mode and the GeoIP table's monthly fetch run as the file Zeal started with says,
    // which `config` holds before any SIGHUP: a `[releases]` or `[map] geoip` change waits for a
    // restart.
    let started = Arc::clone(&config.borrow());
    let core = Arc::new(Core {
        zeal,
        paths,
        running,
        started: Arc::clone(&started),
    });
    let run: Run = Arc::new(move |cmd, args, role| {
        let core = Arc::clone(&core);
        Box::pin(async move {
            let file = Arc::clone(&core.running.borrow());
            cmd::run(
                cmd,
                args,
                role,
                &core.zeal,
                &core.paths,
                file,
                &core.started,
            )
            .await
        })
    });
    let site = Arc::new(Site::new(&EMBEDDED, config, started, run));
    let (counted, writes) = (Arc::clone(&site), Arc::clone(&site.writes));
    let route = move |request| Arc::clone(&site).route(request);
    let task = tokio::spawn(async move {
        let mut minute = tokio::time::interval(Duration::from_secs(60));
        let counts = async {
            loop {
                minute.tick().await;
                counted.counts.log();
            }
        };
        tokio::join!(http::serve(listener, CONNECTIONS, route), counts);
    });
    Some((task, writes))
}

/// Closes the write pool once the writes in flight have ended, or after 10 s: kept-alive
/// connections outlive the accept loop, and their writes must not start as the nodes stop. A
/// write that comes once the drain has begun never starts: it waits behind the drain, and gets
/// 503 with every later one.
pub async fn drain(writes: &Arc<Semaphore>) {
    // 16 fits in a u32.
    let mut all = pin!(Arc::clone(writes).acquire_many_owned(WRITES as u32));
    // The permits the drain took, all or some, go back only after the close: a write they woke
    // before it, on another thread, would start.
    let drained = timeout(WAIT, all.as_mut()).await;
    writes.close();
    if drained.is_err() {
        tracing::warn!("web: writes still run after 10 s; the nodes stop anyway");
    }
}

/// An answer's body, given 16 KiB at a time, with the permit of the command that made it: hyper
/// writes out what it holds before it takes more, and drops the body once it took the last byte.
pub struct Held(Bytes, Option<OwnedSemaphorePermit>);

impl Body for Held {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let rest = &mut self.get_mut().0;
        let next = rest.split_to(rest.len().min(16 * 1024));
        Poll::Ready((!next.is_empty()).then(|| Ok(Frame::data(next))))
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        // A length in memory fits in a u64.
        SizeHint::with_exact(self.0.len() as u64)
    }
}

/// What the website's commands run on: Zeal's handles and directories, the config applied, and
/// the config Zeal started with.
struct Core {
    zeal: Zeal,
    paths: Paths,
    running: watch::Receiver<Arc<Config>>,
    started: Arc<Config>,
}

/// The website, which its connections share.
struct Site {
    assets: &'static Assets,
    sessions: Sessions,
    /// The refusals, logged once a minute.
    counts: Counts,
    /// The config at the start, whose name and data folder the session answer gives.
    started: Arc<Config>,
    run: Run,
    /// The pools of the commands' permits: the reads of a viewer, of an admin, and a viewer's of
    /// the history, one at a time, as the Recorder's one thread answers an admin's too; writes.
    reads: [Arc<Semaphore>; 3],
    writes: Arc<Semaphore>,
}

impl Site {
    fn new(
        assets: &'static Assets,
        config: watch::Receiver<Arc<Config>>,
        started: Arc<Config>,
        run: Run,
    ) -> Self {
        let (sessions, counts) = (Sessions::new(config), Counts::default());
        Self {
            assets,
            sessions,
            counts,
            started,
            run,
            reads: [READS, READS, 1].map(|permits| Arc::new(Semaphore::new(permits))),
            writes: Arc::new(Semaphore::new(WRITES)),
        }
    }

    /// An answer of `status` with the fixed `body`.
    fn refuse(&self, status: StatusCode, body: &'static [u8]) -> Answer {
        self.assets.answer(status, body, &[])
    }

    /// The answer to `request`, `no-store` under `/api/`.
    async fn route<B: In>(self: Arc<Self>, request: Request<B>) -> Answer {
        let api = request.uri().path().starts_with("/api/");
        let mut answer = self.answer(request).await;
        if api {
            let no_store = HeaderValue::from_static("no-store");
            answer.headers_mut().insert(header::CACHE_CONTROL, no_store);
        }
        answer
    }

    async fn answer<B: In>(&self, request: Request<B>) -> Answer {
        // One `Host`, a name or an IP with an optional port, and nothing more.
        let mut hosts = request.headers().get_all(header::HOST).iter();
        let host = hosts.next().filter(|_| hosts.next().is_none());
        let loopback = host.is_some_and(names_this_computer);
        let host = host.and_then(|host| Authority::try_from(host.as_bytes()).ok());
        let bare = |a: &Authority| a.port_u16().is_some() || a.as_str() == a.host();
        let Some(host) = host.filter(|host| !host.as_str().contains('@') && bare(host)) else {
            return self.refuse(StatusCode::BAD_REQUEST, b"send one Host: a name and a port");
        };
        let uri = request.uri();
        if uri.path().len() > MAX_PATH || uri.query().map_or(0, str::len) > MAX_QUERY {
            return self.refuse(StatusCode::URI_TOO_LONG, b"the path or query is too long");
        }
        if request.method() == Method::GET && !request.body().is_end_stream() {
            return self.refuse(StatusCode::BAD_REQUEST, b"a GET has no body");
        }
        if uri.path().starts_with("/api/") {
            return self.api(request, &host, loopback).await;
        }
        if request.method() != Method::GET {
            let allow = [(header::ALLOW, "GET")];
            return (self.assets).answer(StatusCode::METHOD_NOT_ALLOWED, b"GET only", &allow);
        }
        let found = self.assets.serve(uri.path(), &request);
        found.unwrap_or_else(|| self.refuse(StatusCode::NOT_FOUND, b"not found"))
    }

    /// The answer to `request` under `/api/` through `host`, checked in this order: the method
    /// (405), the origin (403, 415), the session (401), which every route but the sign-in needs,
    /// and the role (403).
    async fn api<B: In>(&self, request: Request<B>, host: &Authority, loopback: bool) -> Answer {
        let (head, body) = request.into_parts();
        let path = head.uri.path().strip_prefix("/api/").unwrap_or_default();
        let post = matches!(path, "v1/login" | "v1/logout") || path.starts_with("v1/invoke/");
        let wants = if post { "POST" } else { "GET" };
        if (post || path == "v1/session") && head.method.as_str() != wants {
            let allow = [(header::ALLOW, wants)];
            return (self.assets).answer(StatusCode::METHOD_NOT_ALLOWED, b"another method", &allow);
        }
        let get = head.method == Method::GET;
        let secure = match guard::check(&head.headers, get, host.as_str(), loopback) {
            Ok(secure) => secure,
            Err((status, why)) => {
                self.counts.origin.fetch_add(1, Relaxed);
                return self.refuse(status, why);
            }
        };
        if path == "v1/login" {
            return match read(body, SIGN_IN).await {
                Ok(body) => self.sign_in(&body, host, secure),
                Err((status, why)) => self.refuse(status, why),
            };
        }
        let Some((key, session)) = self.sessions.find(&head.headers, host, loopback) else {
            return self.refuse(StatusCode::UNAUTHORIZED, NOT_SIGNED_IN);
        };
        match path {
            "v1/session" => {
                let left = session.expires.saturating_duration_since(Instant::now());
                let json = cmd::json_of(&WebSession {
                    role: session.role,
                    expires_in: left.as_secs(),
                    name: self.started.zeal.name.clone(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    ui_build: self.assets.build.map(Into::into),
                    default_data_dir: self.started.data_dir.display().to_string(),
                });
                self.json(StatusCode::OK, json)
            }
            "v1/logout" => {
                self.sessions.sign_out(&key, &session);
                let cleared = auth::cookie(secure, host, "", 0);
                with_cookie(self.refuse(StatusCode::NO_CONTENT, b""), &cleared)
            }
            _ => match path.strip_prefix("v1/invoke/") {
                Some(name) => self.invoke(name, body, &session).await,
                None => self.refuse(StatusCode::NOT_FOUND, b"not found"),
            },
        }
    }

    /// `POST api/v1/invoke/<name>` with `body` for `session` (docs/WEB.md, "Commands"): the role
    /// before the body (403), a permit of its pool within 10 s (503), then the body (413, 408)
    /// and its arguments (400). The command runs in a task of its own, which keeps the permit
    /// until it ends even when the client goes, and the answer's body keeps it until hyper has
    /// taken the last byte: 200 with the value, 422 with the error.
    async fn invoke<B: In>(&self, name: &str, body: B, session: &Session) -> Answer {
        let Some(cmd) = WebCmd::from_name(name) else {
            return self.refuse(StatusCode::NOT_FOUND, b"not found");
        };
        let (role, writes) = cmd.need();
        if role == Role::Admin && session.role != Role::Admin {
            self.counts.role.fetch_add(1, Relaxed);
            return self.refuse(StatusCode::FORBIDDEN, b"refused for this session's role");
        }
        let pool = match (writes, session.role) {
            (true, _) => &self.writes,
            (false, Role::Viewer) if cmd.history() => &self.reads[2],
            (false, role) => &self.reads[usize::from(role == Role::Admin)],
        };
        let Ok(Ok(permit)) = timeout(WAIT, Arc::clone(pool).acquire_owned()).await else {
            let retry = [(header::RETRY_AFTER, "5")];
            return (self.assets).answer(StatusCode::SERVICE_UNAVAILABLE, b"busy", &retry);
        };
        let args = read(body, (cmd.max_body(), WAIT))
            .await
            .and_then(|body| serde_json::from_slice::<Args>(&body).map_err(|_| BAD_ARGS));
        let args = match args {
            Ok(args) => args,
            Err((status, why)) => return self.refuse(status, why),
        };
        let id = args.node.as_ref();
        if writes || cmd == WebCmd::CheckProgram {
            let node = id.map_or(String::new(), |id| format!(" node={id}"));
            tracing::info!("web: s{} admin {name}{node}", session.n);
        }
        // Its node's: what it logs goes to that node's log too, as on the desktop.
        let span = id.map_or_else(
            tracing::Span::none,
            |id| tracing::info_span!("node", node = %id),
        );
        let call = (self.run)(cmd, args, session.role).instrument(span);
        let task = tokio::spawn(async move { (call.await, permit) });
        let (status, json, permit) = match task.await {
            Ok((Ok(json), permit)) => (StatusCode::OK, json, permit),
            Ok((Err(Fail::Said(json)), permit)) => (StatusCode::UNPROCESSABLE_ENTITY, json, permit),
            Ok((Err(Fail::Bad), _)) => return self.refuse(BAD_ARGS.0, BAD_ARGS.1),
            Err(_) => return self.refuse(StatusCode::INTERNAL_SERVER_ERROR, b"it failed"),
        };
        let mut answer = self.json(status, json);
        answer.body_mut().1 = Some(permit);
        answer
    }

    /// `POST api/v1/login {"token": ...}` with its `body`: 204 with a new session's cookie, else
    /// 401. A cookie the request presents is never reused.
    fn sign_in(&self, body: &[u8], host: &Authority, secure: bool) -> Answer {
        let body: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        match (self.sessions).sign_in(body["token"].as_str().unwrap_or_default(), host.as_str()) {
            Some((id, lasts)) => {
                let cookie = auth::cookie(secure, host, &id.0, lasts.as_secs());
                with_cookie(self.refuse(StatusCode::NO_CONTENT, b""), &cookie)
            }
            None => {
                self.counts.failed.fetch_add(1, Relaxed);
                self.refuse(StatusCode::UNAUTHORIZED, NOT_SIGNED_IN)
            }
        }
    }

    /// `status` with `json`.
    fn json(&self, status: StatusCode, json: Vec<u8>) -> Answer {
        let kind = [(header::CONTENT_TYPE, "application/json")];
        let mut answer = self.assets.answer(status, b"", &kind);
        answer.body_mut().0 = json.into();
        answer
    }
}

/// `answer` with `cookie` as its `Set-Cookie`.
fn with_cookie(mut answer: Answer, cookie: &str) -> Answer {
    let cookie = HeaderValue::from_str(cookie).expect("an id is base64url, a name ASCII");
    answer.headers_mut().insert(header::SET_COOKIE, cookie);
    answer
}

/// `body` whole, if it has at most `max` bytes and arrives `within`; else 413, 408, or 400 for a
/// body that broke off.
async fn read<B: In>(body: B, (max, within): (usize, Duration)) -> Result<Bytes, Refusal> {
    match tokio::time::timeout(within, Limited::new(body, max).collect()).await {
        Ok(Ok(body)) => Ok(body.to_bytes()),
        Ok(Err(err)) if err.is::<LengthLimitError>() => {
            Err((StatusCode::PAYLOAD_TOO_LARGE, b"the body is too large"))
        }
        Ok(Err(_)) => Err((StatusCode::BAD_REQUEST, b"the body broke off")),
        Err(_) => Err((StatusCode::REQUEST_TIMEOUT, b"the body came too slowly")),
    }
}

#[cfg(test)]
mod embed;
#[cfg(test)]
pub(crate) mod tests;
