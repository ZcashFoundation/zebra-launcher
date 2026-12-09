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
//! The statistics and details appear once the tip has answered and `getinfo` and
//! `getmempoolinfo` have each answered, or failed since the node answered; only the tip's
//! answers refresh their `updated_at`. A tier whose call failed before the node answered, as
//! every call does before zebrad writes its cookie, is asked again as soon as the tip answers.
//! The first failed call of any tier sets the RPC problem, which the next answer of the tip
//! clears.
//!
//! zebrad dates its end of support from its own tip, so the monitor moves the date earlier by
//! the node's lag ([`eos_from`]), with the heights read right before zebrad's answer. A node
//! with no tip yet, in its first moments, gets no date: zebrad dates it from its highest
//! checkpoint then, a height the monitor does not know, so the check waits for the tip and is
//! made again at the tip's interval.
//!
//! The peer list is no tier: [`peers`] asks for it on request, while the UI shows the node's
//! peer table.

use std::{
    future::Future,
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, atomic::AtomicU64},
    task::Poll,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use launcher_herd::herd::spacing;
use launcher_types::{
    EosInfo, Network, NodeDetails, NodeStats, PeerInfo, Phase, RpcProblem, Status, ValuePool,
    herd::BlockRef,
};
use serde_json::json;
use tokio::sync::watch;

use crate::{
    log_span::LogSpan,
    rpc::{
        BlockchainInfo, DeprecationInfo, EndOfService, Info, MempoolInfo, RpcClient, RpcError,
        active_upgrade, zat_to_zec,
    },
};

/// The JSON-RPC error code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;

/// How many tiers there are.
const TIERS: usize = 4;

/// The kinds of polls, each on its own schedule ([`Cadence`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    /// `getblockchaininfo`: the tip, the sync progress and the chain's figures.
    Tip,
    /// `getinfo`: the version, the peer count (`connections`) and zebrad's own warning.
    Info,
    /// `getmempoolinfo`.
    Mempool,
    /// Once the tip says the node is on Mainnet: `getblockchaininfo` for the heights zebrad
    /// dates its end of support from, then, once they show a tip, `getdeprecationinfo`, its date
    /// corrected by them ([`eos_from`]).
    Eos,
}

impl Tier {
    /// Every tier.
    pub const ALL: [Tier; TIERS] = [Tier::Tip, Tier::Info, Tier::Mempool, Tier::Eos];

    /// Its place in [`Tier::ALL`].
    fn index(self) -> usize {
        match self {
            Tier::Tip => 0,
            Tier::Info => 1,
            Tier::Mempool => 2,
            Tier::Eos => 3,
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
    /// Between two end-of-support checks, on Mainnet only. A check that failed in a way that
    /// may pass next time, or found no tip to date from, is due again after [`Cadence::tip`].
    pub eos: Duration,
    /// How long a call of the tip may take.
    pub tip_timeout: Duration,
    /// How long a call of any other tier may take.
    pub call_timeout: Duration,
}

impl Default for Cadence {
    /// The tip every 10 s (every 2 s for the first 2 minutes of a start), `getinfo` and
    /// `getmempoolinfo` every minute, end of support hourly; 5 s for a call of the tip and 10 s
    /// for the others.
    fn default() -> Self {
        Cadence {
            tip: Duration::from_secs(10),
            starting: Duration::from_secs(2),
            starting_for: Duration::from_secs(2 * 60),
            info: Duration::from_secs(60),
            mempool: Duration::from_secs(60),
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
            ..Self::default()
        }
    }

    /// The time limit of one call of `tier`.
    pub fn timeout(&self, tier: Tier) -> Duration {
        match tier {
            Tier::Tip => self.tip_timeout,
            Tier::Info | Tier::Mempool | Tier::Eos => self.call_timeout,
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
    started: [Option<Instant>; TIERS],
    /// The last end-of-support check failed in a way that may pass next time, or found no tip.
    eos_retry: bool,
}

impl Polled {
    /// Notes that a call of `tier` started at `at`.
    pub fn start(&mut self, tier: Tier, at: Instant) {
        self.started[tier.index()] = Some(at);
    }

    /// Makes `tier` due at once, as if it was not called yet in this run.
    pub fn forget(&mut self, tier: Tier) {
        self.started[tier.index()] = None;
    }

    /// Notes whether the last end-of-support check failed in a way that may pass next time, or
    /// found no tip: it is then due again after the tip's interval instead of the hour.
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

/// A call in flight, and when it started.
type Flight = (Instant, Call);

/// What a call of a tier got.
enum Answer {
    Tip(Result<BlockchainInfo, RpcError>),
    Info(Result<Info, RpcError>),
    Mempool(Result<MempoolInfo, RpcError>),
    Eos(Result<EosCheck, RpcError>),
}

/// What an end-of-support check found.
enum EosCheck {
    /// The end of support, dated by the node's lag; `None` without one.
    Dated(Option<EosInfo>),
    /// The node has no tip yet, so zebrad dates its end of support from its highest checkpoint,
    /// which says nothing of when the node halts.
    NoTip,
}

impl Answer {
    /// The tier of the call.
    fn tier(&self) -> Tier {
        match self {
            Answer::Tip(_) => Tier::Tip,
            Answer::Info(_) => Tier::Info,
            Answer::Mempool(_) => Tier::Mempool,
            Answer::Eos(_) => Tier::Eos,
        }
    }

    /// Whether the node answered the call.
    fn is_ok(&self) -> bool {
        match self {
            Answer::Tip(reply) => reply.is_ok(),
            Answer::Info(reply) => reply.is_ok(),
            Answer::Mempool(reply) => reply.is_ok(),
            Answer::Eos(reply) => reply.is_ok(),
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
    calls: [Option<Flight>; TIERS],
    /// Whether each tier has answered in this run, by [`Tier::index`].
    answered: [bool; TIERS],
    /// When each tier's last call that came back, answered or failed, started, by
    /// [`Tier::index`].
    came_back: [Option<Instant>; TIERS],
    /// When the tip's first call that answered started: the node answers from then on.
    answering_since: Option<Instant>,
    /// The tip's last answer, and when it came.
    tip: Option<(BlockchainInfo, SystemTime)>,
    info: Option<Info>,
    mempool: Option<MempoolInfo>,
    /// The end of support, dated by the node's lag when it was asked.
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
            answered: [false; TIERS],
            came_back: [None; TIERS],
            answering_since: None,
            tip: None,
            info: None,
            mempool: None,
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
                self.calls[tier.index()] = Some((now, self.call(tier, cadence.timeout(tier))));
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
            Tier::Eos => {
                Box::pin(async move { Answer::Eos(end_of_support(&client, timeout).await) })
            }
        }
    }

    /// Whether `tier` has answered in this run, or failed in a call that started once the node
    /// answered. A failure from before then, an unwritten cookie or a closed port, says nothing
    /// about what the running node answers.
    fn heard(&self, tier: Tier) -> bool {
        let i = tier.index();
        self.answered[i]
            || matches!(
                (self.came_back[i], self.answering_since),
                (Some(started), Some(since)) if started >= since
            )
    }

    /// Keeps what `answer` to a call started at `started` brought, or notes its failure, then
    /// publishes what changed.
    ///
    /// The statistics and details are first published once the tip has answered and
    /// `getinfo` and `getmempoolinfo` were [heard](Run::heard): so they do not show 0 peers
    /// for the moment before `getinfo` answers. Once the tip answers, a tier not heard and not
    /// in flight is asked again at once, instead of after its interval. End of support comes
    /// when it comes.
    fn apply(
        &mut self,
        (started, answer): (Instant, Answer),
        problem: &mut Option<RpcProblem>,
        out: &Outputs,
    ) {
        let i = answer.tier().index();
        self.came_back[i] = Some(started);
        self.answered[i] |= answer.is_ok();
        match answer {
            Answer::Tip(Ok(chain)) => {
                self.answering_since.get_or_insert(started);
                self.tip = Some((chain, SystemTime::now()));
                if problem.take().is_some() {
                    out.rpc_error.send_replace(None);
                }
            }
            Answer::Info(Ok(info)) => self.info = Some(info),
            Answer::Mempool(Ok(mempool)) => self.mempool = Some(mempool),
            Answer::Eos(Ok(EosCheck::Dated(eos))) => {
                self.polled.retry_eos(false);
                self.eos = eos;
            }
            // No date to keep for an hour, and nothing wrong: asked again after the tip's
            // interval, and the run keeps what it had.
            Answer::Eos(Ok(EosCheck::NoTip)) => self.polled.retry_eos(true),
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
        }
        if self.answering_since.is_some() {
            for tier in self.tiers() {
                if !self.heard(tier) && self.calls[tier.index()].is_none() {
                    self.polled.forget(tier);
                }
            }
        }
        if !(self.heard(Tier::Info) && self.heard(Tier::Mempool)) {
            return;
        }
        let stats = self.stats();
        out.stats
            .send_if_modified(|current| replace(current, stats));
        let details = self.details();
        out.details
            .send_if_modified(|current| replace(current, details));
    }

    /// The statistics from each tier's last answer, once the tip has answered. A tier that
    /// has not answered yet counts nothing.
    fn stats(&self) -> Option<NodeStats> {
        let (chain, at) = self.tip.as_ref()?;
        let info = self.info.as_ref();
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
            warning: info.and_then(Info::last_error).map(str::to_string),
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

/// The next answer of a call in flight, with when the call started, whose slot it empties.
/// Never resolves while no call is in flight.
fn next_answer(
    calls: &mut [Option<Flight>; TIERS],
) -> impl Future<Output = (Instant, Answer)> + '_ {
    std::future::poll_fn(move |cx| {
        for slot in calls.iter_mut() {
            if let Some((started, call)) = slot
                && let Poll::Ready(answer) = call.as_mut().poll(cx)
            {
                let started = *started;
                *slot = None;
                return Poll::Ready((started, answer));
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

/// The node's peers, asked of zebrad now (`getpeerinfo`) through the client the monitor made for
/// the run (`rpc`), so the call shares its cookie, its connections and its request counter.
/// Zeal never polls them: the UI asks while it shows the node's peer table. `None` while the
/// node is not [`Phase::Running`], and when it stopped running while the call was out.
pub async fn peers(
    status: &watch::Receiver<Status>,
    rpc: &watch::Receiver<Option<RpcClient>>,
) -> Result<Option<Vec<PeerInfo>>, RpcError> {
    let running = || status.borrow().phase == Phase::Running;
    if !running() {
        return Ok(None);
    }
    let Some(client) = rpc.borrow().clone() else {
        return Ok(None);
    };
    match client.get_peer_info().await {
        Ok(peers) => Ok(Some(peers.into_iter().map(PeerInfo::from).collect())),
        Err(_) if !running() => Ok(None),
        Err(err) => {
            tracing::debug!(%err, "asking zebrad for its peers failed");
            Err(err)
        }
    }
}

/// The node's end of support: the heights of a `getblockchaininfo`, then `getdeprecationinfo`
/// dated by the node's lag from them ([`eos_from`]), each call within `timeout`. zebrad dates
/// its answer from the tip read first, or from one that came while the second call was out (a
/// tip only moves on), so the date is right or, for a node that syncs fast, a few blocks early.
///
/// Without a tip zebrad answers an estimated height of 0 (it estimates the network's height
/// from its tip) and dates its end of support from its highest compiled-in checkpoint, a height
/// Zeal does not know: [`EosCheck::NoTip`], without asking. Asked the other way round, a tip
/// that came between the calls would have had the checkpoint's date corrected from height 0,
/// years early.
async fn end_of_support(client: &RpcClient, timeout: Duration) -> Result<EosCheck, RpcError> {
    let chain: BlockchainInfo = client
        .call_timeout("getblockchaininfo", json!([]), timeout)
        .await?;
    if chain.estimated_height == 0 {
        return Ok(EosCheck::NoTip);
    }
    let info: DeprecationInfo = client
        .call_timeout("getdeprecationinfo", json!([]), timeout)
        .await?;
    let at = SystemTime::now();
    Ok(EosCheck::Dated(info.end_of_service.map(|end_of_service| {
        eos_from(&end_of_service, chain.blocks, chain.estimated_height, at)
    })))
}

/// zebrad's end of support, its date corrected by the node's lag. zebrad dates the halt from
/// its own tip, `blocks`, at the target spacing; the network is already at `estimated_height`,
/// so a node that is behind gets there sooner, by the target spacing of the blocks in between
/// (Mainnet's, where end of support is enforced). A synced node keeps zebrad's date. The
/// correction saturates and never moves the date before `at`, when zebrad answered; a date
/// zebrad itself gives before then stays.
fn eos_from(
    end_of_service: &EndOfService,
    blocks: u64,
    estimated_height: u64,
    at: SystemTime,
) -> EosInfo {
    // zebrad's heights are u32s; a larger one is no height of a real chain.
    let height = |height: u64| u32::try_from(height).unwrap_or(u32::MAX);
    let lag = spacing::duration_between(Network::Mainnet, height(blocks), height(estimated_height));
    let zebrads = unix_time(end_of_service.estimated_time);
    let earliest = zebrads.min(at);
    EosInfo {
        block_height: end_of_service.block_height,
        estimated_time: zebrads
            .checked_sub(lag)
            .map_or(earliest, |date| date.max(earliest)),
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

    const DAY: u64 = 24 * 60 * 60;

    /// zebrad's end of support at `height`, dated `secs` after `now`.
    fn end_of_service(height: u64, now: SystemTime, secs: u64) -> EndOfService {
        let now = now
            .duration_since(UNIX_EPOCH)
            .expect("the tests' clocks are past 1970")
            .as_secs();
        EndOfService {
            block_height: height,
            estimated_time: i64::try_from(now + secs).expect("a test time fits"),
        }
    }

    /// A node 4 weeks behind: zebrad dates the halt from its own tip, 43,776 blocks of 75 s
    /// before the end of support, less a day. The network is 32,256 blocks further on, so the
    /// halt comes 11,520 blocks from now. Before, the date shown was zebrad's, 4 weeks late.
    #[test]
    fn a_lagging_nodes_end_of_support_date_is_moved_by_its_lag() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let zebrads = end_of_service(3_043_776, now, 43_776 * 75 - DAY);
        assert_eq!(
            eos_from(&zebrads, 3_000_000, 3_032_256, now),
            EosInfo {
                block_height: 3_043_776,
                estimated_time: now + Duration::from_secs(11_520 * 75 - DAY),
            }
        );

        // Across NU7 each block counts at its own spacing: 4 blocks at 75 s, then 6 at 25 s.
        let zebrads = end_of_service(3_600_000, now, 30 * DAY);
        assert_eq!(
            eos_from(&zebrads, 3_543_400, 3_543_410, now).estimated_time,
            now + Duration::from_secs(30 * DAY - 4 * 75 - 6 * 25)
        );

        // A node so far behind that the network passed the end of support: the date moves no
        // earlier than zebrad's answer.
        let zebrads = end_of_service(3_043_776, now, 43_776 * 75 - DAY);
        let answered = now + Duration::from_secs(5);
        assert_eq!(
            eos_from(&zebrads, 3_000_000, 3_100_000, answered).estimated_time,
            answered
        );
        // A height too large for a chain counts as the largest one: no overflow.
        assert_eq!(
            eos_from(&zebrads, 0, u64::MAX, answered).estimated_time,
            answered
        );
    }

    #[test]
    fn a_synced_node_keeps_zebrads_date() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let zebrads = end_of_service(3_043_776, now, 11_520 * 75 - DAY);
        let date = now + Duration::from_secs(11_520 * 75 - DAY);
        for (blocks, estimated_height) in [(3_032_256, 3_032_256), (3_032_257, 3_032_256)] {
            assert_eq!(
                eos_from(&zebrads, blocks, estimated_height, now),
                EosInfo {
                    block_height: 3_043_776,
                    estimated_time: date,
                },
                "{blocks} of {estimated_height}"
            );
        }
        // In zebrad's last day its date is before its answer, and stays, lag or none.
        let zebrads = end_of_service(3_043_776, now, 600);
        let answered = now + Duration::from_secs(DAY);
        for estimated_height in [3_043_000, 3_043_100] {
            assert_eq!(
                eos_from(&zebrads, 3_043_000, estimated_height, answered).estimated_time,
                now + Duration::from_secs(600)
            );
        }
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
        for tier in [Tier::Info, Tier::Mempool, Tier::Eos] {
            assert_eq!(cadence.timeout(tier), Duration::from_secs(10), "{tier:?}");
        }
    }

    /// A run of a node at a made-up address, and the receiver of its statistics.
    fn run_and_outputs() -> (Run, Outputs, watch::Receiver<Option<NodeStats>>) {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 1));
        let client = RpcClient::new(addr, PathBuf::from("/nonexistent/.cookie"))
            .expect("a client of a loopback address builds without a runtime");
        let (stats, stats_rx) = watch::channel(None);
        let outputs = Outputs {
            stats,
            details: watch::channel(None).0,
            rpc_error: watch::channel(None).0,
            rpc: watch::channel(None).0,
        };
        (Run::new(addr, client), outputs, stats_rx)
    }

    /// The call in flight of `answer`'s tier comes back with it, as from `next_answer`. Returns
    /// when the call started.
    fn come_back(
        run: &mut Run,
        answer: Answer,
        problem: &mut Option<RpcProblem>,
        out: &Outputs,
    ) -> Instant {
        let tier = answer.tier();
        let (started, _) = run.calls[tier.index()]
            .take()
            .unwrap_or_else(|| panic!("{tier:?} has a call in flight"));
        run.apply((started, answer), problem, out);
        started
    }

    /// A call of `tier` that failed: with a missing cookie, or with a JSON-RPC error once the
    /// node answers.
    fn failed(tier: Tier, node_answers: bool) -> Answer {
        let err = || match node_answers {
            true => RpcError::Rpc {
                code: -32000,
                message: "not ready".into(),
            },
            false => RpcError::Cookie {
                path: PathBuf::from("/nonexistent/.cookie"),
                source: std::io::ErrorKind::NotFound.into(),
            },
        };
        match tier {
            Tier::Tip => Answer::Tip(Err(err())),
            Tier::Info => Answer::Info(Err(err())),
            Tier::Mempool => Answer::Mempool(Err(err())),
            Tier::Eos => Answer::Eos(Err(err())),
        }
    }

    fn tip() -> Answer {
        Answer::Tip(Ok(serde_json::from_value(json!({
            "blocks": 100,
            "estimatedheight": 100,
            "verificationprogress": 1.0,
            "chain": "test",
        }))
        .expect("the fields getblockchaininfo needs")))
    }

    fn info() -> Answer {
        Answer::Info(Ok(serde_json::from_value(
            json!({"build": "v7.0.0", "connections": 8}),
        )
        .expect("getinfo's fields are all optional")))
    }

    fn mempool() -> Answer {
        Answer::Mempool(Ok(
            serde_json::from_value(json!({"size": 42})).expect("the mempool's size")
        ))
    }

    /// Failures from before the node answered do not let the first statistics out without
    /// `getinfo` and `getmempoolinfo`, and their tiers are asked again as soon as the tip
    /// answers. Before, every call that came back counted, so a cookie written late gave
    /// 0 peers and no version until `getinfo` was asked again a minute later.
    #[test]
    fn the_first_statistics_wait_for_calls_made_once_the_node_answers() {
        let cadence = Cadence::default();
        let t0 = Instant::now();
        let later = t0 + cadence.tip;
        let p = &mut None;

        // Every call fails until zebrad writes its cookie; the tip answers 10 s later.
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        for tier in [Tier::Tip, Tier::Info, Tier::Mempool] {
            come_back(&mut run, failed(tier, false), p, &out);
        }
        assert!(!cadence.due(Tier::Info, &run.polled, later, false));
        run.start_due(&cadence, later, false);
        come_back(&mut run, tip(), p, &out);
        assert_eq!(*stats.borrow(), None, "getinfo has not answered the node");
        for tier in [Tier::Info, Tier::Mempool] {
            assert!(cadence.due(tier, &run.polled, later, false), "{tier:?}");
        }
        run.start_due(&cadence, later, false);
        come_back(&mut run, info(), p, &out);
        assert_eq!(*stats.borrow(), None, "getmempoolinfo has not answered");
        come_back(&mut run, mempool(), p, &out);
        let first = stats.borrow().clone().expect("every gated tier answered");
        assert_eq!(first.peers, 8);
        assert_eq!(first.zebrad_version, "7.0.0");
        assert_eq!(first.mempool_transactions, 42);

        // A call in flight when the tip first answers, started before, that then fails: it
        // does not count either, and its tier is asked again at once.
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        come_back(&mut run, failed(Tier::Info, false), p, &out);
        come_back(&mut run, failed(Tier::Tip, false), p, &out);
        run.start_due(&cadence, later, false);
        come_back(&mut run, tip(), p, &out);
        run.start_due(&cadence, later, false);
        let asked = come_back(&mut run, info(), p, &out);
        assert_eq!(asked, later, "asked again with the tip's answer");
        let asked = come_back(&mut run, failed(Tier::Mempool, false), p, &out);
        assert_eq!(asked, t0, "the mempool's first call, still in flight");
        assert_eq!(*stats.borrow(), None, "it failed before the node answered");
        assert!(cadence.due(Tier::Mempool, &run.polled, later, false));
        run.start_due(&cadence, later, false);
        come_back(&mut run, failed(Tier::Mempool, true), p, &out);
        let first = stats
            .borrow()
            .clone()
            .expect("a failure once it answers counts");
        assert_eq!((first.peers, first.mempool_transactions), (8, 0));

        // A failure of a call started with the tip's first answered call counts, even when it
        // comes back first; it is not asked again before its interval.
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        come_back(&mut run, failed(Tier::Mempool, true), p, &out);
        come_back(&mut run, tip(), p, &out);
        come_back(&mut run, info(), p, &out);
        let first = stats.borrow().clone().expect("published");
        assert_eq!((first.peers, first.mempool_transactions), (8, 0));
        assert!(!cadence.due(Tier::Mempool, &run.polled, later, false));
    }

    /// A tip on Mainnet, where end of support is checked.
    fn mainnet_tip() -> Answer {
        Answer::Tip(Ok(serde_json::from_value(json!({
            "blocks": 3_000_000,
            "estimatedheight": 3_032_256,
            "verificationprogress": 0.99,
            "chain": "main",
        }))
        .expect("the fields getblockchaininfo needs")))
    }

    /// An end-of-support check that finds no tip (zebrad then dates the halt from its highest
    /// checkpoint) publishes no date and no problem, and is made again after the tip's interval
    /// instead of the hour; the date of the next check is kept for the hour (bugs-deferred row
    /// 15). Before, zebrad's checkpoint date was kept for the hour as if it was corrected.
    #[test]
    fn an_end_of_support_check_without_a_tip_is_made_again_with_the_tip() {
        let cadence = Cadence::default();
        let t0 = Instant::now();
        let p = &mut None;
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        come_back(&mut run, mainnet_tip(), p, &out);
        come_back(&mut run, info(), p, &out);
        come_back(&mut run, mempool(), p, &out);
        // The tip says Mainnet: the check is due at once.
        run.start_due(&cadence, t0, false);
        come_back(&mut run, Answer::Eos(Ok(EosCheck::NoTip)), p, &out);
        assert!(p.is_none(), "no RPC problem: {p:?}");
        let published = stats.borrow().clone().expect("every gated tier answered");
        assert_eq!(published.eos, None);
        let soon = t0 + cadence.tip;
        let just_before = soon - Duration::from_millis(1);
        assert!(!cadence.due(Tier::Eos, &run.polled, just_before, false));
        assert!(cadence.due(Tier::Eos, &run.polled, soon, false));

        let eos = EosInfo {
            block_height: 3_043_776,
            estimated_time: UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        };
        run.start_due(&cadence, soon, false);
        let dated = Answer::Eos(Ok(EosCheck::Dated(Some(eos.clone()))));
        come_back(&mut run, dated, p, &out);
        let published = stats.borrow().clone().expect("published");
        assert_eq!(published.eos, Some(eos));
        assert_eq!(
            cadence.until_due(Tier::Eos, &run.polled, soon, false),
            cadence.eos,
            "then hourly"
        );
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
