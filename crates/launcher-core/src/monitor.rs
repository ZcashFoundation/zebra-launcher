//! Polls zebrad's RPC interface while it runs and publishes [`NodeStats`] and
//! [`NodeDetails`], and the run's [`RpcClient`] for the node's other callers.
//!
//! The monitor follows the supervisor's `watch<Status>`: while the phase is
//! [`Phase::Running`] and an RPC address is known, it makes one client for
//! the run, publishes it, and polls every interval; otherwise it publishes
//! `None` on every output and waits for the next status change. It stops when
//! the status sender is dropped, or when every receiver of every output is.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    EosInfo, NodeDetails, NodeStats, PeerInfo, Phase, Status, ValuePool, herd::BlockRef,
};
use tokio::sync::watch;

use crate::{
    log_span::LogSpan,
    rpc::{RpcClient, RpcError, active_upgrade, zat_to_zec},
};

/// The default polling interval.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);
/// The JSON-RPC error code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;

/// The default interval between `getdeprecationinfo` calls.
pub const DEFAULT_EOS_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How the monitor polls.
#[derive(Clone, Debug)]
pub struct MonitorConfig {
    /// zebrad's RPC cookie file.
    pub cookie_file: PathBuf,
    /// Time between polls.
    pub interval: Duration,
    /// Time between end-of-support checks, which only run on Mainnet.
    pub eos_interval: Duration,
    /// The node's request counter, kept across its runs: every request of
    /// the clients the monitor makes adds to it.
    pub requests: Arc<AtomicU64>,
}

impl MonitorConfig {
    /// Polls every `interval` and checks end of support hourly, counting the
    /// requests on a counter of its own.
    pub fn new(cookie_file: PathBuf, interval: Duration) -> Self {
        Self {
            cookie_file,
            interval,
            eos_interval: DEFAULT_EOS_INTERVAL,
            requests: Arc::default(),
        }
    }
}

/// The monitor's outputs, all `None` while zebrad is not running.
#[derive(Clone, Debug)]
pub struct MonitorOutput {
    /// The statistics for the status strip and the dashboard, sent to the UI
    /// in its ticks. Refreshed by every poll.
    pub stats: watch::Receiver<Option<NodeStats>>,
    /// The details behind them, from the same RPC calls, sent to the UI in its
    /// ticks. Refreshed by every poll.
    pub details: watch::Receiver<Option<NodeDetails>>,
    /// The client of the current run, for the node's other callers: its
    /// clones share its cookie, its connections and its request counter.
    pub rpc: watch::Receiver<Option<RpcClient>>,
}

/// The sending halves of a [`MonitorOutput`].
struct Outputs {
    stats: watch::Sender<Option<NodeStats>>,
    details: watch::Sender<Option<NodeDetails>>,
    rpc: watch::Sender<Option<RpcClient>>,
}

impl Outputs {
    /// Publishes `None` on every output, where that is a change.
    fn clear(&self) {
        self.stats.send_if_modified(|stats| stats.take().is_some());
        self.details
            .send_if_modified(|details| details.take().is_some());
        self.rpc.send_if_modified(|rpc| rpc.take().is_some());
    }

    /// Resolves once every receiver of every output is gone.
    async fn closed(&self) {
        tokio::join!(
            self.stats.closed(),
            self.details.closed(),
            self.rpc.closed()
        );
    }
}

/// Starts the polling task.
pub struct Monitor;

impl Monitor {
    /// Polls every `interval` while zebrad runs, with hourly end-of-support
    /// checks. Must be called inside a Tokio runtime.
    pub fn spawn(
        status: watch::Receiver<Status>,
        cookie_file: PathBuf,
        interval: Duration,
    ) -> MonitorOutput {
        Self::spawn_with(status, MonitorConfig::new(cookie_file, interval))
    }

    /// Like [`Monitor::spawn`], with every parameter configurable. The task
    /// logs inside the span that is current here.
    pub fn spawn_with(status: watch::Receiver<Status>, config: MonitorConfig) -> MonitorOutput {
        Self::spawn_in(status, config, LogSpan::Current)
    }

    /// Like [`Monitor::spawn_with`], logging in `span`: a node's runtime
    /// gives the node's spec, so the lines of a renamed node name its new id.
    pub fn spawn_in(
        status: watch::Receiver<Status>,
        config: MonitorConfig,
        span: LogSpan,
    ) -> MonitorOutput {
        let (stats_tx, stats) = watch::channel(None);
        let (details_tx, details) = watch::channel(None);
        let (rpc_tx, rpc) = watch::channel(None);
        let outputs = Outputs {
            stats: stats_tx,
            details: details_tx,
            rpc: rpc_tx,
        };
        let new_client = |addr, config: &MonitorConfig| {
            RpcClient::counted(addr, config.cookie_file.clone(), config.requests.clone())
        };
        tokio::spawn(
            span.here()
                .instrument(run(status, config, outputs, new_client)),
        );
        MonitorOutput {
            stats,
            details,
            rpc,
        }
    }
}

/// The state of one zebrad run.
struct Run {
    addr: SocketAddr,
    client: RpcClient,
    eos: Option<EosInfo>,
    eos_checked: Option<Instant>,
}

/// The monitor task. `new_client` builds the client for each run; it is a
/// parameter so tests can make it fail.
async fn run(
    mut status: watch::Receiver<Status>,
    config: MonitorConfig,
    out: Outputs,
    new_client: impl Fn(SocketAddr, &MonitorConfig) -> Result<RpcClient, RpcError>,
) {
    let mut current: Option<Run> = None;
    loop {
        let rpc_addr = {
            let status = status.borrow_and_update();
            match status.phase {
                Phase::Running => status.rpc_addr,
                _ => None,
            }
        };
        let Some(addr) = rpc_addr else {
            current = None;
            out.clear();
            tokio::select! {
                changed = status.changed() => if changed.is_err() { return },
                () = out.closed() => return,
            }
            continue;
        };

        // Keep the run for the same address; a new address is a new run.
        let run = match current.take() {
            Some(run) if run.addr == addr => current.insert(run),
            _ => {
                let client = match new_client(addr, &config) {
                    Ok(client) => client,
                    Err(err) => {
                        // Keep the task (and the outputs) alive; try again
                        // after the interval. The last run's client is for
                        // another address.
                        tracing::warn!(%err, "could not create the RPC client");
                        out.rpc.send_if_modified(|rpc| rpc.take().is_some());
                        if !wait_for_next_poll(&mut status, &out, config.interval).await {
                            return;
                        }
                        continue;
                    }
                };
                out.rpc.send_replace(Some(client.clone()));
                current.insert(Run {
                    addr,
                    client,
                    eos: None,
                    eos_checked: None,
                })
            }
        };

        let result = poll(run, config.eos_interval).await;
        // A status change during the poll makes the result stale: re-evaluate.
        if !status.has_changed().unwrap_or(true) {
            match result {
                Ok((stats, details)) => {
                    out.stats.send_replace(Some(stats));
                    out.details.send_replace(Some(details));
                }
                Err(err) => {
                    tracing::debug!(%err, "polling zebrad failed");
                    out.stats.send_if_modified(|stats| match stats {
                        Some(stats) => {
                            stats.last_error = Some(err.to_string());
                            true
                        }
                        None => false,
                    });
                }
            }
        }

        if !wait_for_next_poll(&mut status, &out, config.interval).await {
            return;
        }
    }
}

/// Waits for the interval or a status change. False when the monitor should
/// stop: the status sender or every output receiver is gone.
async fn wait_for_next_poll(
    status: &mut watch::Receiver<Status>,
    out: &Outputs,
    interval: Duration,
) -> bool {
    tokio::select! {
        () = tokio::time::sleep(interval) => true,
        changed = status.changed() => changed.is_ok(),
        () = out.closed() => false,
    }
}

/// Polls zebrad once: the statistics and the details behind them, from the
/// same calls.
async fn poll(run: &mut Run, eos_interval: Duration) -> Result<(NodeStats, NodeDetails), RpcError> {
    // The client reads the cookie on the run's first call, once for all four.
    let client = &run.client;
    let (chain, info, mempool, peers) = tokio::join!(
        client.get_blockchain_info(),
        client.get_info(),
        client.get_mempool_info(),
        client.get_peer_info(),
    );
    let (chain, info, mempool, peers) = (chain?, info?, mempool?, peers?);

    // End of support is only enforced (and reported) on Mainnet.
    let eos_due = run
        .eos_checked
        .is_none_or(|checked| checked.elapsed() >= eos_interval);
    if chain.chain == "main" && eos_due {
        match client.get_deprecation_info().await {
            Ok(info) => {
                run.eos_checked = Some(Instant::now());
                run.eos = info.end_of_service.map(|eos| EosInfo {
                    block_height: eos.block_height,
                    estimated_time: unix_time(eos.estimated_time),
                });
            }
            // An older zebrad without the method: no countdown, and no point
            // asking again before the next interval.
            Err(
                err @ RpcError::Rpc {
                    code: METHOD_NOT_FOUND,
                    ..
                },
            ) => {
                run.eos_checked = Some(Instant::now());
                tracing::debug!(%err, "zebrad has no getdeprecationinfo");
            }
            // Anything else may be transient: retry on the next poll.
            Err(err) => tracing::debug!(%err, "getdeprecationinfo failed"),
        }
    }

    let now = SystemTime::now();
    let stats = NodeStats {
        height: chain.blocks,
        estimated_height: chain.estimated_height,
        best: best_block(chain.blocks, chain.best_block_hash.as_deref()),
        verification_progress: chain.verification_progress,
        peers: u32::try_from(peers.len()).unwrap_or(u32::MAX),
        mempool_transactions: mempool.size,
        chain: chain.chain,
        zebrad_version: info.release(),
        last_error: info.last_error().map(str::to_string),
        warning: info.last_error().map(str::to_string),
        ready: None,
        eos: run.eos.clone(),
        updated_at: now,
    };
    let details = NodeDetails {
        peers: peers.into_iter().map(PeerInfo::from).collect(),
        best_block_hash: chain.best_block_hash,
        headers: chain.headers,
        difficulty: chain.difficulty,
        size_on_disk: chain.size_on_disk,
        chain_supply_zec: chain
            .chain_supply
            .and_then(|pool| pool.chain_value_zat)
            .map(zat_to_zec),
        value_pools: chain
            .value_pools
            .into_iter()
            .filter_map(|pool| {
                Some(ValuePool {
                    id: pool.id,
                    zec: zat_to_zec(pool.chain_value_zat?),
                })
            })
            .collect(),
        active_upgrade: active_upgrade(&chain.upgrades),
        subversion: (!info.subversion.is_empty()).then_some(info.subversion),
        protocol_version: info.protocol_version,
        mempool_bytes: mempool.bytes,
        mempool_usage: mempool.usage,
        updated_at: now,
    };
    Ok((stats, details))
}

/// The best block of one `getblockchaininfo` answer: `blocks` and `bestblockhash` come from
/// one state read, so they always belong together. `None` without a hash, or for a height
/// that does not fit zebrad's own `u32`.
fn best_block(height: u64, hash: Option<&str>) -> Option<BlockRef> {
    let hash = hash.filter(|hash| !hash.is_empty())?;
    Some(BlockRef {
        height: u32::try_from(height).ok()?,
        hash: hash.to_owned(),
    })
}

fn unix_time(secs: i64) -> SystemTime {
    match u64::try_from(secs) {
        Ok(secs) => UNIX_EPOCH + Duration::from_secs(secs),
        Err(_) => UNIX_EPOCH,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::Ipv4Addr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::*;

    #[test]
    fn the_best_block_pairs_the_height_with_its_hash() {
        assert_eq!(
            best_block(3_551_204, Some("00ab")),
            Some(BlockRef {
                height: 3_551_204,
                hash: "00ab".into()
            })
        );
        assert_eq!(best_block(7, None), None);
        assert_eq!(best_block(7, Some("")), None);
        assert_eq!(best_block(u64::MAX, Some("00ab")), None);
    }

    #[tokio::test]
    async fn a_failing_client_is_retried_and_the_outputs_stay_open() {
        let (status_tx, status_rx) = watch::channel(Status::default());
        let (stats_tx, mut stats) = watch::channel(None);
        let (details_tx, mut details) = watch::channel(None);
        let (rpc_tx, mut rpc) = watch::channel(None);
        let attempts = Arc::new(AtomicUsize::new(0));
        let config = MonitorConfig {
            interval: Duration::from_millis(10),
            ..MonitorConfig::new(PathBuf::from("/nonexistent/.cookie"), Duration::ZERO)
        };
        let counter = attempts.clone();
        let outputs = Outputs {
            stats: stats_tx,
            details: details_tx,
            rpc: rpc_tx,
        };
        let task = tokio::spawn(run(status_rx, config, outputs, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            Err(RpcError::InvalidResponse("no client".to_string()))
        }));
        status_tx.send_modify(|s| {
            s.phase = Phase::Running;
            s.rpc_addr = Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 1)));
        });

        tokio::time::timeout(Duration::from_secs(10), async {
            while attempts.load(Ordering::Relaxed) < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the client is retried");
        assert!(!task.is_finished());
        assert!(stats.has_changed().is_ok(), "the stats sender is alive");
        assert!(details.has_changed().is_ok(), "the details sender is alive");
        assert!(rpc.borrow().is_none(), "no client is published");

        drop(status_tx);
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the monitor stops in time")
            .expect("the monitor task did not panic");
        for closed in [
            stats.changed().await.is_err(),
            details.changed().await.is_err(),
            rpc.changed().await.is_err(),
        ] {
            assert!(closed, "every output closes with the monitor");
        }
    }

    #[tokio::test]
    async fn the_monitor_runs_until_every_output_is_dropped() {
        let (_status_tx, status_rx) = watch::channel(Status::default());
        let MonitorOutput {
            stats,
            details,
            rpc,
        } = Monitor::spawn_with(
            status_rx,
            MonitorConfig::new(
                PathBuf::from("/nonexistent/.cookie"),
                Duration::from_millis(10),
            ),
        );
        // One receiver left: the task keeps the other outputs alive.
        drop(stats);
        drop(details);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(rpc.has_changed().is_ok(), "the client's sender is alive");
    }
}
