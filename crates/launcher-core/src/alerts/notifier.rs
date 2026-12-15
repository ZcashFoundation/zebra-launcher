//! The Notifier (docs/ALERTS.md, "Webhook"): it POSTs the alerts the Alerts task raises to the
//! webhook, in order, from an outbox of at most [`MAX_QUEUE`] kept in `outbox.json`; GETs the
//! heartbeat URL every 5 minutes while alerts flow; and queues a digest 10 minutes after the
//! start, then every 24 h. Its health feeds the status document. No URL is ever logged: a
//! request's error is logged [`without_url`](reqwest_tls::Error::without_url). After a panic a
//! task beside it starts it again from `outbox.json` and adds to Zeal's restart counter, which
//! raises ZEAL ERROR.

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_types::{
    NodeId, Settings,
    alerts::{Alert, AlertKind, AlertSettings, WebhookFormat},
    status::{StatusDoc, WebhookStatus},
};
use reqwest_tls::{
    Client, Response, StatusCode,
    header::{CONTENT_TYPE, RETRY_AFTER},
    redirect,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, sleep_until},
};

use super::{
    actor::{NotifierHealth, caught},
    digest,
    rules::unix,
};
use crate::{fsutil::write_atomic, paths::Paths, recorder::Latest};

/// The most alerts the outbox holds: a new one past it drops the oldest, which is counted.
pub const MAX_QUEUE: usize = 200;
/// The most bytes of `outbox.json` read: 200 alerts with their details stay far below.
const MAX_OUTBOX: u64 = 4 << 20;

/// The Notifier's times; [`Timing::default`] has docs/ALERTS.md's.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// A request's limit.
    pub timeout: Duration,
    /// The wait after a failed POST, doubling up to `retry_max`. A longer `Retry-After` replaces
    /// it, up to `retry_max` too; a shorter one does not shorten it. `retry_first` is the wait
    /// before a new Notifier starts after a panic, too.
    pub retry_first: Duration,
    pub retry_max: Duration,
    pub heartbeat: Duration,
    pub digest_first: Duration,
    pub digest_every: Duration,
    /// The heartbeat GET stops while an alert has waited this long for the webhook, or while
    /// the status document has not changed for `stale`: the Alerts task stopped ticking.
    pub stuck: Duration,
    pub stale: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        let min = |m: u64| Duration::from_secs(60 * m);
        Self {
            timeout: Duration::from_secs(10),
            retry_first: Duration::from_secs(30),
            retry_max: min(10),
            heartbeat: min(5),
            digest_first: min(10),
            digest_every: min(24 * 60),
            stuck: min(30),
            stale: Duration::from_secs(90),
        }
    }
}

/// How the Notifier runs.
#[derive(Clone, Debug)]
pub struct NotifierConfig {
    /// `outbox.json`.
    pub outbox: PathBuf,
    /// The name that starts each text: `[<name>] ...`; `zeal` when empty.
    pub name: String,
    pub timing: Timing,
    /// The restarts of Zeal's tasks after a panic, which the rules read and the Notifier adds to.
    pub restarts: Arc<AtomicU64>,
    /// URLs over the settings' ones.
    pub urls: UrlOverride,
}

impl NotifierConfig {
    pub fn new(paths: &Paths, name: String, restarts: Arc<AtomicU64>) -> Self {
        let (outbox, timing) = (paths.outbox_file(), Timing::default());
        Self {
            outbox,
            name,
            timing,
            restarts,
            urls: UrlOverride::default(),
        }
    }
}

/// A webhook and a heartbeat URL that replace the settings' while Zeal runs and are never saved:
/// `zeal-headless`'s `$ZEAL_WEBHOOK_URL` and `$ZEAL_HEARTBEAT_URL`.
#[derive(Clone, Debug, Default)]
pub struct UrlOverride {
    pub webhook_url: Option<String>,
    pub heartbeat_url: Option<String>,
}

impl UrlOverride {
    /// `alerts` with these URLs over its own.
    pub fn over(&self, alerts: AlertSettings) -> AlertSettings {
        AlertSettings {
            webhook_url: self.webhook_url.clone().or(alerts.webhook_url),
            heartbeat_url: self.heartbeat_url.clone().or(alerts.heartbeat_url),
            ..alerts
        }
    }
}

/// What the Notifier reads.
pub struct Sources {
    /// The Alerts task's status document: the digest's source; its changes are the task's ticks.
    pub status: watch::Receiver<Arc<StatusDoc>>,
    /// The Recorder's rows, for the digest's last 24 h.
    pub latest: watch::Receiver<Arc<Latest>>,
    /// The settings, whose sender's end, with Zeal's, ends the Notifier.
    pub settings: watch::Receiver<Settings>,
}

/// `outbox.json`: the alerts not sent yet, oldest first, and what the status document shows.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Outbox {
    items: VecDeque<Item>,
    /// The alerts dropped, from a full outbox or refused for good.
    dropped: u64,
    last_ok_at: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Item {
    /// When it was queued, in Unix seconds.
    queued_at: u64,
    alert: Alert,
}

/// Starts the Notifier from `outbox.json`; it sends what `alerts` brings. It ends once that
/// channel closes or the settings' sender is gone: the Alerts task, which holds `alerts`'
/// sender, ends only once the Notifier has dropped its status document, while the settings
/// actor ends with Zeal. Must be called inside a Tokio runtime.
pub fn spawn(
    config: NotifierConfig,
    alerts: mpsc::Receiver<Alert>,
    sources: Sources,
    health: watch::Sender<NotifierHealth>,
) -> JoinHandle<()> {
    tokio::spawn(supervise(config, alerts, sources, health))
}

/// The Notifier's HTTP client: Zeal's user agent, `timeout` a request, no redirect followed.
fn client(timeout: Duration) -> Result<Client, reqwest_tls::Error> {
    // reqwest's rustls comes without a provider: ring, as the updater installs it. Only the
    // first install in the process takes.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = Client::builder().user_agent("zeal").timeout(timeout);
    builder.redirect(redirect::Policy::none()).build()
}

/// `zeal-headless notify-test`: POSTs one TEST alert to the webhook, in its format, and GETs the
/// heartbeat URL once, as the Notifier does. Each answer is its HTTP status, or the error
/// without the URL; `None` for a URL not set.
pub async fn send_test(settings: &AlertSettings, name: &str) -> [Option<Result<u16, String>>; 2] {
    let alert = Alert {
        at: unix(SystemTime::now()),
        kind: AlertKind::Test,
        network: None,
        node: None,
        text: "TEST from zeal-headless notify-test".into(),
        detail: None,
    };
    let client = client(Timing::default().timeout).map_err(|err| err.without_url().to_string());
    let body = payload(&alert, settings.webhook_format, name);
    let post = |client: &Client, url: &String| {
        let post = client.post(url).header(CONTENT_TYPE, "application/json");
        post.body(body.clone())
    };
    let requests: [Option<Result<_, &String>>; 2] = [
        (settings.webhook_url.as_ref()).map(|url| Ok(post(client.as_ref()?, url))),
        (settings.heartbeat_url.as_ref()).map(|url| Ok(client.as_ref()?.get(url))),
    ];
    let mut answers = [None, None];
    for (answer, request) in answers.iter_mut().zip(requests) {
        *answer = match request {
            None => None,
            Some(Err(err)) => Some(Err(err.clone())),
            Some(Ok(request)) => {
                let got = request
                    .send()
                    .await
                    .map_err(|err| err.without_url().to_string());
                Some(got.map(|got| got.status().as_u16()))
            }
        };
    }
    answers
}

/// Runs the Notifier, and after a panic, or without an HTTP client, `retry_first` later a new
/// one from `outbox.json`, counting the restart.
async fn supervise(
    config: NotifierConfig,
    mut alerts: mpsc::Receiver<Alert>,
    mut sources: Sources,
    health: watch::Sender<NotifierHealth>,
) {
    loop {
        match client(config.timing.timeout) {
            Ok(client) => {
                let path = config.outbox.clone();
                let outbox = tokio::task::spawn_blocking(move || load(&path)).await;
                let now = Instant::now();
                let url = config.urls.over(sources.settings.borrow().alerts.clone());
                let url = url.webhook_url;
                let notifier = Notifier {
                    config: &config,
                    sources: &mut sources,
                    health: &health,
                    client,
                    outbox: outbox.unwrap_or_default(),
                    failing: false,
                    url,
                    backoff: config.timing.retry_first,
                    retry_at: now,
                    ticked: now,
                    restarts: BTreeMap::new(),
                };
                if caught(notifier.run(&mut alerts)).await.is_some() {
                    return;
                }
                tracing::error!("the Notifier panicked; it starts again from its outbox");
            }
            Err(err) => {
                let err = err.without_url();
                tracing::error!(%err, "no HTTP client: the Notifier starts again later");
            }
        }
        config.restarts.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(config.timing.retry_first).await;
    }
}

struct Notifier<'a> {
    config: &'a NotifierConfig,
    sources: &'a mut Sources,
    health: &'a watch::Sender<NotifierHealth>,
    client: Client,
    outbox: Outbox,
    /// The last POST failed.
    failing: bool,
    /// The webhook URL as last seen: a new one is tried at once.
    url: Option<String>,
    /// The wait after the next failed POST.
    backoff: Duration,
    /// When the next POST may go.
    retry_at: Instant,
    /// When the status document last changed: the Alerts task's last tick.
    ticked: Instant,
    /// Each node's restarts at the last digest.
    restarts: BTreeMap<NodeId, u32>,
}

impl Notifier<'_> {
    async fn run(mut self, alerts: &mut mpsc::Receiver<Alert>) {
        let t = self.config.timing;
        let mut heartbeat = tokio::time::interval_at(Instant::now() + t.heartbeat, t.heartbeat);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut digest_at = Instant::now() + t.digest_first;
        self.publish();
        loop {
            let due = self.settings().webhook_url.is_some() && !self.outbox.items.is_empty();
            tokio::select! {
                alert = alerts.recv() => match alert {
                    Some(alert) => self.push(alert).await,
                    None => return,
                },
                Ok(()) = self.sources.status.changed() => self.ticked = Instant::now(),
                changed = self.sources.settings.changed() => match changed {
                    Ok(()) => self.reconfigured(),
                    Err(_) => return,
                },
                () = sleep_until(self.retry_at), if due => self.post().await,
                _ = heartbeat.tick() => self.heartbeat().await,
                () = sleep_until(digest_at) => {
                    digest_at += t.digest_every;
                    self.digest().await;
                }
            }
        }
    }

    fn settings(&self) -> AlertSettings {
        (self.config.urls).over(self.sources.settings.borrow().alerts.clone())
    }

    /// Queues `alert`, unless there is no webhook or it is an UNREACHABLE or REACHABLE not
    /// asked for.
    async fn push(&mut self, alert: Alert) {
        let settings = self.settings();
        let reach = matches!(alert.kind, AlertKind::Unreachable | AlertKind::Reachable);
        if settings.webhook_url.is_none() || (reach && !settings.unreachable) {
            return;
        }
        if self.outbox.items.len() >= MAX_QUEUE {
            self.outbox.items.pop_front();
            self.outbox.dropped = self.outbox.dropped.saturating_add(1);
            tracing::warn!("the webhook's outbox is full: its oldest alert is dropped");
        }
        let queued_at = unix(SystemTime::now());
        self.outbox.items.push_back(Item { queued_at, alert });
        self.save().await;
    }

    /// The settings changed: a new webhook URL is tried at once, with the first backoff. Any
    /// other change keeps the wait, which may be the webhook's `Retry-After`.
    fn reconfigured(&mut self) {
        let url = self.settings().webhook_url;
        if url != self.url {
            (self.retry_at, self.backoff) = (Instant::now(), self.config.timing.retry_first);
            self.url = url;
        }
        self.publish();
    }

    /// POSTs the oldest alert: sent or refused for good, it leaves the outbox; otherwise it is
    /// sent again after the backoff, or the answer's `Retry-After` when that is longer.
    async fn post(&mut self) {
        let (settings, t) = (self.settings(), self.config.timing);
        let (Some(url), Some(item)) = (settings.webhook_url, self.outbox.items.front()) else {
            return;
        };
        let body = payload(&item.alert, settings.webhook_format, &self.config.name);
        let post = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/json");
        // Sent (true) or refused for good (false), or to send again, after the answer's
        // `Retry-After` if it has one. The answer's body is never read.
        let answer = match post
            .body(body)
            .send()
            .await
            .map_err(|err| err.without_url())
        {
            Ok(answer) if answer.status().is_success() => Ok(true),
            Ok(answer) if refused(answer.status()) => {
                let status = answer.status();
                tracing::warn!(%status, "the webhook refused an alert for good: it is dropped");
                Ok(false)
            }
            Ok(answer) => {
                let status = answer.status();
                tracing::warn!(%status, "the webhook did not take an alert; it is sent again");
                Err(retry_after(&answer))
            }
            Err(err) => {
                tracing::warn!(%err, "the webhook could not be reached; the alert is sent again");
                Err(None)
            }
        };
        // An alert refused for good says nothing of the webhook's health: with the outbox empty
        // after it, `failing` would hold until the next alert and raise ZEAL ERROR an hour on.
        if answer != Ok(false) {
            self.failing = answer.is_err();
        }
        match answer {
            Ok(sent) => {
                if sent {
                    self.outbox.last_ok_at = Some(unix(SystemTime::now()));
                    self.backoff = t.retry_first;
                } else {
                    self.outbox.dropped = self.outbox.dropped.saturating_add(1);
                }
                self.outbox.items.pop_front();
                self.retry_at = Instant::now();
                self.save().await;
            }
            Err(after) => {
                // The webhook's answer may only lengthen the wait: `Retry-After: 0` would
                // otherwise send again at once, for as long as it answers so.
                let wait = after.unwrap_or_default().max(self.backoff).min(t.retry_max);
                self.retry_at = Instant::now() + wait;
                self.backoff = self.backoff.saturating_mul(2).min(t.retry_max);
                self.publish();
            }
        }
    }

    /// Logs a `zeal::heartbeat` line, then GETs the heartbeat URL while the Alerts task ticks
    /// and no alert is stuck at the webhook. Without one, the alerts kept wait for nothing.
    async fn heartbeat(&mut self) {
        let (t, settings) = (self.config.timing, self.settings());
        let ticking = self.ticked.elapsed() < t.stale;
        let front = self.outbox.items.front();
        let oldest = front.filter(|_| settings.webhook_url.is_some());
        let oldest = oldest.map(|item| item.queued_at);
        let waited = oldest.map(|at| unix(SystemTime::now()).saturating_sub(at));
        let stuck = waited.is_some_and(|secs| secs > t.stuck.as_secs());
        let (pending, dropped) = (self.outbox.items.len(), self.outbox.dropped);
        tracing::info!(target: "zeal::heartbeat", pending, dropped, ticking, stuck, "Zeal runs");
        let Some(url) = settings.heartbeat_url.filter(|_| ticking && !stuck) else {
            return;
        };
        let got = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| err.without_url());
        let why = match got.map(|answer| answer.status()) {
            Ok(status) if status.is_success() => return,
            Ok(status) => status.to_string(),
            Err(err) => err.to_string(),
        };
        tracing::warn!(why, "the heartbeat GET failed");
    }

    /// Queues the digest, if asked for.
    async fn digest(&mut self) {
        if !self.settings().digest {
            return;
        }
        let doc = self.sources.status.borrow().clone();
        let alert = digest::build(&doc, &self.sources.latest.borrow(), &self.restarts);
        self.restarts = doc
            .nodes
            .iter()
            .map(|n| (n.id.clone(), n.restarts))
            .collect();
        self.push(alert).await;
    }

    /// Replaces `outbox.json`, then publishes the health.
    async fn save(&mut self) {
        let bytes = serde_json::to_vec(&self.outbox).expect("alerts and counts serialize");
        let path = self.config.outbox.clone();
        let saved = tokio::task::spawn_blocking(move || {
            path.parent().map_or(Ok(()), fs::create_dir_all)?;
            write_atomic(&path, &bytes)
        });
        if let Ok(Err(err)) = saved.await {
            tracing::warn!(%err, "could not save the webhook's outbox");
        }
        self.publish();
    }

    fn publish(&self) {
        let items = &self.outbox.items;
        let webhook = self.settings().webhook_url.map(|url| {
            let queue = WebhookStatus {
                pending: u32::try_from(items.len()).unwrap_or(u32::MAX),
                oldest_pending_at: items.front().map(|item| item.queued_at),
                last_ok_at: self.outbox.last_ok_at,
                dropped: self.outbox.dropped,
                // The status document hashes the URL.
                url_hash: String::new(),
            };
            (url, queue)
        });
        let failing = self.failing && webhook.is_some();
        self.health
            .send_replace(NotifierHealth { webhook, failing });
    }
}

/// A 4xx other than 408 (timeout) or 429 (too many requests): sending it again changes nothing.
fn refused(status: StatusCode) -> bool {
    let again = [StatusCode::REQUEST_TIMEOUT, StatusCode::TOO_MANY_REQUESTS];
    status.is_client_error() && !again.contains(&status)
}

/// The answer's `Retry-After` in seconds; its date form is not read.
fn retry_after(answer: &Response) -> Option<Duration> {
    let secs = answer.headers().get(RETRY_AFTER)?.to_str().ok()?;
    secs.trim().parse().ok().map(Duration::from_secs)
}

/// The body POSTed for `alert`, with its detail: `{"text":"[<name>] <text>\n<detail>"}`, or
/// `{"zeal":"<name>","alert":<Alert>}`.
fn payload(alert: &Alert, format: WebhookFormat, name: &str) -> Vec<u8> {
    let name = if name.is_empty() { "zeal" } else { name };
    let body = match format {
        WebhookFormat::Text => {
            let detail = alert.detail.as_deref().map(|d| format!("\n{d}"));
            json!({"text": format!("[{name}] {}{}", alert.text, detail.unwrap_or_default())})
        }
        WebhookFormat::Json => json!({"zeal": name, "alert": alert}),
    };
    serde_json::to_vec(&body).expect("strings and an alert serialize")
}

/// `outbox.json` at `path`, read up to [`MAX_OUTBOX`] bytes, with its newest [`MAX_QUEUE`]
/// alerts. A missing file is empty; one that cannot be read or parsed (a larger one is cut, so
/// it does not parse) is empty too, with a warning.
fn load(path: &Path) -> Outbox {
    let mut bytes = Vec::new();
    let read = fs::File::open(path).and_then(|f| f.take(MAX_OUTBOX).read_to_end(&mut bytes));
    let parsed = match read {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Outbox::default(),
        Err(err) => Err(err.to_string()),
        Ok(_) => serde_json::from_slice::<Outbox>(&bytes).map_err(|err| err.to_string()),
    };
    match parsed {
        Ok(mut outbox) => {
            let over = outbox.items.len().saturating_sub(MAX_QUEUE);
            outbox.items.drain(..over);
            outbox
        }
        Err(why) => {
            tracing::warn!(why, "the webhook's outbox cannot be read; it starts empty");
            Outbox::default()
        }
    }
}
