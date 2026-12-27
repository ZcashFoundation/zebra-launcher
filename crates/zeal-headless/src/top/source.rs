//! Where `top` reads Zeal from: the local status server's document, or a remote Zeal's website
//! through its commands (docs/WEB.md). A std thread runs the fetcher on its own current-thread
//! runtime, so the screen's loop stays synchronous; the two talk over channels only.

use std::{
    collections::VecDeque,
    error::Error,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use launcher_core::settings;
use launcher_types::{
    LogLine, NodeId, NodeInfo,
    status::{Mode, StatusDoc},
    web::{Role, WebSession},
};
use reqwest_tls::{Client, RequestBuilder, Response, StatusCode, Url, header, redirect::Policy};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        watch,
    },
    time::{Instant, MissedTickBehavior},
};

use super::keys::Action;

/// How often the document is fetched. The status server answers from bytes it already holds,
/// so a fetch every 2 s costs Zeal less than a website tab, which asks for more every second.
/// A remote Zeal gets at most about 1 request a second: the document, the open detail's new log
/// lines, and the nodes' list every 30 s, below one website tab on its Logs page (`log_history`
/// every second and `web_poll` every 5 s).
pub const EVERY: Duration = Duration::from_secs(2);
/// The shortest gap between two fetches that `r` asks for.
pub const REFRESH_GAP: Duration = Duration::from_secs(1);
/// The longest a fetch may take, its connection included.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// How often the local source reads `launcher.json`'s nodes, for their ports and folders.
pub const INFOS_EVERY: Duration = Duration::from_secs(30);
/// The header's word for the local source.
pub const LOCAL: &str = "local";
/// The most log lines kept for the open detail.
pub const LOG_LINES: usize = 200;
/// The longest an action may take: a Stop waits for the node's grace, a Start may download its
/// program. As docs/WEB.md's proxy example.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(75 * 60);

/// Where to read from.
#[derive(Debug)]
pub enum Source {
    /// The status server at `addr` (`GET /status`), and the data folder whose `launcher.json`
    /// lists the nodes; `None` when `headless.toml` was not read.
    Local {
        addr: SocketAddr,
        data: Option<PathBuf>,
    },
    /// A Zeal's website, through its commands.
    Remote(Box<Remote>),
}

impl Source {
    /// The header's word for it, until a remote session says its role.
    fn label(&self) -> String {
        match self {
            Source::Local { .. } => LOCAL.into(),
            Source::Remote(remote) => remote.host(),
        }
    }
}

/// A Zeal's website at `base`, signed in with a token that stays in this struct: no error, URL
/// or log line holds it.
#[derive(Clone)]
pub struct Remote {
    client: Client,
    base: Url,
    /// The `Origin` its own page sends, which the website wants on every POST.
    origin: String,
    token: String,
    /// The session's `name=value`.
    cookie: Option<String>,
    /// The longest a request may take: [`TIMEOUT`], or [`ACTION_TIMEOUT`] for an action's.
    timeout: Duration,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("base", &self.base.as_str())
            .finish()
    }
}

impl Remote {
    pub fn new(base: Url, token: String) -> Result<Self, String> {
        Ok(Self {
            client: client()?,
            origin: base.origin().ascii_serialization(),
            base,
            token,
            cookie: None,
            timeout: TIMEOUT,
        })
    }

    /// The URL's host and port, as the header shows it.
    pub fn host(&self) -> String {
        self.base.authority().to_owned()
    }

    /// `base`'s `path`.
    fn at(&self, path: &str) -> Result<Url, String> {
        (self.base.join(path)).map_err(|err| format!("{}{path}: {err}", self.base))
    }

    /// `request` sent, with the session's cookie, or why not.
    async fn send(&self, request: RequestBuilder) -> Result<Response, String> {
        let request = match &self.cookie {
            Some(cookie) => request.header(header::COOKIE, cookie),
            None => request,
        };
        let said =
            |err: reqwest_tls::Error| format!("no answer from {}: {}", self.base, chain(&err));
        request.send().await.map_err(said)
    }

    /// `POST path` from this site's page, as JSON.
    async fn post(&self, path: &str, body: &Value) -> Result<Response, String> {
        let request = (self.client.post(self.at(path)?))
            .timeout(self.timeout)
            .header(header::ORIGIN, &self.origin)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        self.send(request).await
    }

    /// `POST api/v1/login` with the token, keeping the session's cookie.
    pub async fn sign_in(&mut self) -> Result<(), String> {
        self.cookie = None;
        let body = json!({ "token": self.token });
        let answer = self.post("api/v1/login", &body).await?;
        match answer.status() {
            StatusCode::NO_CONTENT => {
                let set = answer.headers().get(header::SET_COOKIE);
                let set = set.and_then(|set| set.to_str().ok());
                self.cookie = Some(set.and_then(cookie_of).ok_or("the sign-in set no cookie")?);
                Ok(())
            }
            StatusCode::UNAUTHORIZED => Err("the token was refused".into()),
            StatusCode::FORBIDDEN => {
                Err("the server refused this origin: is a proxy rewriting Host?".into())
            }
            status => Err(format!("the website answered {status} to the sign-in")),
        }
    }

    /// `GET api/v1/session`: the session's role and Zeal's name.
    pub async fn session(&self) -> Result<WebSession, String> {
        let answer = self
            .send(self.client.get(self.at("api/v1/session")?))
            .await?;
        if answer.status() != StatusCode::OK {
            return Err(format!("the website answered {}", answer.status()));
        }
        let body = answer.bytes().await.map_err(|err| chain(&err))?;
        serde_json::from_slice(&body).map_err(|err| format!("not a session: {err}"))
    }

    /// `POST api/v1/invoke/<cmd>` with `args`: its value, or the error it said. A session that
    /// ended signs in again once.
    pub async fn invoke<T: DeserializeOwned>(
        &mut self,
        cmd: &str,
        args: Value,
    ) -> Result<T, String> {
        let path = format!("api/v1/invoke/{cmd}");
        let mut answer = self.post(&path, &args).await?;
        if answer.status() == StatusCode::UNAUTHORIZED {
            self.sign_in().await?;
            answer = self.post(&path, &args).await?;
        }
        let status = answer.status();
        let said = [
            StatusCode::OK,
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::FORBIDDEN,
        ];
        if !said.contains(&status) {
            return Err(match status {
                StatusCode::SERVICE_UNAVAILABLE => "Zeal is busy".into(),
                status => format!("the website answered {status} to {cmd}"),
            });
        }
        let body = answer.bytes().await.map_err(|err| chain(&err))?;
        if status == StatusCode::OK {
            return serde_json::from_slice(&body).map_err(|err| format!("{cmd}'s answer: {err}"));
        }
        // An error is a JSON string, or failing that its text, as a 403's.
        let said = serde_json::from_slice::<String>(&body);
        Err(said.unwrap_or_else(|_| String::from_utf8_lossy(&body).into_owned()))
    }
}

/// The `name=value` a `Set-Cookie` sets.
pub fn cookie_of(set_cookie: &str) -> Option<String> {
    let pair = set_cookie.split(';').next()?.trim();
    let (name, _) = pair.split_once('=')?;
    (!name.is_empty()).then(|| pair.to_owned())
}

/// The open detail's newest log lines, from a remote Zeal.
#[derive(Debug, Default)]
pub struct Logs {
    pub node: Option<NodeId>,
    /// The next line's sequence number.
    pub since: u64,
    pub lines: VecDeque<LogLine>,
}

impl Logs {
    /// Follows `node`, from its whole history again when it is another.
    pub fn focus(&mut self, node: Option<NodeId>) {
        if node != self.node {
            *self = Self {
                node,
                ..Self::default()
            };
        }
    }

    /// Adds the `log_history` answer `got`, keeping the newest [`LOG_LINES`]. Lines from before
    /// `since` mean the node was made again: they start over.
    pub fn add(&mut self, got: Vec<LogLine>) {
        if got
            .first()
            .is_some_and(|line| line.seq < self.since && !line.is_gap_marker())
        {
            self.lines.clear();
        }
        for line in got {
            self.since = line.seq.saturating_add(1);
            self.lines.push_back(line);
        }
        let over = self.lines.len().saturating_sub(LOG_LINES);
        self.lines.drain(..over);
    }
}

/// What the screen asks the fetcher for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// Fetch now, unless the last fetch was under [`REFRESH_GAP`] ago.
    Refresh,
    /// The node whose detail is open, whose recent log lines the source fetches if it can.
    Focus(Option<NodeId>),
    /// Runs the action on the node, through a remote admin session; the local source has none.
    Act(Action, NodeId),
}

/// What the screen shows: the newest document, kept when a later fetch fails.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub doc: Option<Arc<StatusDoc>>,
    /// The nodes' settings, for their ports and data folders; empty while unknown.
    pub infos: Arc<Vec<NodeInfo>>,
    /// The focused node's recent log lines, from a source that has them.
    pub logs: Option<(NodeId, Vec<LogLine>)>,
    /// A remote session's role; `None` for the local source.
    pub role: Option<Role>,
    /// The source in a few words: `local`, or the website's host and the session's role.
    pub label: String,
    /// Why the newest fetch failed; `None` after one that worked.
    pub error: Option<String>,
    /// When the document was fetched.
    pub got_at: Option<std::time::Instant>,
    /// How the last action ended, and when.
    pub said: Option<(String, std::time::Instant)>,
}

/// Starts the fetcher on its own thread, and a task that sets `quit` on SIGINT, SIGTERM or
/// SIGHUP. It stops once the screen drops its sender.
pub fn spawn(
    source: Source,
    quit: Arc<AtomicBool>,
) -> std::io::Result<(UnboundedSender<Ask>, watch::Receiver<Snapshot>)> {
    let (asks, asked) = mpsc::unbounded_channel();
    let (tx, rx) = watch::channel(Snapshot {
        label: source.label(),
        ..Snapshot::default()
    });
    std::thread::Builder::new()
        .name("top-fetch".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(run(source, asked, tx, quit)),
                Err(err) => tx.send_modify(|snap| {
                    snap.error = Some(format!("could not start the async runtime: {err}"));
                }),
            }
        })?;
    Ok((asks, rx))
}

/// Sets `quit` at the first SIGINT, SIGTERM or SIGHUP.
async fn signals(quit: Arc<AtomicBool>) {
    let (Ok(mut int), Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return;
    };
    tokio::select! {
        _ = int.recv() => {}
        _ = term.recv() => {}
        _ = hup.recv() => {}
    }
    quit.store(true, Ordering::Relaxed);
}

/// Fetches every [`EVERY`], and at once on [`Ask::Refresh`]: one request at a time. A remote
/// source signs in first, and stops when that fails.
async fn run(
    mut source: Source,
    mut asked: UnboundedReceiver<Ask>,
    tx: watch::Sender<Snapshot>,
    quit: Arc<AtomicBool>,
) {
    tokio::spawn(signals(quit));
    if let Source::Remote(remote) = &mut source {
        let signed = match remote.sign_in().await {
            Ok(()) => remote.session().await,
            Err(err) => Err(err),
        };
        match signed {
            Ok(session) => tx.send_modify(|snap| {
                let role = match session.role {
                    Role::Admin => "admin",
                    Role::Viewer => "viewer (read-only)",
                };
                snap.label = format!("{} · {role}", remote.host());
                snap.role = Some(session.role);
            }),
            Err(err) => return tx.send_modify(|snap| snap.error = Some(err)),
        }
    }
    let client = match client() {
        Ok(client) => client,
        Err(err) => {
            tx.send_modify(|snap| snap.error = Some(err));
            return;
        }
    };
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut infos_every = tokio::time::interval(INFOS_EVERY);
    infos_every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last: Option<Instant> = None;
    let mut logs = Logs::default();
    // One action at a time runs in its own task, so the document keeps coming during a long Stop.
    let (done_tx, mut done) = mpsc::unbounded_channel::<String>();
    let mut acting = false;
    loop {
        tokio::select! {
            _ = every.tick() => {}
            Some(said) = done.recv() => {
                acting = false;
                let said = Some((said, std::time::Instant::now()));
                tx.send_modify(|snap| snap.said = said);
                every.reset();
            }
            _ = infos_every.tick() => {
                let infos = match &mut source {
                    Source::Local { data: Some(data), .. } => {
                        let data = data.clone();
                        let infos = tokio::task::spawn_blocking(move || infos(&data)).await;
                        Ok(infos.unwrap_or_default())
                    }
                    Source::Local { data: None, .. } => continue,
                    Source::Remote(remote) => remote.invoke("list_nodes", json!({})).await,
                };
                match infos {
                    Ok(infos) => tx.send_modify(|snap| snap.infos = Arc::new(infos)),
                    Err(err) => tx.send_modify(|snap| snap.error = Some(err)),
                }
                continue;
            }
            ask = asked.recv() => match ask {
                None => return,
                Some(Ask::Focus(node)) => {
                    logs.focus(node);
                    tx.send_modify(|snap| snap.logs = None);
                    continue;
                }
                Some(Ask::Refresh) if last.is_some_and(|at| at.elapsed() < REFRESH_GAP) => continue,
                Some(Ask::Refresh) => every.reset(),
                Some(Ask::Act(action, node)) => {
                    let Source::Remote(remote) = &source else {
                        continue;
                    };
                    if acting {
                        let said = ("an action is still running".into(), std::time::Instant::now());
                        tx.send_modify(|snap| snap.said = Some(said));
                        continue;
                    }
                    acting = true;
                    let mut remote = Remote { timeout: ACTION_TIMEOUT, ..(**remote).clone() };
                    let done_tx = done_tx.clone();
                    tokio::spawn(async move {
                        let cmd = action.command();
                        let args = json!({ "node": node });
                        let said = match remote.invoke::<Value>(cmd, args).await {
                            Ok(_) => format!("{cmd} {node}: done"),
                            Err(err) => format!("{cmd} {node}: {err}"),
                        };
                        let _ = done_tx.send(said);
                    });
                    continue;
                }
            },
        }
        last = Some(Instant::now());
        let got = match &mut source {
            Source::Local { addr, .. } => status(&client, &format!("http://{addr}/status")).await,
            Source::Remote(remote) => {
                let args = json!({ "alerts": true });
                remote.invoke("get_status_doc", args).await
            }
        };
        tx.send_modify(|snap| match got {
            Ok(doc) => {
                snap.doc = Some(Arc::new(doc));
                snap.error = None;
                snap.got_at = Some(std::time::Instant::now());
            }
            Err(err) => snap.error = Some(err),
        });
        // The status document has no log lines.
        let (Source::Remote(remote), Some(node)) = (&mut source, logs.node.clone()) else {
            continue;
        };
        let args = json!({ "node": node, "since": logs.since });
        match remote.invoke::<Vec<LogLine>>("log_history", args).await {
            Ok(got) => {
                logs.add(got);
                let lines = logs.lines.iter().cloned().collect();
                tx.send_modify(|snap| snap.logs = Some((node, lines)));
            }
            Err(err) => tx.send_modify(|snap| snap.error = Some(err)),
        }
    }
}

/// The nodes `launcher.json` in `data` lists, as the daemon reads them; none when it cannot be
/// read, so their ports and folders show as unknown.
pub fn infos(data: &Path) -> Vec<NodeInfo> {
    let paths = crate::headless::paths(data);
    settings::peek(&paths, Mode::Headless).map_or_else(
        |_| Vec::new(),
        |(_, specs)| specs.iter().map(|spec| spec.info(&paths)).collect(),
    )
}

/// An HTTP client as launcher-core's: rustls with ring, the user agent `zeal`, and no
/// redirects.
fn client() -> Result<Client, String> {
    // Only the first install in the process takes.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .user_agent("zeal")
        .redirect(Policy::none())
        .connect_timeout(TIMEOUT)
        .timeout(TIMEOUT)
        .build()
        .map_err(|err| format!("no HTTP client: {err}"))
}

/// `GET url`, as a status document.
async fn status(client: &Client, url: &str) -> Result<StatusDoc, String> {
    let said = |err: reqwest_tls::Error| format!("no answer from {url}: {}", chain(&err));
    let answer = client.get(url).send().await.map_err(said)?;
    let answer = answer.error_for_status().map_err(said)?;
    let body = answer.bytes().await.map_err(said)?;
    serde_json::from_slice(&body).map_err(|err| format!("{url} is not a status document: {err}"))
}

/// `err` and its sources, each after a colon.
fn chain(err: &dyn Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(err) = source {
        text = format!("{text}: {err}");
        source = err.source();
    }
    text
}
