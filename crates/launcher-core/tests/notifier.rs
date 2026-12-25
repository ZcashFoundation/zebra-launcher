//! The Notifier against a local HTTP sink: alerts reach it in order as text and as JSON; with the
//! sink down the outbox survives a restart and drains in order; the 201st alert drops the
//! oldest, and alerts that come together are saved in one write; a 400 is dropped and a 429
//! waits for its Retry-After, which never shortens the backoff and which only a new URL cuts
//! short; a 4xx after a failure leaves the webhook healthy, but one that is gone or refuses
//! every alert is failing; the heartbeat GET stops while an alert is stuck at the webhook, the
//! webhook refuses every alert or the Alerts tick is stale; UNREACHABLE is not sent unless asked for; a digest goes out, and one after a panic counts
//! the restarts since the one before; the Notifier ends with the settings, and after a panic
//! starts again from its outbox and counts it. No log line,
//! whatever its level, holds a URL.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_core::{
    alerts::{
        NotifierHealth, RuleState,
        notifier::{self, NotifierConfig, Timing},
        status::{self, Inputs},
    },
    perf::summary::PerfPages,
    recorder::Latest,
};
use launcher_types::{
    Settings,
    alerts::{Alert, AlertKind, AlertSettings, WebhookFormat},
    status::{Mode, StatusDoc, WebhookStatus},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{mpsc, watch},
    task::JoinHandle,
    time::Instant,
};
use tracing_subscriber::{Layer, layer::SubscriberExt};

#[path = "support/helpers.rs"]
mod support;
use support::{free_ports, within};

/// In every URL the tests give: no log line may hold it.
const SECRET: &str = "s3cret-path";

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const BAD: &str = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const GONE: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const DOWN: &str =
    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const LATER: &str = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// A request the sink took.
#[derive(Debug)]
struct Got {
    method: String,
    path: String,
    body: Value,
    at: Instant,
}

/// A local HTTP sink answering each request with the next of `script`, then 200: its base URL
/// and what it takes.
async fn sink(script: Vec<&'static str>) -> (String, mpsc::UnboundedReceiver<Got>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let url = format!("http://{}", listener.local_addr().expect("bound"));
    let (tx, rx) = mpsc::unbounded_channel();
    let mut script = script.into_iter();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut bytes = Vec::new();
            let mut buf = [0; 4096];
            let (head, len) = loop {
                let Ok(n @ 1..) = socket.read(&mut buf).await else {
                    break (String::new(), 0);
                };
                bytes.extend_from_slice(&buf[..n]);
                let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                let len = (head.lines())
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map_or(0, |n| n.trim().parse().expect("a length"));
                bytes.drain(..end + 4);
                break (head, len);
            };
            while bytes.len() < len {
                let Ok(n @ 1..) = socket.read(&mut buf).await else {
                    break;
                };
                bytes.extend_from_slice(&buf[..n]);
            }
            let mut words = head.split_whitespace();
            let (method, path) = (words.next().unwrap_or_default(), words.next());
            let _ = tx.send(Got {
                method: method.to_uppercase(),
                path: path.unwrap_or_default().to_owned(),
                body: serde_json::from_slice(&bytes).unwrap_or_default(),
                at: Instant::now(),
            });
            let answer = script.next().unwrap_or(OK);
            let _ = socket.write_all(answer.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (url, rx)
}

/// A URL nothing listens on.
fn dead() -> String {
    format!("http://127.0.0.1:{}/hook/{SECRET}", free_ports(1)[0])
}

/// Short timings: no digest unless a test asks.
fn timing() -> Timing {
    Timing {
        timeout: Duration::from_secs(2),
        retry_first: Duration::from_millis(50),
        retry_max: Duration::from_secs(5),
        heartbeat: Duration::from_millis(100),
        digest_first: Duration::from_secs(3_600),
        digest_every: Duration::from_secs(86_400),
        stuck: Duration::from_secs(1),
        stale: Duration::from_millis(500),
        wall_look: Duration::from_secs(60),
    }
}

fn alert(text: &str, kind: AlertKind) -> Alert {
    Alert {
        at: 1_765_000_000,
        kind,
        network: None,
        node: None,
        text: text.to_owned(),
        detail: None,
    }
}

/// Every event's level, target and fields, from this thread's tasks.
struct Capture(std::sync::mpsc::Sender<String>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

impl<S: tracing::Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let meta = event.metadata();
        let mut fields = Fields(format!("{} {}", meta.level(), meta.target()));
        event.record(&mut fields);
        let _ = self.0.send(fields.0);
    }
}

/// Panics at the first event of its target, once: a bug in the Notifier.
struct PanicOnce(&'static str, AtomicBool);

impl<S: tracing::Subscriber> Layer<S> for PanicOnce {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == self.0 && !self.1.swap(true, Ordering::SeqCst) {
            panic!("an injected panic");
        }
    }
}

/// A Notifier and what it reads and publishes; [`Run::end`] checks its log.
struct Run {
    alerts: mpsc::Sender<Alert>,
    settings: watch::Sender<Settings>,
    status: watch::Sender<Arc<StatusDoc>>,
    health: watch::Receiver<NotifierHealth>,
    /// Zeal's restart counter, which the Notifier adds to.
    restarts: Arc<AtomicU64>,
    task: JoinHandle<()>,
    lines: std::sync::mpsc::Receiver<String>,
    _log: tracing::subscriber::DefaultGuard,
}

/// Starts a Notifier on `outbox` with the `alerts` settings, logging to a capture on this
/// thread: `#[tokio::test]`'s runtime runs its tasks here.
fn start(outbox: &Path, alerts: AlertSettings, timing: Timing) -> Run {
    start_with(outbox, alerts, timing, None, SystemTime::now)
}

/// [`start`], with a panic at the first event of `panic_at`'s target, on `wall_clock`.
fn start_with(
    outbox: &Path,
    alerts: AlertSettings,
    timing: Timing,
    panic_at: Option<&'static str>,
    wall_clock: fn() -> SystemTime,
) -> Run {
    let (tx, lines) = std::sync::mpsc::channel();
    let panics = panic_at.map(|target| PanicOnce(target, AtomicBool::new(false)));
    let log = tracing_subscriber::registry()
        .with(Capture(tx))
        .with(panics);
    let _log = tracing::subscriber::set_default(log);
    let (alerts_tx, alerts_rx) = mpsc::channel(256);
    let (settings, settings_rx) = watch::channel(Settings {
        alerts,
        ..Settings::default()
    });
    let (status, status_rx) = watch::channel(Arc::new(doc(None)));
    let (health_tx, health) = watch::channel(NotifierHealth::default());
    let restarts = Arc::<AtomicU64>::default();
    let config = NotifierConfig {
        outbox: outbox.to_owned(),
        name: "bench".into(),
        timing,
        restarts: restarts.clone(),
        urls: notifier::UrlOverride::default(),
        wall_clock,
    };
    let sources = notifier::Sources {
        status: status_rx,
        latest: watch::channel(Arc::new(Latest::default())).1,
        settings: settings_rx,
    };
    let task = notifier::spawn(config, alerts_rx, sources, health_tx);
    Run {
        alerts: alerts_tx,
        settings,
        status,
        health,
        restarts,
        task,
        lines,
        _log,
    }
}

/// A status document with no node, as the Alerts task publishes before its first tick.
fn doc(webhook: Option<WebhookStatus>) -> StatusDoc {
    status::build(&Inputs {
        now: 1_765_000_000,
        version: "0.1.0",
        mode: Mode::Headless,
        name: "bench",
        started_at: 1_765_000_000,
        webhook,
        nodes: Vec::new(),
        herds: &[],
        volumes: &[],
        rules: &RuleState::default(),
        latest: &Latest::default(),
        alerts: &[],
        perf: &PerfPages::default(),
        p2p: None,
    })
}

fn webhook(url: String) -> AlertSettings {
    AlertSettings {
        webhook_url: Some(url),
        ..AlertSettings::default()
    }
}

impl Run {
    async fn send(&self, alert: Alert) {
        self.alerts.send(alert).await.expect("the Notifier runs");
    }

    /// The health once `done` holds.
    async fn health(&mut self, done: impl FnMut(&NotifierHealth) -> bool) -> NotifierHealth {
        within(self.health.wait_for(done))
            .await
            .expect("runs")
            .clone()
    }

    /// Ends the Notifier, then checks that no log line held a URL: returns the lines.
    async fn end(self) -> Vec<String> {
        drop(self.alerts);
        within(self.task).await.expect("the Notifier ends cleanly");
        let lines: Vec<String> = self.lines.try_iter().collect();
        for line in &lines {
            assert!(!line.contains(SECRET), "{line}");
            // Zeal's own lines name no host either.
            let zeal = line.contains(" launcher_core") || line.contains(" zeal");
            assert!(!zeal || !line.contains("127.0.0.1"), "{line}");
        }
        lines
    }
}

/// Long enough for an alert pending at a dead webhook to be stuck ([`timing`]'s 1 s, counted in
/// whole wall-clock seconds, as `queued_at` is), even after the wall clock steps back 2 s, as
/// WSL2's does about once a minute.
const STUCK: Duration = Duration::from_millis(4_500);

/// The next `n` requests the sink takes.
async fn next(got: &mut mpsc::UnboundedReceiver<Got>, n: usize) -> Vec<Got> {
    let mut out = Vec::new();
    while out.len() < n {
        out.push(within(got.recv()).await.expect("the sink runs"));
    }
    out
}

/// The outbox file's items' texts, and its dropped count.
fn outbox(path: &Path) -> (Vec<String>, u64) {
    let saved: Value = serde_json::from_slice(&std::fs::read(path).expect("saved")).expect("json");
    let items = saved["items"].as_array().expect("items").iter();
    let texts = items.map(|i| i["alert"]["text"].as_str().expect("a text").to_owned());
    (texts.collect(), saved["dropped"].as_u64().expect("a count"))
}

#[tokio::test]
async fn alerts_reach_the_sink_in_order_as_text_and_then_as_json() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![]).await;
    let mut run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing(),
    );
    run.send(alert("STALLED a", AlertKind::Stalled)).await;
    let detailed = Alert {
        detail: Some("exit 101".into()),
        ..alert("GAVE UP b", AlertKind::GaveUp)
    };
    run.send(detailed.clone()).await;
    run.send(alert("SYNCED c", AlertKind::Synced)).await;
    let texts: Vec<_> = next(&mut got, 3)
        .await
        .into_iter()
        .map(|g| g.body)
        .collect();
    assert_eq!(
        texts,
        [
            json!({"text": "[bench] STALLED a"}),
            json!({"text": "[bench] GAVE UP b\nexit 101"}),
            json!({"text": "[bench] SYNCED c"}),
        ]
    );
    run.settings
        .send_modify(|s| s.alerts.webhook_format = WebhookFormat::Json);
    run.send(detailed.clone()).await;
    let posted = next(&mut got, 1).await.remove(0);
    assert_eq!(
        (posted.method.as_str(), posted.path),
        ("POST", format!("/hook/{SECRET}"))
    );
    let expected = json!({"zeal": "bench", "alert": detailed});
    assert_eq!(posted.body, expected);
    let health = run
        .health(|h| h.webhook.as_ref().is_some_and(|w| w.pending == 0))
        .await;
    let queue = health.webhook.expect("a webhook");
    assert!(queue.last_ok_at.is_some() && !health.failing && queue.dropped == 0);
    // The Notifier gives the URL only as its hash.
    assert_eq!(
        queue.url_hash,
        status::url_hash(&format!("{url}/hook/{SECRET}"))
    );
    let doc = serde_json::to_string(&doc(Some(queue))).expect("serializes");
    assert!(!doc.contains(SECRET), "{doc}");
    run.end().await;
}

#[tokio::test]
async fn with_the_sink_down_the_outbox_survives_a_restart_and_drains_in_order() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("zeal").join("outbox.json");
    let mut run = start(&path, webhook(dead()), timing());
    for text in ["one", "two", "three"] {
        run.send(alert(text, AlertKind::Stalled)).await;
    }
    let health = run.health(|h| h.failing && h.webhook.as_ref().is_some_and(|w| w.pending == 3));
    let queue = health.await.webhook.expect("a webhook");
    assert!(queue.oldest_pending_at.is_some() && queue.last_ok_at.is_none());
    let lines = run.end().await;
    assert!(
        lines
            .iter()
            .any(|l| l.contains("WARN") && l.contains("webhook")),
        "{lines:?}"
    );
    assert_eq!(
        outbox(&path),
        (vec!["one".into(), "two".into(), "three".into()], 0)
    );

    let (url, mut got) = sink(vec![]).await;
    let mut run = start(&path, webhook(format!("{url}/hook/{SECRET}")), timing());
    let texts: Vec<_> = next(&mut got, 3)
        .await
        .into_iter()
        .map(|g| g.body)
        .collect();
    let expected = ["one", "two", "three"].map(|t| json!({"text": format!("[bench] {t}")}));
    assert_eq!(texts, expected);
    run.health(|h| h.webhook.as_ref().is_some_and(|w| w.pending == 0))
        .await;
    assert_eq!(outbox(&path), (vec![], 0));
    run.end().await;
}

/// The alerts that wait on the channel together are saved in one write, at most 200 at a time:
/// 201 at once, as the Alerts task's sends without a wait bring one evaluation's, take 2 writes
/// of `outbox.json`, not 201, each a whole file flushed to the disk.
#[tokio::test]
async fn the_201st_alert_drops_the_oldest_and_counts_it() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("outbox.json");
    let mut run = start(&path, webhook(dead()), timing());
    // Without an await, so all of them wait before the Notifier takes the first.
    for i in 1..=201 {
        let stalled = alert(&format!("STALLED {i}"), AlertKind::Stalled);
        run.alerts.try_send(stalled).expect("the channel holds 256");
    }
    let health = run.health(|h| h.webhook.as_ref().is_some_and(|w| w.dropped == 1));
    assert_eq!(health.await.webhook.expect("a webhook").pending, 200);
    let (texts, dropped) = outbox(&path);
    assert_eq!((texts.len(), dropped), (200, 1));
    assert_eq!(
        (texts[0].as_str(), texts[199].as_str()),
        ("STALLED 2", "STALLED 201")
    );
    let lines = run.end().await;
    let saves = (lines.iter())
        .filter(|l| l.contains("a state file is replaced") && l.contains("outbox.json"))
        .count();
    assert_eq!(saves, 2, "the outbox is saved per 200 alerts taken");
}

#[tokio::test]
async fn a_400_is_dropped_and_counted_and_a_429_waits_for_its_retry_after() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![BAD, LATER]).await;
    let mut run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing(),
    );
    run.send(alert("refused", AlertKind::Stalled)).await;
    run.send(alert("later", AlertKind::Stalled)).await;
    let got = next(&mut got, 3).await;
    let texts: Vec<_> = got.iter().map(|g| g.body["text"].clone()).collect();
    assert_eq!(texts, ["[bench] refused", "[bench] later", "[bench] later"]);
    // Retry-After's second, not the 50 ms backoff.
    let waited = got[2].at - got[1].at;
    assert!(waited >= Duration::from_millis(950), "{waited:?}");
    let health = run.health(|h| h.webhook.as_ref().is_some_and(|w| w.pending == 0));
    let health = health.await;
    assert!(!health.failing);
    assert_eq!(health.webhook.expect("a webhook").dropped, 1);
    let lines = run.end().await;
    assert!(lines.iter().any(|l| l.contains("400")), "{lines:?}");
}

/// An alert refused for good is no failing webhook: with nothing more to send, an hour of quiet
/// after it must not raise ZEAL ERROR `webhook`.
#[tokio::test]
async fn a_refused_alert_alone_leaves_the_webhook_healthy() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![BAD]).await;
    let mut run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing(),
    );
    run.send(alert("too big", AlertKind::Stalled)).await;
    next(&mut got, 1).await;
    let dropped = |h: &NotifierHealth| h.webhook.as_ref().is_some_and(|w| w.dropped == 1);
    let health = run.health(dropped).await;
    assert!(!health.failing);
    run.end().await;
}

/// A 4xx after a failed POST proves the webhook reachable: with nothing more to send, an hour
/// of quiet after it must not raise ZEAL ERROR `webhook`.
#[tokio::test]
async fn a_refusal_after_a_failure_leaves_the_webhook_healthy() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![DOWN, BAD]).await;
    let mut run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing(),
    );
    run.send(alert("too big", AlertKind::Stalled)).await;
    next(&mut got, 2).await;
    let dropped = |h: &NotifierHealth| h.webhook.as_ref().is_some_and(|w| w.dropped == 1);
    let health = run.health(dropped).await;
    assert!(!health.failing);
    run.end().await;
}

/// A webhook that is gone (404) or refuses three alerts in a row is failing, and the heartbeat
/// GETs stop, until an alert is taken again.
#[tokio::test]
async fn a_webhook_that_refuses_every_alert_is_failing_and_stops_the_heartbeat() {
    for script in [vec![GONE], vec![BAD, BAD, BAD]] {
        let dir = tempfile::tempdir().expect("a folder");
        let refusals = script.len();
        let (url, mut posts) = sink(script).await;
        let (beat, mut beats) = sink(vec![]).await;
        let settings = AlertSettings {
            heartbeat_url: Some(format!("{beat}/beat/{SECRET}")),
            ..webhook(format!("{url}/hook/{SECRET}"))
        };
        let mut run = start(&dir.path().join("outbox.json"), settings, timing());
        let _ticking = ticks(&run.status);
        next(&mut beats, 1).await;
        for n in 0..refusals {
            run.send(alert(&format!("refused {n}"), AlertKind::Stalled))
                .await;
            next(&mut posts, 1).await;
        }
        let health = run.health(|h| h.failing).await;
        assert_eq!(health.webhook.expect("a webhook").pending, 0);
        quiet(&mut beats, Duration::from_millis(300)).await;
        // An alert taken: healthy again, and the GETs go on.
        run.send(alert("taken", AlertKind::Stalled)).await;
        next(&mut posts, 1).await;
        run.health(|h| !h.failing).await;
        next(&mut beats, 2).await;
        run.end().await;
    }
}

#[tokio::test]
async fn the_heartbeat_stops_while_an_alert_is_stuck_or_the_tick_is_stale() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![]).await;
    let settings = AlertSettings {
        heartbeat_url: Some(format!("{url}/beat/{SECRET}")),
        ..webhook(dead())
    };
    let run = start(&dir.path().join("outbox.json"), settings, timing());
    let ticking = ticks(&run.status);
    let beat = next(&mut got, 2).await.remove(1);
    assert_eq!(
        (beat.method.as_str(), beat.path),
        ("GET", format!("/beat/{SECRET}"))
    );
    // No tick for 0.5 s: the GETs stop (1.5 s leaves room for a GET under way).
    ticking.store(false, Ordering::SeqCst);
    quiet(&mut got, Duration::from_millis(1_500)).await;
    // Ticks again, then an alert stays pending past 1 s: they stop again.
    ticking.store(true, Ordering::SeqCst);
    next(&mut got, 1).await;
    run.send(alert("stuck", AlertKind::Stalled)).await;
    tokio::time::sleep(STUCK).await;
    quiet(&mut got, Duration::ZERO).await;
    let lines = run.end().await;
    assert!(
        lines.iter().any(|l| l.contains("zeal::heartbeat")),
        "{lines:?}"
    );
}

/// Review wave R28: an alert queued while the clock was a year ahead, kept in `outbox.json`,
/// read as waiting 0 s once the clock was set right, so the heartbeat went on while the alert
/// was stuck. A time queued after now counts from now.
#[tokio::test]
async fn an_alert_queued_while_the_clock_was_ahead_still_stops_the_heartbeat() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("outbox.json");
    let ahead = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
        + 365 * 86_400;
    let item = json!({"queued_at": ahead, "alert": alert("ahead", AlertKind::Stalled)});
    let saved = json!({"items": [item], "dropped": 0});
    std::fs::write(&path, saved.to_string()).expect("written");
    let (url, mut got) = sink(vec![]).await;
    let settings = AlertSettings {
        heartbeat_url: Some(format!("{url}/beat/{SECRET}")),
        ..webhook(dead())
    };
    let run = start(&path, settings, timing());
    let _ticking = ticks(&run.status);
    quiet(&mut got, STUCK).await;
    run.end().await;
}

/// Changes the status document every 100 ms while the flag returned is set, as the Alerts task
/// ticks.
fn ticks(status: &watch::Sender<Arc<StatusDoc>>) -> Arc<AtomicBool> {
    let (ticking, status) = (Arc::new(AtomicBool::new(true)), status.clone());
    let on = ticking.clone();
    tokio::spawn(async move {
        while !status.is_closed() {
            if on.load(Ordering::SeqCst) {
                status.send_modify(|_| {});
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    ticking
}

/// After `settle`, no request for a second.
async fn quiet(got: &mut mpsc::UnboundedReceiver<Got>, settle: Duration) {
    tokio::time::sleep(settle).await;
    while got.try_recv().is_ok() {}
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(got.try_recv().is_err(), "a request came");
}

#[tokio::test]
async fn unreachable_is_sent_only_when_asked_for() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![]).await;
    let run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing(),
    );
    run.send(alert("UNREACHABLE mainnet", AlertKind::Unreachable))
        .await;
    run.send(alert("REACHABLE mainnet", AlertKind::Reachable))
        .await;
    run.send(alert("STALLED a", AlertKind::Stalled)).await;
    assert_eq!(next(&mut got, 1).await[0].body["text"], "[bench] STALLED a");
    run.settings.send_modify(|s| s.alerts.unreachable = true);
    run.send(alert("UNREACHABLE mainnet", AlertKind::Unreachable))
        .await;
    let posted = next(&mut got, 1).await.remove(0);
    assert_eq!(posted.body["text"], "[bench] UNREACHABLE mainnet");
    run.end().await;
}

#[tokio::test]
async fn a_digest_goes_out_after_its_first_delay_unless_turned_off() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![]).await;
    let timing = Timing {
        digest_first: Duration::from_millis(300),
        digest_every: Duration::from_millis(300),
        ..timing()
    };
    let run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing,
    );
    let digest = next(&mut got, 1).await.remove(0).body["text"].clone();
    let digest = digest.as_str().expect("a text").to_owned();
    assert!(digest.starts_with("[bench] DIGEST: 0 nodes"), "{digest}");
    run.settings.send_modify(|s| s.alerts.digest = false);
    quiet(&mut got, Duration::from_secs(1)).await;
    run.end().await;
}

/// A 503 that asks to be tried again at once.
const NOW: &str = "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// How far the sleep test's computer has slept: its wall clock is that far ahead of this one's.
static SLEPT: AtomicU64 = AtomicU64::new(0);

/// The wall clock of the sleep test's computer.
fn slept_wall() -> SystemTime {
    SystemTime::now() + Duration::from_secs(SLEPT.load(Ordering::SeqCst))
}

/// The digest's delay and a retry's wait were timed on the monotonic clock, which stops while a
/// Linux or macOS computer sleeps: a laptop awake a few hours a day sent its daily digest every
/// few days, and an alert whose POST failed just before a night's sleep waited up to the rest
/// of its 10 min after the wake. Both now come due by the wall clock too, read at least each
/// `wall_look`: here an hour's retry and an hour's digest go once a 2 h sleep has passed.
#[tokio::test]
async fn a_digest_and_a_retry_due_while_the_computer_slept_go_once_it_wakes() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![NOW]).await;
    let hour = Duration::from_secs(3_600);
    let timing = Timing {
        retry_first: hour,
        retry_max: hour,
        digest_first: hour,
        wall_look: Duration::from_millis(100),
        ..timing()
    };
    let path = dir.path().join("outbox.json");
    let hook = webhook(format!("{url}/hook/{SECRET}"));
    let run = start_with(&path, hook, timing, None, slept_wall);
    run.send(alert("before the sleep", AlertKind::Stalled))
        .await;
    let refused = next(&mut got, 1).await.remove(0);
    assert_eq!(refused.body["text"], "[bench] before the sleep");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(got.try_recv().is_err(), "the retry waits its hour");

    SLEPT.fetch_add(2 * 3_600, Ordering::SeqCst);
    let woke = next(&mut got, 2).await;
    assert_eq!(woke[0].body["text"], "[bench] before the sleep");
    let digest = woke[1].body["text"].as_str().expect("a text");
    assert!(digest.starts_with("[bench] DIGEST: 0 nodes"), "{digest}");
    run.end().await;
}

#[tokio::test]
async fn a_retry_after_shorter_than_the_backoff_waits_the_backoff() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![NOW, NOW]).await;
    let timing = Timing {
        retry_first: Duration::from_millis(500),
        ..timing()
    };
    let run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing,
    );
    run.send(alert("later", AlertKind::Stalled)).await;
    let got = next(&mut got, 3).await;
    // The backoff's 0.5 s, then 1 s: `Retry-After: 0` shortens neither.
    let waits = [got[1].at - got[0].at, got[2].at - got[1].at];
    assert!(waits[0] >= Duration::from_millis(500), "{waits:?}");
    assert!(waits[1] >= Duration::from_millis(1_000), "{waits:?}");
    run.end().await;
}

#[tokio::test]
async fn an_alert_kept_without_a_webhook_does_not_stop_the_heartbeat() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![]).await;
    let settings = AlertSettings {
        heartbeat_url: Some(format!("{url}/beat/{SECRET}")),
        ..webhook(dead())
    };
    let run = start(&dir.path().join("outbox.json"), settings, timing());
    let _ticking = ticks(&run.status);
    run.send(alert("stuck", AlertKind::Stalled)).await;
    // Pending past 1 s at a webhook that is down: the GETs stop.
    tokio::time::sleep(STUCK).await;
    quiet(&mut got, Duration::ZERO).await;
    // Without a webhook the alert is kept but waits for nothing: they go on.
    run.settings.send_modify(|s| s.alerts.webhook_url = None);
    let beats = next(&mut got, 2).await;
    assert!(beats.iter().all(|b| b.method == "GET"), "{beats:?}");
    run.end().await;
}

/// An answer that asks to wait 5 s.
const WAIT: &str = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

#[tokio::test]
async fn a_settings_change_keeps_the_retry_after_unless_the_url_changes() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![WAIT]).await;
    let run = start(
        &dir.path().join("outbox.json"),
        webhook(format!("{url}/hook/{SECRET}")),
        timing(),
    );
    run.send(alert("later", AlertKind::Stalled)).await;
    next(&mut got, 1).await;
    run.settings.send_modify(|s| {
        s.close_to_tray = !s.close_to_tray;
        s.alerts.digest = false;
    });
    quiet(&mut got, Duration::ZERO).await;
    // A new URL is tried at once.
    let (other, mut moved) = sink(vec![]).await;
    let changed = Instant::now();
    run.settings.send_modify(|s| {
        s.alerts.webhook_url = Some(format!("{other}/hook/{SECRET}"));
    });
    let posted = next(&mut moved, 1).await.remove(0);
    assert_eq!(posted.body["text"], "[bench] later");
    assert!(posted.at - changed < Duration::from_secs(1));
    run.end().await;
}

#[tokio::test]
async fn the_notifier_ends_once_the_settings_are_gone() {
    let dir = tempfile::tempdir().expect("a folder");
    let run = start(&dir.path().join("outbox.json"), webhook(dead()), timing());
    // The Alerts task keeps its sender while the Notifier holds its status document: the
    // settings, which end with Zeal, end the Notifier.
    let Run {
        alerts,
        settings,
        task,
        ..
    } = run;
    drop(settings);
    within(task).await.expect("the Notifier ends cleanly");
    drop(alerts);
}

#[tokio::test]
async fn after_a_panic_the_notifier_starts_again_from_its_outbox_and_counts_it() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("outbox.json");
    // The first heartbeat, at 100 ms, panics.
    let heartbeat = Some("zeal::heartbeat");
    let mut run = start_with(&path, webhook(dead()), timing(), heartbeat, SystemTime::now);
    run.send(alert("kept", AlertKind::Stalled)).await;
    run.health(|h| h.webhook.as_ref().is_some_and(|w| w.pending == 1))
        .await;
    let restarts = run.restarts.clone();
    within(async {
        while restarts.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let (url, mut got) = sink(vec![]).await;
    run.settings.send_modify(|s| {
        s.alerts.webhook_url = Some(format!("{url}/hook/{SECRET}"));
    });
    run.send(alert("after", AlertKind::Stalled)).await;
    let texts: Vec<_> = next(&mut got, 2)
        .await
        .into_iter()
        .map(|g| g.body["text"].clone())
        .collect();
    assert_eq!(texts, ["[bench] kept", "[bench] after"]);
    assert_eq!(run.restarts.load(Ordering::SeqCst), 1);
    let lines = run.end().await;
    let panicked = |l: &String| l.starts_with("ERROR") && l.contains("panicked");
    assert!(lines.iter().any(panicked), "{lines:?}");
}

/// The digest's "restarts in 24 h" counted from a baseline the Notifier kept in its own memory:
/// after a panic, the next digest counted every restart since Zeal started again.
#[tokio::test]
async fn a_digest_after_a_panic_counts_only_the_restarts_since_the_one_before() {
    let dir = tempfile::tempdir().expect("a folder");
    let (url, mut got) = sink(vec![]).await;
    // The first digest at 200 ms, then the first heartbeat, at 500 ms, panics; the Notifier
    // started again sends its own first digest 200 ms later.
    let timing = Timing {
        heartbeat: Duration::from_millis(500),
        digest_first: Duration::from_millis(200),
        ..timing()
    };
    let heartbeat = Some("zeal::heartbeat");
    let path = dir.path().join("outbox.json");
    let alerts = webhook(format!("{url}/hook/{SECRET}"));
    let run = start_with(&path, alerts, timing, heartbeat, SystemTime::now);
    let mut doc = doc(None);
    doc.nodes.push(
        serde_json::from_value(
            json!({"id": "zebrad-a", "name": "zebrad-a", "kind": "zebrad",
            "program": {"from": "release", "tag": "v1"}, "network": "mainnet",
            "state": "running", "pruned": false, "restarts": 3, "stalled": false,
            "logs": {"warn": 0, "error": 0}}),
        )
        .expect("a node"),
    );
    run.status.send_replace(Arc::new(doc));
    let texts: Vec<String> = next(&mut got, 2)
        .await
        .into_iter()
        .map(|g| g.body["text"].as_str().expect("a text").to_owned())
        .collect();
    assert!(texts[0].contains("3 restarts in 24 h"), "{texts:?}");
    assert!(texts[1].contains("0 restarts in 24 h"), "{texts:?}");
    assert_eq!(
        run.restarts.load(Ordering::SeqCst),
        1,
        "it panicked between"
    );
    run.end().await;
}
