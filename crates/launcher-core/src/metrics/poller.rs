//! Polls zebrad's `/metrics` page while it runs and publishes
//! [`MetricsSnapshot`]s.
//!
//! The poller follows the supervisor's `watch<Status>` like the RPC monitor
//! ([`crate::monitor`]): while the phase is [`Phase::Running`] and a metrics
//! address is known, it reads the page every interval and publishes the parsed
//! snapshot, its families named as zebrad names them ([`Impl::metric_renames`])
//! and reduced to those in [`KEPT_FAMILIES`]; otherwise it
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
    MetricFamily, MetricSample, MetricsSnapshot, Phase, Status, metrics::KEPT_FAMILIES,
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

/// Reads and parses `http://<addr>/metrics` once, renames its families with
/// `renames` ([`Impl::metric_renames`]) and keeps only those in
/// [`KEPT_FAMILIES`]: about 1 KB of the page's 17 KB as JSON, which every tick
/// to the UI carries.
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
        match kept.iter_mut().find(|other| other.name == family.name) {
            // One sample with the sum, which the dashboard reads as the family's value.
            Some(other) => {
                let sum = other.total().unwrap_or(0.0) + family.total().unwrap_or(0.0);
                let name = other.name.clone();
                other.samples = vec![MetricSample {
                    name,
                    labels: Vec::new(),
                    value: sum,
                }];
            }
            None => kept.push(family),
        }
    }
    snapshot.families = kept;
    Ok(snapshot)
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

    /// A loopback address nothing listens on.
    fn closed_port() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        listener.local_addr().expect("addr")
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
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for body in ["", "<html>not metrics</html>"] {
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
        let client = client();
        let err = fetch(&client, addr, &[]).await.expect_err("404");
        assert!(matches!(err, MetricsError::Status(404)), "{err}");
        let err = fetch(&client, addr, &[]).await.expect_err("html");
        assert!(matches!(err, MetricsError::Parse(_)), "{err}");
        assert!(err.to_string().starts_with("metrics line 1: "), "{err}");
    }
}
