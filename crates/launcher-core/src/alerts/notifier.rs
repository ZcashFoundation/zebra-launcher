//! The Notifier (docs/ALERTS.md, "Webhook"). No URL is ever logged: a request's error is logged
//! [`without_url`](reqwest_tls::Error::without_url).

use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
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
    unix_secs,
};
use reqwest_tls::{
    Client, RequestBuilder, Response, StatusCode,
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

use super::{actor::NotifierHealth, digest, rules, status::url_hash, store};
use crate::{
    clock::{Due, WALL_CLOCK_LOOK},
    panics,
    paths::Paths,
    recorder::Latest,
};

/// The most alerts the outbox holds: a new one past it drops the oldest, which is counted.
pub const MAX_QUEUE: usize = 200;
/// The most alerts taken off the channel at a time, all saved in one write: more would only
/// push out the oldest of the same write.
const MAX_TAKEN: usize = MAX_QUEUE;
/// The most bytes of `outbox.json` read: 200 alerts with their details stay far below.
const MAX_OUTBOX: u64 = 4 << 20;
/// The alerts refused for good in a row, with none taken, that make the webhook failing.
const MAX_REFUSED: u32 = 3;

/// The Notifier's times; [`Timing::default`] has docs/ALERTS.md's ("Webhook").
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub timeout: Duration,
    /// Also the wait before a new Notifier starts after a panic.
    pub retry_first: Duration,
    pub retry_max: Duration,
    pub heartbeat: Duration,
    pub digest_first: Duration,
    pub digest_every: Duration,
    pub stuck: Duration,
    pub stale: Duration,
    /// How often the Notifier reads the wall clock at least, so a digest or a retry that came
    /// due while the computer slept goes soon after it wakes: by default a minute, the
    /// crate's `clock::WALL_CLOCK_LOOK`.
    pub wall_look: Duration,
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
            wall_look: WALL_CLOCK_LOOK,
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
    /// The wall clock, which counts the time the computer sleeps; tests move it.
    pub wall_clock: fn() -> SystemTime,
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
            wall_clock: SystemTime::now,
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
    let text = "from zeal-headless notify-test".into();
    let alert = rules::labelled(unix_secs(SystemTime::now()), AlertKind::Test, text);
    let text = |err: reqwest_tls::Error| err.without_url().to_string();
    let client = client(Timing::default().timeout).map_err(text);
    let body = payload(&alert, settings.webhook_format, name);
    let ask = async |url: &Option<String>, post: bool| {
        let (url, client) = (url.as_ref()?, client.as_ref().map_err(String::clone));
        let asked = async {
            let request = match post {
                true => post_json(client?, url, body.clone()),
                false => client?.get(url),
            };
            Ok(request.send().await.map_err(text)?.status().as_u16())
        };
        Some(asked.await)
    };
    let webhook = ask(&settings.webhook_url, true).await;
    [webhook, ask(&settings.heartbeat_url, false).await]
}

/// A POST of the JSON `body` to `url`.
fn post_json(client: &Client, url: &str, body: Vec<u8>) -> RequestBuilder {
    client
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
}

/// Runs the Notifier, and after a panic, or without an HTTP client, `retry_first` later a new
/// one from `outbox.json`, counting the restart. Each node's restarts at the last digest
/// outlive a Notifier, so a digest after a panic counts only the restarts since the one before.
async fn supervise(
    config: NotifierConfig,
    mut alerts: mpsc::Receiver<Alert>,
    mut sources: Sources,
    health: watch::Sender<NotifierHealth>,
) {
    let mut restarts = BTreeMap::new();
    loop {
        match client(config.timing.timeout) {
            Ok(client) => {
                let path = config.outbox.clone();
                let load = move || store::load::<Outbox>(&path, MAX_OUTBOX);
                let outbox = tokio::task::spawn_blocking(load).await;
                let mut outbox: Outbox = outbox.ok().flatten().unwrap_or_default();
                let over = outbox.items.len().saturating_sub(MAX_QUEUE);
                outbox.items.drain(..over);
                let url = config.urls.over(sources.settings.borrow().alerts.clone());
                let url = url.webhook_url;
                let notifier = Notifier {
                    config: &config,
                    sources: &mut sources,
                    health: &health,
                    client,
                    outbox,
                    saved: Vec::new(),
                    failing: false,
                    refused: 0,
                    url,
                    backoff: config.timing.retry_first,
                    retry_at: Due::after(Duration::ZERO, (config.wall_clock)()),
                    ticked: Instant::now(),
                    restarts: &mut restarts,
                };
                if panics::catch_future(notifier.run(&mut alerts), false)
                    .await
                    .is_some()
                {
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
    /// `outbox.json` as it was last saved.
    saved: Vec<u8>,
    /// The last POST failed, or the webhook refuses every alert ([`Notifier::refusing`]).
    failing: bool,
    /// The alerts refused for good since one was taken; [`MAX_REFUSED`] once it answered that
    /// it is gone.
    refused: u32,
    /// The webhook URL as last seen: a new one is tried at once.
    url: Option<String>,
    /// The wait after the next failed POST.
    backoff: Duration,
    /// When the next POST may go, by either clock.
    retry_at: Due,
    /// When the status document last changed: the Alerts task's last tick.
    ticked: Instant,
    /// Each node's restarts at the last digest, which [`supervise`] keeps.
    restarts: &'a mut BTreeMap<NodeId, u32>,
}

impl Notifier<'_> {
    async fn run(mut self, alerts: &mut mpsc::Receiver<Alert>) {
        let t = self.config.timing;
        let mut heartbeat = tokio::time::interval_at(Instant::now() + t.heartbeat, t.heartbeat);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut digest_due = self.due_after(t.digest_first);
        let mut taken = Vec::new();
        self.publish();
        loop {
            let (now, wall) = (Instant::now(), (self.config.wall_clock)());
            let (retry_at, digest_at) = (
                self.retry_at.instant(now, wall),
                digest_due.instant(now, wall),
            );
            let due = self.settings().webhook_url.is_some() && !self.outbox.items.is_empty();
            tokio::select! {
                // The alerts that wait together, one evaluation's, cost one write.
                n = alerts.recv_many(&mut taken, MAX_TAKEN) => match n {
                    0 => return,
                    _ => self.push(taken.drain(..)).await,
                },
                Ok(()) = self.sources.status.changed() => self.ticked = Instant::now(),
                changed = self.sources.settings.changed() => match changed {
                    Ok(()) => self.reconfigured(),
                    Err(_) => return,
                },
                () = sleep_until(retry_at), if due => self.post().await,
                _ = heartbeat.tick() => self.heartbeat().await,
                () = sleep_until(digest_at) => {
                    digest_due = self.due_after(t.digest_every);
                    self.digest().await;
                }
                // Nothing tells the Notifier the computer woke: it reads the wall clock again.
                () = tokio::time::sleep(t.wall_look) => {}
            }
        }
    }

    /// `wait` from now, by both clocks.
    fn due_after(&self, wait: Duration) -> Due {
        Due::after(wait, (self.config.wall_clock)())
    }

    fn settings(&self) -> AlertSettings {
        (self.config.urls).over(self.sources.settings.borrow().alerts.clone())
    }

    /// Queues each of `alerts`, unless there is no webhook or it is an UNREACHABLE or REACHABLE
    /// not asked for, then saves the outbox once if any was queued.
    async fn push(&mut self, alerts: impl IntoIterator<Item = Alert>) {
        let settings = self.settings();
        let mut queued = false;
        for alert in alerts {
            let reach = matches!(alert.kind, AlertKind::Unreachable | AlertKind::Reachable);
            if settings.webhook_url.is_none() || (reach && !settings.unreachable) {
                continue;
            }
            if self.outbox.items.len() >= MAX_QUEUE {
                self.outbox.items.pop_front();
                self.outbox.dropped = self.outbox.dropped.saturating_add(1);
                tracing::warn!("the webhook's outbox is full: its oldest alert is dropped");
            }
            let queued_at = unix_secs(SystemTime::now());
            self.outbox.items.push_back(Item { queued_at, alert });
            queued = true;
        }
        if queued {
            self.save().await;
        }
    }

    /// The settings changed: a new webhook URL is tried at once, with the first backoff. Any
    /// other change keeps the wait, which may be the webhook's `Retry-After`.
    fn reconfigured(&mut self) {
        let url = self.settings().webhook_url;
        if url != self.url {
            (self.retry_at, self.backoff) = (
                self.due_after(Duration::ZERO),
                self.config.timing.retry_first,
            );
            self.url = url;
            // A new webhook has neither failed nor refused anything yet.
            (self.failing, self.refused) = (false, 0);
        }
        self.publish();
    }

    /// The webhook refused [`MAX_REFUSED`] alerts in a row, or answered that it is gone: every
    /// alert is lost, as it would be at a webhook that cannot be reached.
    fn refusing(&self) -> bool {
        self.refused >= MAX_REFUSED
    }

    /// POSTs the oldest alert: sent or refused for good, it leaves the outbox; otherwise it is
    /// sent again after the backoff, or the answer's `Retry-After` when that is longer.
    async fn post(&mut self) {
        let (settings, t) = (self.settings(), self.config.timing);
        let (Some(url), Some(item)) = (settings.webhook_url, self.outbox.items.front()) else {
            return;
        };
        let body = payload(&item.alert, settings.webhook_format, &self.config.name);
        let sent = post_json(&self.client, &url, body).send().await;
        // Sent (true) or refused for good (false), or to send again, after the answer's
        // `Retry-After` if it has one. The answer's body is never read.
        let answer = match sent.map_err(|err| err.without_url()) {
            Ok(answer) if answer.status().is_success() => Ok(true),
            Ok(answer) if refused(answer.status()) => {
                let status = answer.status();
                tracing::warn!(%status, "the webhook refused an alert for good: it is dropped");
                self.refused = match gone(status) {
                    true => MAX_REFUSED,
                    false => self.refused.saturating_add(1),
                };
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
        // Any answer proves the webhook reachable: an alert refused for good alone does not make
        // it failing, nor leave a failure before it standing with the outbox empty after it,
        // which would raise ZEAL ERROR an hour on. A webhook that refuses every alert does.
        if answer == Ok(true) {
            self.refused = 0;
        }
        self.failing = answer.is_err() || self.refusing();
        match answer {
            Ok(sent) => {
                if sent {
                    self.outbox.last_ok_at = Some(unix_secs(SystemTime::now()));
                    self.backoff = t.retry_first;
                } else {
                    self.outbox.dropped = self.outbox.dropped.saturating_add(1);
                }
                self.outbox.items.pop_front();
                self.retry_at = self.due_after(Duration::ZERO);
                self.save().await;
            }
            Err(after) => {
                // The webhook's answer may only lengthen the wait: `Retry-After: 0` would
                // otherwise send again at once, for as long as it answers so.
                let wait = after.unwrap_or_default().max(self.backoff).min(t.retry_max);
                self.retry_at = self.due_after(wait);
                self.backoff = self.backoff.saturating_mul(2).min(t.retry_max);
                self.publish();
            }
        }
    }

    /// Logs a `zeal::heartbeat` line, then GETs the heartbeat URL while the Alerts task ticks,
    /// no alert is stuck at the webhook and the webhook does not refuse every alert. Without
    /// one, the alerts kept wait for nothing.
    async fn heartbeat(&mut self) {
        let (t, settings) = (self.config.timing, self.settings());
        let ticking = self.ticked.elapsed() < t.stale;
        let now = unix_secs(SystemTime::now());
        // An alert queued while the clock was ahead has waited since it was set right.
        for item in &mut self.outbox.items {
            item.queued_at = item.queued_at.min(now);
        }
        let front = self.outbox.items.front();
        let oldest = front.filter(|_| settings.webhook_url.is_some());
        let oldest = oldest.map(|item| item.queued_at);
        let waited = oldest.map(|at| now.saturating_sub(at));
        let refusing = self.refusing() && settings.webhook_url.is_some();
        let stuck = refusing || waited.is_some_and(|secs| secs > t.stuck.as_secs());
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
        let alert = digest::build(&doc, &self.sources.latest.borrow(), self.restarts);
        *self.restarts = doc
            .nodes
            .iter()
            .map(|n| (n.id.clone(), n.restarts))
            .collect();
        self.push([alert]).await;
    }

    /// Replaces `outbox.json`, then publishes the health.
    async fn save(&mut self) {
        let bytes = serde_json::to_vec(&self.outbox).expect("alerts and counts serialize");
        store::save_changed(&self.config.outbox, bytes, &mut self.saved).await;
        self.publish();
    }

    fn publish(&self) {
        let items = &self.outbox.items;
        let webhook = self.settings().webhook_url.map(|url| WebhookStatus {
            pending: u32::try_from(items.len()).unwrap_or(u32::MAX),
            oldest_pending_at: items.front().map(|item| item.queued_at),
            last_ok_at: self.outbox.last_ok_at,
            dropped: self.outbox.dropped,
            url_hash: url_hash(&url),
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

/// A 401, 403, 404 or 410: the webhook is revoked or deleted, and refuses every alert.
fn gone(status: StatusCode) -> bool {
    let gone = [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::GONE,
    ];
    gone.contains(&status)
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
