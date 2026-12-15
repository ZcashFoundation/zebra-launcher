//! Polls zebrad's `/metrics` page while it runs and publishes
//! [`MetricsSnapshot`]s.
//!
//! The poller follows the supervisor's `watch<Status>` like the RPC monitor
//! ([`crate::monitor`]): while the phase is [`Phase::Running`] and a metrics
//! address is known, it reads the page every interval and publishes the parsed
//! snapshot, its families named as zebrad names them ([`Impl::metric_renames`])
//! and reduced to those in [`KEPT_FAMILIES`], with the address book's gauges, the failed
//! TCP handshakes and the successful ones' time read before that into
//! [`MetricsSnapshot::peers`], [`MetricsSnapshot::turned_away`] and
//! [`MetricsSnapshot::handshake`]; otherwise it
//! publishes `None`. [`FAILURE_LIMIT`] consecutive
//! failed reads also publish `None`, with one warning in the launcher log,
//! until a read succeeds again. Each read is added to the node's request
//! counter, which the node's RPC clients add to as well. The task stops when
//! the status sender or every snapshot receiver is dropped.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use launcher_types::{
    MetricFamily, MetricSample, MetricsSnapshot, Phase, Status,
    metrics::{KEPT_FAMILIES, names},
    peers::PeerGauges,
};
use tokio::sync::watch;

use super::{ParseError, parse};
use crate::{impls::Impl, log_span::LogSpan};

/// How long one read may take. zebrad answers from memory, on loopback.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Consecutive failed reads after which the snapshot is withdrawn.
pub const FAILURE_LIMIT: u32 = 3;
/// Cap on `/metrics` response payload size so a rogue loopback listener cannot exhaust memory.
const MAX_METRICS_BYTES: usize = 4 * 1024 * 1024;

/// A read of the metrics page failed.
#[derive(Debug, thiserror::Error)]
pub enum MetricsError {
    /// The HTTP request failed: connection refused, timeout, and so on.
    #[error("metrics request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// zebrad answered with an HTTP error status.
    #[error("metrics request failed with HTTP status {0}")]
    Status(u16),
    /// The page is not in the Prometheus text format.
    #[error(transparent)]
    Parse(#[from] ParseError),
}

/// Starts the polling task, which reads the page of a node of `imp` every `interval` while it
/// runs, logging in `span` and adding each read to `requests`. A node's runtime gives the
/// node's spec, so the lines of a renamed node name its new id, and the node's request
/// counter, which its RPC clients add to as well. Must be called inside a Tokio runtime.
pub fn spawn(
    status: watch::Receiver<Status>,
    interval: Duration,
    span: LogSpan,
    requests: Arc<AtomicU64>,
    imp: &'static Impl,
) -> watch::Receiver<Option<MetricsSnapshot>> {
    let (tx, rx) = watch::channel(None);
    let task = run(status, interval, tx, requests, imp.metric_renames);
    tokio::spawn(span.here().instrument(task));
    rx
}

/// A client for zebrad's loopback endpoint: short timeout, no proxy. Its pool
/// keeps the connection alive between reads where the node allows it.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        // zebrad is always on loopback; never route through a system proxy or follow redirects.
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect(crate::rpc::BUILDS)
}

/// Reads and parses `http://<addr>/metrics` once, reads the address book's gauges
/// into `peers` (about 30 B as JSON) and the handshakes into `turned_away` and `handshake`,
/// renames its families with `renames` ([`Impl::metric_renames`]) and keeps only those in
/// [`KEPT_FAMILIES`], the failed handshakes as their total: about 1 KB of the page's 17 KB
/// as JSON, which every tick to the UI carries.
pub async fn fetch(
    client: &reqwest::Client,
    addr: SocketAddr,
    renames: &[(&str, &str)],
) -> Result<MetricsSnapshot, MetricsError> {
    let mut response = client.get(format!("http://{addr}/metrics")).send().await?;
    let status = response.status();
    if !status.is_success() {
        return Err(MetricsError::Status(status.as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_METRICS_BYTES {
            return Err(MetricsError::Parse(ParseError {
                line: 1,
                reason: "metrics page exceeds 4 MiB".into(),
            }));
        }
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(body).map_err(|_| {
        MetricsError::Parse(ParseError {
            line: 1,
            reason: "metrics page is not valid UTF-8".into(),
        })
    })?;
    let mut snapshot = parse(&text, SystemTime::now())?;
    snapshot.peers = peer_gauges(&snapshot);
    snapshot.turned_away = turned_away(&snapshot);
    snapshot.handshake = handshake(&snapshot);
    let mut kept: Vec<MetricFamily> = Vec::new();
    for mut family in snapshot.families {
        if let Some(name) = renamed(&family.name, renames) {
            family.name = name;
            for sample in &mut family.samples {
                if let Some(name) = renamed(&sample.name, renames) {
                    sample.name = name;
                }
            }
        }
        if !KEPT_FAMILIES.contains(&family.name.as_str()) {
            continue;
        }
        // Its reasons are in `turned_away`, and the dashboard reads its total.
        if family.name == names::HANDSHAKE_FAILURES {
            family.samples = sum(&family.name, family.total().unwrap_or(0.0));
        }
        match kept.iter_mut().find(|other| other.name == family.name) {
            // One sample with the sum, which the dashboard reads as the family's value.
            Some(other) => {
                let total = other.total().unwrap_or(0.0) + family.total().unwrap_or(0.0);
                other.samples = sum(&other.name, total);
            }
            None => kept.push(family),
        }
    }
    snapshot.families = kept;
    Ok(snapshot)
}

/// A family's samples as one, without labels, of `value`.
fn sum(name: &str, value: f64) -> Vec<MetricSample> {
    let name = name.to_owned();
    vec![MetricSample {
        name,
        labels: Vec::new(),
        value,
    }]
}

/// The handshake histogram: with `_bucket` samples from zebrad 7.2, a summary from Zakura, each
/// with its `_sum` and `_count`.
const HANDSHAKE_SECONDS: &str = "zcash_net_peer_handshake_duration_seconds";

/// Whether `sample` has the label `key` with `value`.
fn labelled(sample: &MetricSample, key: &str, value: &str) -> bool {
    sample.labels.iter().any(|(k, v)| k == key && v == value)
}

/// A page's failed TCP handshakes by `reason`: `obsolete_version`, `timeout` and every other
/// reason, matched exactly, each summed and saturating at `u32`. Zeros without the family;
/// `None` when a sample is not a count.
fn turned_away(page: &MetricsSnapshot) -> Option<[u32; 3]> {
    let mut sums = [0_u32; 3];
    let family = page.family(names::HANDSHAKE_FAILURES);
    for sample in family.map_or(&[][..], |family| &family.samples) {
        let slot = if labelled(sample, "reason", "obsolete_version") {
            0
        } else if labelled(sample, "reason", "timeout") {
            1
        } else {
            2
        };
        // A NaN fails the test. The cast drops a fraction and saturates at u32::MAX.
        let count = (sample.value >= 0.0).then_some(sample.value as u32)?;
        sums[slot] = sums[slot].saturating_add(count);
    }
    Some(sums)
}

/// The seconds and the count of a page's successful TCP handshakes: the `_sum` and `_count` of
/// the `result="success"` series. Zeros without them; `None` with only one, or when the sum is
/// not finite and ≥ 0 or the count is not a count.
fn handshake(page: &MetricsSnapshot) -> Option<(f64, u64)> {
    let family = page.family(HANDSHAKE_SECONDS);
    let samples = family.map_or(&[][..], |family| &family.samples);
    let total = |suffix: &str| {
        let name = format!("{HANDSHAKE_SECONDS}{suffix}");
        let ours = samples.iter().filter(|s| s.name == name);
        let success = ours.filter(|s| labelled(s, "result", "success"));
        success.map(|s| s.value).reduce(|a, b| a + b)
    };
    match (total("_sum"), total("_count")) {
        (None, None) => Some((0.0, 0)),
        // A NaN fails the tests. The cast drops a fraction and saturates at u64::MAX.
        (Some(secs), Some(count)) if secs.is_finite() && secs >= 0.0 && count >= 0.0 => {
            Some((secs, count as u64))
        }
        _ => None,
    }
}

/// The address book's gauges in [`PeerGauges::book`]'s order, as zebrad (labelled with the
/// network) and Zakura (unlabelled) name them. `candidate_set_responded` is not read: it is
/// `recently_live` plus `disconnected`.
const BOOK_GAUGES: [&str; 5] = [
    "candidate_set_recently_live",
    "candidate_set_disconnected",
    "candidate_set_pending",
    "candidate_set_gossiped",
    "candidate_set_failed",
];

/// The address book's gauges on a page, and Zakura's P2P v2 connections: `None` unless all
/// five book gauges are counts up to 65,535, and no v2 count unless it is one too.
fn peer_gauges(page: &MetricsSnapshot) -> Option<PeerGauges> {
    let count = |name: &str| {
        let value = page.gauge(name)?;
        // A NaN is in no range. The cast is kept only in 0..=65,535, where it drops a fraction.
        (0.0..=f64::from(u16::MAX))
            .contains(&value)
            .then_some(value as u16)
    };
    let mut book = [0; 5];
    for (slot, name) in book.iter_mut().zip(BOOK_GAUGES) {
        *slot = count(name)?;
    }
    let v2 = count("zakura_p2p_conn_active").map(u32::from);
    Some(PeerGauges { book, v2 })
}

/// `name` renamed by the first of `renames` that applies: a `from` ending in `_` to every
/// name it starts, any other to the one name it is.
fn renamed(name: &str, renames: &[(&str, &str)]) -> Option<String> {
    renames.iter().find_map(|&(from, to)| {
        if from.ends_with('_') {
            name.strip_prefix(from).map(|rest| format!("{to}{rest}"))
        } else {
            (name == from).then(|| to.to_owned())
        }
    })
}

/// The polling task.
async fn run(
    mut status: watch::Receiver<Status>,
    interval: Duration,
    tx: watch::Sender<Option<MetricsSnapshot>>,
    requests: Arc<AtomicU64>,
    renames: &'static [(&'static str, &'static str)],
) {
    let client = client();
    let mut failures = 0u32;
    loop {
        let metrics_addr = {
            let status = status.borrow_and_update();
            match status.phase {
                Phase::Running => status.metrics_addr,
                _ => None,
            }
        };
        let Some(addr) = metrics_addr else {
            failures = 0;
            tx.send_if_modified(|snapshot| snapshot.take().is_some());
            tokio::select! {
                changed = status.changed() => if changed.is_err() { return },
                () = tx.closed() => return,
            }
            continue;
        };

        requests.fetch_add(1, Ordering::Relaxed);
        let result = fetch(&client, addr, renames).await;
        // A status change during the read makes the result stale: re-evaluate.
        if !status.has_changed().unwrap_or(true) {
            match result {
                Ok(snapshot) => {
                    failures = 0;
                    tx.send_replace(Some(snapshot));
                }
                Err(err) => {
                    failures = failures.saturating_add(1);
                    if failures == FAILURE_LIMIT {
                        tracing::warn!(
                            %err,
                            %addr,
                            "reading zebrad's metrics failed {FAILURE_LIMIT} times in a row; the metrics are withdrawn until a read succeeds"
                        );
                        tx.send_if_modified(|snapshot| snapshot.take().is_some());
                    } else {
                        tracing::debug!(%err, failures, "reading zebrad's metrics failed");
                    }
                }
            }
        }

        tokio::select! {
            () = tokio::time::sleep(interval) => {}
            changed = status.changed() => if changed.is_err() { return },
            () = tx.closed() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};

    use super::*;

    const ZEBRAD_PAGE: &str = include_str!("../../tests/fixtures/zebrad-7.0.0-metrics.txt");
    const ZAKURA_PAGE: &str = include_str!("../../tests/fixtures/zakura-metrics.txt");
    /// zebrad 7.2.0's handshake families, captured on Mainnet.
    const ZEBRAD_HANDSHAKES: &str =
        include_str!("../../tests/fixtures/zebrad-7.2.0-handshakes.txt");

    /// A loopback address nothing listens on.
    fn closed_port() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        listener.local_addr().expect("addr")
    }

    /// Answers one request per body on loopback, in order: a 404 for an empty one.
    async fn serve(bodies: Vec<String>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for body in bodies {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let status = if body.is_empty() {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.expect("write");
                stream.shutdown().await.expect("shutdown");
            }
        });
        addr
    }

    #[tokio::test]
    async fn nothing_is_polled_until_running_with_an_address() {
        let (status_tx, status_rx) = watch::channel(Status::default());
        let ten_ms = Duration::from_millis(10);
        let mut metrics = spawn(
            status_rx,
            ten_ms,
            LogSpan::Current,
            Arc::default(),
            &crate::impls::ZEBRAD,
        );
        assert_eq!(*metrics.borrow(), None);

        // Starting with the address known, then Running without it: still nothing.
        status_tx.send_modify(|s| {
            s.phase = Phase::Starting;
            s.metrics_addr = Some(closed_port());
        });
        status_tx.send_modify(|s| {
            s.phase = Phase::Running;
            s.metrics_addr = None;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!metrics.has_changed().expect("the poller is alive"));
        assert_eq!(*metrics.borrow(), None);

        // Dropping the status sender ends the task.
        drop(status_tx);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), metrics.changed())
                .await
                .expect("in time")
                .is_err(),
            "the poller ended"
        );
    }

    #[tokio::test]
    async fn failed_reads_leave_the_snapshot_empty_and_the_task_alive() {
        let (status_tx, status_rx) = watch::channel(Status {
            phase: Phase::Running,
            metrics_addr: Some(closed_port()),
            ..Status::default()
        });
        let ten_ms = Duration::from_millis(10);
        let metrics = spawn(
            status_rx,
            ten_ms,
            LogSpan::Current,
            Arc::default(),
            &crate::impls::ZEBRAD,
        );
        // Well past FAILURE_LIMIT reads.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!metrics.has_changed().expect("the poller is alive"));
        assert_eq!(*metrics.borrow(), None);
        drop(status_tx);
    }

    #[tokio::test]
    async fn fetch_rejects_a_non_metrics_answer() {
        let addr = serve(vec![String::new(), "<html>not metrics</html>".into()]).await;
        let client = client();
        let err = fetch(&client, addr, &[]).await.expect_err("404");
        assert!(matches!(err, MetricsError::Status(404)), "{err}");
        let err = fetch(&client, addr, &[]).await.expect_err("html");
        assert!(matches!(err, MetricsError::Parse(_)), "{err}");
        assert!(err.to_string().starts_with("metrics line 1: "), "{err}");
    }

    /// zebrad labels the address book's gauges with the network, Zakura does not, and only
    /// Zakura counts P2P v2 connections. They are read before the page is reduced, so none of
    /// their families rides the snapshot.
    #[tokio::test]
    async fn fetch_reads_the_address_book_gauges_and_keeps_none_of_their_families() {
        let addr = serve(vec![ZEBRAD_PAGE.into(), ZAKURA_PAGE.into()]).await;
        let client = client();
        let zebrad = fetch(&client, addr, crate::impls::ZEBRAD.metric_renames)
            .await
            .expect("zebrad's page");
        // The fixture's five gauges, read from Regtest, are all 0.
        let book = [0; 5];
        assert_eq!(zebrad.peers, Some(PeerGauges { book, v2: None }));
        let zakura = fetch(&client, addr, crate::impls::ZAKURA.metric_renames)
            .await
            .expect("Zakura's page");
        let book = [7, 3, 1, 120, 15];
        assert_eq!(zakura.peers, Some(PeerGauges { book, v2: Some(4) }));
        for snapshot in [&zebrad, &zakura] {
            assert!(!snapshot.families.is_empty());
            for family in &snapshot.families {
                let name = &family.name;
                assert!(!name.starts_with("candidate_set_"), "{name}");
                assert_ne!(name, "zakura_p2p_conn_active");
            }
        }
    }

    /// The failed handshakes by reason and the successful ones' time and count, from zebrad's
    /// histogram with buckets and Zakura's summary, are read before the page is reduced: the
    /// kept snapshot has neither family's buckets, quantiles or reasons, only the failures'
    /// total, which the dashboard reads. A page without a book gauge still gives them.
    #[tokio::test]
    async fn fetch_reads_the_handshakes_and_keeps_none_of_their_buckets() {
        let zebrad_page = format!("{ZEBRAD_PAGE}{ZEBRAD_HANDSHAKES}");
        let bookless = ZAKURA_PAGE.replace("candidate_set_pending 1", "");
        let addr = serve(vec![zebrad_page, ZAKURA_PAGE.into(), bookless]).await;
        let client = client();
        let zebrad = fetch(&client, addr, crate::impls::ZEBRAD.metric_renames)
            .await
            .expect("zebrad's page");
        // connection_closed 5 and serialization 95 are neither obsolete nor timed out.
        assert_eq!(zebrad.turned_away, Some([0, 0, 100]));
        assert_eq!(zebrad.handshake, Some((6.065_239_48, 9)));
        let zakura = fetch(&client, addr, crate::impls::ZAKURA.metric_renames)
            .await
            .expect("Zakura's page");
        assert_eq!(zakura.turned_away, Some([10, 20, 70]));
        assert_eq!(zakura.handshake, Some((9.0, 9)));
        for (snapshot, total) in [(&zebrad, 100.0), (&zakura, 100.0)] {
            for family in &snapshot.families {
                assert_ne!(family.name, HANDSHAKE_SECONDS);
                let labels = family.samples.iter().flat_map(|s| &s.labels);
                for (key, _) in labels {
                    assert!(!["le", "quantile", "reason", "result"].contains(&key.as_str()));
                }
            }
            let failures = snapshot.family(names::HANDSHAKE_FAILURES).expect("kept");
            assert_eq!(failures.samples.len(), 1);
            assert_eq!(snapshot.total(names::HANDSHAKE_FAILURES), Some(total));
        }
        let bookless = fetch(&client, addr, crate::impls::ZAKURA.metric_renames)
            .await
            .expect("Zakura's page without a book gauge");
        assert_eq!(bookless.peers, None);
        assert_eq!(
            (bookless.turned_away, bookless.handshake),
            (zakura.turned_away, zakura.handshake)
        );
    }

    /// A reason is matched exactly, any other goes to other, and sums saturate; a sample that is
    /// not a count gives none.
    #[test]
    fn an_unknown_reason_is_other_and_a_bad_count_gives_none() {
        let read = |page: &str| turned_away(&parse(page, SystemTime::UNIX_EPOCH).expect("parses"));
        let page = |reason: &str, value: &str| {
            ZAKURA_PAGE.replace(
                "{reason=\"io_error\"} 30",
                &format!("{{reason=\"{reason}\"}} {value}"),
            )
        };
        assert_eq!(read(&page("Timeout", "30")), Some([10, 20, 70]));
        assert_eq!(read(&page("timeout ", "30")), Some([10, 20, 70]));
        assert_eq!(read(&page("timeout", "30")), Some([10, 50, 40]));
        assert_eq!(read(&page("brand_new", "1e12")), Some([10, 20, u32::MAX]));
        for bad in ["NaN", "-1"] {
            assert_eq!(read(&page("io_error", bad)), None, "{bad}");
        }
        assert_eq!(read(ZEBRAD_PAGE), Some([0; 3]), "no family, no failure");
    }

    /// Only the `result="success"` series is read, and a sum that is not finite and ≥ 0, or a
    /// count without its sum, gives none.
    #[test]
    fn only_successful_handshakes_are_read_and_a_bad_sum_gives_none() {
        let read = |page: &str| handshake(&parse(page, SystemTime::UNIX_EPOCH).expect("parses"));
        let sum = "_sum{result=\"success\"} 9";
        let with =
            |value: &str| ZAKURA_PAGE.replace(sum, &format!("_sum{{result=\"success\"}} {value}"));
        assert_eq!(read(&with("0")), Some((0.0, 9)));
        for bad in ["NaN", "-0.5", "+Inf"] {
            assert_eq!(read(&with(bad)), None, "{bad}");
        }
        let only_failures = ZAKURA_PAGE.replace("result=\"success\"", "result=\"failed\"");
        assert_eq!(read(&only_failures), Some((0.0, 0)));
        let no_sum = ZAKURA_PAGE.replace(&format!("{HANDSHAKE_SECONDS}{sum}"), "");
        assert_eq!(read(&no_sum), None);
        assert_eq!(read(ZEBRAD_PAGE), Some((0.0, 0)), "no family, no handshake");
    }

    /// A gauge that is not a count up to 65,535, or missing, gives no book; a bad v2 count
    /// gives no v2.
    #[test]
    fn a_gauge_that_is_no_count_gives_none() {
        let gauges =
            |page: &str| peer_gauges(&parse(page, SystemTime::UNIX_EPOCH).expect("parses"));
        for bad in ["NaN", "-1", "70000"] {
            let page = ZAKURA_PAGE.replace(
                "candidate_set_failed 15",
                &format!("candidate_set_failed {bad}"),
            );
            assert_eq!(gauges(&page), None, "{bad}");
            let page = ZAKURA_PAGE.replace(
                "zakura_p2p_conn_active 4",
                &format!("zakura_p2p_conn_active {bad}"),
            );
            assert_eq!(gauges(&page).map(|g| g.v2), Some(None), "{bad}");
        }
        let page = ZAKURA_PAGE.replace("candidate_set_pending 1", "");
        assert_eq!(gauges(&page), None, "a missing family");
    }
}
