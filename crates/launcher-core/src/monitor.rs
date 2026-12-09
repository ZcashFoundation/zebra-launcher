//! Polls zebrad's RPC interface in tiers while it runs, and publishes [`NodeStats`],
//! [`NodeDetails`], the [`RpcProblem`] of its failing calls, and the run's [`RpcClient`] for
//! the node's other callers.
//!
//! The monitor follows the supervisor's `watch<Status>`: while the phase is
//! [`Phase::Starting`] or [`Phase::Running`] and an RPC address is known, it makes one client
//! for the run, publishes it, and polls each [`Tier`] on its own [`Cadence`]; otherwise it
//! publishes `None` on every output and waits for the next status change. It stops when the
//! status sender is dropped, or when every receiver of every output is.
//!
//! Each tier's call has its own time limit and runs apart from the others, so a slow or
//! failing call holds up no other tier, and a tier that fails keeps what it last answered.
//! The statistics and details appear once the tip has answered and the first `getinfo` and
//! `getmempoolinfo` calls came back, and only the tip's answers refresh their `updated_at`.
//! The first failed call of any tier sets the RPC problem, which the next answer of the tip
//! clears.

use std::{
    future::Future,
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, atomic::AtomicU64},
    task::Poll,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use launcher_types::{
    EosInfo, NodeDetails, NodeStats, PeerInfo, Phase, RpcProblem, Status, ValuePool, herd::BlockRef,
};
use serde_json::json;
use tokio::sync::watch;

use crate::{
    log_span::LogSpan,
    rpc::{
        BlockchainInfo, DeprecationInfo, Info, MempoolInfo, Peer, RpcClient, RpcError,
        active_upgrade, zat_to_zec,
    },
};

/// The JSON-RPC error code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;

/// The kinds of polls, each on its own schedule ([`Cadence`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    /// `getblockchaininfo`: the tip, the sync progress and the chain's figures.
    Tip,
    /// `getinfo`: the version, the peer count (`connections`) and zebrad's own warning.
    Info,
    /// `getmempoolinfo`.
    Mempool,
    /// `getpeerinfo`: the peer list in [`NodeDetails`].
    Peers,
    /// `getdeprecationinfo`, once the tip says the node is on Mainnet.
    Eos,
}

impl Tier {
    /// Every tier.
    pub const ALL: [Tier; 5] = [Tier::Tip, Tier::Info, Tier::Mempool, Tier::Peers, Tier::Eos];

    /// Its place in [`Tier::ALL`].
    fn index(self) -> usize {
        match self {
            Tier::Tip => 0,
            Tier::Info => 1,
            Tier::Mempool => 2,
            Tier::Peers => 3,
            Tier::Eos => 4,
        }
    }
}

/// How often each tier is polled, and how long one call may take. A tier is due its interval
/// after its last call started, however long that call took; a tier whose call is still in
/// flight is not called again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cadence {
    /// Between two calls of the tip.
    pub tip: Duration,
    /// Between two calls of the tip in the first [`Cadence::starting_for`] of
    /// [`Phase::Starting`] with an RPC address, while the node finds its feet.
    pub starting: Duration,
    /// How long from when the monitor first sees the run starting the tip uses
    /// [`Cadence::starting`].
    pub starting_for: Duration,
    /// Between two `getinfo` calls.
    pub info: Duration,
    /// Between two `getmempoolinfo` calls.
    pub mempool: Duration,
    /// Between two `getpeerinfo` calls.
    pub peers: Duration,
    /// Between two end-of-support checks, on Mainnet only. A check that failed in a way that
    /// may pass next time is due again after [`Cadence::tip`].
    pub eos: Duration,
    /// How long a call of the tip may take.
    pub tip_timeout: Duration,
    /// How long a call of any other tier may take.
    pub call_timeout: Duration,
}

impl Default for Cadence {
    /// The tip every 10 s (every 2 s for the first 2 minutes of a start), `getinfo`,
    /// `getmempoolinfo` and `getpeerinfo` every minute, end of support hourly; 5 s for a call
    /// of the tip and 10 s for the others.
    fn default() -> Self {
        Cadence {
            tip: Duration::from_secs(10),
            starting: Duration::from_secs(2),
            starting_for: Duration::from_secs(2 * 60),
            info: Duration::from_secs(60),
            mempool: Duration::from_secs(60),
            peers: Duration::from_secs(60),
            eos: Duration::from_secs(60 * 60),
            tip_timeout: Duration::from_secs(5),
            call_timeout: Duration::from_secs(10),
        }
    }
}

impl Cadence {
    /// Every tier but end of support every `every`, a start included, with the default
    /// hourly end-of-support checks and time limits.
    pub fn uniform(every: Duration) -> Self {
        Cadence {
            tip: every,
            starting: every,
            info: every,
            mempool: every,
            peers: every,
            ..Self::default()
        }
    }

    /// The time limit of one call of `tier`.
    pub fn timeout(&self, tier: Tier) -> Duration {
        match tier {
            Tier::Tip => self.tip_timeout,
            Tier::Info | Tier::Mempool | Tier::Peers | Tier::Eos => self.call_timeout,
        }
    }

    /// The time between two calls of `tier`, given the calls so far and whether the run is in
    /// its first [`Cadence::starting_for`] of starting.
    pub fn interval(&self, tier: Tier, polled: &Polled, starting: bool) -> Duration {
        match tier {
            Tier::Tip if starting => self.starting,
            Tier::Tip => self.tip,
            Tier::Info => self.info,
            Tier::Mempool => self.mempool,
            Tier::Peers => self.peers,
            Tier::Eos if polled.eos_retry => self.tip,
            Tier::Eos => self.eos,
        }
    }

    /// How long from `now` until `tier` is due: zero when it is due, as it is when it was not
    /// called yet in this run.
    pub fn until_due(&self, tier: Tier, polled: &Polled, now: Instant, starting: bool) -> Duration {
        match polled.started[tier.index()] {
            Some(last) => self
                .interval(tier, polled, starting)
                .saturating_sub(now.saturating_duration_since(last)),
            None => Duration::ZERO,
        }
    }

    /// Whether `tier` is due at `now`.
    pub fn due(&self, tier: Tier, polled: &Polled, now: Instant, starting: bool) -> bool {
        self.until_due(tier, polled, now, starting).is_zero()
    }
}

/// When each tier of one run last started a call, for [`Cadence::due`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Polled {
    started: [Option<Instant>; 5],
    /// The last end-of-support check failed in a way that may pass next time.
    eos_retry: bool,
}

impl Polled {
    /// Notes that a call of `tier` started at `at`.
    pub fn start(&mut self, tier: Tier, at: Instant) {
        self.started[tier.index()] = Some(at);
    }

    /// Notes whether the last end-of-support check failed in a way that may pass next time:
    /// it is then due again after the tip's interval instead of the hour.
    pub fn retry_eos(&mut self, retry: bool) {
        self.eos_retry = retry;
    }
}

/// How the monitor polls.
#[derive(Clone, Debug)]
pub struct MonitorConfig {
    /// zebrad's RPC cookie file.
    pub cookie_file: PathBuf,
    /// How often each tier is polled.
    pub cadence: Cadence,
    /// The node's request counter, kept across its runs: every request of
    /// the clients the monitor makes adds to it.
    pub requests: Arc<AtomicU64>,
}

impl MonitorConfig {
    /// Polls on `cadence`, counting the requests on a counter of its own.
    pub fn new(cookie_file: PathBuf, cadence: Cadence) -> Self {
        Self {
            cookie_file,
            cadence,
            requests: Arc::default(),
        }
    }
}

/// The monitor's outputs, all `None` while zebrad is not running.
#[derive(Clone, Debug)]
pub struct MonitorOutput {
    /// The statistics for the status strip and the dashboard, sent to the UI
    /// in its ticks. Published once the tip has answered, and refreshed by
    /// each answer of any tier that changes them.
    pub stats: watch::Receiver<Option<NodeStats>>,
    /// The details behind them, sent to the UI in its ticks. Published and
    /// refreshed with the statistics.
    pub details: watch::Receiver<Option<NodeDetails>>,
    /// Zeal's calls to the node are failing: set by the first failed call of
    /// any tier, before the first answer too, and cleared by the next answer
    /// of the tip.
    pub rpc_error: watch::Receiver<Option<RpcProblem>>,
    /// The client of the current run, for the node's other callers: its
    /// clones share its cookie, its connections and its request counter.
    pub rpc: watch::Receiver<Option<RpcClient>>,
}

/// The sending halves of a [`MonitorOutput`].
struct Outputs {
    stats: watch::Sender<Option<NodeStats>>,
    details: watch::Sender<Option<NodeDetails>>,
    rpc_error: watch::Sender<Option<RpcProblem>>,
    rpc: watch::Sender<Option<RpcClient>>,
}

impl Outputs {
    /// Publishes `None` on every output, where that is a change.
    fn clear(&self) {
        self.stats.send_if_modified(|stats| stats.take().is_some());
        self.details
            .send_if_modified(|details| details.take().is_some());
        self.rpc_error
            .send_if_modified(|problem| problem.take().is_some());
        self.rpc.send_if_modified(|rpc| rpc.take().is_some());
    }

    /// Resolves once every receiver of every output is gone.
    async fn closed(&self) {
        tokio::join!(
            self.stats.closed(),
            self.details.closed(),
            self.rpc_error.closed(),
            self.rpc.closed()
        );
    }

    /// Notes a failed call of `tier`: the first starts the problem, the others count on it
    /// and give it their error.
    fn failed(&self, tier: Tier, err: &RpcError, problem: &mut Option<RpcProblem>) {
        tracing::debug!(%err, ?tier, "polling zebrad failed");
        let (message, kind) = (err.to_string(), err.kind());
        match problem {
            Some(problem) => {
                problem.failures = problem.failures.saturating_add(1);
                problem.message = message;
                problem.kind = kind;
            }
            None => {
                *problem = Some(RpcProblem {
                    message,
                    since: SystemTime::now(),
                    failures: 1,
                    kind,
                });
            }
        }
        self.rpc_error.send_replace(problem.clone());
    }
}

/// Starts the polling task.
pub struct Monitor;

impl Monitor {
    /// Polls on `cadence` while zebrad runs. Must be called inside a Tokio
    /// runtime.
    pub fn spawn(
        status: watch::Receiver<Status>,
        cookie_file: PathBuf,
        cadence: Cadence,
    ) -> MonitorOutput {
        Self::spawn_with(status, MonitorConfig::new(cookie_file, cadence))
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
        let (rpc_error_tx, rpc_error) = watch::channel(None);
        let (rpc_tx, rpc) = watch::channel(None);
        let outputs = Outputs {
            stats: stats_tx,
            details: details_tx,
            rpc_error: rpc_error_tx,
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
            rpc_error,
            rpc,
        }
    }
}

/// One call of a tier, in flight.
type Call = Pin<Box<dyn Future<Output = Answer> + Send>>;

/// What a call of a tier got.
enum Answer {
    Tip(Result<BlockchainInfo, RpcError>),
    Info(Result<Info, RpcError>),
    Mempool(Result<MempoolInfo, RpcError>),
    Peers(Result<Vec<Peer>, RpcError>),
    Eos(Result<DeprecationInfo, RpcError>),
}

impl Answer {
    /// The tier of the call.
    fn tier(&self) -> Tier {
        match self {
            Answer::Tip(_) => Tier::Tip,
            Answer::Info(_) => Tier::Info,
            Answer::Mempool(_) => Tier::Mempool,
            Answer::Peers(_) => Tier::Peers,
            Answer::Eos(_) => Tier::Eos,
        }
    }
}

/// The state of one zebrad run: its calls, and what each tier last answered, kept while it
/// fails.
struct Run {
    addr: SocketAddr,
    client: RpcClient,
    /// When the monitor first saw this run starting.
    starting_since: Option<Instant>,
    polled: Polled,
    /// Each tier's call in flight, by [`Tier::index`].
    calls: [Option<Call>; 5],
    /// Whether each tier's first call came back, answered or failed, by [`Tier::index`].
    back: [bool; 5],
    /// The tip's last answer, and when it came.
    tip: Option<(BlockchainInfo, SystemTime)>,
    info: Option<Info>,
    mempool: Option<MempoolInfo>,
    peers: Vec<PeerInfo>,
    eos: Option<EosInfo>,
}

impl Run {
    fn new(addr: SocketAddr, client: RpcClient) -> Self {
        Run {
            addr,
            client,
            starting_since: None,
            polled: Polled::default(),
            calls: Default::default(),
            back: [false; 5],
            tip: None,
            info: None,
            mempool: None,
            peers: Vec::new(),
            eos: None,
        }
    }

    /// The tiers this run polls: end of support only once the tip says Mainnet, where it is
    /// enforced.
    fn tiers(&self) -> impl Iterator<Item = Tier> + use<> {
        let mainnet = self
            .tip
            .as_ref()
            .is_some_and(|(chain, _)| chain.chain == "main");
        Tier::ALL
            .into_iter()
            .filter(move |tier| *tier != Tier::Eos || mainnet)
    }

    /// Starts a call of each tier that is due at `now` and has none in flight.
    fn start_due(&mut self, cadence: &Cadence, now: Instant, starting: bool) {
        for tier in self.tiers() {
            if self.calls[tier.index()].is_none() && cadence.due(tier, &self.polled, now, starting)
            {
                self.polled.start(tier, now);
                self.calls[tier.index()] = Some(self.call(tier, cadence.timeout(tier)));
            }
        }
    }

    /// How long from `now` until a tier with no call in flight is due. With every tier in
    /// flight, their answers wake the monitor first.
    fn until_next(&self, cadence: &Cadence, now: Instant, starting: bool) -> Duration {
        self.tiers()
            .filter(|tier| self.calls[tier.index()].is_none())
            .map(|tier| cadence.until_due(tier, &self.polled, now, starting))
            .min()
            .unwrap_or(cadence.tip)
    }

    /// A call of `tier` within `timeout`, on a clone of the run's client.
    fn call(&self, tier: Tier, timeout: Duration) -> Call {
        let client = self.client.clone();
        match tier {
            Tier::Tip => Box::pin(async move {
                Answer::Tip(
                    client
                        .call_timeout("getblockchaininfo", json!([]), timeout)
                        .await,
                )
            }),
            Tier::Info => Box::pin(async move {
                Answer::Info(client.call_timeout("getinfo", json!([]), timeout).await)
            }),
            Tier::Mempool => Box::pin(async move {
                Answer::Mempool(
                    client
                        .call_timeout("getmempoolinfo", json!([]), timeout)
                        .await,
                )
            }),
            Tier::Peers => Box::pin(async move {
                Answer::Peers(client.call_timeout("getpeerinfo", json!([]), timeout).await)
            }),
            Tier::Eos => Box::pin(async move {
                Answer::Eos(
                    client
                        .call_timeout("getdeprecationinfo", json!([]), timeout)
                        .await,
                )
            }),
        }
    }

    /// Keeps what `answer` brought, or notes its failure, then publishes what changed.
    ///
    /// The statistics and details are first published once the tip has answered and the
    /// first calls of `getinfo` and `getmempoolinfo`, which the tip's first call starts with,
    /// came back: so they do not show 0 peers for the moment before `getinfo` answers. The
    /// peer list and end of support come when they come.
    fn apply(&mut self, answer: Answer, problem: &mut Option<RpcProblem>, out: &Outputs) {
        self.back[answer.tier().index()] = true;
        match answer {
            Answer::Tip(Ok(chain)) => {
                self.tip = Some((chain, SystemTime::now()));
                if problem.take().is_some() {
                    out.rpc_error.send_replace(None);
                }
            }
            Answer::Info(Ok(info)) => self.info = Some(info),
            Answer::Mempool(Ok(mempool)) => self.mempool = Some(mempool),
            Answer::Peers(Ok(peers)) => {
                self.peers = peers.into_iter().map(PeerInfo::from).collect();
            }
            Answer::Eos(Ok(info)) => {
                self.polled.retry_eos(false);
                self.eos = info.end_of_service.map(|eos| EosInfo {
                    block_height: eos.block_height,
                    estimated_time: unix_time(eos.estimated_time),
                });
            }
            // An older zebrad without the method: no countdown, and no point asking again
            // before the next interval.
            Answer::Eos(Err(
                err @ RpcError::Rpc {
                    code: METHOD_NOT_FOUND,
                    ..
                },
            )) => {
                self.polled.retry_eos(false);
                tracing::debug!(%err, "zebrad has no getdeprecationinfo");
            }
            // Anything else may be transient: asked again after the tip's interval.
            Answer::Eos(Err(err)) => {
                self.polled.retry_eos(true);
                out.failed(Tier::Eos, &err, problem);
            }
            Answer::Tip(Err(err)) => out.failed(Tier::Tip, &err, problem),
            Answer::Info(Err(err)) => out.failed(Tier::Info, &err, problem),
            Answer::Mempool(Err(err)) => out.failed(Tier::Mempool, &err, problem),
            Answer::Peers(Err(err)) => out.failed(Tier::Peers, &err, problem),
        }
        if !(self.back[Tier::Info.index()] && self.back[Tier::Mempool.index()]) {
            return;
        }
        let stats = self.stats(problem.as_ref());
        out.stats
            .send_if_modified(|current| replace(current, stats));
        let details = self.details();
        out.details
            .send_if_modified(|current| replace(current, details));
    }

    /// The statistics from each tier's last answer, once the tip has answered. A tier that
    /// has not answered yet counts nothing.
    fn stats(&self, problem: Option<&RpcProblem>) -> Option<NodeStats> {
        let (chain, at) = self.tip.as_ref()?;
        let info = self.info.as_ref();
        let warning = info.and_then(Info::last_error).map(str::to_string);
        Some(NodeStats {
            height: chain.blocks,
            estimated_height: chain.estimated_height,
            best: best_block(chain.blocks, chain.best_block_hash.as_deref()),
            verification_progress: chain.verification_progress,
            peers: info.map_or(0, |info| {
                u32::try_from(info.connections).unwrap_or(u32::MAX)
            }),
            mempool_transactions: self.mempool.as_ref().map_or(0, |mempool| mempool.size),
            chain: chain.chain.clone(),
            zebrad_version: info.map(Info::release).unwrap_or_default(),
            last_error: problem
                .map(|problem| problem.message.clone())
                .or_else(|| warning.clone()),
            warning,
            ready: None,
            eos: self.eos.clone(),
            updated_at: *at,
        })
    }

    /// The details from each tier's last answer, once the tip has answered.
    fn details(&self) -> Option<NodeDetails> {
        let (chain, at) = self.tip.as_ref()?;
        let info = self.info.as_ref();
        let mempool = self.mempool.as_ref();
        Some(NodeDetails {
            peers: self.peers.clone(),
            best_block_hash: chain.best_block_hash.clone(),
            headers: chain.headers,
            difficulty: chain.difficulty,
            size_on_disk: chain.size_on_disk,
            chain_supply_zec: chain
                .chain_supply
                .as_ref()
                .and_then(|pool| pool.chain_value_zat)
                .map(zat_to_zec),
            value_pools: chain
                .value_pools
                .iter()
                .filter_map(|pool| {
                    Some(ValuePool {
                        id: pool.id.clone(),
                        zec: zat_to_zec(pool.chain_value_zat?),
                    })
                })
                .collect(),
            active_upgrade: active_upgrade(&chain.upgrades),
            subversion: info
                .filter(|info| !info.subversion.is_empty())
                .map(|info| info.subversion.clone()),
            protocol_version: info.and_then(|info| info.protocol_version),
            mempool_bytes: mempool.and_then(|mempool| mempool.bytes),
            mempool_usage: mempool.and_then(|mempool| mempool.usage),
            updated_at: *at,
        })
    }
}

/// Puts `new` in `current` when they differ; whether it did.
fn replace<T: PartialEq>(current: &mut T, new: T) -> bool {
    let changed = *current != new;
    if changed {
        *current = new;
    }
    changed
}

/// The next answer of a call in flight, whose slot it empties. Never resolves while no call
/// is in flight.
fn next_answer(calls: &mut [Option<Call>; 5]) -> impl Future<Output = Answer> + '_ {
    std::future::poll_fn(move |cx| {
        for slot in calls.iter_mut() {
            if let Some(call) = slot
                && let Poll::Ready(answer) = call.as_mut().poll(cx)
            {
                *slot = None;
                return Poll::Ready(answer);
            }
        }
        Poll::Pending
    })
}

/// The monitor task. `new_client` builds the client for each run; it is a
/// parameter so tests can make it fail.
async fn run(
    mut status: watch::Receiver<Status>,
    config: MonitorConfig,
    out: Outputs,
    new_client: impl Fn(SocketAddr, &MonitorConfig) -> Result<RpcClient, RpcError>,
) {
    let cadence = config.cadence;
    let mut current: Option<Run> = None;
    let mut problem: Option<RpcProblem> = None;
    loop {
        let (rpc_addr, starting) = {
            let status = status.borrow_and_update();
            match status.phase {
                Phase::Starting => (status.rpc_addr, true),
                Phase::Running => (status.rpc_addr, false),
                _ => (None, false),
            }
        };
        let Some(addr) = rpc_addr else {
            current = None;
            problem = None;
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
            _ => match new_client(addr, &config) {
                Ok(client) => {
                    out.rpc.send_replace(Some(client.clone()));
                    current.insert(Run::new(addr, client))
                }
                Err(err) => {
                    // Keep the task (and the outputs) alive; try again after the tip's
                    // interval. The last run's client is for another address.
                    tracing::warn!(%err, "could not create the RPC client");
                    out.rpc.send_if_modified(|rpc| rpc.take().is_some());
                    out.failed(Tier::Tip, &err, &mut problem);
                    tokio::select! {
                        () = tokio::time::sleep(cadence.tip) => {}
                        changed = status.changed() => if changed.is_err() { return },
                        () = out.closed() => return,
                    }
                    continue;
                }
            },
        };

        let now = Instant::now();
        // The tip is polled more often in the first moments of a start, from when the monitor
        // first sees the run starting.
        let starting = starting && {
            let since = *run.starting_since.get_or_insert(now);
            now.saturating_duration_since(since) < cadence.starting_for
        };
        run.start_due(&cadence, now, starting);
        let wait = run.until_next(&cadence, now, starting);
        tokio::select! {
            answer = next_answer(&mut run.calls) => run.apply(answer, &mut problem, &out),
            () = tokio::time::sleep(wait) => {}
            changed = status.changed() => if changed.is_err() { return },
            () = out.closed() => return,
        }
    }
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
        collections::HashMap,
        net::Ipv4Addr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use launcher_types::RpcProblemKind;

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

    /// The calls of each tier over `secs` seconds from `start`, stepping 100 ms and starting
    /// each tier as soon as it is due, as the monitor does with no call in flight.
    fn calls_over(
        cadence: &Cadence,
        polled: &mut Polled,
        start: Instant,
        secs: u64,
        starting: bool,
    ) -> HashMap<Tier, u32> {
        let mut calls = HashMap::new();
        for step in 0..secs * 10 {
            let now = start + Duration::from_millis(100 * step);
            for tier in Tier::ALL {
                if cadence.due(tier, polled, now, starting) {
                    polled.start(tier, now);
                    *calls.entry(tier).or_default() += 1;
                }
            }
        }
        calls
    }

    #[test]
    fn the_cadence_gives_six_tips_and_one_info_and_mempool_a_minute() {
        let cadence = Cadence::default();
        let start = Instant::now();
        let mut polled = Polled::default();
        let minute = calls_over(&cadence, &mut polled, start, 60, false);
        assert_eq!(minute[&Tier::Tip], 6);
        assert_eq!(minute[&Tier::Info], 1);
        assert_eq!(minute[&Tier::Mempool], 1);
        assert_eq!(minute[&Tier::Peers], 1);
        assert_eq!(minute[&Tier::Eos], 1);
        // The next minute of the same run: the same, but end of support, once an hour.
        let next = calls_over(
            &cadence,
            &mut polled,
            start + Duration::from_secs(60),
            60,
            false,
        );
        assert_eq!(next[&Tier::Tip], 6);
        assert_eq!(next[&Tier::Info], 1);
        assert_eq!(next.get(&Tier::Eos), None);

        // In the first 2 minutes of a start the tip is asked every 2 s.
        let mut polled = Polled::default();
        let starting = calls_over(&cadence, &mut polled, start, 60, true);
        assert_eq!(starting[&Tier::Tip], 30);
        assert_eq!(starting[&Tier::Info], 1);

        // A failed end-of-support check is asked again with the tip, until one passes.
        let mut polled = Polled::default();
        polled.start(Tier::Eos, start);
        polled.retry_eos(true);
        let later = start + cadence.tip;
        assert!(cadence.due(Tier::Eos, &polled, later, false));
        polled.retry_eos(false);
        assert!(!cadence.due(Tier::Eos, &polled, later, false));
        assert_eq!(
            cadence.until_due(Tier::Eos, &polled, later, false),
            cadence.eos - cadence.tip
        );

        // A tier not asked yet is due at once; a clock read before the last start is not.
        assert!(cadence.due(Tier::Info, &Polled::default(), start, false));
        let mut polled = Polled::default();
        polled.start(Tier::Info, start + Duration::from_secs(1));
        assert_eq!(
            cadence.until_due(Tier::Info, &polled, start, false),
            cadence.info
        );

        assert_eq!(cadence.timeout(Tier::Tip), Duration::from_secs(5));
        for tier in [Tier::Info, Tier::Mempool, Tier::Peers, Tier::Eos] {
            assert_eq!(cadence.timeout(tier), Duration::from_secs(10), "{tier:?}");
        }
    }

    #[tokio::test]
    async fn a_failing_client_is_retried_and_the_outputs_stay_open() {
        let (status_tx, status_rx) = watch::channel(Status::default());
        let (stats_tx, mut stats) = watch::channel(None);
        let (details_tx, mut details) = watch::channel(None);
        let (rpc_error_tx, mut rpc_error) = watch::channel(None);
        let (rpc_tx, mut rpc) = watch::channel(None);
        let attempts = Arc::new(AtomicUsize::new(0));
        let config = MonitorConfig::new(
            PathBuf::from("/nonexistent/.cookie"),
            Cadence::uniform(Duration::from_millis(10)),
        );
        let counter = attempts.clone();
        let outputs = Outputs {
            stats: stats_tx,
            details: details_tx,
            rpc_error: rpc_error_tx,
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
        // Each failed attempt counts on one problem.
        let problem = rpc_error
            .borrow()
            .clone()
            .expect("a client that cannot be made is a problem");
        assert_eq!(problem.kind, RpcProblemKind::Invalid);
        assert!(problem.failures >= 2, "{problem:?}");
        assert!(stats.borrow().is_none(), "no statistics without an answer");

        drop(status_tx);
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the monitor stops in time")
            .expect("the monitor task did not panic");
        // A value sent before the end may still be unseen: `changed` gives it first.
        async fn closes<T>(output: &mut watch::Receiver<T>) -> bool {
            for _ in 0..2 {
                if output.changed().await.is_err() {
                    return true;
                }
            }
            false
        }
        for closed in [
            closes(&mut stats).await,
            closes(&mut details).await,
            closes(&mut rpc_error).await,
            closes(&mut rpc).await,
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
            rpc_error,
            rpc,
        } = Monitor::spawn_with(
            status_rx,
            MonitorConfig::new(
                PathBuf::from("/nonexistent/.cookie"),
                Cadence::uniform(Duration::from_millis(10)),
            ),
        );
        // One receiver left: the task keeps the other outputs alive.
        drop(stats);
        drop(details);
        drop(rpc_error);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(rpc.has_changed().is_ok(), "the client's sender is alive");
    }
}
